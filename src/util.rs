use anyhow::{Context, Result};
use serde_json::Value;
use std::{env, fs, os::fd::AsRawFd, path::{Path, PathBuf}, sync::OnceLock};

pub fn root() -> &'static Path {
    static R: OnceLock<PathBuf> = OnceLock::new();
    R.get_or_init(|| env::var_os("RUV_HOME").and_then(|h| std::path::absolute(h).ok()).unwrap_or_else(|| {
        let base = env::var_os("XDG_CACHE_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env::var_os("HOME").expect("HOME is not set")).join(".cache"));
        base.join("ruv")
    }))
}

pub fn read_json(p: &Path) -> Option<Value> { serde_json::from_slice(&fs::read(p).ok()?).ok() }

pub fn write_atomic(p: &Path, data: &[u8]) -> Result<()> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fs::create_dir_all(p.parent().unwrap())?;
    let tmp = p.with_extension(format!("tmp{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    fs::write(&tmp, data)?;
    Ok(fs::rename(tmp, p)?)
}

pub fn ask(q: &str) -> Result<String> {
    eprint!("{q} ");
    std::io::Write::flush(&mut std::io::stderr())?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_owned())
}

/// Whether a file has these bytes in it.
pub fn contains(p: &Path, what: &[u8]) -> bool { fs::read(p).is_ok_and(|b| memchr::memmem::find(&b, what).is_some()) }

/// Puts a file from the store somewhere, as a link to it if possible. Whatever is there is replaced in one step.
///
/// Never by writing to `to`: that may be a link to `from` already, and opening it for writing would empty both.
pub fn put(from: &Path, to: &Path) -> Result<()> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = to.with_file_name(format!(".ruv-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let _ = fs::remove_file(&tmp);
    let r = fs::hard_link(from, &tmp).or_else(|_| fs::copy(from, &tmp).map(|_| ())).and_then(|_| fs::rename(&tmp, to));
    // If both were the same file already, renaming does nothing and leaves this one.
    let _ = fs::remove_file(&tmp);
    r.with_context(|| format!("putting {} in place", to.display()))
}

pub fn hash(s: &str) -> String { blake3::hash(s.as_bytes()).to_hex()[..32].to_owned() }

/// Big files are only read again if their time, size or place on disk changed. Small ones are as quick to read as to look up.
type Hashes = std::collections::HashMap<PathBuf, (i64, i64, u64, u64, String)>;
static HASHES: std::sync::Mutex<Option<(Hashes, bool)>> = std::sync::Mutex::new(None);

pub fn hash_file(p: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let read = || Some(blake3::hash(&fs::read(p).ok()?).to_hex()[..32].to_owned());
    let m = fs::metadata(p).ok()?;
    if m.len() < 256 << 10 { return read() }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    let key = (m.mtime(), m.mtime_nsec(), m.size(), m.ino());
    let get = |h: &Hashes| h.get(p).filter(|x| (x.0, x.1, x.2, x.3) == key).map(|x| x.4.clone());
    if let Some(h) = get(&HASHES.lock().unwrap().get_or_insert_with(|| (fs::read(root().join("hashes")).ok().and_then(|b| postcard::from_bytes(&b).ok()).unwrap_or_default(), false)).0) { return Some(h) }
    let h = read()?;
    // Just written, it could change again without its time showing it.
    if now - m.mtime() > 2 && let Some(t) = HASHES.lock().unwrap().as_mut() { t.0.insert(p.into(), (key.0, key.1, key.2, key.3, h.clone())); t.1 = true }
    Some(h)
}

pub fn save_hashes() {
    if let Some((h, true)) = HASHES.lock().unwrap().as_mut() {
        // Its own store's are kept there already.
        h.retain(|p, _| !p.starts_with(root()) && !p.starts_with("/dev/shm") && p.exists());
        if let Ok(b) = postcard::to_stdvec(h) { let _ = write_atomic(&root().join("hashes"), &b); }
    }
}

pub fn total_ram() -> u64 { fs::read_to_string("/proc/meminfo").ok().and_then(|s| s.lines().next()?.split_whitespace().nth(1)?.parse::<u64>().ok()).unwrap_or(0) * 1024 }

/// If programs are already waiting for memory, more compilers only make it worse.
pub fn short_of_ram() -> bool {
    let waiting = fs::read_to_string("/proc/pressure/memory").ok().and_then(|s| s.lines().next()?.split("avg10=").nth(1)?.split(' ').next()?.parse::<f64>().ok()).unwrap_or(0.0);
    available_ram() < 2 << 30 || waiting > 10.0
}

/// Files by content, folders by everything inside. Missing paths are a value too, so creating one counts.
///
/// Except system folders, by names, sizes and times: there are build scripts that depend on all of `/usr/lib`.
pub fn hash_path(p: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    fn walk(p: &Path, base: &Path, system: bool, h: &mut blake3::Hasher) {
        let mut v: Vec<_> = fs::read_dir(p).into_iter().flatten().flatten().collect();
        v.sort_by_key(|e| e.file_name());
        let mut dirs = vec![];
        for e in v {
            let (path, name) = (e.path(), e.file_name());
            h.update(path.strip_prefix(base).unwrap().as_os_str().as_encoded_bytes());
            if system {
                // Links aren't followed, there are loops in there.
                let Ok(m) = e.metadata() else { continue };
                if m.is_dir() { dirs.push(path) } else { for x in [m.mtime(), m.mtime_nsec(), m.size() as i64, m.ino() as i64] { h.update(&x.to_le_bytes()); } }
            } else if path.is_dir() {
                if name == ".git" || (name == "target" && path.join("CACHEDIR.TAG").exists()) { continue }
                walk(&path, base, system, h)
            } else { h.update(hash_file(&path).unwrap_or_default().as_bytes()); }
        }
        // Each folder on its own, so all threads can help.
        let parts: Vec<String> = if p == base && dirs.len() > 8 {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let out = std::sync::Mutex::new(vec![String::new(); dirs.len()]);
            std::thread::scope(|s| for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get()) { s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(d) = dirs.get(i) else { return };
                let mut h = blake3::Hasher::new();
                walk(d, base, system, &mut h);
                out.lock().unwrap()[i] = h.finalize().to_hex().to_string();
            }); });
            out.into_inner().unwrap()
        } else { for d in &dirs { walk(d, base, system, h) } vec![] };
        for x in parts { h.update(x.as_bytes()); }
    }
    if !p.is_dir() { return hash_file(p).unwrap_or("missing".into()) }
    let system = ["/usr", "/lib", "/lib64", "/opt", "/etc", "/bin", "/nix"].iter().any(|s| p.starts_with(s)) || p == Path::new("/");
    // Several crates may ask for the same one in one build.
    static SEEN: std::sync::Mutex<Vec<(PathBuf, String)>> = std::sync::Mutex::new(vec![]);
    let mut seen = SEEN.lock().unwrap();
    if system && let Some(x) = seen.iter().find(|x| x.0 == p) { return x.1.clone() }
    let mut h = blake3::Hasher::new();
    walk(p, p, system, &mut h);
    let r = h.finalize().to_hex()[..32].to_owned();
    if system { seen.push((p.into(), r.clone())) }
    r
}

/// Held until dropped. Keeps two ruvs from building the same thing.
pub struct Lock(#[allow(dead_code)] fs::File);
pub fn lock(name: &str) -> Result<Lock> {
    let p = root().join("locks").join(name);
    fs::create_dir_all(p.parent().unwrap())?;
    let f = fs::File::create(p)?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 { return Err(std::io::Error::last_os_error().into()) }
    Ok(Lock(f))
}

pub fn available_ram() -> u64 {
    fs::read_to_string("/proc/meminfo").ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("MemAvailable:")?.trim().split(' ').next()?.parse::<u64>().ok()))
        .map_or(u64::MAX, |k| k * 1024)
}

/// Builds share this, deleting needs it alone. `None` if it's taken.
pub fn busy(alone: bool) -> Result<Option<Lock>> {
    fs::create_dir_all(root())?;
    let f = fs::File::create(root().join("busy"))?;
    let how = if alone { libc::LOCK_EX } else { libc::LOCK_SH };
    Ok((unsafe { libc::flock(f.as_raw_fd(), how | libc::LOCK_NB) } == 0).then_some(Lock(f)))
}

/// With `RUV_TIMES` set: when things happen, for finding what's slow.
pub fn mark(what: &str) {
    static T: OnceLock<Option<std::time::Instant>> = OnceLock::new();
    if let Some(t) = T.get_or_init(|| env::var_os("RUV_TIMES").map(|_| std::time::Instant::now())) { eprintln!("  {what}: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn putting_never_empties_the_original() {
        let d = std::env::temp_dir().join(format!("ruv-put-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let (a, b) = (d.join("a"), d.join("b"));
        fs::write(&a, "a whole program").unwrap();
        // Nothing there, the same file, and another one.
        put(&a, &b).unwrap();
        put(&a, &b).unwrap();
        fs::remove_file(&b).unwrap();
        fs::write(&b, "something else").unwrap();
        put(&a, &b).unwrap();
        // Many at once.
        std::thread::scope(|s| for _ in 0..8 { s.spawn(|| for _ in 0..200 { put(&a, &b).unwrap() }); });
        let r = (fs::read_to_string(&a).unwrap(), fs::read_to_string(&b).unwrap(), fs::read_dir(&d).unwrap().count());
        fs::remove_dir_all(&d).unwrap();
        assert_eq!(r, ("a whole program".to_owned(), "a whole program".to_owned(), 2));
    }
}
