//! Builds when a file is saved, so it's done before it's asked for. One for each project, started by any ruv there.
//!
//! In `ruv-config.toml` or `~/.config/ruv/config.toml`:
//!
//! ```toml
//! [daemon]
//! enabled = true
//! build_after_check = true   # code without errors is built in the background. false: only when asked for
//! idle_minutes = 30     # quits after this long without a save or a command
//! [memory]
//! limit = "30%"         # of memory, at most, for files read ahead. "0%" turns it off
//! ```
use crate::{config, hot, util::*};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{collections::{HashMap, HashSet}, env, fs, io::Read, os::unix::process::CommandExt, path::{Path, PathBuf}, process::{Child, Command, Stdio}, time::{Duration, Instant, SystemTime}};

fn file(project: &Path, what: &str) -> PathBuf { root().join("daemon").join(format!("{}.{what}", hash(&project.display().to_string()))) }

/// Held by the daemon for as long as it lives, and has its process number.
fn hold(project: &Path) -> Result<Option<fs::File>> {
    use std::os::fd::AsRawFd;
    let p = file(project, "pid");
    fs::create_dir_all(p.parent().unwrap())?;
    let f = fs::File::options().create(true).truncate(false).read(true).write(true).open(p)?;
    Ok((unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(f))
}

fn set(project: &Path, k: &str) -> bool { config::ours(project).get("daemon").and_then(|d| d.get(k)).and_then(|x| x.as_bool()) != Some(false) }

/// Stops it, and keeps it from starting for as long as the result lives. `ruv run hot` builds by itself, and in its own way:
/// what the daemon makes would take the place of the program.
pub fn instead(project: &Path) -> Option<fs::File> {
    use std::io::Write;
    let _ = stop(project);
    let t = Instant::now();
    loop {
        // It may be saving to disk.
        match hold(project) {
            Ok(Some(mut f)) => { let _ = f.set_len(0).and_then(|_| f.write_all(b"run hot")); return Some(f) }
            _ if t.elapsed() > Duration::from_secs(5) => return None,
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Remembers this command for the next save, and starts the daemon if there's none. Never gets in the way of a build.
pub fn note(project: &Path, verb: &str, args: &[String], folders: &[PathBuf], used: &[PathBuf]) {
    let (on, ahead) = (set(project, "enabled"), set(project, "build_after_check"));
    if !on || env::var_os("CI").is_some() || env::var_os("RUV_DAEMON").is_some() { return }
    let go = || -> Result<()> {
        let kind = if matches!(verb, "check" | "clippy") { "check" } else { "build" };
        let vars: Vec<_> = env::vars().filter(|(k, _)| k.starts_with("RUST") || k.starts_with("CARGO")).collect();
        let p = file(project, "json");
        let mut v = read_json(&p).unwrap_or(json!({}));
        v[kind] = json!({"verb": if kind == "build" { "build" } else { verb }, "args": args, "cwd": env::current_dir()?, "env": vars});
        // Nobody asked for a build yet. The program will be wanted at some point, and then it's there.
        if v["build"].is_null() || v["build"]["guess"] == true {
            v["build"] = if kind == "check" && ahead && !args.iter().any(|a| a == "--release" || a == "-r") {
                let args: Vec<_> = args.iter().filter(|a| *a != "--all-targets" && !a.starts_with("--message-format")).collect();
                json!({"verb": "build", "args": args, "cwd": v[kind]["cwd"], "env": v[kind]["env"], "guess": true})
            } else { Value::Null };
        }
        v["folders"] = json!(folders);
        v["used"] = json!(used);
        // Written even if it's the same: its time shows the project is in use.
        write_atomic(&p, v.to_string().as_bytes())?;
        if hold(project)?.is_none() { return Ok(()) }
        let mut c = Command::new(env::current_exe()?);
        c.args(["daemon", "watch"]).arg(project).current_dir("/").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        unsafe { c.pre_exec(|| { libc::setsid(); Ok(()) }) };
        c.spawn()?;
        Ok(())
    };
    let _ = go();
}

pub fn status(project: &Path) -> Result<Option<String>> {
    Ok(if hold(project)?.is_some() { None } else { Some(fs::read_to_string(file(project, "pid"))?) })
}

pub fn stop(project: &Path) -> Result<bool> {
    let Some(pid) = status(project)?.and_then(|p| p.trim().parse::<i32>().ok()) else { return Ok(false) };
    Ok(unsafe { libc::kill(pid, libc::SIGTERM) } == 0)
}

pub struct Watch { fd: i32, dirs: HashMap<i32, PathBuf>, seen: HashMap<PathBuf, String> }

impl Watch {
    pub fn new() -> Result<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 { return Err(std::io::Error::last_os_error().into()) }
        Ok(Watch { fd, dirs: HashMap::new(), seen: HashMap::new() })
    }
    pub fn add(&mut self, d: &Path) {
        use std::os::unix::ffi::OsStrExt;
        if self.dirs.len() > 8000 || d.join("CACHEDIR.TAG").exists() || matches!(d.file_name().and_then(|n| n.to_str()), Some("target" | "node_modules")) { return }
        let Ok(c) = std::ffi::CString::new(d.as_os_str().as_bytes()) else { return };
        let w = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE | libc::IN_CREATE | libc::IN_ONLYDIR) };
        if w < 0 { return }
        self.dirs.insert(w, d.into());
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) && !e.file_name().as_encoded_bytes().starts_with(b".") { self.add(&e.path()) }
        }
    }
    /// True if a file really has something else in it now. Editors and build scripts touch a lot without changing it.
    pub fn wait(&mut self, ms: i32) -> bool {
        let mut p = libc::pollfd { fd: self.fd, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, ms) } <= 0 { return false }
        let mut buf = [0u8; 65536];
        let mut changed = false;
        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 { return changed }
            let mut at = 0;
            while at + size_of::<libc::inotify_event>() <= n as usize {
                // The buffer has no alignment, so it's copied out.
                let e: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(at).cast()) };
                let from = at + size_of::<libc::inotify_event>();
                let name = &buf[from..from + e.len as usize];
                let name = String::from_utf8_lossy(name.split(|b| *b == 0).next().unwrap_or_default()).into_owned();
                at = from + e.len as usize;
                if e.mask & libc::IN_Q_OVERFLOW != 0 { changed = true; continue }
                if e.mask & libc::IN_IGNORED != 0 { self.dirs.remove(&e.wd); continue }
                let Some(d) = self.dirs.get(&e.wd) else { continue };
                if name.is_empty() || name.starts_with('.') || name.ends_with('~') || name.ends_with(".tmp") || name == "4913" { continue }
                let p = d.join(&name);
                if p.is_dir() { if e.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 { self.add(&p); changed = true } continue }
                // A new file is only complete once it's closed.
                if e.mask & libc::IN_CREATE != 0 { continue }
                let h = hash_file(&p).unwrap_or_default();
                if self.seen.insert(p, h.clone()) != Some(h) { changed = true }
            }
        }
    }
}

/// Reads what the next build needs, so it's in memory when it does. The system takes it back if something else needs it.
fn preload(used: Vec<PathBuf>, limit: u64) {
    let mut left = limit;
    let mut buf = vec![0u8; 1 << 20];
    for d in used {
        let files: Vec<_> = if d.is_dir() { fs::read_dir(&d).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file()).collect() } else { vec![d] };
        for f in files {
            let n = fs::metadata(&f).map_or(0, |m| m.len());
            if n > left { return }
            left -= n;
            let Ok(mut f) = fs::File::open(f) else { continue };
            while f.read(&mut buf).is_ok_and(|n| n > 0) {}
        }
    }
}

/// Never so much that programs would have to make room.
fn limit(project: &Path) -> u64 { crate::hot::limit(project).min(available_ram() / 2) }

/// Its own process group, so that stopping it also stops the compilers it started.
fn start(r: &Value) -> Option<Child> {
    let list = |v: &Value| v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_owned)).collect::<Vec<_>>();
    let mut c = Command::new(env::current_exe().ok()?);
    c.arg(r["verb"].as_str()?).args(list(&r["args"])).arg("-q").current_dir(r["cwd"].as_str()?).env("RUV_DAEMON", "1");
    for v in r["env"].as_array().into_iter().flatten() { c.env(v[0].as_str()?, v[1].as_str()?); }
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    unsafe { c.pre_exec(|| { libc::nice(5); Ok(()) }) };
    c.spawn().ok()
}

/// Logging out and shutting down ask first. There's time to save then.
static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
extern "C" fn stopped(_: i32) { STOP.store(true, std::sync::atomic::Ordering::Relaxed) }

/// Without a save for this long, the last build is probably worth keeping.
const QUIET: u64 = 180;

pub fn watch(project: &Path) -> Result<()> {
    use std::io::Write;
    let Some(mut held) = hold(project)? else { return Ok(()) };
    held.set_len(0)?;
    write!(held, "{}", std::process::id())?;
    let recipe = file(project, "json");
    let v = read_json(&recipe).context("nothing to build")?;
    let paths = |v: &Value| v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(PathBuf::from)).collect::<Vec<_>>();
    let mut w = Watch::new()?;
    for d in paths(&v["folders"]).into_iter().collect::<HashSet<_>>() { w.add(&d) }
    let (used, most) = (paths(&v["used"]), limit(project));
    std::thread::spawn(move || preload(used, most));
    let idle = config::ours(project).get("daemon").and_then(|d| d.get("idle_minutes")).and_then(|x| x.as_integer()).unwrap_or(30).max(1) as u64 * 60;
    let me = env::current_exe()?;
    let born = fs::metadata(&me).and_then(|m| m.modified()).ok();

    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] { unsafe { libc::signal(s, stopped as extern "C" fn(i32) as libc::sighandler_t) }; }
    let mut unsaved = true;
    let mut child: Option<Child> = None;
    // If that's what was just done, it's over at once.
    let mut queue: Vec<&str> = vec!["build"];
    let mut last = Instant::now();
    let mut recent: Vec<Instant> = vec![];
    loop {
        let busy = child.is_some() || !queue.is_empty();
        if w.wait(if busy { 15 } else { 30_000 }) {
            // Saving everything at once is many events.
            while w.wait(25) {}
            last = Instant::now();
            unsaved = true;
            recent.retain(|t| t.elapsed() < Duration::from_secs(60));
            recent.push(last);
            if let Some(mut c) = child.take() {
                unsafe { libc::kill(-(c.id() as i32), libc::SIGKILL) };
                let _ = c.wait();
            }
            // A build script that writes a different file each time would keep this going forever.
            queue = if recent.len() > 40 { vec![] } else { vec!["check", "build"] };
        }
        if STOP.load(std::sync::atomic::Ordering::Relaxed) { break }
        // ruv was updated, or everything was deleted: the next command starts a new one.
        if fs::metadata(&me).and_then(|m| m.modified()).ok() != born || !recipe.exists() { break }
        if let Some(c) = &mut child {
            match c.try_wait() { Ok(None) => continue, Ok(Some(s)) if s.success() => {} _ => queue.clear() }
            child = None;
        }
        if !queue.is_empty() {
            let k = queue.remove(0);
            // Read each time, so turning it off counts right away.
            if (k != "build" || set(project, "build_after_check")) && let Some(v) = read_json(&recipe) && !v[k].is_null() { child = start(&v[k]) }
            continue
        }
        let asked = fs::metadata(&recipe).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).unwrap_or_default();
        let quiet = last.elapsed().min(asked).as_secs();
        if quiet < 40 { unsaved = true }
        if unsaved && quiet > QUIET { let _ = hot::save(); unsaved = false }
        if quiet > idle { break }
    }
    if let Some(mut c) = child { unsafe { libc::kill(-(c.id() as i32), libc::SIGKILL) }; let _ = c.wait(); }
    // Unless everything was deleted on purpose.
    if recipe.exists() { hot::save()?; }
    Ok(())
}

/// Read ahead too: the compiler itself.
pub fn compiler(sysroot: &Path) -> Vec<PathBuf> {
    let mut v: Vec<_> = fs::read_dir(sysroot.join("lib")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().contains(".so")).collect();
    v.push(sysroot.join("bin/rustc"));
    v
}

