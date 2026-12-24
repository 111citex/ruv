//! `Cargo.toml`, with what it inherits from its workspace filled in.
use anyhow::{Context, Result, bail};
use std::{collections::BTreeMap, fs, path::{Path, PathBuf}};
use toml::{Table, Value};

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Kind { Normal, Build, Dev }

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Dep {
    /// The name in this manifest, and the real one.
    pub name: String,
    pub package: String,
    pub renamed: bool,
    pub kind: Kind,
    pub target: Option<String>,
    pub req: Option<String>,
    pub path: Option<PathBuf>,
    pub git: Option<String>,
    pub optional: bool,
    pub default: bool,
    pub features: Vec<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Target { #[serde(deserialize_with = "kind")] pub kind: Word, pub name: String, pub src: PathBuf, pub crate_types: Vec<String>, pub edition: String, pub required: Vec<String>, /** Has tests in it, uses the usual test runner, and has examples in its documentation to test. */ pub test: bool, pub harness: bool, pub doctest: bool }

/// Named, because serde would try to borrow a plain `&str` from the input.
type Word = &'static str;

fn kind<'a, D: serde::Deserializer<'a>>(d: D) -> Result<&'static str, D::Error> {
    let s: String = serde::Deserialize::deserialize(d)?;
    ["lib", "proc-macro", "bin", "example", "test", "bench", "custom-build"].into_iter().find(|k| *k == s).ok_or_else(|| serde::de::Error::custom("unknown kind"))
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    pub dir: PathBuf,
    pub name: String,
    pub version: String,
    pub edition: String,
    /// The `[package]` fields that are text, lists joined with `:`.
    pub package: BTreeMap<String, String>,
    pub deps: Vec<Dep>,
    pub features: BTreeMap<String, Vec<String>>,
    pub targets: Vec<Target>,
    /// As arguments for rustc.
    pub lints: Vec<String>,
}

pub fn read(p: &Path) -> Result<Table> { fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?.parse().with_context(|| format!("reading {}", p.display())) }

pub fn list(v: Option<&Value>) -> Vec<String> { v.and_then(Value::as_array).into_iter().flatten().filter_map(|x| x.as_str().map(str::to_owned)).collect() }

fn sub<'a>(t: &'a Table, keys: &[&str]) -> Option<&'a Table> { keys.iter().try_fold(t, |t, k| t.get(*k)?.as_table()) }

fn either<'a>(t: &'a Table, name: &str) -> Option<&'a Value> { t.get(name).or_else(|| t.get(&name.replace('-', "_"))) }

/// The folder and manifest of the workspace that `dir` belongs to, itself if none.
pub fn workspace(dir: &Path) -> Result<(PathBuf, Table)> {
    let own = read(&dir.join("Cargo.toml"))?;
    if own.contains_key("workspace") { return Ok((dir.into(), own)) }
    if let Some(p) = sub(&own, &["package"]).and_then(|p| p.get("workspace")?.as_str()) {
        let d = dir.join(p).canonicalize()?;
        return Ok((d.clone(), read(&d.join("Cargo.toml"))?))
    }
    for d in dir.ancestors().skip(1).filter(|d| d.join("Cargo.toml").is_file()) {
        let t = read(&d.join("Cargo.toml"))?;
        let Some(ws) = sub(&t, &["workspace"]) else { continue };
        if list(ws.get("exclude")).iter().any(|x| dir.starts_with(d.join(x))) { break }
        return Ok((d.into(), t))
    }
    Ok((dir.into(), own))
}

/// `shared` is the workspace, for crates that aren't from a registry.
pub fn load(dir: &Path, shared: Option<&(PathBuf, Table)>) -> Result<Manifest> {
    let t = read(&dir.join("Cargo.toml"))?;
    let empty = Table::new();
    let ws = shared.and_then(|s| sub(&s.1, &["workspace"])).unwrap_or(&empty);
    let inherits = |v: &Value| v.get("workspace").and_then(Value::as_bool) == Some(true);
    let mut package = t.get("package").or(t.get("project")).and_then(Value::as_table).with_context(|| format!("{} has no [package]", dir.display()))?.clone();
    for (k, v) in package.iter_mut() {
        if k != "metadata" && inherits(v) { *v = sub(ws, &["package"]).and_then(|p| p.get(k)).with_context(|| format!("{}: the workspace has no `{k}`", dir.display()))?.clone() }
    }
    let name = package.get("name").and_then(Value::as_str).context("a package has no name")?.to_owned();
    let get = |k: &str, or: &str| package.get(k).and_then(Value::as_str).unwrap_or(or).to_owned();
    let (version, edition) = (get("version", "0.0.0"), get("edition", "2015"));

    let mut deps = vec![];
    let mut scopes = vec![(None, &t)];
    for (k, v) in sub(&t, &["target"]).into_iter().flatten() { if let Some(v) = v.as_table() { scopes.push((Some(k.clone()), v)) } }
    for (target, scope) in scopes {
        for (key, kind) in [("dependencies", Kind::Normal), ("build-dependencies", Kind::Build), ("dev-dependencies", Kind::Dev)] {
            for (dep, own) in either(scope, key).and_then(Value::as_table).into_iter().flatten() {
                let (spec, base) = if inherits(own) {
                    (sub(ws, &["dependencies"]).and_then(|d| d.get(dep)).with_context(|| format!("{name}: the workspace has no dependency `{dep}`"))?, shared.unwrap().0.as_path())
                } else { (own, dir) };
                let s = |k: &str| spec.get(k).and_then(Value::as_str).map(str::to_owned);
                let flag = |v: &Value| v.get("default-features").or_else(|| v.get("default_features")).and_then(Value::as_bool);
                let mut features = list(spec.get("features"));
                if inherits(own) { features.extend(list(own.get("features"))) }
                deps.push(Dep {
                    name: dep.clone(), package: s("package").unwrap_or(dep.clone()), renamed: spec.get("package").is_some(), kind, target: target.clone(),
                    req: spec.as_str().map(str::to_owned).or(s("version")),
                    path: s("path").map(|p| base.join(p)), git: s("git"),
                    optional: own.get("optional").and_then(Value::as_bool).unwrap_or(false),
                    // A member can turn the defaults back on, but not off.
                    default: if inherits(own) { flag(spec).unwrap_or(true) || flag(own) == Some(true) } else { flag(spec).unwrap_or(true) },
                    features,
                });
            }
        }
    }

    let mut features: BTreeMap<String, Vec<String>> = sub(&t, &["features"]).into_iter().flatten().map(|(k, v)| (k.clone(), list(Some(v)))).collect();
    let explicit: Vec<String> = features.values().flatten().filter_map(|f| f.strip_prefix("dep:").map(str::to_owned)).collect();
    for d in deps.iter().filter(|d| d.optional && !explicit.contains(&d.name)) { features.entry(d.name.clone()).or_insert_with(|| vec![format!("dep:{}", d.name)]); }

    let targets = targets(dir, &t, &package, &name, &edition)?;
    let lints = match t.get("lints") {
        Some(l) if inherits(l) => sub(ws, &["lints"]).cloned().unwrap_or_default(),
        l => l.and_then(Value::as_table).cloned().unwrap_or_default(),
    };
    let lints = lint_args(&lints);
    let package = package.iter().filter_map(|(k, v)| Some((k.clone(), match v { Value::String(s) => s.clone(), Value::Array(_) => list(Some(v)).join(":"), _ => return None }))).collect();
    Ok(Manifest { dir: dir.into(), name, version, edition, package, deps, features, targets, lints })
}

fn targets(dir: &Path, t: &Table, package: &Table, name: &str, edition: &str) -> Result<Vec<Target>> {
    let mut out = vec![];
    let make = |kind, v: Option<&Value>, name: String, src: PathBuf, types: Vec<String>| Target {
        kind, name, src, crate_types: types, required: list(v.and_then(|v| v.get("required-features"))),
        test: v.and_then(|v| v.get("test")?.as_bool()).unwrap_or(!matches!(kind, "example" | "bench" | "custom-build")), harness: v.and_then(|v| v.get("harness")?.as_bool()).unwrap_or(true),
        doctest: v.and_then(|v| v.get("doctest")?.as_bool()).unwrap_or(true) && matches!(kind, "lib" | "proc-macro"),
        edition: v.and_then(|v| v.get("edition")?.as_str()).unwrap_or(edition).to_owned(),
    };
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let lib = t.get("lib");
    let src = lib.and_then(|l| text(l, "path")).unwrap_or("src/lib.rs".into());
    if lib.is_some() || (dir.join(&src).is_file() && package.get("autolib").and_then(Value::as_bool) != Some(false)) {
        let is_macro = lib.is_some_and(|l| either_bool(l, "proc-macro"));
        let mut types = lib.map(|l| list(l.get("crate-type").or(l.get("crate_type")))).unwrap_or_default();
        if is_macro { types = vec!["proc-macro".into()] } else if types.is_empty() { types = vec!["lib".into()] }
        let kind = if types == ["proc-macro"] { "proc-macro" } else { "lib" };
        out.push(make(kind, lib, lib.and_then(|l| text(l, "name")).unwrap_or(name.replace('-', "_")), dir.join(src), types));
    }
    for (kind, key, folder) in [("bin", "bin", "src/bin"), ("example", "example", "examples"), ("test", "test", "tests"), ("bench", "bench", "benches")] {
        let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
        if kind == "bin" && dir.join("src/main.rs").is_file() { found.insert(name.into(), dir.join("src/main.rs")); }
        for e in fs::read_dir(dir.join(folder)).into_iter().flatten().flatten() {
            let (p, f) = (e.path(), e.file_name().to_string_lossy().into_owned());
            if f.starts_with('.') { continue }
            if let Some(n) = f.strip_suffix(".rs") && p.is_file() { found.insert(n.into(), p); }
            else if p.join("main.rs").is_file() { found.insert(f, p.join("main.rs")); }
        }
        let auto = package.get(&if key == "bench" { "autobenches".to_owned() } else { format!("auto{key}s") }).and_then(Value::as_bool) != Some(false);
        let mut listed = vec![];
        for v in t.get(key).and_then(Value::as_array).into_iter().flatten() {
            let n = text(v, "name").context("a target has no name")?;
            let src = match text(v, "path") { Some(p) => dir.join(p), None => found.get(&n).with_context(|| format!("can't find the source of `{n}`"))?.clone() };
            let types = list(v.get("crate-type"));
            listed.push((n.clone(), src.clone()));
            out.push(make(kind, Some(v), n, src, if types.is_empty() { vec!["bin".into()] } else { types }));
        }
        if auto { for (n, p) in found { if !listed.iter().any(|l| l.0 == n || l.1 == p) { out.push(make(kind, None, n, p, vec!["bin".into()])) } } }
    }
    let build = match package.get("build") {
        Some(Value::Boolean(false)) => None,
        Some(Value::String(s)) => Some(dir.join(s)),
        Some(Value::Array(_)) => bail!("{name} has several build scripts, which ruv doesn't know"),
        _ => Some(dir.join("build.rs")).filter(|p| p.is_file()),
    };
    if let Some(p) = build { out.push(make("custom-build", None, format!("build-script-{}", p.file_stem().unwrap_or_default().to_string_lossy()), p, vec!["bin".into()])) }
    Ok(out)
}

fn either_bool(v: &Value, k: &str) -> bool { v.as_table().and_then(|t| either(t, k)).and_then(Value::as_bool).unwrap_or(false) }

fn lint_args(t: &Table) -> Vec<String> {
    let (mut v, mut checks) = (vec![], vec![]);
    for (tool, l) in t { for (n, x) in l.as_table().into_iter().flatten() {
        let Some(level) = x.as_str().or(x.get("level").and_then(|x| x.as_str())) else { continue };
        let name = if tool == "rust" { n.clone() } else { format!("{tool}::{n}") };
        v.push((x.get("priority").and_then(|x| x.as_integer()).unwrap_or(0), std::cmp::Reverse(name), level.to_owned()));
        for c in list(x.get("check-cfg")) { checks.extend(["--check-cfg".to_owned(), c]) }
    } }
    v.sort();
    v.into_iter().map(|(_, n, l)| format!("--{l}={}", n.0)).chain(checks).collect()
}
