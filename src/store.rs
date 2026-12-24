//! Finished work, by what went into it.
//!
//! `store/<id>/` holds one compile or build script run. `records/<base>` lists the ids made from the same
//! command and dependencies, each with the files and variables it read: it is a match if all are still the same.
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

/// Marks it as used, if it's there. Writing that down once an hour is enough.
pub fn touch(id: &str) -> bool {
    let p = dir(id).join("ok");
    let Ok(m) = fs::metadata(&p) else { return false };
    if m.modified().is_ok_and(|t| t.elapsed().unwrap_or_default() > Duration::from_secs(1800)) { let _ = fs::File::options().write(true).open(p).and_then(|f| f.set_modified(SystemTime::now())); }
    true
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

/// The id of a match, or the first thing that differs from the newest record.
pub fn find(base: &str, set: &HashMap<String, String>) -> Result<String, Option<String>> {
    let Some(v) = read_json(&root().join("records").join(base)) else { return Err(None) };
    let mut why = None;
    let mut seen = HashMap::new();
    for r in v.as_array().into_iter().flatten().rev() {
        let id = r["id"].as_str().unwrap_or_default();
        if !dir(id).join("ok").exists() { why.get_or_insert("its build was cleared from the store".to_owned()); continue }
        let file = r["files"].as_array().into_iter().flatten().find(|f| {
            let p = f[0].as_str().unwrap_or_default();
            f[1].as_str() != Some(seen.entry(p.to_owned()).or_insert_with(|| hash_path(Path::new(p))))
        });
        if let Some(f) = file { why.get_or_insert(format!("{} changed", f[0].as_str().unwrap_or_default())); continue }
        let e = r["envs"].as_array().into_iter().flatten().find(|e| var(e[0].as_str().unwrap_or_default(), set) != e[1]);
        if let Some(e) = e { why.get_or_insert(format!("the variable {} changed", e[0].as_str().unwrap_or_default())); continue }
        touch(id);
        note_steady(id, r["files"].as_array().into_iter().flatten().filter_map(|f| f[0].as_str().map(Path::new)), r["envs"].as_array().into_iter().flatten().filter_map(|e| e[0].as_str()), set);
        return Ok(id.to_owned())
    }
    Err(why)
}

/// `files` that changed after `start` may not be what was read, so then nothing is recorded.
pub fn record(base: &str, id: &str, files: &[PathBuf], envs: &[String], set: &HashMap<String, String>, start: SystemTime) -> Result<()> {
    note_steady(id, files.iter().map(|f| f.as_path()), envs.iter().map(String::as_str), set);
    if files.iter().any(|f| fs::metadata(f).and_then(|m| m.modified()).is_ok_and(|m| m >= start)) { return Ok(()) }
    let r = json!({"id": id, "files": files.iter().map(|f| json!([f, hash_path(f)])).collect::<Vec<_>>(),
        "envs": envs.iter().map(|k| json!([k, var(k, set)])).collect::<Vec<_>>()});
    let p = root().join("records").join(base);
    let mut v = match read_json(&p) { Some(Value::Array(a)) => a, _ => vec![] };
    v.retain(|x| x["files"] != r["files"] || x["envs"] != r["envs"]);
    v.push(r);
    if v.len() > 8 { v.remove(0); }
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
