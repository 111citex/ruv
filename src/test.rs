//! `ruv test`: all test programs at the same time. One that fails is tried again on its own, some don't like company.
use crate::{exec::Test, ui::{Ui, time}, util::*};
use anyhow::Result;
use std::{collections::HashSet, fs, path::{Path, PathBuf}, process::{Command, Stdio}, sync::{Mutex, atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}}, time::{Duration, Instant}};

pub struct Settings { pub changed: bool, pub filter: Vec<String>, pub args: Vec<String>, pub sysroot: PathBuf }

#[derive(Default, Clone)]
struct Outcome { ok: bool, passed: usize, ignored: usize, failed: Vec<String>, text: String, took: Duration }

/// How many, which, and what they said.
pub fn read(text: &str) -> (usize, usize, Vec<String>, String) {
    let (mut passed, mut ignored, mut failed) = (0, 0, vec![]);
    for l in text.lines() {
        if let Some(r) = l.strip_prefix("test result: ") {
            let n = |w: &str| r.split([';', '.']).find_map(|p| p.trim().strip_suffix(w)?.trim().rsplit(' ').next()?.parse::<usize>().ok()).unwrap_or(0);
            passed += n("passed"); ignored += n("ignored");
        } else if let Some(n) = l.strip_prefix("test ").and_then(|l| l.strip_suffix(" ... FAILED")) { failed.push(n.to_owned()) }
    }
    // From the first `failures:` to the second, which only lists the names again.
    let said = text.split_once("\nfailures:\n").map(|x| x.1).map(|s| s.split("\nfailures:\n").next().unwrap_or(s)).unwrap_or_default().trim().to_owned();
    (passed, ignored, failed, said)
}

fn run(t: &Test, s: &Settings, threads: usize) -> Result<Outcome> {
    let start = Instant::now();
    let mut c = match &t.program { Some(p) => Command::new(p), None => { let mut c = Command::new(s.sysroot.join("bin/rustdoc")); c.args(&t.doc); c } };
    let args: Vec<&String> = s.filter.iter().chain(&s.args).collect();
    if t.program.is_some() { c.args(args) } else { for a in args { c.arg("--test-args").arg(a); } &mut c };
    let mut libs = vec![s.sysroot.join("lib").display().to_string()];
    for (k, v) in &t.env { if k == "+LIB" { libs.push(v.clone()) } else { c.env(k, v); } }
    if let Ok(l) = std::env::var("LD_LIBRARY_PATH") { libs.push(l) }
    c.env("LD_LIBRARY_PATH", libs.join(":"));
    if std::env::var_os("RUST_TEST_THREADS").is_none() { c.env("RUST_TEST_THREADS", threads.to_string()); }
    let o = c.current_dir(&t.dir).stdin(Stdio::null()).output()?;
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    let (passed, ignored, failed, said) = read(&out);
    let err = String::from_utf8_lossy(&o.stderr);
    let mut text = if t.harness && !said.is_empty() { said } else { out };
    if !o.status.success() && !err.trim().is_empty() { text += "\n"; text += err.trim_end() }
    if !o.status.success() && failed.is_empty() { text += &format!("\n({})", o.status) }
    Ok(Outcome { ok: o.status.success(), passed, ignored, failed, text, took: start.elapsed() })
}

/// If nothing in a crate looks like an example, there's no need to start rustdoc to find that out.
fn has_docs(dir: &Path) -> bool {
    fn walk(d: &Path) -> bool {
        fs::read_dir(d).into_iter().flatten().flatten().any(|e| {
            let p = e.path();
            if p.is_dir() { let n = e.file_name(); return n != "target" && n != ".git" && walk(&p) }
            if p.extension().is_none_or(|x| x != "rs") { return false }
            // Text from elsewhere, block comments and indented code could have some too.
            fs::read_to_string(&p).map_or(true, |s| s.contains("```") || s.contains("~~~") || s.contains("[doc") || s.contains("/**") || s.contains("/*!") || s.contains("cfg_attr") || s.lines().any(|l| { let l = l.trim_start(); l.strip_prefix("///").or(l.strip_prefix("//!")).is_some_and(|l| l.starts_with("     ") || l.starts_with('\t') || l.starts_with(" \t")) }))
        })
    }
    walk(dir)
}

/// The same program in the same surroundings: what it's made from, its arguments, and the files next to it.
fn mark(t: &Test, s: &Settings, files: &str) -> PathBuf { root().join("passed").join(hash(&format!("3 {} {} {:?} {:?} {:?} {files}", t.id, t.name, t.dir, s.filter, s.args))) }

/// What tests could read. The code that's compiled isn't part of it, that's known better already.
fn files(dir: &Path) -> String {
    fn walk(d: &Path, base: &Path, o: &mut String) {
        let mut v: Vec<_> = fs::read_dir(d).into_iter().flatten().flatten().map(|e| (e.file_name(), e.path())).collect();
        v.sort();
        for (n, p) in v {
            let rel = p.strip_prefix(base).unwrap_or(&p);
            if p.is_dir() { if n != ".git" && n != "target" && !p.join("CACHEDIR.TAG").exists() { walk(&p, base, o) } continue }
            let code = p.extension().is_some_and(|x| x == "rs") && (rel.starts_with("src") || rel.components().count() <= 2);
            if !code { *o += &format!("{} {}\n", rel.display(), hash_file(&p).unwrap_or_default()) }
        }
    }
    let mut o = String::new();
    walk(dir, dir, &mut o);
    hash(&o)
}

/// True if all passed.
pub fn all(tests: Vec<Test>, s: &Settings, ui: &Ui) -> Result<bool> {
    let tests: Vec<Test> = tests.into_iter().filter(|t| t.program.is_some() || has_docs(&t.dir)).collect();
    if s.args.iter().any(|a| a == "--nocapture" || a == "--no-capture" || a == "--list") {
        // Someone wants to read along, so one by one.
        let mut ok = true;
        for t in &tests {
            let Some(p) = &t.program else { continue };
            ui.print(&format!("{}:", t.name));
            let mut c = Command::new(p);
            for (k, v) in &t.env { if k != "+LIB" { c.env(k, v); } }
            ok &= c.args(&s.filter).args(&s.args).current_dir(&t.dir).status()?.success();
        }
        return Ok(ok)
    }
    let mut dirs: std::collections::HashMap<PathBuf, String> = Default::default();
    for t in &tests { dirs.entry(t.dir.clone()).or_insert_with(|| files(&t.dir)); }
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let (next, same, stop) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicBool::new(false));
    let done: Mutex<Vec<(usize, Outcome)>> = Mutex::new(vec![]);
    let error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    std::thread::scope(|scope| {
        let painter = scope.spawn(|| while !stop.load(Relaxed) { std::thread::park_timeout(ui.frame()); ui.tick() });
        let w: Vec<_> = (0..cores.min(tests.len())).map(|_| scope.spawn(|| loop {
            let i = next.fetch_add(1, Relaxed);
            let Some(t) = tests.get(i) else { return };
            if s.changed && mark(t, s, &dirs[&t.dir]).exists() { same.fetch_add(1, Relaxed); continue }
            ui.begin(i, "Testing", &t.name, "");
            match run(t, s, (cores / cores.min(tests.len())).max(2)) {
                Ok(o) => { ui.end(i, true, false); done.lock().unwrap().push((i, o)) }
                Err(e) => { ui.end(i, true, false); error.lock().unwrap().get_or_insert(e.context(format!("running the tests of {}", t.name))); }
            }
        })).collect();
        for w in w { let _ = w.join(); }
        stop.store(true, Relaxed);
        painter.thread().unpark();
    });
    ui.wipe();
    if let Some(e) = error.into_inner().unwrap() { return Err(e) }
    let mut done = done.into_inner().unwrap();
    done.sort_by_key(|d| d.0);
    let (mut passed, mut ignored, mut failed) = (0, 0, 0);
    for (i, o) in &mut done {
        let t = &tests[*i];
        let mut alone = false;
        if !o.ok && tests.len() > 1 { let again = run(t, s, cores)?; alone = again.ok; *o = again }
        (passed, ignored, failed) = (passed + o.passed, ignored + o.ignored, failed + o.failed.len().max(!o.ok as usize));
        if o.ok { let _ = write_atomic(&mark(t, s, &dirs[&t.dir]), b""); }
        if o.ok && o.passed + o.ignored == 0 && t.harness { continue }
        let n = if t.harness { format!("{} {}{}", o.passed, if o.passed == 1 { "test" } else { "tests" }, if o.ignored > 0 { format!(", {} ignored", o.ignored) } else { String::new() }) } else { String::new() };
        if o.ok { ui.done("Passed", &format!("{} {n}{}", t.name, if alone { ". Only when run alone: something in it can't share" } else { "" }), &time(o.took)); continue }
        let seen: HashSet<&String> = o.failed.iter().collect();
        ui.alert(&format!("Failed {}{}", t.name, if seen.is_empty() { String::new() } else { format!(": {}", o.failed.join(", ")) }));
        ui.print(&format!("{}\n", o.text.trim()));
    }
    let same = same.load(Relaxed);
    let more = [(ignored > 0).then(|| format!("{ignored} ignored")), (same > 0).then(|| format!("{same} test programs unchanged since they passed")), (failed > 0).then(|| format!("{failed} failed"))].into_iter().flatten().map(|x| format!(", {x}")).collect::<String>();
    let line = format!("{passed} passed{more}");
    if failed > 0 { ui.alert(&format!("{line}  {}", time(ui.elapsed()))) } else { ui.done("Tests", &line, &time(ui.elapsed())) }
    Ok(failed == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn results() {
        let t = "\nrunning 3 tests\ntest a::b ... ok\ntest c ... FAILED\ntest d ... ignored\n\nfailures:\n\n---- c stdout ----\nthread 'c' panicked at x:1:2:\nno\n\n\nfailures:\n    c\n\ntest result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        let (p, i, f, s) = read(t);
        assert_eq!((p, i, f), (1, 1, vec!["c".to_owned()]));
        assert!(s.starts_with("---- c stdout ----") && s.ends_with("no"));
    }
}
