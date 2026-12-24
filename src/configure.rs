//! `ruv configure GOAL [--release]`: sets the profile to fit a goal. Where several settings do, the one that has the most
//! in the store already.
//!
//! Dependencies never get less optimized, except for the smallest release. Nothing is written without a yes.
use crate::{config, exec::{Exec, Settings}, graph::{self, Graph, Mode, Options}, manifest, ui::{Ui, time}, util::*};
use anyhow::{Context, Result, bail};
use std::{collections::{HashMap, HashSet}, fs, io::IsTerminal, path::{Path, PathBuf}, time::{Duration, Instant}};
use toml::{Table, Value};

const DEV: [(&str, &str); 3] = [("fastest", "shortest builds"), ("smooth", "runs well while you work on it"), ("debug", "a debugger sees everything in your crates")];
const RELEASE: [(&str, &str); 4] = [("fastest", "shortest release builds, still optimized"), ("smooth", "the fastest app"), ("small", "the smallest app"), ("debug", "release speed, and profilers can read it")];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Of { Mine, Deps }
type Change = (Of, &'static str, Value);
/// The `[profile]` of `Cargo.toml`, and of the config files, which win.
type Tables = (Table, Table);

fn text(v: &Value) -> String { v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()) }

fn default(release: bool, key: &str) -> Value {
    match key { "opt-level" => Value::Integer(if release { 3 } else { 0 }), "debug" => Value::Boolean(!release), "codegen-units" => Value::Integer(if release { 16 } else { 256 }), _ => Value::Boolean(false) }
}

fn within<'a>(t: &'a Table, name: &str, of: Of) -> Option<&'a Table> {
    let t = t.get(name)?.as_table()?;
    if of == Of::Mine { Some(t) } else { t.get("package")?.get("*")?.as_table() }
}

/// In the order cargo has it: files win over `Cargo.toml`, and what's said about dependencies over what's said about all.
fn now(t: &Tables, release: bool, of: Of, key: &str) -> Value {
    let name = if release { "release" } else { "dev" };
    let get = |of| [&t.1, &t.0].into_iter().find_map(|t| within(t, name, of)?.get(key).cloned());
    (if of == Of::Deps { get(Of::Deps) } else { None }).or_else(|| get(Of::Mine)).unwrap_or_else(|| default(release, key))
}

/// Different ways to say the same.
fn same(key: &str, a: &Value, b: &Value) -> bool {
    let n = |v: &Value| match (key, text(v).as_str()) { ("debug", "true" | "full") => "2".into(), ("debug", "false" | "none") => "0".into(), ("debug", "limited") => "1".into(), ("strip", "true") => "symbols".into(), ("strip", "none") => "false".into(), ("lto", "true") => "fat".into(), (_, s) => s.to_owned() };
    n(a) == n(b)
}

fn put(t: &mut Table, name: &str, c: &Change) {
    let path: &[&str] = if c.0 == Of::Mine { &[name] } else { &[name, "package", "*"] };
    let mut t = t;
    for p in path { t = t.entry(*p).or_insert_with(|| Value::Table(Table::new())).as_table_mut().expect("a profile is a table") }
    t.insert(c.1.into(), c.2.clone());
}

/// With the changes in, and those that are needed for it. The second list goes into the project's own config file, as
/// something outside of `Cargo.toml` says otherwise.
fn apply(t: &Tables, release: bool, want: &[Change]) -> (Tables, Vec<Change>, Vec<Change>) {
    let name = if release { "release" } else { "dev" };
    let (mut t, mut here, mut there) = (t.clone(), vec![], vec![]);
    // What's set for all applies to dependencies too, so theirs come after.
    for c in want.iter().filter(|c| c.0 == Of::Mine).chain(want.iter().filter(|c| c.0 == Of::Deps)) {
        if same(c.1, &now(&t, release, c.0, c.1), &c.2) { continue }
        put(&mut t.0, name, c);
        if same(c.1, &now(&t, release, c.0, c.1), &c.2) { here.push(c.clone()) } else { put(&mut t.1, name, c); there.push(c.clone()) }
    }
    (t, here, there)
}

fn rank(opt: &Value) -> i64 { text(opt).parse().unwrap_or(2) }

/// Everything that fits the goal, the best first.
fn fitting(goal: &str, release: bool, t: &Tables) -> Vec<Vec<Change>> {
    let is = |of, k| now(t, release, of, k);
    let (opt, int, on) = ("opt-level", Value::Integer, Value::Boolean);
    let lines = Value::String("line-tables-only".into());
    let deps = is(Of::Deps, opt);
    let better: Vec<Value> = (rank(&deps)..=3).map(int).collect();
    match (goal, release) {
        ("fastest", false) => {
            let mut mine = vec![];
            if matches!(text(&is(Of::Mine, "debug")).as_str(), "true" | "full" | "2" | "1" | "limited") { mine.push((Of::Mine, "debug", lines)) }
            // The first is what it is now. Without the debug info of dependencies it's always less work.
            [deps.clone()].into_iter().chain(better.into_iter().filter(|b| *b != deps)).map(|o| [vec![(Of::Deps, opt, o), (Of::Deps, "debug", on(false))], mine.clone()].concat()).collect()
        }
        ("smooth", false) => better.into_iter().rev().filter(|o| rank(o) >= 2).map(|o| vec![(Of::Deps, opt, o), (Of::Mine, opt, if rank(&is(Of::Mine, opt)) < 1 { int(1) } else { is(Of::Mine, opt) }), (Of::Deps, "debug", is(Of::Deps, "debug"))]).collect(),
        ("debug", false) => [is(Of::Deps, "debug"), on(false), lines].into_iter().map(|d| vec![(Of::Mine, opt, int(0)), (Of::Mine, "debug", on(true)), (Of::Deps, opt, deps.clone()), (Of::Deps, "debug", d)]).collect(),
        ("fastest", true) => vec![vec![(Of::Mine, "lto", on(false)), (Of::Mine, "codegen-units", int(text(&is(Of::Mine, "codegen-units")).parse().unwrap_or(16).max(16)))]],
        ("smooth", true) => vec![vec![(Of::Mine, opt, int(3)), (Of::Deps, opt, int(3)), (Of::Mine, "lto", Value::String("fat".into())), (Of::Mine, "codegen-units", int(1)), (Of::Deps, "codegen-units", int(1))]],
        ("small", true) => { let z = Value::String("z".into()); vec![vec![(Of::Mine, opt, z.clone()), (Of::Deps, opt, z), (Of::Mine, "lto", Value::String("fat".into())), (Of::Mine, "codegen-units", int(1)), (Of::Deps, "codegen-units", int(1)), (Of::Mine, "strip", on(true))]] }
        _ => vec![vec![(Of::Mine, "debug", lines.clone()), (Of::Deps, "debug", lines), (Of::Mine, "strip", on(false))]],
    }
}

/// What the store has, and how long everything in it took.
struct Known { have: HashSet<String>, took: HashMap<(String, bool), Vec<(i64, f64)>> }

impl Known {
    fn new() -> Self {
        let mut k = Known { have: HashSet::new(), took: HashMap::new() };
        for d in fs::read_dir(root().join("store")).into_iter().flatten().flatten() {
            let Some(i) = read_json(&d.path().join("info")) else { continue };
            if i["check"] == true || !d.path().join("ok").exists() { continue }
            // Those from before it was noted have it in the names of their files.
            let named = || fs::read_dir(d.path()).ok()?.flatten().find_map(|f| f.file_name().to_str()?.rsplit_once('-')?.1.split('.').next().filter(|x| x.len() == 16 && x.bytes().all(|b| b.is_ascii_hexdigit())).map(str::to_owned));
            k.have.extend(i["ident"].as_str().map(str::to_owned).or_else(named));
            if let (Some(n), Some(s)) = (i["name"].as_str(), i["seconds"].as_f64()) { k.took.entry((n.into(), i["kind"] == "custom-build")).or_default().push((i["opt"].as_str().and_then(|o| o.parse().ok()).unwrap_or(2), s)) }
        }
        k
    }

    /// From builds of the same crate, best with the same optimization. That costs about twice the time.
    fn guess(&self, name: &str, script: bool, opt: i64) -> Option<f64> {
        let v = self.took.get(&(name.to_owned(), script))?;
        // The quickest: how long it takes also depends on what else was running.
        let least = |v: Vec<f64>| v.into_iter().reduce(f64::min);
        least(v.iter().filter(|x| (x.0 > 0) == (opt > 0)).map(|x| x.1).collect()).or_else(|| least(v.iter().map(|x| x.1 * if opt > 0 { 2.0 } else { 0.5 }).collect()))
    }

    /// Goes through the build without doing it.
    fn cost(&self, g: &Graph, e: &Exec) -> Cost {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let mut c = Cost::default();
        // Others can start once the interface of a library is known, about halfway. Programs and macros need all of it.
        let (mut end, mut face, mut free) = (vec![0.0f64; g.units.len()], vec![0.0f64; g.units.len()], vec![0.0f64; threads]);
        for (i, u) in g.units.iter().enumerate() {
            let kind = |i: usize| { let k = &g.units[i].key; g.pkgs[k.pkg].manifest.targets[k.target].kind };
            let ready = u.deps.iter().map(|d| if kind(i) == "lib" { face[d.1] } else { end[d.1] }).fold(0.0, f64::max);
            (end[i], face[i]) = (ready, ready);
            if u.key.mode == Mode::RunScript { continue }
            c.all += 1;
            if self.have.contains(&e.homes[i]) { c.have += 1; continue }
            let p = &g.pkgs[u.key.pkg].manifest;
            let s = self.guess(&p.name, p.targets[u.key.target].kind == "custom-build", u.key.profile.opt.parse().unwrap_or(2)).unwrap_or_else(|| { c.unknown += 1; 1.0 });
            let w = (0..threads).min_by(|a, b| free[*a].total_cmp(&free[*b])).unwrap();
            let start = ready.max(free[w]);
            (end[i], face[i]) = (start + s, start + if kind(i) == "lib" { s / 2.0 } else { s });
            free[w] = end[i];
        }
        c.seconds = end.iter().copied().fold(0.0, f64::max);
        c
    }
}

#[derive(Default, Clone, Copy)]
struct Cost { seconds: f64, all: usize, have: usize, unknown: usize }

/// The first is the best for the goal. Another one has to save enough to be worth it.
fn pick(costs: &[f64]) -> usize {
    let least = costs.iter().copied().fold(f64::MAX, f64::min);
    costs.iter().position(|c| *c <= least + (least * 0.1).max(3.0)).unwrap_or(0)
}

fn losses(before: &Tables, release: bool, c: &[Change]) -> Vec<&'static str> {
    let mut v = vec![];
    for (of, k, new) in c {
        let (old, t) = (now(before, release, *of, k), text(new));
        v.push(match (*of, *k, t.as_str()) {
            (Of::Mine, "debug", "line-tables-only") if !release => "Debuggers can't show variables of your crates anymore. Backtraces still have file and line.",
            (_, "debug", "true" | "line-tables-only") => "Programs get bigger, and linking them takes longer.",
            (_, "opt-level", "z") => "The app will run slower, sometimes a lot. Measure it.",
            (Of::Mine, "opt-level", "0") => "Your own code runs slower.",
            (Of::Mine, "opt-level", _) if rank(new) > rank(&old) && !release => "Your crates may take longer after an edit, and debuggers skip some lines and variables.",
            (_, "lto", "fat") => "Release builds take a lot longer.",
            (_, "lto", "false") => "The app may run a bit slower.",
            (_, "strip", "true") => "Crashes in the app won't say where in the code.",
            _ => continue,
        });
    }
    v.dedup();
    v
}

fn insert(file: &Path, inside: &str, changes: &[Change]) -> Result<Option<(PathBuf, Option<String>, String)>> {
    if changes.is_empty() { return Ok(None) }
    let old = match fs::read_to_string(file) { Ok(s) => Some(s), Err(e) if e.kind() == std::io::ErrorKind::NotFound => None, Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())) };
    let mut doc: toml_edit::DocumentMut = old.as_deref().unwrap_or_default().parse().with_context(|| format!("reading {}", file.display()))?;
    for (of, key, v) in changes {
        let mut t: &mut dyn toml_edit::TableLike = doc.as_table_mut();
        let path: &[&str] = if *of == Of::Mine { &["profile", inside] } else { &["profile", inside, "package", "*"] };
        for (i, p) in path.iter().enumerate() {
            // Only the last one gets a header of its own.
            let last = i + 1 == path.len();
            let next = t.entry(p).or_insert_with(|| { let mut n = toml_edit::Table::new(); n.set_implicit(!last); toml_edit::Item::Table(n) });
            if last && let Some(n) = next.as_table_mut() { n.set_implicit(false) }
            t = next.as_table_like_mut().with_context(|| format!("[{}] in {} isn't a table", path.join("."), file.display()))?;
        }
        let new: toml_edit::Value = match v { Value::Integer(n) => (*n).into(), Value::Boolean(b) => (*b).into(), v => text(v).into() };
        match t.get_mut(key).and_then(|i| i.as_value_mut()) {
            // A comment behind it stays.
            Some(x) => { let d = x.decor().clone(); *x = new; *x.decor_mut() = d }
            None => { t.insert(key, toml_edit::Item::Value(new)); }
        }
    }
    let new = doc.to_string();
    Ok(Some((file.into(), old, new)))
}

fn undo_file(ws: &Path) -> PathBuf { root().join("configured").join(hash(&ws.display().to_string())) }

fn undo(ws: &Path, ui: &Ui) -> Result<()> {
    let f = undo_file(ws);
    let v = read_json(&f).context("there's nothing to undo here")?;
    let files: Vec<(PathBuf, Option<String>, String)> = serde_json::from_value(v)?;
    for (p, _, new) in &files { if fs::read_to_string(p).ok().as_ref() != Some(new) { bail!("{} was changed since, and undoing would lose that", p.display()) } }
    for (p, old, _) in &files { match old { Some(o) => write_atomic(p, o.as_bytes())?, None => { fs::remove_file(p)?; if let Some(d) = p.parent().filter(|d| d.ends_with(".cargo")) { let _ = fs::remove_dir(d); } } } }
    fs::remove_file(f)?;
    ui.done("Undone", &files.iter().map(|f| f.0.strip_prefix(ws).unwrap_or(&f.0).display().to_string()).collect::<Vec<_>>().join(" and "), "");
    Ok(())
}

pub struct How { pub release: bool, pub yes: bool, pub dry: bool }

pub fn configure(cwd: &Path, goal: Option<&str>, how: &How, flags: &[String], linker: &Option<String>, ui: &Ui) -> Result<()> {
    let here = cwd.ancestors().find(|d| d.join("Cargo.toml").is_file()).context("there's no Cargo.toml here or above")?;
    let (ws, manifest) = manifest::workspace(here)?;
    if goal == Some("undo") { return undo(&ws, ui) }
    let goals: &[(&str, &str)] = if how.release { &RELEASE } else { &DEV };
    let person = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let profile = |t: &Table| t.get("profile").and_then(Value::as_table).cloned().unwrap_or_default();
    let before: Tables = (profile(&manifest), profile(&config::load(&ws)?));
    let goal = match goal {
        Some(g) => g.to_owned(),
        None => {
            let is = |of| format!("opt-level {}, debug {}", text(&now(&before, how.release, of, "opt-level")), text(&now(&before, how.release, of, "debug")));
            ui.done(if how.release { "Release builds now" } else { "Development builds now" }, "", "");
            ui.row("your crates", &is(Of::Mine));
            ui.row("dependencies", &is(Of::Deps));
            eprintln!();
            for (i, (g, what)) in goals.iter().enumerate() { ui.row(&format!("{} {g}", i + 1), what) }
            eprintln!();
            if !person { return Ok(()) }
            let a = ask("Which one? [Enter for none]")?;
            if a.is_empty() { return Ok(()) }
            a.parse::<usize>().ok().and_then(|n| goals.get(n.checked_sub(1)?)).map_or(a, |g| g.0.to_owned())
        }
    };
    if !goals.iter().any(|g| g.0 == goal) {
        if goal == "small" { bail!("small is for release builds: `ruv configure small --release`") }
        bail!("ruv has no goal `{goal}`. There are {}, and `undo`", goals.iter().map(|g| g.0).collect::<Vec<_>>().join(", "))
    }

    // Planning has to work, and downloads what's missing.
    let opt = Options { release: how.release, workspace: true, ..Default::default() };
    graph::load(&ws, &opt, flags)?;
    let known = Known::new();
    let cost = |t: &Tables| -> Result<Cost> {
        let g = graph::trial(&ws, &Options { profile: Some(t.clone()), ..opt.clone() }, flags)?;
        let set = Settings { flags: flags.to_vec(), linker: linker.clone(), json: false, quiet: true, start: Instant::now(), prelink: false, release: how.release, hot: false, clippy: None };
        Ok(known.cost(&g, &Exec::new(&g, &set)?))
    };
    let mut ways: Vec<(Tables, Vec<Change>, Vec<Change>)> = vec![];
    for w in fitting(&goal, how.release, &before) { let w = apply(&before, how.release, &w); if !ways.iter().any(|x| x.0 == w.0) { ways.push(w) } }
    let (old, costs) = std::thread::scope(|s| -> Result<_> {
        let old = s.spawn(|| cost(&before));
        let all: Vec<_> = ways.iter().map(|w| { let cost = &cost; s.spawn(move || cost(&w.0)) }).collect();
        let get = |h: std::thread::ScopedJoinHandle<Result<Cost>>| h.join().map_err(|_| anyhow::anyhow!("ruv itself failed"))?;
        Ok((get(old)?, all.into_iter().map(get).collect::<Result<Vec<_>>>()?))
    })?;
    let i = pick(&costs.iter().map(|c| c.seconds).collect::<Vec<_>>());
    let ((_, near, far), new) = (&ways[i], costs[i]);
    let changes: Vec<Change> = near.iter().chain(far).cloned().collect();
    let what = goals.iter().find(|g| g.0 == goal).unwrap().1;
    if changes.is_empty() { ui.done("Nothing to change", &format!("this is already set for {goal}: {what}"), ""); return Ok(()) }

    let name = if how.release { "release" } else { "dev" };
    ui.done(&format!("{}{} for {name} builds", goal[..1].to_uppercase(), &goal[1..]), what, "");
    for (of, k, v) in &changes {
        // With nothing set for them, a dependency has what your crates have.
        ui.row(if *of == Of::Mine { "your crates" } else { "dependencies" }, &format!("{k} {} → {}", text(&now(&before, how.release, *of, k)), text(v)));
    }
    let about = |c: Cost| format!("up to {}", time(Duration::from_secs_f64(c.seconds.max(0.1))));
    eprintln!();
    ui.row("next full build", &format!("{}, {} of {} parts are built already", about(new), new.have, new.all));
    ui.row("with what's set now", &format!("{}, {} of {}", about(old), old.have, old.all));
    if new.unknown > 0 { ui.row("", &format!("{} parts were never built here, so it may take longer", new.unknown)) }
    if i > 0 { ui.row("", "picked over other settings that fit, as the store has more of it") }
    for l in losses(&before, how.release, &changes) { ui.row("the price", l) }
    if !far.is_empty() { ui.row("", &format!("{} set outside of this project, so {} into .cargo/config.toml", far.iter().map(|c| c.1).collect::<HashSet<_>>().into_iter().collect::<Vec<_>>().join(" and "), if far.len() == 1 { "that goes" } else { "those go" })) }
    eprintln!();
    let own = if ws.join(".cargo/config").is_file() { ".cargo/config" } else { ".cargo/config.toml" };
    let files: Vec<_> = [insert(&ws.join("Cargo.toml"), name, near)?, insert(&ws.join(own), name, far)?].into_iter().flatten().collect();
    if how.dry { return Ok(()) }
    if !how.yes {
        if !person { bail!("nothing was written. `--yes` does it without asking") }
        if !matches!(ask(&format!("Write this to {}? [y/N]", files.iter().map(|f| f.0.strip_prefix(&ws).unwrap_or(&f.0).display().to_string()).collect::<Vec<_>>().join(" and ")))?.as_str(), "y" | "Y" | "yes") { ui.done("Cancelled", "nothing was written", ""); return Ok(()) }
    }
    write_atomic(&undo_file(&ws), serde_json::to_string(&files)?.as_bytes())?;
    for (p, old, new) in &files {
        if fs::read_to_string(p).ok() != *old { bail!("{} changed in the meantime, so it was left alone", p.display()) }
        write_atomic(p, new.as_bytes())?;
    }
    // Asked again from the files, not from what was meant to be in them.
    let after: Tables = (profile(&manifest::read(&ws.join("Cargo.toml"))?), profile(&config::load(&ws)?));
    if let Some(c) = changes.iter().find(|c| !same(c.1, &now(&after, how.release, c.0, c.1), &c.2)) { bail!("{} is still {}, something else sets it. `ruv configure undo` puts it back", c.1, text(&now(&after, how.release, c.0, c.1))) }
    ui.done("Written", "`ruv configure undo` puts it back", "");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(a: &str, b: &str) -> Tables { (a.parse().unwrap(), b.parse().unwrap()) }
    #[test]
    fn dependencies_never_get_worse() {
        for a in ["", "[dev]\nopt-level=1", "[dev]\nopt-level=3", "[dev.package.'*']\nopt-level=2", "[dev]\nopt-level='s'"] { for b in ["", "[dev]\nopt-level=2", "[dev.package.'*']\nopt-level=3\ndebug=false"] { for (g, _) in DEV {
            let old = t(a, b);
            for w in fitting(g, false, &old) {
                let (new, ..) = apply(&old, false, &w);
                assert!(rank(&now(&new, false, Of::Deps, "opt-level")) >= rank(&now(&old, false, Of::Deps, "opt-level")), "{g} {a} {b}");
                for c in &w { assert!(same(c.1, &now(&new, false, c.0, c.1), &c.2), "{g} {a} {b} {c:?}") }
                assert_eq!(now(&new, true, Of::Deps, "opt-level"), now(&old, true, Of::Deps, "opt-level"));
            }
        } } }
    }
    #[test]
    fn what_wins() {
        let x = t("[dev]\ndebug=true", "[dev]\ndebug='line-tables-only'");
        let (_, near, far) = apply(&x, false, &[(Of::Mine, "debug", Value::Boolean(true)), (Of::Mine, "opt-level", Value::Integer(1))]);
        assert_eq!((near.len(), far.len()), (1, 1));
        assert_eq!((pick(&[60.0, 5.0]), pick(&[6.0, 5.0]), pick(&[5.0, 5.0])), (1, 0, 0));
    }
}
