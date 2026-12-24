//! `ruv clean old`, `ruv clean full` and `ruv nuke`.
use crate::{store, ui::{Ui, time}, util::*};
use anyhow::{Result, bail};
use std::{collections::{HashMap, HashSet}, fs, io::{IsTerminal, Write}, path::Path, time::{Duration, Instant, SystemTime}};

pub fn bytes(n: u64) -> String { match n { 0..1_000_000 => format!("{} KB", n / 1000), 1_000_000..1_000_000_000 => format!("{} MB", n / 1_000_000), _ => format!("{:.1} GB", n as f64 / 1e9) } }

/// What was built from the project's own code. `idents` finds builds from before their folder was noted.
fn own(project: &Path, idents: &HashSet<String>) -> Vec<(String, SystemTime, std::path::PathBuf)> {
    let memory = crate::hot::place().map(|p| p.join("store"));
    [Some(root().join("store")), memory].into_iter().flatten().flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten()).filter_map(|e| {
        let info = read_json(&e.path().join("info"));
        let ident = match info.as_ref().and_then(|i| Some((i["ident"].as_str()?, i["dir"].as_str()?))) {
            Some((ident, dir)) => Path::new(dir).starts_with(project).then(|| ident.to_owned())?,
            None => fs::read_dir(e.path()).ok()?.flatten().find_map(|f| { let n = f.file_name().to_string_lossy().into_owned(); Some(n.strip_suffix(".d")?.rsplit_once('-')?.1.to_owned()) }).filter(|i| idents.contains(i))?,
        };
        // Using a build marks it, so the newest mark is the latest build, even after an undo.
        let used = fs::metadata(e.path().join("ok")).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
        Some((ident, used, e.path()))
    }).collect()
}

fn remove(paths: &[std::path::PathBuf]) -> u64 {
    paths.iter().map(|p| { let n = store::size(p); let _ = fs::remove_file(p.join("ok")); if fs::remove_dir_all(p).is_ok() { n } else { 0 } }).sum()
}

pub fn clean(full: bool, project: &Path, target: &Path, idents: &HashSet<String>, ui: &Ui, start: Instant) -> Result<()> {
    let Some(_alone) = busy(true)? else { bail!("another ruv is building right now") };
    let all = own(project, idents);
    let mut last: HashMap<&str, SystemTime> = HashMap::new();
    for (i, t, _) in &all { let l = last.entry(i).or_insert(*t); *l = (*l).max(*t) }
    let gone: Vec<_> = all.iter().filter(|(i, t, _)| full || *t < last[i.as_str()]).map(|x| x.2.clone()).collect();
    let mut n = remove(&gone);
    if full {
        n += last.keys().copied().chain(idents.iter().map(String::as_str)).collect::<HashSet<_>>().into_iter().map(crate::hot::forget).sum::<u64>();
        if target.is_dir() { n += remove(&[target.to_path_buf()]) }
    }
    ui.done("Cleaned", &if full { format!("every build of this project, {}. Dependencies stay", bytes(n)) } else { format!("{} old builds, {}. The latest stays", gone.len(), bytes(n)) }, &time(start.elapsed()));
    Ok(())
}

const PARTS: [&[&str]; 4] = [
    &["tiny", "brave", "sleepy", "angry", "golden", "quiet", "rusty", "cosmic"],
    &["owls", "crabs", "wizards", "pancakes", "robots", "penguins", "goblins", "turtles"],
    &["eat", "chase", "borrow", "forget", "launch", "paint", "steal", "juggle"],
    &["clouds", "lifetimes", "moonlight", "compilers", "volcanoes", "sandwiches", "planets", "umbrellas"],
];

fn sentence() -> Result<String> {
    use std::io::Read;
    let mut b = [0u8; 5];
    fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    // Three or four words.
    Ok(PARTS.iter().zip(b).skip((b[4] % 2) as usize).map(|(w, r)| w[r as usize % w.len()]).collect::<Vec<_>>().join(" "))
}

fn ask(q: &str) -> Result<String> {
    eprint!("{q} ");
    std::io::stderr().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_owned())
}

/// All that ruv keeps, by name: `RUV_HOME` may point anywhere, so never just the folder itself.
const KEPT: [&str; 17] = ["passed", "known", "index", "hashes", "scripts", "prelinked", "daemon", "busy", "store", "records", "last", "inc", "plans", "toolchains", "locks", "times", "trimmed"];

pub fn nuke(ui: &Ui) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() { bail!("nuke only works by hand, in a terminal") }
    let Some(_alone) = busy(true)? else { bail!("another ruv is building right now") };
    let n = store::size(root()) + crate::hot::place().map_or(0, store::size);
    let stop = |_| { ui.done("Cancelled", "nothing was deleted", ""); Ok(()) };
    ui.alert(&format!("This deletes everything ruv has built, for every project: {} in {}", bytes(n), root().display()));
    if !matches!(ask("Are you sure? [y/N]")?.as_str(), "y" | "Y" | "yes") { return stop(()) }
    if !matches!(ask("Really? Every project compiles from zero after this. [y/N]")?.as_str(), "y" | "Y" | "yes") { return stop(()) }
    let s = sentence()?;
    if ask(&format!("Type \"{s}\":"))? != s { return stop(()) }
    for i in (1..=5).rev() {
        ui.alert_over(&format!("Nuking in {i}, Ctrl+C to stop"));
        std::thread::sleep(Duration::from_secs(1));
    }
    let start = Instant::now();
    ui.alert_over("Nuking");
    for k in KEPT { let p = root().join(k); if p.is_dir() { fs::remove_dir_all(p)? } else if p.exists() { fs::remove_file(p)? } }
    if let Some(p) = crate::hot::place() { fs::remove_dir_all(p)? }
    eprint!("\r\x1b[K");
    ui.done("Nuked", &bytes(n), &time(start.elapsed()));
    Ok(())
}
