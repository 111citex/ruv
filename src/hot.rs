//! Edits are built in memory. A crate's first build goes to disk, that's rare and worth keeping. What comes after is
//! replaced within minutes, and only wears the disk out. After a restart just the edited crates are built again.
//!
//! At most `[memory] limit` in `ruv-config.toml`, 30% by default. Without room, everything goes to disk.
use crate::{config, store, util::*};
use anyhow::Result;
use std::{fs, io, os::unix::fs::{DirBuilderExt, MetadataExt, symlink}, path::{Path, PathBuf}, sync::OnceLock, time::SystemTime};

/// Ours alone: anyone can make folders in there, so one that isn't provably our own is not used.
pub fn place() -> Option<&'static Path> {
    static P: OnceLock<Option<PathBuf>> = OnceLock::new();
    P.get_or_init(|| {
        let uid = unsafe { libc::getuid() };
        let p = PathBuf::from(format!("/dev/shm/ruv-{uid}-{}", &hash(&root().display().to_string())[..8]));
        let _ = fs::DirBuilder::new().mode(0o700).create(&p);
        let m = fs::symlink_metadata(&p).ok()?;
        if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 { return None }
        // Build scripts and macros have to run from there.
        let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
        let c = std::ffi::CString::new(p.to_str()?).ok()?;
        if unsafe { libc::statvfs(c.as_ptr(), &mut v) } != 0 || v.f_flag & libc::ST_NOEXEC != 0 { return None }
        fs::create_dir_all(p.join("store")).ok()?;
        fs::create_dir_all(p.join("inc")).ok()?;
        Some(p)
    }).as_deref()
}

pub fn limit(project: &Path) -> u64 {
    let c = config::ours(project);
    let part = c.get("memory").and_then(|m| m.get("limit")).and_then(|l| l.as_str()).and_then(|s| s.trim_end_matches('%').trim().parse::<u64>().ok()).unwrap_or(30).min(90);
    total_ram() / 100 * part
}

/// If this crate was built before, and there's room for it.
pub fn fits(ident: &str, limit: u64) -> bool {
    let (Some(p), work) = (place(), root().join("inc").join(ident)) else { return false };
    if limit == 0 || !work.join("state").is_dir() { return false }
    let need = if work.is_symlink() { 0 } else { store::size(&work) } + (64 << 20);
    // Measuring takes a while. It hardly changes from one edit to the next, and the limit isn't that exact.
    let file = p.join("size");
    let used = fs::metadata(&file).and_then(|m| m.modified()).ok().filter(|t| t.elapsed().unwrap_or_default().as_secs() < 30).and_then(|_| fs::read_to_string(&file).ok()?.parse().ok()).unwrap_or_else(|| {
        let n = store::size(p);
        let _ = fs::write(&file, n.to_string());
        n
    });
    used + need < limit && available_ram() > need + (2 << 30)
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? { let e = e?; let t = to.join(e.file_name()); if e.file_type()?.is_symlink() { let _ = fs::remove_file(&t); symlink(fs::read_link(e.path())?, t)? } else if e.file_type()?.is_dir() { copy(&e.path(), &t)? } else { fs::copy(e.path(), t)?; } }
    Ok(())
}

/// The folder a crate is compiled in. Always the same path, as moving it costs all incremental work: in memory, it's a link.
pub fn work(ident: &str, hot: bool) -> Result<PathBuf> {
    let link = root().join("inc").join(ident);
    let disk = root().join("inc").join(format!("{ident}.disk"));
    if link.is_symlink() && !link.exists() {
        // The memory is gone after a restart. What was on disk before is older, and still good.
        fs::remove_file(&link)?;
        if disk.exists() { fs::rename(&disk, &link)? }
    }
    match (hot, link.is_symlink(), place()) {
        (true, false, Some(p)) => {
            let real = p.join("inc").join(ident);
            let _ = fs::remove_dir_all(&real);
            fs::create_dir_all(&real)?;
            if link.join("state").is_dir() { copy(&link.join("state"), &real.join("state"))? }
            let _ = fs::remove_dir_all(&disk);
            if link.exists() { fs::rename(&link, &disk)? }
            symlink(&real, &link)?;
        }
        (false, true, _) => {
            let real = fs::read_link(&link)?;
            let _ = fs::remove_dir_all(&disk);
            copy(&real, &disk)?;
            fs::remove_file(&link)?;
            fs::rename(&disk, &link)?;
            fs::remove_dir_all(real)?;
        }
        _ => fs::create_dir_all(&link)?,
    }
    Ok(link)
}

/// Writes the latest build of each crate to disk, so a restart doesn't cost it. Only what isn't there yet.
///
/// Every step leaves something complete behind: the power may go at any moment.
pub fn save() -> Result<u64> {
    let Some(p) = place() else { return Ok(0) };
    let _one = lock("save")?;
    let mut last: std::collections::HashMap<String, (SystemTime, PathBuf)> = Default::default();
    for e in fs::read_dir(p.join("store"))?.flatten() {
        let Some(i) = read_json(&e.path().join("info")).and_then(|i| Some(i["ident"].as_str()?.to_owned())) else { continue };
        let Ok(t) = fs::metadata(e.path().join("ok")).and_then(|m| m.modified()) else { continue };
        if last.get(&i).is_none_or(|l| l.0 < t) { last.insert(i, (t, e.path())); }
    }
    let kept = root().join("store");
    let mut n = 0;
    for (ident, (_, from)) in last {
        let to = kept.join(from.file_name().unwrap_or_default());
        if to.join("ok").exists() { continue }
        // Not while it's being compiled.
        let _alone = lock(&ident)?;
        if !from.join("ok").exists() { continue }
        let _ = fs::remove_dir_all(&to);
        copy(&from, &to.with_extension("new"))?;
        let old: Vec<_> = fs::read_dir(&kept)?.flatten().filter(|e| e.file_name().as_encoded_bytes().starts_with(b"m") && e.path() != to && read_json(&e.path().join("info")).is_some_and(|i| i["ident"] == ident.as_str())).map(|e| e.path()).filter(|e| e.extension().is_none()).collect();
        fs::rename(to.with_extension("new"), &to)?;
        for o in old { let _ = fs::remove_file(o.join("ok")); let _ = fs::remove_dir_all(o); }
        n += store::size(&to);
        let link = root().join("inc").join(&ident);
        if link.is_symlink() && link.join("state").is_dir() {
            let (disk, new) = (root().join("inc").join(format!("{ident}.disk")), root().join("inc").join(format!("{ident}.new")));
            let _ = fs::remove_dir_all(&new);
            copy(&link.join("state"), &new.join("state"))?;
            let _ = fs::remove_dir_all(&disk);
            fs::rename(&new, &disk)?;
            n += store::size(&disk);
        }
    }
    Ok(n)
}

/// Forgets a crate's compile folder, wherever it is.
pub fn forget(ident: &str) -> u64 {
    let link = root().join("inc").join(ident);
    let real = place().map(|p| p.join("inc").join(ident));
    let mut n = 0;
    if link.is_symlink() { let _ = fs::remove_file(&link); }
    for p in [Some(link), Some(root().join("inc").join(format!("{ident}.disk"))), real].into_iter().flatten().filter(|p| p.is_dir()) { n += store::size(&p); let _ = fs::remove_dir_all(p); }
    n
}

/// Of each crate the last few stay, for undoing an edit.
pub fn tidy(ident: &str) {
    let Some(p) = place() else { return };
    let mut v: Vec<(SystemTime, PathBuf)> = fs::read_dir(p.join("store")).into_iter().flatten().flatten().filter(|e| read_json(&e.path().join("info")).is_some_and(|i| i["ident"] == ident))
        .filter_map(|e| Some((fs::metadata(e.path().join("ok")).and_then(|m| m.modified()).ok()?, e.path()))).collect();
    v.sort();
    for (_, p) in v.iter().rev().skip(3) { let _ = fs::remove_file(p.join("ok")); let _ = fs::remove_dir_all(p); }
}
