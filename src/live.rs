//! `ruv run hot`: the program keeps running while its code changes. It needs nothing from the program.
//!
//! ```toml
//! [hot]
//! hold = "once"       # hold Enter for the first swap, then they happen by themselves. Or "always", or "auto"
//! hold_seconds = 5
//! ```
use crate::{config, daemon::Watch, shape::{self, Sources}, swap::{self, Process}, ui::{Ui, time}};
use anyhow::Result;
use std::{fs, os::unix::process::ExitStatusExt, path::{Path, PathBuf}, process::{Child, Command, ExitStatus, Stdio}, time::{Duration, Instant}};

pub struct Built { pub program: PathBuf, pub pieces: PathBuf, pub folders: Vec<PathBuf> }
type Pieces = Vec<Vec<u8>>;
struct Version { pieces: Pieces, sources: Sources }

/// Shaders, texts and the like: a program reads them when it starts, or they're inside of it. Code can be swapped either way.
fn asset(p: &Path) -> bool { p.extension().is_none_or(|x| x != "rs" && x != "toml") }
fn code(s: &Sources) -> Sources { s.iter().filter(|x| !asset(x.0)).map(|(k, v)| (k.clone(), v.clone())).collect() }
fn assets(old: &Sources, new: &Sources) -> Vec<PathBuf> { old.keys().chain(new.keys()).filter(|p| asset(p) && old.get(*p) != new.get(*p)).cloned().collect::<std::collections::BTreeSet<_>>().into_iter().collect() }

fn sources(folders: &[PathBuf]) -> Sources {
    fn walk(d: &Path, o: &mut Sources) {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let (p, n) = (e.path(), e.file_name().to_string_lossy().into_owned());
            if n.starts_with('.') || n.ends_with('~') || n == "target" { continue }
            if p.is_dir() { if !p.join("CACHEDIR.TAG").exists() { walk(&p, o) } }
            else if let Ok(s) = fs::read(&p) { if n != "Cargo.lock" && n != "README.md" { o.insert(p, String::from_utf8(s).unwrap_or_else(|e| blake3::hash(e.as_bytes()).to_string())); } }
        }
    }
    let mut o = Sources::new();
    for f in folders { walk(f, &mut o) }
    o
}

/// Keys one by one, and as before when it's over, however it ends.
struct Keys(Option<libc::termios>);
impl Keys {
    fn new() -> Self {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::isatty(0) == 0 || libc::tcgetattr(0, &mut t) != 0 { return Keys(None) }
            let old = t;
            t.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            (t.c_cc[libc::VMIN], t.c_cc[libc::VTIME]) = (0, 0);
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Keys(Some(old))
        }
    }
    fn read(&self) -> Vec<u8> {
        if self.0.is_none() { return vec![] }
        let mut b = [0u8; 256];
        let n = unsafe { libc::read(0, b.as_mut_ptr().cast(), b.len()) };
        b[..n.max(0) as usize].to_vec()
    }
}
impl Drop for Keys { fn drop(&mut self) { if let Some(t) = &self.0 { unsafe { libc::tcsetattr(0, libc::TCSANOW, t); } } } }

fn start(b: &Built, args: &[String]) -> Result<Child> { Ok(Command::new(&b.program).args(args).stdin(Stdio::null()).spawn()?) }

/// The part of a mangled name people know: the last two words of it.
fn short(n: &str) -> String {
    let (mut words, mut i, b) = (vec![], 2, n.as_bytes());
    while i < b.len() {
        if !b[i].is_ascii_digit() || b[i - 1] == b's' { i += 1; continue }
        let from = i;
        while i < b.len() && b[i].is_ascii_digit() { i += 1 }
        let len: usize = n[from..i].parse().unwrap_or(0);
        if len == 0 || i + len > b.len() { continue }
        let w = &n[i..i + len];
        if w.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') && w.bytes().any(|c| c.is_ascii_alphabetic()) { words.push(w.trim_start_matches('_')); i += len }
    }
    words.last().map_or(n.into(), |w| w.to_string())
}

fn names(v: &[String]) -> String {
    let mut l: Vec<String> = v.iter().map(|n| short(n)).collect();
    l.sort();
    l.dedup();
    if l.len() > 3 { format!("{} and {} more", l[..3].join(", "), l.len() - 3) } else { l.join(", ") }
}

pub fn run(project: &Path, args: &[String], build: &dyn Fn(bool) -> Result<Option<Built>>) -> Result<i32> {
    let c = config::ours(project);
    let hot = c.get("hot");
    let hold = hot.and_then(|h| h.get("hold")).and_then(|h| h.as_str()).unwrap_or("once").to_owned();
    let seconds = hot.and_then(|h| h.get("hold_seconds")).and_then(|h| h.as_float().or(h.as_integer().map(|i| i as f64))).unwrap_or(5.0).clamp(0.0, 60.0);
    let ui = Ui::new(project, false, false, Instant::now());
    let Some(mut built) = build(true)? else { return Ok(101) };
    let load = |b: &Built| -> Result<Version> { Ok(Version { pieces: swap::pieces(&b.pieces)?, sources: sources(&b.folders) }) };
    let mut watch = Watch::new()?;
    for f in &built.folders { watch.add(f) }
    let mut now = load(&built)?;
    // Read once so that only real changes count from here on.
    let keys = Keys::new();
    let mut child = start(&built, args)?;
    let mut born = Instant::now();
    let mut process: Option<Process> = None;
    let mut before: Vec<Version> = vec![];
    let mut allowed = hold == "auto";
    let mut next: Option<(Version, Option<String>)> = None;
    let mut last: Option<(Instant, Vec<String>)> = None;
    let mut held: Option<(Instant, Instant)> = None;
    // What it was started with, and the changed files that were mentioned already.
    let mut began = now.sources.clone();
    let mut told: Vec<(PathBuf, Option<String>)> = vec![];
    let mut lost = false;
    ui.done("Hot", if allowed { "changes are swapped in as you save. That can be unstable" } else { "save a change, and it can be swapped in" }, "u undoes, r restarts, q quits");

    loop {
        if let Some(s) = child.try_wait()? {
            let bad = |s: ExitStatus| s.signal().is_some() || s.code() == Some(101) || s.code() == Some(134);
            match last.take() {
                Some((t, v)) if bad(s) && t.elapsed() < Duration::from_secs(30) => {
                    ui.alert(&format!("Crashed after swapping {}. Starting again, with a normal build", names(&v)));
                    let Some(b) = build(false)? else { return Ok(101) };
                    (built, allowed, next, process) = (b, false, None, None);
                    before.clear();
                    now = load(&built)?;
                    began = now.sources.clone();
                    told.clear();
                    child = start(&built, args)?;
                    born = Instant::now();
                    continue
                }
                _ => return Ok(s.code().unwrap_or(128 + s.signal().unwrap_or(0))),
            }
        }
        // What it's made of is read now: the next build replaces its file.
        if process.is_none() && born.elapsed() > Duration::from_millis(400) {
            process = match Process::new(child.id() as i32) {
                Ok(p) => Some(p),
                Err(e) => { if born.elapsed() > Duration::from_secs(3) && !lost { lost = true; ui.alert(&format!("Can't get into the program to swap: {e:#}")) } None }
            }
        }

        let mut again = false;
        if process.is_some() && watch.wait(if held.is_some() { 5 } else { 30 }) {
            while watch.wait(20) {}
            let t = Instant::now();
            match build(false)? {
                None => ui.alert("Not swapped, it doesn't compile"),
                Some(b) => {
                    let v = load(&b)?;
                    built = b;
                    let files: Vec<_> = assets(&began, &v.sources).into_iter().map(|p| { let s = v.sources.get(&p).cloned(); (p, s) }).collect();
                    if !files.is_empty() && files != told {
                        ui.alert(&format!("{} is only read at the start. Press r to restart with it", files.iter().take(3).filter_map(|f| f.0.file_name()).map(|n| n.to_string_lossy()).collect::<Vec<_>>().join(", ")));
                    }
                    told = files;
                    let (old, new) = (code(&now.sources), code(&v.sources));
                    if old == new { now.sources = v.sources; next = None } else {
                        let why = shape::restart(&old, &new);
                        match &why {
                            Some(_) if matches!(&next, Some((_, x)) if *x == why) => {}
                            Some(w) => ui.alert(&format!("Restart needed: {w}. Press Enter when you're ready")),
                            None if !allowed => ui.alert(&format!("Ready. Hold Enter for {seconds} seconds to swap it into the running program. It may crash it")),
                            None => {}
                        }
                        if why.is_none() && !allowed { ui.done("Built", "", &time(t.elapsed())) }
                        next = Some((v, why));
                    }
                }
            }
            held = None;
        } else if process.is_none() { std::thread::sleep(Duration::from_millis(30)) }

        for k in keys.read() {
            match k {
                b'\r' | b'\n' => { let t = Instant::now(); held = Some((held.map_or(t, |h| h.0), t)); }
                b'u' if !before.is_empty() => {
                    if let Some(p) = &mut process { match p.undo() { Ok(()) => { now = before.pop().unwrap(); last = None; next = None; ui.done("Undone", "the functions from before are back", "") } Err(e) => ui.alert(&format!("Not undone: {e:#}")) } }
                }
                b'r' => again = true,
                b'q' | 3 => { let _ = child.kill(); child.wait()?; return Ok(0) }
                _ => {}
            }
        }
        let mut go = allowed;
        if let Some((from, seen)) = held {
            match &next {
                Some((_, Some(_))) => { again = true; held = None }
                // Holding a key is it coming again and again. The first time takes longer.
                Some((_, None)) if seen.elapsed() < Duration::from_millis(900) => {
                    let part = if seconds == 0.0 { 1.0 } else { (seen - from).as_secs_f64() / seconds };
                    ui.bar(part.min(1.0));
                    if part >= 1.0 { go = true; held = None; ui.clear() }
                }
                Some(_) => { held = None; ui.clear() }
                None => { again = !told.is_empty(); held = None }
            }
        }
        if again {
            // Always: something else may have put its own build in the place of the program.
            let Some(b) = build(false)? else { ui.alert("Not restarted, it doesn't compile"); continue };
            built = b;
            let _ = child.kill();
            child.wait()?;
            now = load(&built)?;
            (next, began, lost) = (None, now.sources.clone(), false);
            told.clear();
            before.clear();
            (process, last, held) = (None, None, None);
            child = start(&built, args)?;
            born = Instant::now();
            ui.done("Restarted", "", "");
            continue
        }
        if go && matches!(next, Some((_, None))) && let Some(p) = &mut process {
            let (v, _) = next.take().unwrap();
            let t = Instant::now();
            let r = loop { match p.swap(&now.pieces, &v.pieces) { Err(e) if e.to_string().starts_with("busy") && t.elapsed() < Duration::from_secs(2) => std::thread::sleep(Duration::from_millis(1)), r => break r } };
            match r {
                Ok(l) if l.is_empty() => { now = v; ui.done("Same", "the change makes no difference to the code", "") }
                Ok(l) => {
                    ui.done("Swapped", &names(&l), &time(t.elapsed()));
                    before.push(std::mem::replace(&mut now, v));
                    // Each is a whole copy of what the program is made of, so not without end.
                    if before.len() > 10 { before.remove(0); }
                    last = Some((Instant::now(), l));
                    if hold == "once" { allowed = true }
                }
                Err(e) => { ui.alert(&format!("Restart needed: {e:#}. Press Enter when you're ready")); next = Some((v, Some(String::new()))) }
            }
        }
    }
}
