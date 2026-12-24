//! Prelinked dependencies: ruv stands in as rustc's linker, links everything that isn't the project's own code into
//! one shared library, once, and then each edit only links the little that's left against it.
//!
//! It only counts if the program behaves the same. Whatever can't be shown to is linked the normal way, see `why not`.
//! For development builds. `[prelink]` in `ruv-config.toml` has `dev = true` and `release = false`.
use crate::{store, util::*};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::{collections::BTreeSet, env, fs, path::{Path, PathBuf}, os::unix::process::CommandExt, process::{Command, Output, Stdio}};

fn run(c: &mut Command) -> Result<Output> { c.output().with_context(|| format!("running {:?}", c.get_program())) }

/// As rustc asked for it. Its output is what the user sees if it fails.
fn normal(linker: &str, args: &[String]) -> Result<i32> { Ok(Command::new(linker).args(args).status().with_context(|| format!("running {linker}"))?.code().unwrap_or(1)) }

fn missing(o: &Output) -> BTreeSet<String> {
    // mold says `undefined symbol: x`, lld too.
    String::from_utf8_lossy(&o.stderr).lines().filter_map(|l| Some(l.split_once("undefined symbol: ")?.1.trim().to_owned())).collect()
}

pub fn main(linker: &str, args: Vec<String>) -> Result<i32> {
    let mut why = String::new();
    if let Some(d) = env::var_os("RUV_LINK_NAMES") { if busy(false)?.is_some() && let Err(e) = stand_in(linker, Path::new(&d)) { fs::write(Path::new(&d).join("no-stand-in"), format!("{e:#}"))? } return Ok(0) }
    if let Some(d) = env::var_os("RUV_LINK_LATER") {
        // Nobody waits for it. If it doesn't work out, the next edit finds out why.
        unsafe { libc::nice(10); }
        let r = busy(false).and_then(|b| if b.is_some() { prelinked(linker, &args, &mut why) } else { Ok(false) });
        let _ = fs::remove_dir_all(d);
        return r.map(|_| 0)
    }
    // For replacing functions while it runs: what the program is made of, before rustc deletes it.
    if let Some(d) = env::var_os("RUV_LINK_KEEP") {
        let mine = env::var("RUV_LINK_MINE").unwrap_or_default();
        fs::create_dir_all(&d)?;
        for a in args.iter().map(Path::new) {
            let n = a.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if n.ends_with(".rcgu.o") || mine.split(' ').any(|m| m == n && !m.is_empty()) { fs::copy(a, Path::new(&d).join(n))?; }
        }
    }
    match prelinked(linker, &args, &mut why) {
        Ok(true) => Ok(0),
        r => {
            let code = normal(linker, &args)?;
            // Only if the normal way works was it prelinking's fault, and not a mistake in the program.
            if code == 0 && let Some(base) = env::var_os("RUV_LINK_NOTE") { let _ = fs::write(base, r.err().map_or(why, |e| format!("{e:#}"))); }
            Ok(code)
        }
    }
}

/// What the compiler driver would start the linker with. Asking it takes as long as linking does, and the answer only
/// depends on the arguments, not on what the files among them are called.
fn direct(linker: &str, args: &[String]) -> Option<Command> {
    let out = args.iter().position(|a| a == "-o")? + 1;
    let file = |i: usize| i == out || (!args[i].starts_with('-') && (args[i].ends_with(".o") || args[i].ends_with(".rlib") || args[i].ends_with(".so")));
    // rustc's own folder for the time being, named at random.
    let temp = args.iter().flat_map(|a| a.split('/')).find(|p| p.len() == 11 && p.starts_with("rustc") && p.bytes().all(|b| b.is_ascii_alphanumeric())).unwrap_or("\u{1}");
    let shape: Vec<String> = args.iter().enumerate().map(|(i, a)| if file(i) { "\0".into() } else { a.replace(temp, "\u{1}") }).collect();
    let stamp = |p: &Path| fs::metadata(p).ok().map(|m| (m.modified().ok(), m.len()));
    let which = |n: &str| if n.contains('/') { Some(n.into()) } else { env::split_paths(&env::var_os("PATH")?).map(|d| d.join(n)).find(|p| p.is_file()) };
    let driver = which(linker)?;
    // Only clang answers in a way that leaves nothing out. It may read settings from there.
    if !driver.file_name()?.to_str()?.starts_with("clang") { return None }
    let settings: Vec<_> = ["/etc/clang", "/usr/lib/gcc/x86_64-pc-linux-gnu"].iter().flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten()).map(|e| (e.path(), stamp(&e.path()))).collect();
    let kept = root().join("prelinked").join(format!("call-{}", hash(&format!("1 {driver:?} {:?} {settings:?} {shape:?}", stamp(&driver)))));
    let known = read_json(&kept).and_then(|v| serde_json::from_value::<Vec<(Option<usize>, String)>>(v).ok()).filter(|k| k.first().is_some_and(|k| Path::new(&k.1).is_file()));
    let call = match known {
        Some(k) => k,
        None => {
            let o = run(Command::new(&driver).arg("-###").args(args)).ok()?;
            let words = quoted(String::from_utf8_lossy(&o.stderr).trim_end().lines().last()?)?;
            if !o.status.success() || !words.first()?.contains("mold") { return None }
            let k: Vec<(Option<usize>, String)> = words.into_iter().map(|w| match (0..args.len()).find(|i| file(*i) && args[*i] == w) { Some(i) => (Some(i), String::new()), None => (None, w.replace(temp, "\u{1}")) }).collect();
            // Every file has to be in there, or this isn't understood well enough.
            if (0..args.len()).any(|i| file(i) && !k.iter().any(|x| x.0 == Some(i) || x.0.is_some_and(|j| args[j] == args[i]))) { return None }
            write_atomic(&kept, json!(k).to_string().as_bytes()).ok()?;
            k
        }
    };
    let mut c = Command::new(&call[0].1);
    c.args(call[1..].iter().map(|(i, w)| i.map_or_else(|| w.replace('\u{1}', temp), |i| args[i].clone())));
    Some(c)
}

/// Words the way clang prints them: each in quotes, with backslashes before special characters.
fn quoted(s: &str) -> Option<Vec<String>> {
    let (mut v, mut it) = (vec![], s.chars().peekable());
    loop {
        while it.next_if(|c| *c == ' ').is_some() {}
        match it.next() { None => return Some(v), Some('"') => {} _ => return None }
        let mut w = String::new();
        loop { match it.next()? { '"' => break, '\\' => w.push(it.next()?), c => w.push(c) } }
        v.push(w);
    }
}

/// A library with the same name as the real one, and nothing in it but the names that programs used so far. The linker
/// only wants to know they exist, and goes through all of them each time: that's a thousand instead of a hundred thousand.
///
/// Programs load the real one. A name that isn't in here yet is an error, and then the real one is used for linking too.
fn stand_in(linker: &str, dir: &Path) -> Result<()> {
    use object::{Object, ObjectSymbol, SymbolKind};
    let library = fs::read_dir(dir)?.flatten().map(|e| e.path()).find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("libruv-"))).context("no library")?;
    let wanted: BTreeSet<String> = serde_json::from_value(read_json(&dir.join("wanted")).context("nothing is wanted")?)?;
    let data = fs::read(&library)?;
    let elf = object::File::parse(&*data)?;
    let mut s = String::from(".text\n");
    for x in elf.dynamic_symbols() {
        let n = x.name()?;
        if n.is_empty() || n.contains(['"', '\\', '\n']) { continue }
        // What it needs from the program: that has to be visible there.
        if x.is_undefined() { if !x.is_weak() && (n.starts_with("_R") || n.starts_with("_ZN") || n.starts_with("__rust")) { s += &format!(".data\n.quad \"{n}\"\n") } continue }
        if !wanted.contains(n) { continue }
        s += match x.kind() { SymbolKind::Text => ".text\n", SymbolKind::Tls => ".section .tdata,\"awT\",@progbits\n", _ => ".data\n" };
        s += &format!(".globl \"{n}\"\n.type \"{n}\",@{}\n.size \"{n}\",{}\n\"{n}\": .byte 0\n", match x.kind() { SymbolKind::Text => "function", SymbolKind::Tls => "tls_object", _ => "object" }, x.size());
    }
    let tmp = dir.join(format!("stand-in.{}", std::process::id()));
    fs::write(tmp.with_extension("s"), s + ".section .note.GNU-stack,\"\",@progbits\n")?;
    let o = run(Command::new(linker).args(["-shared", "-nostdlib", "-fuse-ld=mold", "-Wl,-z,undefs"]).arg(format!("-Wl,-soname,{}", library.file_name().unwrap().to_string_lossy())).arg("-o").arg(&tmp).arg(tmp.with_extension("s")))?;
    let _ = fs::remove_file(tmp.with_extension("s"));
    if !o.status.success() { let _ = fs::remove_file(&tmp); bail!("{}", String::from_utf8_lossy(&o.stderr)) }
    Ok(fs::rename(tmp, dir.join("stand-in.so"))?)
}

/// Adds what this program uses to the names, in the background. It's for the next edit.
fn want(linker: &str, dir: &Path, program: &Path) -> Result<()> {
    use object::{Object, ObjectSymbol};
    if dir.join("no-stand-in").exists() { return Ok(()) }
    let data = fs::read(program)?;
    let mut names: BTreeSet<String> = read_json(&dir.join("wanted")).and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    names.extend(object::File::parse(&*data)?.dynamic_symbols().filter(|x| x.is_undefined()).filter_map(|x| x.name().ok().map(str::to_owned)));
    write_atomic(&dir.join("wanted"), json!(names).to_string().as_bytes())?;
    Command::new(env::current_exe()?).env("RUV_LINK", linker).env("RUV_LINK_NAMES", dir).current_dir("/").process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    Ok(())
}

struct Bridge { symbols: BTreeSet<String> }

impl Bridge {
    /// Hidden functions can't be called from outside a library. These two halves pass calls on under another name.
    fn build(&self, linker: &str, dir: &Path) -> Result<(PathBuf, PathBuf)> {
        let end = ".section .note.GNU-stack,\"\",@progbits\n";
        let inside: String = self.symbols.iter().map(|x| format!(".globl \"ruv.{x}\"\n.type \"ruv.{x}\",@function\n\"ruv.{x}\": jmp \"{x}\"\n")).collect();
        let outside: String = self.symbols.iter().map(|x| format!(".globl \"{x}\"\n.hidden \"{x}\"\n.type \"{x}\",@function\n\"{x}\": jmp *\"ruv.{x}\"@GOTPCREL(%rip)\n")).collect();
        let make = |n: &str, s: String| -> Result<PathBuf> {
            let (from, to) = (dir.join(format!("{n}.s")), dir.join(format!("{n}.o")));
            fs::write(&from, format!(".text\n{s}{end}"))?;
            if !run(Command::new(linker).arg("-c").arg(&from).arg("-o").arg(&to))?.status.success() { bail!("the bridge didn't assemble") }
            Ok(to)
        };
        Ok((make("inside", inside)?, make("outside", outside)?))
    }
}

/// Does the same again in the background, with copies: rustc deletes its files once it's done.
fn later(linker: &str, args: &[String], base: &str, outside: impl Fn(&String) -> bool) -> Result<()> {
    let d = root().join("prelinked").join(format!("{base}.{}", std::process::id()));
    let out = args.iter().position(|a| a == "-o").context("no output")? + 1;
    fs::create_dir_all(&d)?;
    let new = args.iter().enumerate().map(|(i, a)| {
        if i == out { return Ok(d.join("program").display().to_string()) }
        if outside(a) || a.starts_with('-') || !Path::new(a).is_file() { return Ok(a.clone()) }
        let to = d.join(format!("{i}")).join(Path::new(a).file_name().context("no name")?);
        fs::create_dir_all(to.parent().unwrap())?;
        fs::copy(a, &to)?;
        Ok(to.display().to_string())
    }).collect::<Result<Vec<String>>>();
    let start = |new| Ok(Command::new(env::current_exe()?).args(new).env("RUV_LINK", linker).env("RUV_LINK_LATER", &d).current_dir("/")
        .process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ())?);
    new.and_then(start).inspect_err(|_| { let _ = fs::remove_dir_all(&d); })
}

fn prelinked(linker: &str, args: &[String], why: &mut String) -> Result<bool> {
    let mut no = |s: &str| { *why = s.to_owned(); Ok(false) };
    let has = |s: &str| args.iter().any(|a| a == s);
    let mold = args.iter().any(|a| a.starts_with("-fuse-ld=") && a.contains("mold"));
    if !mold && !args.iter().any(|a| a.starts_with("-fuse-ld=") && a.contains("lld")) { return no("it needs mold or lld as the linker") }
    if args.iter().any(|a| a.starts_with('@')) || has("-shared") || !has("-pie") || !cfg!(target_arch = "x86_64") { return no("it's not a usual program for x86-64") }
    let sysroot = env::var("RUV_LINK_SYSROOT")?;
    let kept = root().join("store");
    // The project's own may be anywhere, and would make a new library with every edit.
    let mine = env::var("RUV_LINK_MINE").unwrap_or_default();
    let mine: Vec<&str> = mine.split(' ').collect();
    let outside = |a: &String| a.ends_with(".rlib") && !Path::new(a).file_name().is_some_and(|n| mine.iter().any(|m| *m == n)) && (Path::new(a).starts_with(&kept) || a.starts_with(&sysroot));
    let theirs: Vec<&String> = args.iter().filter(|a| outside(a)).collect();
    if theirs.len() < 10 { return no("there are too few dependencies for it to help") }
    let at = args.iter().position(|a| a == "-o").context("no output")?;
    let out = Path::new(args.get(at + 1).context("no output")?);

    // Everything else that could change what the library is. Folders with the project's own work in them aren't.
    let mut rest: Vec<&String> = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-L" { if let Some(d) = it.next() && !Path::new(d).starts_with(root().join("inc")) { rest.extend([a, d]) } }
        else if a.starts_with("-l") || a.starts_with("-fuse-ld=") || a == "-m64" || a == "-nodefaultlibs" || (a.starts_with("-L") && a.len() > 2) || a == "-Wl,-Bstatic" || a == "-Wl,-Bdynamic" { rest.push(a) }
    }
    let base = hash(&format!("3 {linker} {theirs:?} {rest:?}"));
    let state = root().join("prelinked").join(&base);
    // Waiting for that would take longer than the normal way.
    let going = |e: fs::DirEntry| e.file_name().to_string_lossy().starts_with(&format!("{base}.")) && e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().unwrap_or_default().as_secs() < 20);
    if env::var_os("RUV_LINK_LATER").is_none() && env::var_os("RUV_LINK_KEEP").is_none() && !state.exists() && fs::read_dir(root().join("prelinked")).into_iter().flatten().flatten().any(going) { return no("it's being prelinked right now, and used from the next edit on") }
    let _lock = lock(&format!("prelink-{base}"))?;
    let known = read_json(&state).unwrap_or_default();
    // The first time takes longest, and there may never be an edit. The normal way is quicker now, and this can follow.
    if known.is_null() && env::var_os("RUV_LINK_LATER").is_none() && env::var_os("RUV_LINK_KEEP").is_none() && later(linker, args, &base, outside).is_ok() { return no("it was linked for the first time, and is prelinked from the next edit on") }
    if let Some(s) = known["no"].as_str() { return no(s) }
    let mut bridge = Bridge { symbols: known["bridge"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_owned)).collect() };
    // The standard library's own are needed by every program, so another one's are a good start.
    let common = root().join("prelinked").join(format!("std-{}", hash(&theirs.iter().filter(|a| a.starts_with(&sysroot)).map(|a| a.as_str()).collect::<Vec<_>>().join(" "))));
    if known.is_null() { bridge.symbols.extend(read_json(&common).unwrap_or_default().as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_owned))) }
    let give_up = |s: &str| -> Result<()> { write_atomic(&state, json!({"no": s}).to_string().as_bytes()) };

    if known.is_null() {
        // `__start_x` and `__stop_x` around a section only see one half of it if it's split in two.
        let o = run(Command::new("readelf").arg("-SW").args(&theirs))?;
        let text = String::from_utf8_lossy(&o.stdout);
        let odd = text.lines().filter_map(|l| l.trim_start().strip_prefix('[')?.split_once("] ")?.1.split_whitespace().next()).find(|n| n.chars().all(|c| c.is_alphanumeric() || c == '_') && !matches!(*n, "NULL" | "Name"));
        if !o.status.success() || odd.is_some() { let s = format!("a dependency has the section {}, which must stay in one piece", odd.unwrap_or("?")); give_up(&s)?; return no(&s) }
    }

    for _ in 0..4 {
        let id = hash(&format!("{base} {:?}", bridge.symbols));
        let dir = store::dir(&id);
        let name = format!("libruv-{}.so", &id[..12]);
        let library = dir.join(&name);
        if !dir.join("ok").exists() {
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir)?;
            let (inside, _) = bridge.build(linker, &dir)?;
            // Only Rust's own names go out. Bundled C code must not stand in for the system's, which drivers may load later.
            fs::write(dir.join("names"), "{ global: _R*; _ZN*17h*E; __rust*; rust_*; \"ruv.*\"; ruv.*; local: *; };\n")?;
            let o = run(Command::new(linker).arg("-shared").arg("-o").arg(&library).arg(&inside).args([format!("-Wl,-soname,{name}"), format!("-Wl,--version-script={}", dir.join("names").display())])
                .args(["-Wl,-z,undefs", "-Wl,-z,lazy", "-Wl,-Bsymbolic", "-Wl,--whole-archive"]).args(&theirs).arg("-Wl,--no-whole-archive").args(&rest))?;
            if !o.status.success() { let s = format!("the library didn't link: {}", String::from_utf8_lossy(&o.stderr).lines().next().unwrap_or_default()); give_up(&s)?; return no(&s) }
            fs::write(dir.join("ok"), "")?;
        }
        let _ = fs::File::options().write(true).open(dir.join("ok")).and_then(|f| f.set_modified(std::time::SystemTime::now()));

        let near = out.parent().context("no folder")?.join(".ruv");
        fs::create_dir_all(&near)?;
        let copy = near.join(&name);
        if !copy.exists() { let _ = fs::remove_file(&copy); }
        if !copy.exists() && fs::hard_link(&library, &copy).is_err() { std::os::unix::fs::symlink(&library, &copy)?; }
        let mut c: Vec<String> = vec![dir.join("outside.o").display().to_string()];
        c.extend(args.iter().filter(|a| !outside(a) && !a.contains("-z,now") && *a != "-Wl,--gc-sections").cloned());
        let place = c.len();
        c.push(library.display().to_string());
        // A copied variable would exist twice. Better an error, and the normal way.
        c.extend(["-Wl,-rpath,$ORIGIN/.ruv", "-Wl,-z,lazy", "-Wl,-z,nocopyreloc", "-Wl,--no-demangle"].map(String::from));
        // It's little work, for which mold's many threads cost more than they bring.
        if mold { c.push("-Wl,--thread-count=4".into()); }
        let t = std::time::Instant::now();
        let go = |c: &[String]| -> Result<Output> {
            if mold && let Some(mut d) = direct(linker, c) && let Ok(o) = run(&mut d) && o.status.success() { return Ok(o) }
            run(Command::new(linker).args(c))
        };
        let names = dir.join("stand-in.so");
        let quick = mold && names.exists() && {
            let mut c = c.clone();
            c[place] = names.display().to_string();
            direct(linker, &c).and_then(|mut d| run(&mut d).ok()).is_some_and(|o| o.status.success())
        };
        let o = if quick { Output { status: Default::default(), stdout: vec![], stderr: vec![] } } else { go(&c)? };
        let linked = t.elapsed();
        if o.status.success() {
            // With everything it will load: is anything left that nobody has? An edit can change that, so every time.
            let l = run(Command::new("ldd").arg("-r").arg(out))?;
            if let Some(f) = env::var_os("RUV_LINK_TIMES") { let _ = fs::write(f, format!("quick {quick}, linker {linked:.0?}, check {:.0?}", t.elapsed() - linked)); }
            let text = format!("{}{}", String::from_utf8_lossy(&l.stdout), String::from_utf8_lossy(&l.stderr));
            if let Some(l) = text.lines().find(|l| l.contains("undefined symbol") || l.contains("not found")) { let s = format!("something would be missing when it starts: {}", l.trim()); fs::remove_dir_all(&near)?; return no(&s) }
            if known["bridge"].as_array().map_or(0, |b| b.len()) != bridge.symbols.len() || known.is_null() {
                write_atomic(&state, json!({"bridge": bridge.symbols}).to_string().as_bytes())?;
                write_atomic(&common, json!(bridge.symbols.iter().filter(|s| s.contains("___rustc") && s.contains("___rdl_")).collect::<Vec<_>>()).to_string().as_bytes())?
            }
            if mold && !quick { let _ = want(linker, &dir, out); }
            return Ok(true)
        }
        let _ = fs::remove_file(&copy);
        let need = missing(&o);
        if need.is_empty() || need.is_subset(&bridge.symbols) { let _ = fs::remove_dir_all(&near); return no(&format!("the program didn't link: {}", String::from_utf8_lossy(&o.stderr).lines().next().unwrap_or_default())) }
        // Only functions can be passed on. The rest, and what's not there at all, is for the normal way.
        let o = run(Command::new("nm").arg(&library))?;
        let functions: BTreeSet<String> = String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| { let mut w = l.split_whitespace(); let (_, k, n) = (w.next()?, w.next()?, w.next()?); matches!(k, "t" | "T" | "W" | "w").then(|| n.to_owned()) }).filter(|n| need.contains(n)).collect();
        if let Some(x) = need.difference(&functions).next() { let _ = fs::remove_dir_all(&near); return no(&format!("{x} can't be reached in a library")) }
        bridge.symbols.extend(need);
    }
    no("it didn't settle")
}
