mod add;
mod cfg;
mod clean;
mod config;
mod configure;
mod daemon;
mod exec;
mod graph;
mod hot;
mod link;
mod live;
mod manifest;
mod registry;
mod resolve;
mod shape;
mod store;
mod swap;
mod test;
mod ui;
mod util;

use anyhow::{Context, Result, bail};
use std::{env, os::unix::process::CommandExt, process::Command};

const HELP: &str = "ruv build | run | check | clippy    [-p NAME] [--workspace] [--release] [--bin NAME] [--example NAME]
                                    [--features A,B] [--all-features] [--no-default-features] [-q] [--message-format=json] [-- ARGS]
ruv run hot                         runs it, and swaps in code you change while it runs
ruv add NAME[@VERSION][+FEATURE]    adds crates, and compiles them in the background
        [--dev] [--build] [--optional] [--no-default-features] [-p PACKAGE] [--no-build]
ruv remove NAME                     and takes them out again
ruv update [--dry-run]               newest versions that fit, into Cargo.lock
ruv test [NAME] [--lib] [--doc] [--test FILE] [-- ARGS]
                                    runs all tests, or those with NAME in their name
ruv test changed                    only those that changed since they passed
ruv configure [GOAL] [--release]    sets the profile for a goal, and asks first: fastest, smooth, debug, or small
        [--dry-run] [--yes]         for a release. `undo` puts it back
ruv clean old                       deletes this project's old builds, keeps the latest
ruv clean full                      deletes all builds of this project and its programs, keeps dependencies
ruv nuke                            deletes everything ruv ever built, for every project. It asks first
ruv daemon [stop]                   what builds on save here, and stopping it. It starts by itself
ruv why [NAME]                      why the last build had to redo something
ruv plan [--check]                  what would be compiled, without doing it
ruv --version                       which ruv this is";

/// Every config file's flags are joined, so the same `-C` often arrives twice and would split the store.
fn flags(c: &toml::Table, host: &str, cfgs: &[String]) -> Result<(Vec<String>, Option<String>)> {
    let list = |v: Option<&toml::Value>| match v { Some(toml::Value::String(s)) => s.split_whitespace().map(str::to_owned).collect(), v => manifest::list(v) };
    let (mut f, mut linker) = (vec![], None);
    for (k, t) in c.get("target").and_then(|t| t.as_table()).into_iter().flatten() {
        if !cfg::matches(k, host, cfgs)? { continue }
        f.extend(list(t.get("rustflags")));
        linker = t.get("linker").and_then(|l| l.as_str()).map(str::to_owned).or(linker);
    }
    if f.is_empty() { f = list(c.get("build").and_then(|b| b.get("rustflags"))) }
    if let Ok(s) = env::var("RUSTFLAGS") { f = s.split_whitespace().map(str::to_owned).collect() }
    if let Ok(s) = env::var("CARGO_ENCODED_RUSTFLAGS") { f = s.split('\x1f').filter(|x| !x.is_empty()).map(str::to_owned).collect() }
    let mut out: Vec<Vec<String>> = vec![];
    let mut it = f.into_iter();
    while let Some(x) = it.next() {
        let g: Vec<String> = if x == "-C" { [x].into_iter().chain(it.next()).collect() } else { vec![x] };
        if g.len() == 1 || !out.contains(&g) { out.push(g) }
    }
    Ok((out.concat(), linker))
}

fn main() { match real() { Ok(c) => std::process::exit(c), Err(e) => { eprintln!("error: {e:#}"); std::process::exit(101) } } }

fn real() -> Result<i32> {
    let clock = std::time::Instant::now();
    let mut args: Vec<String> = env::args().skip(1).collect();
    // rustc called: we are its linker.
    if let Ok(l) = env::var("RUV_LINK") { return link::main(&l, args) }
    if args.first().is_some_and(|a| a == "swap-test") { swap::test(&args[1..])?; return Ok(0) }
    let rest = args.iter().position(|a| a == "--").map(|i| { let r = args.split_off(i + 1); args.pop(); r }).unwrap_or_default();
    let given: Vec<String> = args.iter().skip(1).cloned().collect();
    let mut it = args.into_iter();
    let verb = it.next().unwrap_or_default();
    if matches!(verb.as_str(), "--version" | "-V" | "version") { println!("ruv {}", env!("CARGO_PKG_VERSION")); return Ok(0) }
    let (mut o, mut json, mut quiet, mut name) = (graph::Options::default(), false, false, None);
    let mut yes = false;
    let (mut dry, mut keep, mut dev, mut for_build, mut optional, mut later) = (false, false, false, false, false, false);
    let mut names: Vec<String> = vec![];
    while let Some(a) = it.next() {
        let (k, v) = a.split_once('=').map_or((a.clone(), None), |(k, v)| (k.to_owned(), Some(v.to_owned())));
        let mut val = || v.clone().or_else(|| it.next()).with_context(|| format!("{k} needs a value"));
        match k.as_str() {
            "-p" | "--package" => o.packages.push(val()?),
            "--features" | "-F" => o.features.extend(val()?.split([',', ' ']).filter(|s| !s.is_empty()).map(str::to_owned)),
            "--bin" => o.bin = Some(val()?),
            "--example" => o.example = Some(val()?),
            "--message-format" => json = val()?.starts_with("json"),
            "--release" | "-r" => o.release = true,
            "--workspace" | "--all" => o.workspace = true,
            "--all-features" => o.all_features = true,
            "--no-default-features" => o.no_default = true,
            "--check" => o.check = true,
            "--all-targets" => o.all_targets = true,
            "--tests" if verb == "plan" => o.test = true,
            "--lib" | "--doc" => o.only = Some(k[2..].to_owned()),
            "--test" => o.only = Some(format!("test={}", val()?)),
            "--quiet" | "-q" => quiet = true,
            "--dry-run" => dry = true,
            "--keep" => keep = true,
            "--dev" | "-D" => dev = true,
            "--build" | "-B" => for_build = true,
            "--optional" => optional = true,
            "--no-build" => later = true,
            "--yes" | "-y" => yes = true,
            _ if !k.starts_with('-') && matches!(verb.as_str(), "add" | "remove" | "test") => names.push(a),
            _ if !k.starts_with('-') && matches!(verb.as_str(), "why" | "clean" | "run" | "configure") || (verb == "daemon" && name.is_none()) => name = Some(a),
            _ if verb == "daemon" && name.as_deref() == Some("watch") => { daemon::watch(std::path::Path::new(&a))?; return Ok(0) },
            _ => bail!("ruv doesn't know `{a}`\n{HELP}"),
        }
    }
    if !matches!(verb.as_str(), "build" | "run" | "check" | "clippy" | "plan" | "why" | "clean" | "nuke" | "daemon" | "update" | "add" | "remove" | "test" | "configure") { println!("{HELP}"); return Ok(if verb.is_empty() || verb == "help" || verb == "--help" { 0 } else { 2 }) }
    o.test |= verb == "test";
    o.check |= verb == "check" || verb == "clippy";
    let cwd = env::current_dir()?;
    if verb == "nuke" { clean::nuke(&ui::Ui::new(&cwd, false, false, clock))?; return Ok(0) }
    let full = name.as_deref() == Some("full");
    if verb == "clean" && !full && name.as_deref() != Some("old") { bail!("clean what? `ruv clean old` keeps the latest build, `ruv clean full` keeps only dependencies") }
    let mark = util::mark;
    mark("started");
    if verb == "daemon" {
        let here = cwd.ancestors().find(|d| d.join("Cargo.toml").is_file()).context("there's no Cargo.toml here or above")?;
        let (ws, _) = manifest::workspace(here)?;
        let ui = ui::Ui::new(&ws, false, false, clock);
        if name.as_deref() == Some("stop") { let s = daemon::stop(&ws)?; ui.done(if s { "Stopped" } else { "Nothing to stop" }, "", ""); }
        else { match daemon::status(&ws)? { Some(p) => ui.done("Building on save", &format!("process {p}"), ""), None => ui.done("Not running", "any build or check starts it", "") } }
        return Ok(0)
    }
    let config = config::load(&cwd)?;
    let plain = graph::toolchain(&[])?;
    mark("toolchain");
    let (flags, linker) = flags(&config, &plain.host, &plain.cfg)?;
    if verb == "add" || verb == "remove" {
        let how = add::How { dev, build: for_build, optional, no_default: o.no_default, features: o.features.clone(), package: o.packages.first().cloned(), later };
        let ui = ui::Ui::new(&cwd, quiet, false, clock);
        if verb == "add" { add::add(&cwd, &names, &how, &plain, &ui)? } else { add::remove(&cwd, &names, &how, &plain, &ui)? }
        return Ok(0)
    }
    if verb == "configure" { configure::configure(&cwd, name.as_deref(), &configure::How { release: o.release, yes, dry }, &flags, &linker, &ui::Ui::new(&cwd, false, false, clock))?; return Ok(0) }
    if verb == "update" {
        let (new, old, file, text) = graph::plan_update(&cwd, &plain, keep)?;
        if dry { print!("{}", resolve::write(&new, &text)); return Ok(0) }
        if new != old { util::write_atomic(&file, resolve::write(&new, &text).as_bytes())? }
        let ui = ui::Ui::new(&cwd, quiet, false, clock);
        let mut n = 0;
        for l in &new { if let Some(o) = old.iter().find(|o| o.name == l.name && o.source == l.source && !new.iter().any(|x| x.name == o.name && x.version == o.version)) && !old.contains(l) && o.version != l.version { ui.done("Updated", &format!("{} {} to {}", l.name, o.version, l.version), ""); n += 1 } }
        ui.done("Locked", &format!("{} crates, {n} updated", new.len()), &ui::time(clock.elapsed()));
        return Ok(0)
    }
    if verb == "clean" {
        // Every way this project can be built, to find what belongs to it.
        let (mut idents, mut place) = (std::collections::HashSet::new(), None);
        for (check, release) in [(false, false), (true, false), (false, true), (true, true)] {
            let g = graph::load(&cwd, &graph::Options { check, release, workspace: true, ..Default::default() }, &flags)?;
            let set = exec::Settings { flags: flags.clone(), linker: linker.clone(), json, quiet, start: clock, prelink: false, release, hot: false, clippy: None };
            let e = exec::Exec::new(&g, &set)?;
            idents.extend(g.units.iter().zip(&e.homes).filter(|(u, _)| { let p = &g.pkgs[u.key.pkg]; p.source.is_none() && p.manifest.dir.starts_with(&g.ws_root) }).map(|x| x.1.clone()));
            place = Some((g.ws_root.clone(), e.target_dir()));
        }
        let (project, target) = place.context("no project here")?;
        clean::clean(full, &project, &target, &idents, &ui::Ui::new(&project, quiet, false, clock), clock)?;
        return Ok(0)
    }
    if verb == "run" && let Some(n) = &name {
        if n != "hot" { bail!("run what? `ruv run hot`, or `ruv run -- {n}` to pass it on") }
        if o.release { bail!("release builds can't be changed while they run") }
        let ws = manifest::workspace(cwd.ancestors().find(|d| d.join("Cargo.toml").is_file()).context("there's no Cargo.toml here or above")?)?.0;
        // It would build the same things at the same time.
        let _instead = daemon::instead(&ws);
        let build = |loud: bool| -> Result<Option<live::Built>> {
            let g = graph::load(&cwd, &o, &flags)?;
            let set = exec::Settings { flags: flags.clone(), linker: linker.clone(), json: false, quiet: !loud, start: std::time::Instant::now(), prelink: true, hot: true, release: false, clippy: None };
            let e = exec::Exec::new(&g, &set)?;
            let _busy = util::busy(false)?.context("ruv is cleaning up in another terminal")?;
            if !e.run()? { e.finish(false); return Ok(None) }
            let programs = e.place()?;
            e.finish(true);
            let [program] = programs.as_slice() else { bail!("which one? Choose with --bin") };
            let mut folders: Vec<_> = g.pkgs.iter().filter(|p| p.source.is_none() && !p.manifest.dir.starts_with(&g.ws_root)).map(|p| p.manifest.dir.clone()).collect();
            folders.push(g.ws_root.clone());
            Ok(Some(live::Built { program: program.clone(), pieces: e.pieces().context("nothing to swap")?, folders }))
        };
        return live::run(&ws, &rest, &build)
    }
    let g = graph::load(&cwd, &o, &flags)?;
    mark("planned");
    if verb == "plan" {
        for u in &g.units { let (k, p) = (&u.key, &g.pkgs[u.key.pkg].manifest); println!("{} {} {} {:?} [{}] opt={} debug={}", p.name, p.version, p.targets[k.target].kind, k.mode, k.features.join(","), k.profile.opt, k.profile.debug) }
        return Ok(0)
    }
    let set = exec::Settings { flags, linker, json, quiet, start: clock, prelink: config::ours(&g.ws_root).get("prelink").and_then(|p| p.get(if o.release { "release" } else { "dev" })).and_then(|x| x.as_bool()).unwrap_or(!o.release), release: o.release, hot: false, clippy: (verb == "clippy").then(|| rest.clone()) };
    mark("settings");
    let e = exec::Exec::new(&g, &set)?;
    mark("identities");
    if verb == "why" {
        let v = util::read_json(&e.target_dir().join("why.json")).context("nothing was built here yet")?;
        for (k, w) in v.as_object().into_iter().flatten() { if name.as_ref().is_none_or(|n| k.split(' ').next() == Some(n)) { println!("{k}: {}", w.as_str().unwrap_or_default()) } }
        return Ok(0)
    }
    let _busy = util::busy(false)?.context("ruv is cleaning up in another terminal")?;
    let ok = e.run()?;
    let note = || {
        let mut dirs: Vec<_> = g.pkgs.iter().filter(|p| p.source.is_none() && !p.manifest.dir.starts_with(&g.ws_root)).map(|p| p.manifest.dir.clone()).collect();
        dirs.push(g.ws_root.clone());
        let mut used = daemon::compiler(&g.tool.sysroot);
        used.extend(e.used());
        daemon::note(&g.ws_root, &verb, &given, &dirs, &used)
    };
    if !ok { e.finish(false); note(); return Ok(101) }
    mark("built");
    e.tag();
    let programs = e.place()?;
    e.finish(true);
    if verb == "test" {
        let changed = names.first().is_some_and(|n| n == "changed");
        if changed { names.remove(0); }
        let _ = std::fs::create_dir_all(e.target_dir().join("tmp"));
        let ok = test::all(e.tests(), &test::Settings { changed, filter: names, args: rest, sysroot: g.tool.sysroot.clone() }, &ui::Ui::new(&g.ws_root, quiet, false, std::time::Instant::now()))?;
        util::save_hashes();
        store::trim()?;
        return Ok(if ok { 0 } else { 101 })
    }
    note();
    mark("placed");
    util::save_hashes();
    store::trim()?;
    mark("trimmed");
    if verb == "run" {
        let [p] = programs.as_slice() else { bail!("which one? Choose with --bin: {}", programs.iter().map(|p| p.file_name().unwrap_or_default().to_string_lossy()).collect::<Vec<_>>().join(", ")) };
        return Err(Command::new(p).args(rest).exec()).with_context(|| format!("starting {}", p.display()))
    }
    Ok(0)
}
