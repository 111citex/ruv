//! Replaces functions in a running program. It's paused, the new code is written next to it, and the old functions are
//! made to jump there. Nothing of the program's own is called for it, so it can't matter what it was in the middle of.
//!
//! What can't be replaced safely is an error, and nothing was touched then.
use anyhow::{Context, Result, bail};
use object::{Object, ObjectSection, ObjectSymbol, RelocationFlags, RelocationTarget, SectionIndex, SectionKind, SymbolKind, SymbolSection, elf};
use std::{collections::{BTreeMap, HashMap, HashSet}, fs, io, os::unix::fs::FileExt, path::{Path, PathBuf}};

/// The compiled pieces of the project's own crates: loose objects, and those in libraries.
pub fn pieces(dir: &Path) -> Result<Vec<Vec<u8>>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)?.flatten().map(|e| e.path()).collect();
    files.sort();
    let mut out = vec![];
    for f in files {
        let data = fs::read(&f)?;
        if f.extension().is_some_and(|x| x == "o") { out.push(data); continue }
        if f.extension().is_none_or(|x| x != "rlib") { continue }
        for m in object::read::archive::ArchiveFile::parse(&*data)?.members() {
            let m = m?;
            if m.name().ends_with(b".o") { out.push(m.data(&*data)?.to_vec()) }
        }
    }
    Ok(out)
}

struct Fixup { at: u64, kind: u32, add: i64, to: Target }
enum Target { Name(String), Local(usize, SectionIndex, u64) }

struct Code<'a> { files: Vec<object::File<'a>>, /** Where each name is defined: file, section, offset, and if it's a function. */ names: HashMap<String, (usize, SectionIndex, u64, bool)> }

impl<'a> Code<'a> {
    fn new(data: &'a [Vec<u8>]) -> Result<Self> {
        let files = data.iter().map(|d| object::File::parse(&**d)).collect::<Result<Vec<_>, _>>()?;
        let mut names = HashMap::new();
        for (i, f) in files.iter().enumerate() {
            for s in f.symbols() {
                if let (SymbolSection::Section(x), Ok(n)) = (s.section(), s.name()) && !n.is_empty() && s.kind() != SymbolKind::Section && !n.starts_with(".L") { names.insert(n.to_owned(), (i, x, s.address(), s.kind() == SymbolKind::Text)); }
            }
        }
        Ok(Code { files, names })
    }

    fn fixups(&self, file: usize, section: SectionIndex) -> Result<Vec<Fixup>> {
        let f = &self.files[file];
        f.section_by_index(section)?.relocations().map(|(at, r)| {
            let RelocationFlags::Elf { r_type } = r.flags() else { bail!("not an ELF object") };
            let RelocationTarget::Symbol(i) = r.target() else { bail!("a reference to nothing") };
            let s = f.symbol_by_index(i)?;
            let name = s.name().unwrap_or_default();
            let to = match s.section() { SymbolSection::Section(x) if name.is_empty() || name.starts_with(".L") || s.kind() == SymbolKind::Section => Target::Local(file, x, s.address()), _ => Target::Name(name.to_owned()) };
            Ok(Fixup { at, kind: r_type.0, add: r.addend(), to })
        }).collect()
    }

    /// The same if it does the same: its bytes, what it refers to by name, and for what has no name, that itself.
    fn print(&self, file: usize, section: SectionIndex, seen: &mut HashSet<(usize, usize)>) -> Result<String> {
        if !seen.insert((file, section.0)) { return Ok("again".into()) }
        let s = self.files[file].section_by_index(section)?;
        let mut h = blake3::Hasher::new();
        h.update(s.data()?);
        for x in self.fixups(file, section)? {
            h.update(format!("{} {} {}", x.at, x.kind, x.add).as_bytes());
            match x.to { Target::Name(n) => { h.update(n.as_bytes()); } Target::Local(f, s, o) => { h.update(format!("{o} {}", self.print(f, s, seen)?).as_bytes()); } }
        }
        Ok(h.finalize().to_hex().to_string())
    }
}

/// Closures are told apart by counting, so after an edit the same name can mean another one with other captures.
/// A new one is only used by new code, the old one stays as it is for whoever still has it.
fn closure(name: &str) -> bool { name.contains("closure") || (name.starts_with("_R") && { let b = name.as_bytes(); b.windows(2).any(|w| w[0] == b'N' && w[1] == b'C') }) }

pub struct Process { pid: i32, mem: fs::File, names: HashMap<String, u64>, slots: HashMap<String, u64>, start: u64, sizes: HashMap<String, u64>, /** For undoing: what the replaced functions began with, and what the names meant. */ old: Vec<(Vec<(u64, Vec<u8>)>, HashMap<String, u64>)>, /** Free memory near the program, from and to. */ room: (u64, u64) }

fn check(r: i64) -> Result<i64> { if r < 0 { Err(io::Error::last_os_error().into()) } else { Ok(r) } }

impl Process {
    /// `pid` has to be our own child, others aren't ours to change.
    pub fn new(pid: i32) -> Result<Self> {
        let mem = fs::File::options().read(true).write(true).open(format!("/proc/{pid}/mem"))?;
        // Its file may be gone or replaced by now. What runs can still be read.
        let exe = PathBuf::from(fs::read_link(format!("/proc/{pid}/exe"))?.to_string_lossy().trim_end_matches(" (deleted)"));
        let mut first: BTreeMap<PathBuf, u64> = BTreeMap::new();
        for l in fs::read_to_string(format!("/proc/{pid}/maps"))?.lines() {
            let w: Vec<&str> = l.split_whitespace().collect();
            if w.len() < 6 || !w[5].starts_with('/') { continue }
            let from = u64::from_str_radix(w[0].split('-').next().unwrap_or_default(), 16)?;
            first.entry(PathBuf::from(w[5])).or_insert(from);
        }
        let start = *first.get(&exe).context("the program isn't loaded yet")?;
        let (mut names, mut slots, mut sizes) = (HashMap::new(), HashMap::new(), HashMap::new());
        let mut order: Vec<_> = first.into_iter().filter(|(p, _)| *p == exe || p.to_string_lossy().contains(".so")).collect();
        order.sort_by_key(|(p, _)| (*p != exe, !p.to_string_lossy().contains("/.ruv/")));
        for (p, base) in order {
            let ours = p == exe || p.to_string_lossy().contains("/.ruv/");
            let Ok(data) = (if p == exe { fs::read(format!("/proc/{pid}/exe")) } else { fs::read(&p) }) else { continue };
            let Ok(f) = object::File::parse(&*data) else { continue };
            let mut add = |s: object::Symbol| {
                // Some of the system's functions are chosen when starting. Their address here is only of what chooses.
                let odd = matches!(s.flags(), object::SymbolFlags::Elf { st_info, .. } if st_info.0 & 15 == elf::STT_GNU_IFUNC.0);
                if s.is_definition() && !odd && s.kind() != SymbolKind::Tls && let Ok(n) = s.name() && !n.is_empty() && !names.contains_key(n) { names.insert(n.to_owned(), base + s.address()); if p == exe { sizes.insert(n.to_owned(), s.size()); } }
            };
            if ours { f.symbols().for_each(&mut add) }
            f.dynamic_symbols().for_each(&mut add);
            if ours && let (Some(r), Some(t)) = (f.dynamic_relocations(), f.dynamic_symbol_table()) {
                use object::ObjectSymbolTable;
                for (at, r) in r { if let RelocationTarget::Symbol(i) = r.target() && let RelocationFlags::Elf { r_type: elf::R_X86_64_GLOB_DAT | elf::R_X86_64_JUMP_SLOT } = r.flags() && let Ok(s) = t.symbol_by_index(i) && let Ok(n) = s.name() { slots.entry(n.to_owned()).or_insert(base + at); } }
            }
        }
        Ok(Process { pid, mem, names, slots, start, sizes, old: vec![], room: (0, 0) })
    }

    fn address(&self, name: &str) -> Result<Option<u64>> {
        if let Some(a) = self.names.get(name) { return Ok(Some(*a)) }
        let Some(s) = self.slots.get(name) else { return Ok(None) };
        let mut b = [0; 8];
        self.mem.read_exact_at(&mut b, *s)?;
        Ok(Some(u64::from_le_bytes(b)).filter(|x| *x != 0))
    }

    /// The names of what was replaced.
    pub fn swap(&mut self, before: &[Vec<u8>], after: &[Vec<u8>]) -> Result<Vec<String>> {
        let (a, b) = (Code::new(before)?, Code::new(after)?);
        let mut changed = vec![];
        for (n, (f, s, _, text)) in &b.names {
            if !text { continue }
            let was = a.names.get(n).map(|(f, s, ..)| a.print(*f, *s, &mut HashSet::new())).transpose()?;
            if was.is_some_and(|w| b.print(*f, *s, &mut HashSet::new()).is_ok_and(|x| x != w)) { changed.push(n.clone()) }
        }
        changed.sort();
        if changed.is_empty() { return Ok(vec![]) }
        let fresh: HashSet<&String> = changed.iter().collect();

        // Lay out the changed functions, and what they need that isn't in the program.
        let mut place: HashMap<(usize, usize), u64> = HashMap::new();
        let mut order = vec![];
        let mut size = 0u64;
        let mut todo: Vec<(usize, SectionIndex)> = changed.iter().map(|n| (b.names[n].0, b.names[n].1)).collect();
        while let Some((f, s)) = todo.pop() {
            if place.contains_key(&(f, s.0)) { continue }
            let x = b.files[f].section_by_index(s)?;
            if matches!(x.kind(), SectionKind::Tls | SectionKind::UninitializedTls) { bail!("a thread-local variable is involved") }
            size = size.next_multiple_of(x.align().max(16));
            place.insert((f, s.0), size);
            order.push((f, s));
            size += x.size();
            for r in b.fixups(f, s)? {
                match r.to {
                    Target::Local(f, s, _) => todo.push((f, s)),
                    Target::Name(n) if fresh.contains(&n) || self.address(&n)?.is_none() => { let d = b.names.get(&n).with_context(|| format!("`{n}` isn't in the running program"))?; todo.push((d.0, d.1)) }
                    Target::Name(_) => {}
                }
            }
        }
        // Room for addresses that code looks up instead of having them built in, and for jumps too far for a short one.
        let table = size.next_multiple_of(16);
        // At most one of each for every reference.
        let (mut got, mut far): (BTreeMap<u64, u64>, BTreeMap<u64, u64>) = Default::default();
        let room = table + 24 * order.iter().map(|(f, s)| b.fixups(*f, *s).map_or(0, |r| r.len() as u64)).sum::<u64>();

        let threads = Threads::stop(self.pid)?;
        // Not in the few bytes about to become a jump.
        let entries: Vec<(String, u64)> = changed.iter().filter(|n| !closure(n)).filter_map(|n| Some((n.clone(), *self.names.get(n)?))).collect();
        for (n, _) in &entries { if self.sizes.get(n).is_some_and(|s| *s < 5) { bail!("`{n}` is too small to be replaced") } }
        for t in &threads.0 { let ip = regs(*t)?.rip; if entries.iter().any(|(_, a)| ip > *a && ip < a + 5) { bail!("busy, try again") } }
        let room = room.next_multiple_of(4096);
        // Taken in big parts. Old versions stay, something may still be running in them.
        if self.room.1 - self.room.0 < room { let n = room.max(32 << 20); let a = map(&threads, self.start, n)?; self.room = (a, a + n) }
        let base = self.room.0;
        self.room.0 += room;

        let mut image = vec![0u8; room as usize];
        let mut next = table;
        for (f, s) in &order {
            let at = place[&(*f, s.0)];
            let x = b.files[*f].section_by_index(*s)?;
            let d = x.data()?;
            image[at as usize..at as usize + d.len()].copy_from_slice(d);
            for r in b.fixups(*f, *s)? {
                let to = match &r.to {
                    Target::Local(f, s, o) => base + place[&(*f, s.0)] + o,
                    Target::Name(n) => match b.names.get(n).and_then(|d| Some(base + place.get(&(d.0, d.1.0))? + d.2)) { Some(x) => x, None => self.address(n)?.with_context(|| format!("`{n}` isn't in the running program"))? },
                };
                let here = base + at + r.at;
                let i = (at + r.at) as usize;
                let mut entry = |m: &mut BTreeMap<u64, u64>, code: bool, image: &mut Vec<u8>| -> u64 {
                    *m.entry(to).or_insert_with(|| {
                        let p = next;
                        if code { image[p as usize..p as usize + 6].copy_from_slice(&[0xff, 0x25, 2, 0, 0, 0]); image[p as usize + 8..p as usize + 16].copy_from_slice(&to.to_le_bytes()); next += 16 }
                        else { image[p as usize..p as usize + 8].copy_from_slice(&to.to_le_bytes()); next += 8 }
                        base + p
                    })
                };
                let short = |to: u64| i32::try_from((to as i64).wrapping_add(r.add).wrapping_sub(here as i64)).ok();
                match object::elf::RelocationType(r.kind) {
                    elf::R_X86_64_64 => image[i..i + 8].copy_from_slice(&(to as i64 + r.add).to_le_bytes()),
                    elf::R_X86_64_PLT32 => { let v = short(to).or_else(|| short(entry(&mut far, true, &mut image))).context("too far to jump")?; image[i..i + 4].copy_from_slice(&v.to_le_bytes()) }
                    elf::R_X86_64_PC32 => { let v = short(to).context("a variable is too far away")?; image[i..i + 4].copy_from_slice(&v.to_le_bytes()) }
                    elf::R_X86_64_GOTPCREL | elf::R_X86_64_GOTPCRELX | elf::R_X86_64_REX_GOTPCRELX => { let v = short(entry(&mut got, false, &mut image)).context("too far")?; image[i..i + 4].copy_from_slice(&v.to_le_bytes()) }
                    k => bail!("a kind of reference that can't be moved ({})", k.0),
                }
            }
        }
        self.mem.write_all_at(&image, base)?;
        // From here on it can't fail halfway: everything is in place, only the jumps are missing.
        let mut undo = (vec![], self.names.clone());
        for (n, a) in &entries {
            let d = &b.names[n];
            let to = base + place[&(d.0, d.1.0)] + d.2;
            let mut j = vec![0xe9u8];
            j.extend(i32::try_from(to as i64 - (*a as i64 + 5)).context("too far to jump")?.to_le_bytes());
            let mut was = vec![0; 5];
            self.mem.read_exact_at(&mut was, *a)?;
            undo.0.push((*a, was));
            self.mem.write_all_at(&j, *a)?;
        }
        // What's new, and closures, are found there from now on. What was replaced is still at its old address, which jumps.
        for (n, (f, s, o, _)) in &b.names {
            if let Some(p) = place.get(&(*f, s.0)) && (closure(n) || !self.names.contains_key(n)) { self.names.insert(n.clone(), base + p + o); }
        }
        self.old.push(undo);
        Ok(changed.into_iter().filter(|n| !n.contains("4core") && !n.contains("5alloc") && !n.contains("3std")).collect())
    }

    /// Back to before the last swap.
    pub fn undo(&mut self) -> Result<()> {
        let Some((code, names)) = self.old.pop() else { return Ok(()) };
        let threads = Threads::stop(self.pid)?;
        // A jump is a single instruction, nobody can be in the middle of one.
        for (a, b) in code { self.mem.write_all_at(&b, a)?; }
        drop(threads);
        self.names = names;
        Ok(())
    }
}

/// All threads of a program, paused until this is dropped.
struct Threads(Vec<i32>);

impl Threads {
    fn stop(pid: i32) -> Result<Self> {
        let mut s = Threads(vec![]);
        // Threads may start new ones while they're being stopped.
        loop {
            let new: Vec<i32> = fs::read_dir(format!("/proc/{pid}/task"))?.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).filter(|t| !s.0.contains(t)).collect();
            if new.is_empty() { return Ok(s) }
            for t in new {
                unsafe {
                    if libc::ptrace(libc::PTRACE_SEIZE, t, 0, 0) != 0 { let e = io::Error::last_os_error(); if e.raw_os_error() == Some(libc::ESRCH) { continue } return Err(e).context("pausing the program") }
                    s.0.push(t);
                    check(libc::ptrace(libc::PTRACE_INTERRUPT, t, 0, 0))?;
                    let mut st = 0;
                    check(libc::waitpid(t, &mut st, libc::__WALL) as i64)?;
                    if !libc::WIFSTOPPED(st) { bail!("the program stopped by itself") }
                }
            }
        }
    }
}

impl Drop for Threads { fn drop(&mut self) { for t in &self.0 { unsafe { libc::ptrace(libc::PTRACE_DETACH, *t, 0, 0); } } } }

fn regs(t: i32) -> Result<libc::user_regs_struct> { unsafe { let mut r = std::mem::zeroed(); check(libc::ptrace(libc::PTRACE_GETREGS, t, 0, &mut r))?; Ok(r) } }

/// Has a paused thread ask the system for memory, close enough to the program for short jumps, and puts it back as it was.
fn map(t: &Threads, start: u64, size: u64) -> Result<u64> {
    let t = *t.0.first().context("no threads")?;
    let old = regs(t)?;
    unsafe {
        *libc::__errno_location() = 0;
        let word = libc::ptrace(libc::PTRACE_PEEKTEXT, t, old.rip, 0);
        if word == -1 && *libc::__errno_location() != 0 { bail!("reading the program") }
        check(libc::ptrace(libc::PTRACE_POKETEXT, t, old.rip, (word & !0xffff) | 0x050f))?;
        let mut got = Err(anyhow::anyhow!("there's no room near the program"));
        for step in 1..200u64 {
            let want = (start - size - step * (4 << 20)) & !4095;
            let mut r = old;
            (r.rax, r.rdi, r.rsi, r.rdx, r.r10, r.r8, r.r9) = (libc::SYS_mmap as u64, want, size, 7, (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED_NOREPLACE) as u64, u64::MAX, 0);
            // Or the system would think it's still in the call it was paused in.
            r.orig_rax = u64::MAX;
            check(libc::ptrace(libc::PTRACE_SETREGS, t, 0, &r))?;
            check(libc::ptrace(libc::PTRACE_SINGLESTEP, t, 0, 0))?;
            let mut st = 0;
            check(libc::waitpid(t, &mut st, libc::__WALL) as i64)?;
            if !libc::WIFSTOPPED(st) { bail!("the program ended") }
            if regs(t)?.rax == want { got = Ok(want); break }
        }
        check(libc::ptrace(libc::PTRACE_POKETEXT, t, old.rip, word))?;
        check(libc::ptrace(libc::PTRACE_SETREGS, t, 0, &old))?;
        got
    }
}

/// `ruv swap-test PROGRAM A B TIMES`: swaps between two versions of its code while it runs.
pub fn test(args: &[String]) -> Result<()> {
    let [program, a, b, n] = args else { bail!("swap-test PROGRAM A B TIMES") };
    let (a, b) = (pieces(Path::new(a))?, pieces(Path::new(b))?);
    let mut c = std::process::Command::new(program).spawn()?;
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let mut p = Process::new(c.id() as i32)?;
    let (mut done, mut busy, mut times) = (0, 0, vec![]);
    for i in 0..n.parse::<usize>()? {
        let (x, y) = if i % 2 == 0 { (&a, &b) } else { (&b, &a) };
        loop {
            let t = std::time::Instant::now();
            match p.swap(x, y) {
                Ok(l) => { times.push(t.elapsed()); if i == 0 { eprintln!("swapped {l:?}") } done += 1; break }
                Err(e) if e.to_string().starts_with("busy") && busy < 1000 => { busy += 1; std::thread::sleep(std::time::Duration::from_millis(1)) }
                Err(e) => { let _ = c.kill(); return Err(e) }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
        if let Some(s) = c.try_wait()? { bail!("the program ended after {done} swaps: {s}") }
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    let alive = c.try_wait()?.is_none();
    times.sort();
    eprintln!("{done} swaps, {busy} retries, {:?} each, still running: {alive}", times[times.len() / 2]);
    if std::env::var_os("RUV_SWAP_WAIT").is_none() { c.kill()? }
    c.wait()?;
    Ok(())
}
