//! Prelinked dependencies: ruv stands in as rustc's linker, links everything that isn't the project's own code into
//! one shared library, once, and then each edit only links the little that's left against it.
//!
//! It only counts if the program behaves the same. Whatever can't be shown to is linked the normal way, see `why not`.
//! For development builds. `[prelink]` in `ruv-config.toml` has `dev = true` and `release = false`.
use crate::{store, util::*};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::{collections::BTreeSet, env, fs, path::{Path, PathBuf}, process::{Command, Output}};

fn run(c: &mut Command) -> Result<Output> { c.output().with_context(|| format!("running {:?}", c.get_program())) }

/// As rustc asked for it. Its output is what the user sees if it fails.
fn normal(linker: &str, args: &[String]) -> Result<i32> { Ok(Command::new(linker).args(args).status().with_context(|| format!("running {linker}"))?.code().unwrap_or(1)) }

fn missing(o: &Output) -> BTreeSet<String> {
    // mold says `undefined symbol: x`, lld too.
    String::from_utf8_lossy(&o.stderr).lines().filter_map(|l| Some(l.split_once("undefined symbol: ")?.1.trim().to_owned())).collect()
}

pub fn main(linker: &str, args: Vec<String>) -> Result<i32> {
    let mut why = String::new();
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
    let _lock = lock(&format!("prelink-{base}"))?;
    let known = read_json(&state).unwrap_or_default();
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
        if !copy.exists() && fs::hard_link(&library, &copy).is_err() { std::os::unix::fs::symlink(&library, &copy)?; }
        let mut c = Command::new(linker);
        c.arg(dir.join("outside.o")).args(args.iter().filter(|a| !outside(a) && !a.contains("-z,now") && *a != "-Wl,--gc-sections")).arg(&library);
        // A copied variable would exist twice. Better an error, and the normal way.
        c.args(["-Wl,-rpath,$ORIGIN/.ruv", "-Wl,-z,lazy", "-Wl,-z,nocopyreloc", "-Wl,--no-demangle"]);
        // It's little work, for which mold's many threads cost more than they bring.
        if mold { c.arg("-Wl,--thread-count=4"); }
        let o = run(&mut c)?;
        if o.status.success() {
            // With everything it will load: is anything left that nobody has? An edit can change that, so every time.
            let l = run(Command::new("ldd").arg("-r").arg(out))?;
            let text = format!("{}{}", String::from_utf8_lossy(&l.stdout), String::from_utf8_lossy(&l.stderr));
            if let Some(l) = text.lines().find(|l| l.contains("undefined symbol") || l.contains("not found")) { let s = format!("something would be missing when it starts: {}", l.trim()); fs::remove_dir_all(&near)?; return no(&s) }
            if known["bridge"].as_array().map_or(0, |b| b.len()) != bridge.symbols.len() || known.is_null() {
                write_atomic(&state, json!({"bridge": bridge.symbols}).to_string().as_bytes())?;
                write_atomic(&common, json!(bridge.symbols.iter().filter(|s| s.contains("___rustc") && s.contains("___rdl_")).collect::<Vec<_>>()).to_string().as_bytes())?
            }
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
