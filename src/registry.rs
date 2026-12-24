//! crates.io: what versions there are, and their code. Both are kept where cargo keeps its code, so nothing is downloaded twice.
use crate::{config, manifest::{Dep, Kind}, util::*};
use anyhow::{Context, Result, bail};
use semver::Version;
use serde::Deserialize;
use sha2::Digest;
use std::{collections::{BTreeMap, HashMap}, fs, io::Read, path::{Path, PathBuf}, sync::{Arc, Mutex, OnceLock}, time::Duration};

pub const SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";
const INDEX: &str = "https://index.crates.io";
const FOLDER: &str = "index.crates.io-1949cf8c6b5b557f";

pub struct Release { pub version: Version, pub deps: Vec<Dep>, pub features: BTreeMap<String, Vec<String>>, pub checksum: String, pub yanked: bool, pub rust: Option<Version> }

#[derive(Deserialize)]
struct Line { vers: String, #[serde(default)] deps: Vec<LineDep>, cksum: String, #[serde(default)] features: BTreeMap<String, Vec<String>>, #[serde(default)] features2: Option<BTreeMap<String, Vec<String>>>, #[serde(default)] yanked: bool, #[serde(default)] rust_version: Option<String>, #[serde(default)] v: Option<u32> }
#[derive(Deserialize)]
struct LineDep { name: String, req: String, #[serde(default)] features: Vec<String>, #[serde(default)] optional: bool, #[serde(default = "yes")] default_features: bool, #[serde(default)] target: Option<String>, #[serde(default)] kind: Option<String>, #[serde(default)] package: Option<String>, #[serde(default)] registry: Option<String> }
fn yes() -> bool { true }

/// `1.60` means `1.60.0`.
pub fn rust_version(s: &str) -> Option<Version> { let n = s.split('.').count(); Version::parse(&format!("{s}{}", ".0".repeat(3usize.saturating_sub(n)))).ok() }

/// Optional dependencies are features too, unless they're only ever called `dep:x`.
pub fn implied(deps: &[Dep], features: &mut BTreeMap<String, Vec<String>>) {
    let explicit: Vec<String> = features.values().flatten().filter_map(|f| f.strip_prefix("dep:").map(str::to_owned)).collect();
    for d in deps.iter().filter(|d| d.optional && !explicit.contains(&d.name)) { features.entry(d.name.clone()).or_insert_with(|| vec![format!("dep:{}", d.name)]); }
}

fn agent() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| ureq::Agent::config_builder().user_agent("ruv").https_only(true).http_status_as_error(false).max_idle_connections(64).max_idle_connections_per_host(32)
        .timeout_connect(Some(Duration::from_secs(10))).timeout_recv_response(Some(Duration::from_secs(20))).timeout_global(Some(Duration::from_secs(300))).build().into())
}

fn get(url: &str, etag: Option<&str>) -> Result<(u16, Option<String>, Vec<u8>)> {
    let mut last = None;
    for wait in [0, 200, 1000] {
        std::thread::sleep(Duration::from_millis(wait));
        let mut r = agent().get(url);
        if let Some(e) = etag { r = r.header("If-None-Match", e) }
        match r.call() {
            Ok(mut r) => {
                let s = r.status().as_u16();
                if s >= 500 || s == 429 { last = Some(anyhow::anyhow!("{url} says {s}")); continue }
                let tag = r.headers().get("etag").and_then(|t| t.to_str().ok()).map(str::to_owned);
                match r.body_mut().with_config().limit(512 << 20).read_to_vec() { Ok(b) => return Ok((s, tag, b)), Err(e) => last = Some(e.into()) }
            }
            Err(e) => last = Some(e.into()),
        }
    }
    Err(last.unwrap()).with_context(|| format!("downloading {url}"))
}

fn index_path(name: &str) -> String {
    let n = name.to_lowercase();
    match n.len() { 1 => format!("1/{n}"), 2 => format!("2/{n}"), 3 => format!("3/{}/{n}", &n[..1]), _ => format!("{}/{}/{n}", &n[..2], &n[2..4]) }
}

pub fn valid(name: &str) -> bool { !name.is_empty() && name.len() <= 64 && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') }

type Known = Mutex<HashMap<String, Option<Arc<Vec<Release>>>>>;

fn known() -> &'static Known { static KNOWN: OnceLock<Known> = OnceLock::new(); KNOWN.get_or_init(Default::default) }
pub fn is_known(name: &str) -> bool { known().lock().unwrap().contains_key(name) }

/// Every version of a crate, oldest first. `None` if there's no such crate. Asked again after ten minutes, which is
/// quick as long as nothing changed.
pub fn releases(name: &str) -> Result<Option<Arc<Vec<Release>>>> {
    let known = known();
    if let Some(r) = known.lock().unwrap().get(name) { return Ok(r.clone()) }
    if !valid(name) { bail!("`{name}` can't be the name of a crate") }
    let file = root().join("index").join(index_path(name));
    // The first line is the server's mark for this state of it.
    let old = fs::read_to_string(&file).ok().and_then(|s| s.split_once('\n').map(|(a, b)| (a.to_owned(), b.to_owned())));
    let recent = fs::metadata(&file).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().unwrap_or_default() < Duration::from_secs(600));
    let text = match &old {
        Some((_, t)) if recent => t.clone(),
        _ => match get(&format!("{INDEX}/{}", index_path(name)), old.as_ref().map(|o| o.0.as_str()).filter(|t| !t.is_empty())) {
            Ok((304, ..)) => { let _ = fs::File::options().write(true).open(&file).and_then(|f| f.set_modified(std::time::SystemTime::now())); old.unwrap_or_default().1 }
            Ok((200, tag, b)) => { let t = String::from_utf8(b)?; write_atomic(&file, format!("{}\n{t}", tag.unwrap_or_default()).as_bytes())?; t }
            Ok((404 | 410 | 451, ..)) => { known.lock().unwrap().insert(name.into(), None); return Ok(None) }
            Ok((s, ..)) => bail!("crates.io says {s} for {name}"),
            // Offline, what's known is better than nothing.
            Err(e) => match old { Some((_, t)) => t, None => return Err(e) },
        },
    };
    let mut v: Vec<Release> = text.lines().filter_map(|l| {
        let l: Line = serde_json::from_str(l).ok()?;
        if l.v.unwrap_or(1) > 2 { return None }
        let deps: Vec<Dep> = l.deps.into_iter().map(|d| Dep { renamed: d.package.is_some(), package: d.package.unwrap_or_else(|| d.name.clone()), name: d.name, kind: match d.kind.as_deref() { Some("dev") => Kind::Dev, Some("build") => Kind::Build, _ => Kind::Normal },
            target: d.target, req: Some(d.req), path: None, git: d.registry, optional: d.optional, default: d.default_features, features: d.features }).collect();
        let mut features = l.features;
        for (k, mut x) in l.features2.unwrap_or_default() { features.entry(k).or_default().append(&mut x) }
        implied(&deps, &mut features);
        Some(Release { version: Version::parse(&l.vers).ok()?, deps, features, checksum: l.cksum, yanked: l.yanked, rust: l.rust_version.as_deref().and_then(rust_version) })
    }).collect();
    v.sort_by(|a, b| a.version.cmp(&b.version));
    let r = Some(Arc::new(v));
    known.lock().unwrap().insert(name.into(), r.clone());
    Ok(r)
}

/// Work that goes on by itself while something else is thought about. First come, first served.
struct Pool { todo: Mutex<(std::collections::VecDeque<Job>, std::collections::HashSet<Job>)>, wake: std::sync::Condvar, news: (Mutex<(u64, Option<String>)>, std::sync::Condvar) }
#[derive(Clone, PartialEq, Eq, Hash)]
enum Job { Index(String), Code(String, String, String) }

fn pool() -> &'static Pool {
    static P: OnceLock<Pool> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let p = P.get_or_init(|| Pool { todo: Default::default(), wake: Default::default(), news: Default::default() });
    STARTED.call_once(|| for _ in 0..40 { std::thread::spawn(move || loop {
        let mut t = p.todo.lock().unwrap();
        let j = loop { match t.0.pop_front() { Some(j) => break j, None => t = p.wake.wait(t).unwrap() } };
        drop(t);
        let r = match &j {
            Job::Index(n) => releases(n).map(|r| {
                // What its newest version always needs is likely next.
                if let Some(r) = r.and_then(|r| r.iter().rev().find(|r| !r.yanked && r.version.pre.is_empty()).map(|r| r.deps.iter().filter(|d| d.kind != Kind::Dev && !d.optional).map(|d| d.package.clone()).collect::<Vec<_>>())) { ask(r) }
            }),
            // Only a head start. If it fails, it's tried again when it's really needed, and that says why.
            Job::Code(n, v, c) => { let _ = download(n, v, c); Ok(()) }
        };
        let mut n = p.news.0.lock().unwrap();
        n.0 += 1;
        if let Err(e) = r { n.1.get_or_insert(format!("{e:#}")); }
        p.news.1.notify_all();
    }); });
    p
}

fn give(jobs: impl Iterator<Item = Job>, front: bool) {
    let p = pool();
    let mut t = p.todo.lock().unwrap();
    for j in jobs { if t.1.insert(j.clone()) { if front { t.0.push_front(j) } else { t.0.push_back(j) } p.wake.notify_one(); } }
}
/// Finds out about these crates, without waiting. Questions go before downloads, more depends on them.
pub fn ask(names: Vec<String>) { give(names.into_iter().filter(|n| !is_known(n)).map(Job::Index), true) }
/// Downloads these in the meantime.
pub fn start(crates: impl Iterator<Item = (String, String, String)>) { give(crates.filter(|c| !code_dir(&c.0, &c.1).join(".cargo-ok").is_file()).map(|c| Job::Code(c.0, c.1, c.2)), false) }
pub fn news() -> u64 { pool().news.0.lock().unwrap().0 }
/// Waits until something came in since `then`.
pub fn wait(then: u64) -> Result<()> {
    let p = pool();
    let mut n = p.news.0.lock().unwrap();
    while n.0 == then && n.1.is_none() { n = p.news.1.wait(n).unwrap() }
    match &n.1 { Some(e) => bail!("{e}"), None => Ok(()) }
}

/// How many crates were downloaded, and their size.
pub static GOT: (std::sync::atomic::AtomicUsize, std::sync::atomic::AtomicU64) = (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicU64::new(0));

/// Does `work` for everything given and everything that finds, on many threads: it's mostly waiting for the network.
pub fn spread<T: Send + Clone + Eq + std::hash::Hash>(first: Vec<T>, work: impl Fn(&T) -> Result<Vec<T>> + Sync) -> Result<()> {
    struct S<T> { todo: Vec<T>, seen: std::collections::HashSet<T>, busy: usize, error: Option<anyhow::Error> }
    let s = Mutex::new(S { seen: first.iter().cloned().collect(), todo: first, busy: 0, error: None });
    let wake = std::sync::Condvar::new();
    std::thread::scope(|scope| for _ in 0..24 { scope.spawn(|| {
        let mut g = s.lock().unwrap();
        loop {
            if g.error.is_some() || (g.todo.is_empty() && g.busy == 0) { wake.notify_all(); return }
            let Some(t) = g.todo.pop() else { g = wake.wait(g).unwrap(); continue };
            g.busy += 1;
            drop(g);
            let r = work(&t);
            g = s.lock().unwrap();
            g.busy -= 1;
            match r { Ok(v) => for x in v { if g.seen.insert(x.clone()) { g.todo.push(x) } }, Err(e) => { g.error.get_or_insert(e); } }
            wake.notify_all();
        }
    }); });
    s.into_inner().unwrap().error.map_or(Ok(()), Err)
}

pub fn code_dir(name: &str, version: &str) -> PathBuf { config::cargo_home().join("registry/src").join(FOLDER).join(format!("{name}-{version}")) }

/// Gets a crate's code, unless it's there. Returns how much was downloaded.
pub fn download(name: &str, version: &str, checksum: &str) -> Result<u64> {
    let to = code_dir(name, version);
    if to.join("Cargo.toml").is_file() && to.join(".cargo-ok").is_file() { return Ok(0) }
    if !valid(name) || Version::parse(version).is_err() { bail!("`{name} {version}` isn't a crate") }
    let _one = lock(&format!("get-{name}-{version}"))?;
    if to.join("Cargo.toml").is_file() && to.join(".cargo-ok").is_file() { return Ok(0) }
    let kept = config::cargo_home().join("registry/cache").join(FOLDER).join(format!("{name}-{version}.crate"));
    let right = |b: &[u8]| sha2::Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect::<String>() == checksum;
    let (data, n) = match fs::read(&kept).ok().filter(|b| right(b)) {
        Some(b) => (b, 0),
        None => {
            let (s, _, b) = get(&format!("https://static.crates.io/crates/{name}/{name}-{version}.crate"), None)?;
            if s != 200 { bail!("crates.io says {s} for {name} {version}") }
            // Before anything in it is looked at.
            if !right(&b) { bail!("{name} {version} isn't what Cargo.lock says it is: the checksum is wrong. Nothing of it was used") }
            write_atomic(&kept, &b)?;
            let n = b.len() as u64;
            (b, n)
        }
    };
    let part = to.with_file_name(format!(".ruv-{name}-{version}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&part);
    fs::create_dir_all(&part)?;
    unpack(&data, &format!("{name}-{version}"), &part).with_context(|| format!("unpacking {name} {version}"))?;
    let from = part.join(format!("{name}-{version}"));
    fs::write(from.join(".cargo-ok"), "{\"v\":1}")?;
    let _ = fs::remove_dir_all(&to);
    fs::rename(&from, &to)?;
    fs::remove_dir_all(&part)?;
    if n > 0 { GOT.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed); GOT.1.fetch_add(n, std::sync::atomic::Ordering::Relaxed); }
    Ok(n)
}

fn unpack(data: &[u8], top: &str, to: &Path) -> Result<()> {
    // A small file can unpack to an endless one.
    let mut a = tar::Archive::new(flate2::read::GzDecoder::new(data).take(2 << 30));
    a.set_preserve_mtime(false);
    for e in a.entries()? {
        let mut e = e?;
        let p = e.path()?.into_owned();
        if p.components().next().map(|c| c.as_os_str()) != Some(top.as_ref()) { bail!("it has files outside its own folder") }
        if p == Path::new(top).join(".cargo-ok") { continue }
        if !matches!(e.header().entry_type(), tar::EntryType::Regular | tar::EntryType::Directory | tar::EntryType::Continuous) { continue }
        if !e.unpack_in(to)? { bail!("it has files outside its own folder") }
    }
    Ok(())
}
