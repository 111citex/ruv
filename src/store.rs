//! Finished work, by what went into it.
//!
//! `store/<id>/` holds one compile or build script run. `records/<base>` lists the ids made from the same
//! command and dependencies, each with the files and variables it read: it is a match if all are still the same.
//! Files of the project start with `./` there, so a copy of it in another folder can match too.
use crate::util::*;
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::HashMap, env, fs, path::{Path, PathBuf}, time::{Duration, SystemTime}};

/// Those starting with `m` were made in memory. Once that's gone, the saved one takes its place.
pub fn dir(id: &str) -> PathBuf {
    let disk = root().join("store").join(id);
    match crate::hot::place() { Some(p) if id.starts_with('m') && !(disk.join("ok").exists() && !p.join("store").join(id).exists()) => p.join("store").join(id), _ => disk }
}

fn var(k: &str, set: &HashMap<String, String>) -> Value {
    set.get(k).cloned().or_else(|| env::var(k).ok()).map_or(Value::Null, Value::from)
}

/// The prelinked libraries a program needs that are kept elsewhere. In memory, and saved from there, it only has links to them.
fn libraries(d: &Path) -> impl Iterator<Item = PathBuf> { fs::read_dir(d.join(".ruv")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_symlink()) }

/// Finished, and nothing it needs was deleted since.
pub fn ready(id: &str) -> bool { let d = dir(id); d.join("ok").exists() && libraries(&d).all(|l| l.exists()) }

/// Marks it as used, if it's there. Writing that down once an hour is enough.
pub fn touch(id: &str) -> bool {
    if !ready(id) { return false }
    let d = dir(id);
    fresh(&d.join("ok"));
    // Else they'd look unused, and go before the program does.
    for l in libraries(&d) { if let Some(d) = l.canonicalize().ok().as_deref().and_then(Path::parent) { fresh(&d.join("ok")) } }
    true
}

fn fresh(p: &Path) {
    let Ok(m) = fs::metadata(p) else { return };
    if m.modified().is_ok_and(|t| t.elapsed().unwrap_or_default() > Duration::from_secs(1800)) { let _ = fs::File::options().write(true).open(p).and_then(|f| f.set_modified(SystemTime::now())); }
}

/// The outside variables that went into it, if there was nothing else from outside: no files but a registry's.
pub fn steady(id: &str) -> Option<Vec<(String, Option<String>)>> { serde_json::from_slice(&fs::read(dir(id).join("steady2")).ok()?).ok() }

pub fn same_vars(v: &[(String, Option<String>)]) -> bool { v.iter().all(|(k, x)| env::var(k).ok() == *x) }

fn note_steady<'a>(id: &str, files: impl Iterator<Item = &'a Path>, vars: impl Iterator<Item = &'a str>, set: &HashMap<String, String>) {
    let home = crate::config::cargo_home().join("registry");
    let (mut files, p) = (files, dir(id).join("steady2"));
    if p.exists() || !files.all(|f| f.starts_with(&home)) { return }
    let v: Vec<(String, Option<String>)> = vars.filter(|k| !set.contains_key(*k)).map(|k| (k.to_owned(), env::var(k).ok())).collect();
    let _ = write_atomic(&p, json!(v).to_string().as_bytes());
}

/// Whether what was made in `from` says so somewhere. Then it only fits there. Looked up once, when another folder asks.
fn bound(id: &str, from: &str) -> bool {
    let mark = dir(id).join("bound");
    if let Ok(s) = fs::read_to_string(&mark) { return s == "1" }
    let real = Path::new(from).canonicalize().map(|p| p.display().to_string()).unwrap_or(from.into());
    let b = fs::read_dir(dir(id)).into_iter().flatten().flatten().any(|e| {
        let p = e.path();
        // Lists of what was read and notes of our own aren't part of it.
        p.is_file() && p.extension().is_none_or(|x| x != "d") && e.file_name() != "info" && (contains(&p, from.as_bytes()) || contains(&p, real.as_bytes()))
    });
    let _ = write_atomic(&mark, if b { b"1" } else { b"0" });
    b
}

/// The id of a match, or the first thing that differs from the newest record. With `folder`, one made elsewhere is fine too.
pub fn find(base: &str, set: &HashMap<String, String>, folder: Option<&Path>) -> Result<String, Option<String>> {
    let Some(v) = read_json(&root().join("records").join(base)) else { return Err(None) };
    let mut why = None;
    let mut seen = HashMap::new();
    let at = |f: &str| match (f.strip_prefix("./"), folder) { (Some(r), Some(d)) => d.join(r), _ => PathBuf::from(f) };
    for r in v.as_array().into_iter().flatten().rev() {
        let id = r["id"].as_str().unwrap_or_default();
        if !ready(id) { why.get_or_insert("its build was cleared from the store".to_owned()); continue }
        let file = r["files"].as_array().into_iter().flatten().find(|f| {
            let p = at(f[0].as_str().unwrap_or_default());
            f[1].as_str() != Some(seen.entry(p.clone()).or_insert_with(|| hash_path(&p)))
        });
        if let Some(f) = file { why.get_or_insert(format!("{} changed", f[0].as_str().unwrap_or_default())); continue }
        let e = r["envs"].as_array().into_iter().flatten().find(|e| var(e[0].as_str().unwrap_or_default(), set) != e[1]);
        if let Some(e) = e { why.get_or_insert(format!("the variable {} changed", e[0].as_str().unwrap_or_default())); continue }
        if let (Some(d), Some(from)) = (folder, r["from"].as_str()) && Path::new(from) != d && bound(id, from) { why.get_or_insert(format!("it was made for {from}")); continue }
        touch(id);
        note_steady(id, r["files"].as_array().into_iter().flatten().filter_map(|f| f[0].as_str().map(Path::new)), r["envs"].as_array().into_iter().flatten().filter_map(|e| e[0].as_str()), set);
        return Ok(id.to_owned())
    }
    Err(why)
}

/// `files` that changed after `start` may not be what was read, so then nothing is recorded.
pub fn record(base: &str, id: &str, files: &[PathBuf], envs: &[String], set: &HashMap<String, String>, start: SystemTime, folder: Option<&Path>) -> Result<()> {
    note_steady(id, files.iter().map(|f| f.as_path()), envs.iter().map(String::as_str), set);
    if files.iter().any(|f| fs::metadata(f).and_then(|m| m.modified()).is_ok_and(|m| m >= start)) { return Ok(()) }
    let r = json!({"id": id, "files": files.iter().map(|f| json!([folder.and_then(|d| f.strip_prefix(d).ok()).map_or(f.clone(), |r| Path::new(".").join(r)), hash_path(f)])).collect::<Vec<_>>(), "from": folder,
        "envs": envs.iter().map(|k| json!([k, var(k, set)])).collect::<Vec<_>>()});
    let p = root().join("records").join(base);
    let mut v = match read_json(&p) { Some(Value::Array(a)) => a, _ => vec![] };
    v.retain(|x| x["files"] != r["files"] || x["envs"] != r["envs"] || (x["from"] != r["from"] && x["id"] != r["id"]));
    v.push(r);
    if v.len() > 16 { v.remove(0); }
    write_atomic(&p, json!(v).to_string().as_bytes())
}

pub fn size(p: &Path) -> u64 {
    fs::read_dir(p).into_iter().flatten().flatten().map(|e| match e.metadata() {
        Ok(m) if m.is_dir() => size(&e.path()),
        Ok(m) => m.len(),
        _ => 0,
    }).sum()
}

/// Oldest use goes first. What was used in the last hour stays, another ruv may be reading it.
pub fn trim() -> Result<()> {
    // Measuring everything takes longer than a small build, so not every time.
    let mark = root().join("trimmed");
    if fs::metadata(&mark).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().unwrap_or_default() < Duration::from_secs(600)) { return Ok(()) }
    write_atomic(&mark, b"")?;
    let cap = env::var("RUV_MAX_GB").ok().and_then(|s| s.parse().ok()).unwrap_or(20u64) << 30;
    let mut v: Vec<(SystemTime, PathBuf)> = fs::read_dir(root().join("store")).into_iter().flatten().flatten().map(|e| {
        let used = fs::metadata(e.path().join("ok")).and_then(|m| m.modified()).or_else(|_| e.metadata().and_then(|m| m.modified())).unwrap_or(SystemTime::now());
        (used, e.path())
    }).collect();
    // Left by a build that was stopped midway.
    v.retain(|(used, p)| p.join("ok").exists() || used.elapsed().unwrap_or_default() < Duration::from_secs(3600) || fs::remove_dir_all(p).is_err());
    // Compile folders nobody came back to.
    for e in fs::read_dir(root().join("inc")).into_iter().flatten().flatten() {
        let old = fs::metadata(e.path().join("state")).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().unwrap_or_default() > Duration::from_secs(7 * 86400));
        if old && !e.path().is_symlink() { let _ = fs::remove_dir_all(e.path()); }
    }
    // What build scripts did, if it's gone.
    for e in fs::read_dir(root().join("scripts")).into_iter().flatten().flatten() { if fs::read_to_string(e.path()).is_ok_and(|id| !dir(&id).exists()) { let _ = fs::remove_file(e.path()); } }
    v.sort();
    let sizes: Vec<u64> = v.iter().map(|x| size(&x.1)).collect();
    let mut total: u64 = sizes.iter().sum();
    for ((used, p), n) in v.iter().zip(sizes) {
        if total <= cap || used.elapsed().unwrap_or_default() < Duration::from_secs(3600) { break }
        let _ = fs::remove_file(p.join("ok"));
        if fs::remove_dir_all(p).is_ok() { total -= n }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_program_without_its_library_is_not_ready() {
        let (a, b) = (format!("test-program-{}", std::process::id()), format!("test-library-{}", std::process::id()));
        fs::create_dir_all(dir(&a).join(".ruv")).unwrap();
        fs::create_dir_all(dir(&b)).unwrap();
        for f in [dir(&a).join("ok"), dir(&b).join("ok"), dir(&b).join("libruv-x.so")] { fs::write(f, "").unwrap() }
        std::os::unix::fs::symlink(dir(&b).join("libruv-x.so"), dir(&a).join(".ruv/libruv-x.so")).unwrap();
        // Long ago, so that using it is noted.
        let old = SystemTime::now() - Duration::from_secs(7200);
        for d in [&a, &b] { fs::File::options().write(true).open(dir(d).join("ok")).unwrap().set_modified(old).unwrap() }
        let kept = touch(&a) && [&a, &b].iter().all(|d| fs::metadata(dir(d).join("ok")).unwrap().modified().unwrap() > old + Duration::from_secs(3600));
        fs::remove_dir_all(dir(&b)).unwrap();
        let gone = !ready(&a) && !touch(&a);
        fs::remove_dir_all(dir(&a)).unwrap();
        assert_eq!((kept, gone), (true, true));
    }
}
