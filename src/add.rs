//! `ruv add` and `ruv remove`. Either all of it works, or nothing is changed.
use crate::{graph::{self, Toolchain}, manifest, registry, ui::{Ui, time}, util::*};
use anyhow::{Context, Result, bail};
use semver::{Version, VersionReq};
use std::{fs, os::unix::process::CommandExt, path::{Path, PathBuf}, process::{Command, Stdio}};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, Value};

pub struct How { pub dev: bool, pub build: bool, pub optional: bool, pub no_default: bool, pub features: Vec<String>, pub package: Option<String>, pub later: bool }

/// How many letters are different, for guessing what was meant.
fn apart(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut last = row[0];
        row[0] = i + 1;
        for j in 0..b.len() { let n = (last + (x != b[j]) as usize).min(row[j] + 1).min(row[j + 1] + 1); last = row[j + 1]; row[j + 1] = n }
    }
    row[b.len()]
}

fn close<'a>(name: &str, all: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut v: Vec<(usize, &str)> = all.map(|x| (apart(name, x), x)).filter(|x| x.0 <= 1 + name.len() / 5).collect();
    v.sort();
    v.dedup();
    v.into_iter().take(3).map(|x| x.1.to_owned()).collect()
}

/// The crate as crates.io spells it. `serde-json` finds `serde_json`.
fn find(name: &str) -> Result<(String, std::sync::Arc<Vec<registry::Release>>)> {
    for n in [name.to_owned(), name.replace('_', "-"), name.replace('-', "_")] { if let Some(r) = registry::releases(&n)? && !r.is_empty() { return Ok((n, r)) } }
    // Only crates this computer has seen: a crate with a similar name could be anybody's.
    let seen: Vec<String> = fs::read_dir(registry::code_dir("a", "0").parent().unwrap()).into_iter().flatten().flatten().filter_map(|e| { let n = e.file_name().to_string_lossy().into_owned(); let i = n.match_indices('-').find(|(i, _)| n[i + 1..].starts_with(|c: char| c.is_ascii_digit()))?.0; Some(n[..i].to_owned()) }).collect();
    let c = close(name, seen.iter().map(String::as_str));
    bail!("there's no crate `{name}`{}", if c.is_empty() { String::new() } else { format!(". Did you mean {}?", c.join(" or ")) })
}

/// The manifest that's meant: the one here, or the member called that.
fn target(cwd: &Path, package: Option<&str>) -> Result<(PathBuf, PathBuf)> {
    let here = cwd.ancestors().find(|d| d.join("Cargo.toml").is_file()).context("there's no Cargo.toml here or above")?;
    let ws = manifest::workspace(here)?.0;
    let l = graph::member_names(here)?;
    let list = || l.iter().map(|m| m.0.as_str()).collect::<Vec<_>>().join(", ");
    let dir = match package {
        Some(p) => l.iter().find(|m| m.0 == p).with_context(|| format!("no package `{p}` here. There are {}", list()))?.1.clone(),
        None if manifest::read(&here.join("Cargo.toml"))?.contains_key("package") => here.into(),
        None if l.len() == 1 => l[0].1.clone(),
        None => bail!("which package? Choose with -p: {}", list()),
    };
    Ok((dir.join("Cargo.toml"), ws))
}

/// Writes, solves, and puts everything back if that didn't work.
fn apply(cwd: &Path, file: &Path, ws: &Path, text: &str, tool: &Toolchain) -> Result<usize> {
    let lock = ws.join("Cargo.lock");
    let (old, old_lock) = (fs::read_to_string(file)?, fs::read(&lock).ok());
    let had: Vec<_> = graph::read_lock(ws).unwrap_or_default().into_iter().map(|l| (l.name, l.version)).collect();
    write_atomic(file, text.as_bytes())?;
    let r = graph::update(cwd, tool, true).and_then(|l| { graph::fetch(cwd, tool)?; Ok(l) });
    match r {
        Ok(l) => Ok(l.iter().filter(|l| !had.contains(&(l.name.clone(), l.version.clone()))).count()),
        Err(e) => {
            write_atomic(file, old.as_bytes())?;
            match old_lock { Some(b) => write_atomic(&lock, &b)?, None => { let _ = fs::remove_file(&lock); } }
            Err(e.context("nothing was changed"))
        }
    }
}

pub fn add(cwd: &Path, specs: &[String], how: &How, tool: &Toolchain, ui: &Ui) -> Result<()> {
    if specs.is_empty() { bail!("add what? Like `ruv add serde`, `ruv add serde@1.0.200`, or `ruv add serde+derive`") }
    let (file, ws) = target(cwd, how.package.as_deref())?;
    let shared = manifest::read(&ws.join("Cargo.toml"))?;
    let rust = manifest::read(&file)?.get("package").and_then(|p| p.get("rust-version")).and_then(|r| r.as_str()).and_then(registry::rust_version)
        .or_else(|| Version::parse(tool.version.split_whitespace().nth(1)?.split('-').next()?).ok());
    let mut doc: DocumentMut = fs::read_to_string(&file)?.parse()?;
    let key = if how.dev { "dev-dependencies" } else if how.build { "build-dependencies" } else { "dependencies" };

    let parsed: Vec<(String, Option<String>, Vec<String>)> = specs.iter().map(|s| {
        let (s, f) = s.split_once('+').map_or((s.as_str(), ""), |x| x);
        // A version can have a plus too, but then not one of a feature.
        let (n, v) = s.split_once('@').map_or((s, None), |(n, v)| (n, Some(v.to_owned())));
        let mut f: Vec<String> = f.split([',', '+']).filter(|x| !x.is_empty()).map(str::to_owned).collect();
        for x in &how.features { match x.split_once('/') { Some((c, x)) if c == n => f.push(x.into()), None if specs.len() == 1 => f.push(x.clone()), None => bail!("which crate is the feature `{x}` for? Write it as {n}/{x}"), _ => {} } }
        Ok((n.to_owned(), v, f))
    }).collect::<Result<_>>()?;
    // All at once, it's only waiting.
    registry::spread(parsed.iter().map(|p| p.0.clone()).collect(), |n| { if registry::valid(n) { registry::releases(n)?; } Ok(vec![]) })?;

    let mut lines = vec![];
    for (name, req, features) in parsed {
        let (name, all) = find(&name)?;
        let q = req.as_deref().map(VersionReq::parse).transpose().with_context(|| format!("`{}` isn't a version", req.as_deref().unwrap_or_default()))?;
        let fits: Vec<&registry::Release> = all.iter().filter(|r| !r.yanked && q.as_ref().map_or(r.version.pre.is_empty(), |q| q.matches(&r.version))).collect();
        let newest = fits.last().copied().or_else(|| all.iter().rfind(|r| !r.yanked && q.is_none())).with_context(|| format!("{name} has no version {}. The newest is {}", req.as_deref().unwrap_or("that can be used"), all.last().unwrap().version))?;
        let r = fits.iter().rev().find(|r| match (&r.rust, &rust) { (Some(a), Some(b)) => a <= b, _ => true }).copied().unwrap_or(newest);
        for f in &features { if !r.features.contains_key(f) {
            let c = close(f, r.features.keys().map(String::as_str));
            bail!("{name} {} has no feature `{f}`. {}", r.version, if c.is_empty() { format!("It has {}", r.features.keys().filter(|k| *k != "default").take(12).cloned().collect::<Vec<_>>().join(", ")) } else { format!("Did you mean {}?", c.join(" or ")) })
        } }
        let inherited = shared.get("workspace").and_then(|w| w.get("dependencies")).and_then(|d| d.get(&name)).is_some() && q.is_none();

        let table = doc.entry(key).or_insert(Item::Table(Table::new())).as_table_like_mut().with_context(|| format!("[{key}] isn't a table"))?;
        let had = table.contains_key(&name);
        let sorted = table.iter().map(|x| x.0.to_owned()).collect::<Vec<_>>().is_sorted();
        let old = table.get(&name).cloned();
        let item = edit(old, if inherited { None } else { Some(req.clone().unwrap_or(r.version.to_string())) }, req.is_some(), &features, how);
        table.insert(&name, item);
        if !had && sorted { sort(table) }
        let more: Vec<&str> = r.features.keys().map(String::as_str).filter(|k| *k != "default" && !k.starts_with('_') && !features.iter().any(|f| f == k)).collect();
        lines.push((if had { "Changed" } else { "Added" }, format!("{name} {}", if inherited { "from the workspace".to_owned() } else { r.version.to_string() }),
            [(!features.is_empty()).then(|| format!("with {}", features.join(", "))), (!more.is_empty()).then(|| format!("also has {}{}", more[..more.len().min(6)].join(", "), if more.len() > 6 { format!(" and {} more", more.len() - 6) } else { String::new() })), (newest.version != r.version).then(|| format!("{} needs a newer Rust", newest.version))].into_iter().flatten().collect::<Vec<_>>().join(", ")));
    }
    let n = apply(cwd, &file, &ws, &doc.to_string(), tool)?;
    for (w, n, m) in &lines { ui.done(w, n, m) }
    let ready = if how.later { "" } else if warm(cwd).is_ok() { ", compiling in the background" } else { "" };
    ui.done("Ready", &format!("{n} new crates{ready}"), &time(ui.elapsed()));
    Ok(())
}

/// The entry as it was, with what's asked for on top.
fn edit(old: Option<Item>, version: Option<String>, force: bool, features: &[String], how: &How) -> Item {
    let mut t = match old.map(|o| o.into_value()) {
        Some(Ok(Value::InlineTable(t))) => t,
        Some(Ok(Value::String(s))) => InlineTable::from_iter([("version", Value::from(s.into_value()))]),
        _ => match &version { Some(v) => InlineTable::from_iter([("version", Value::from(v.as_str()))]), None => InlineTable::from_iter([("workspace", Value::from(true))]) },
    };
    if force && let Some(v) = &version { t.insert("version", v.as_str().into()); }
    if how.no_default { t.insert("default-features", false.into()); }
    if !features.is_empty() {
        let mut a = t.get("features").and_then(|f| f.as_array()).cloned().unwrap_or_else(Array::new);
        for f in features { if !a.iter().any(|x| x.as_str() == Some(f)) { a.push(f.as_str()) } }
        t.insert("features", a.into());
    }
    if how.optional { t.insert("optional", true.into()); }
    if t.len() == 1 && let Some(v) = t.get("version").and_then(|v| v.as_str()) { return toml_edit::value(v) }
    toml_edit::value(t)
}

fn sort(t: &mut dyn TableLike) { t.sort_values() }

/// Compiles what's new while the code that uses it is still being written.
fn warm(cwd: &Path) -> Result<()> {
    let mut c = Command::new(std::env::current_exe()?);
    c.args(["build", "-q", "--workspace"]).current_dir(cwd).env("RUV_DAEMON", "1").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe { c.pre_exec(|| { libc::setsid(); libc::nice(5); Ok(()) }) };
    c.spawn()?;
    Ok(())
}

pub fn remove(cwd: &Path, names: &[String], how: &How, tool: &Toolchain, ui: &Ui) -> Result<()> {
    if names.is_empty() { bail!("remove what?") }
    let (file, ws) = target(cwd, how.package.as_deref())?;
    let mut doc: DocumentMut = fs::read_to_string(&file)?.parse()?;
    for n in names {
        let mut found = false;
        for key in ["dependencies", "dev-dependencies", "build-dependencies"].into_iter().filter(|k| if how.dev { k.starts_with("dev") } else if how.build { k.starts_with("build") } else { true }) {
            let Some(t) = doc.get_mut(key).and_then(|t| t.as_table_like_mut()) else { continue };
            found |= t.remove(n).is_some();
            if t.is_empty() { doc.remove(key); }
        }
        if !found { bail!("{n} isn't a dependency here") }
        // Features that only switched it on would point to nothing.
        if let Some(f) = doc.get_mut("features").and_then(|f| f.as_table_like_mut()) {
            for (_, v) in f.iter_mut() { if let Some(a) = v.as_array_mut() { a.retain(|x| x.as_str().is_none_or(|x| x != format!("dep:{n}") && !x.starts_with(&format!("{n}/")) && !x.starts_with(&format!("{n}?/")))) } }
        }
    }
    apply(cwd, &file, &ws, &doc.to_string(), tool)?;
    ui.done("Removed", &names.join(", "), &time(ui.elapsed()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn entries() {
        let h = How { dev: false, build: false, optional: false, no_default: false, features: vec![], package: None, later: true };
        let e = |old: Option<&str>, f: &[&str], h: &How| edit(old.map(|o| format!("a = {o}").parse::<DocumentMut>().unwrap()["a"].clone()), Some("2.0.1".into()), false, &f.iter().map(|s| s.to_string()).collect::<Vec<_>>(), h).to_string().trim().to_owned();
        assert_eq!(e(None, &[], &h), "\"2.0.1\"");
        assert_eq!(e(None, &["x"], &h), "{ version = \"2.0.1\", features = [\"x\"] }");
        assert_eq!(e(Some("\"1.5\""), &["x"], &h), "{ version = \"1.5\", features = [\"x\"] }");
        assert_eq!(e(None, &[], &How { no_default: true, ..h }), "{ version = \"2.0.1\", default-features = false }");
    }
    #[test]
    fn guesses() { assert_eq!((apart("tokoi", "tokio"), close("serd", ["serde", "syn"].into_iter())), (2, vec!["serde".to_owned()])) }
}
