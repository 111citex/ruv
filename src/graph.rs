//! From manifests and `Cargo.lock` to every compiler run, with its features and profile.
use crate::{cfg, config, manifest::{self, Dep, Kind, Manifest}, resolve, util::*};
use anyhow::{Context, Result, bail};
use std::{collections::{BTreeMap, BTreeSet, HashMap}, fs, path::{Path, PathBuf}, process::Command};
use toml::{Table, Value};

#[derive(Clone)]
pub struct Toolchain { pub version: String, pub host: String, pub sysroot: PathBuf, pub cfg: Vec<String> }

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Pkg { pub manifest: Manifest, pub source: Option<String>, pub checksum: Option<String>, pub member: bool, #[serde(skip)] links: Vec<(Dep, usize)>, #[serde(skip)] missing: Vec<(Dep, String)> }

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, serde::Serialize, serde::Deserialize)]
pub struct Profile { pub opt: String, pub debug: String, pub debug_assertions: bool, pub overflow_checks: bool, pub incremental: bool, pub panic: String, pub codegen_units: Option<i64>, pub lto: String, pub strip: String, pub split_debuginfo: Option<String> }

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, serde::Serialize, serde::Deserialize)]
pub enum Mode { Build, Check, RunScript, /** With its tests in it. */ Test, CheckTest }

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, serde::Serialize, serde::Deserialize)]
pub struct Key { pub pkg: usize, pub target: usize, pub mode: Mode, pub host: bool, pub features: Vec<String>, pub profile: Profile }

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Unit { pub key: Key, /** Name to import it by, and which unit. */ pub deps: Vec<(String, usize)> }

pub struct Graph { pub pkgs: Vec<Pkg>, pub units: Vec<Unit>, pub roots: Vec<usize>, pub ws_root: PathBuf, pub tool: Toolchain, pub config: Table }

#[derive(Default, Clone, Debug)]
pub struct Options { /** Build the tests. */ pub test: bool, /** Check tests, examples and benches too. */ pub all_targets: bool, /** Only these: `lib`, `doc`, or a test by its name. */ pub only: Option<String>, pub check: bool, pub release: bool, pub packages: Vec<String>, pub workspace: bool, pub features: Vec<String>, pub all_features: bool, pub no_default: bool, pub bin: Option<String>, pub example: Option<String>, /** Instead of the profiles in `Cargo.toml` and the config files, to see what would come of it. */ pub profile: Option<(Table, Table)> }

/// Asking rustc takes several starts of it, so the answers are kept until what picks or is the compiler changes.
pub fn toolchain(flags: &[String]) -> Result<Toolchain> {
    let cwd = std::env::current_dir()?;
    let home = |v: &str, d: &str| std::env::var_os(v).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(d));
    let mut key = format!("1 {flags:?} {:?} {:?}", std::env::var_os("RUSTUP_TOOLCHAIN"), std::env::var_os("PATH"));
    for d in cwd.ancestors() { for f in ["rust-toolchain", "rust-toolchain.toml"] { if let Ok(s) = fs::read_to_string(d.join(f)) { key += &format!("{d:?} {s}") } } }
    // Overrides for folders are in here too, and apply by where we are.
    if let Ok(s) = fs::read_to_string(home("RUSTUP_HOME", ".rustup").join("settings.toml")) { key += &s; if s.contains("[overrides]") { key += &format!("{cwd:?}") } }
    let file = root().join("toolchains").join(hash(&key));
    let stamp = |sysroot: &Path| fs::metadata(sysroot.join("bin/rustc")).ok().map(|m| format!("{:?} {}", m.modified().ok(), m.len()));
    if let Some(v) = read_json(&file) {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
        let sysroot = PathBuf::from(s("sysroot"));
        if stamp(&sysroot).is_some_and(|x| v["stamp"] == x.as_str()) {
            return Ok(Toolchain { version: s("version"), host: s("host"), cfg: s("cfg").lines().map(str::to_owned).collect(), sysroot })
        }
    }
    let run = |args: &[&str]| -> Result<String> {
        let o = Command::new("rustc").args(args).args(flags).output().context("running rustc")?;
        if !o.status.success() { bail!("rustc: {}", String::from_utf8_lossy(&o.stderr)) }
        Ok(String::from_utf8(o.stdout)?)
    };
    let version = run(&["-vV"])?;
    let host = version.lines().find_map(|l| l.strip_prefix("host: ")).context("rustc didn't say its host")?.to_owned();
    let cfg = run(&["--print=cfg"])?;
    let sysroot = PathBuf::from(run(&["--print=sysroot"])?.trim());
    if let Some(x) = stamp(&sysroot) { write_atomic(&file, serde_json::json!({"stamp": x, "version": version, "host": host, "cfg": cfg, "sysroot": sysroot}).to_string().as_bytes())? }
    Ok(Toolchain { host, sysroot, cfg: cfg.lines().map(str::to_owned).collect(), version })
}

#[derive(Clone, PartialEq, Debug)]
pub struct Locked { pub name: String, pub version: String, pub source: Option<String>, pub checksum: Option<String>, pub deps: Vec<String> }

pub fn read_lock(root: &Path) -> Result<Vec<Locked>> {
    let p = root.join("Cargo.lock");
    if !p.is_file() { bail!("there's no Cargo.lock. It is out of date") }
    let t = manifest::read(&p)?;
    Ok(t.get("package").and_then(Value::as_array).into_iter().flatten().map(|p| {
        let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_owned);
        Locked { name: s("name").unwrap_or_default(), version: s("version").unwrap_or_default(), source: s("source"), checksum: s("checksum"), deps: manifest::list(p.get("dependencies")) }
    }).collect())
}

fn members(root: &Path, t: &Table) -> Result<Vec<PathBuf>> {
    let mut out = vec![];
    if t.contains_key("package") { out.push(root.to_path_buf()) }
    let Some(ws) = t.get("workspace") else { return Ok(out) };
    let exclude: Vec<_> = manifest::list(ws.get("exclude")).iter().map(|e| root.join(e)).collect();
    for m in manifest::list(ws.get("members")) {
        let mut found = vec![root.to_path_buf()];
        for part in m.split('/').filter(|p| !p.is_empty() && *p != ".") {
            if part == "**" { bail!("`**` in workspace members isn't supported yet") }
            found = found.into_iter().flat_map(|d| match part.split_once('*') {
                None => vec![d.join(part)],
                Some((a, b)) => fs::read_dir(&d).into_iter().flatten().flatten().filter(|e| { let n = e.file_name().to_string_lossy().into_owned(); n.len() >= a.len() + b.len() && n.starts_with(a) && n.ends_with(b) && e.path().join("Cargo.toml").is_file() }).map(|e| e.path()).collect(),
            }).collect();
        }
        for d in found { let d = d.canonicalize().with_context(|| format!("workspace member {m}"))?; if !out.contains(&d) && !exclude.contains(&d) { out.push(d) } }
    }
    Ok(out)
}

/// Where a crate from a registry or git is on disk.
fn source_dir(l: &Locked) -> Result<PathBuf> {
    let source = l.source.as_deref().unwrap_or_default();
    let home = config::cargo_home();
    let dirs = |p: PathBuf| fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    if let Some(git) = source.strip_prefix("git+") {
        let (url, rev) = git.rsplit_once('#').context("a git dependency has no commit")?;
        let url = url.split('?').next().unwrap_or(url);
        let repo = url.trim_end_matches('/').rsplit('/').next().unwrap_or_default().trim_end_matches(".git");
        for d in dirs(home.join("git/checkouts")).into_iter().filter(|d| d.file_name().unwrap_or_default().to_string_lossy().rsplit_once('-').is_some_and(|x| x.0 == repo)) {
            for c in dirs(d).into_iter().filter(|c| rev.starts_with(&*c.file_name().unwrap_or_default().to_string_lossy())) { if let Some(p) = find_package(&c, &l.name, 5) { return Ok(p) } }
        }
    } else if source == "registry+https://github.com/rust-lang/crates.io-index" || source == "sparse+https://index.crates.io/" {
        for d in dirs(home.join("registry/src")).into_iter().filter(|d| d.file_name().unwrap_or_default().to_string_lossy().starts_with("index.crates.io-")) {
            let p = d.join(format!("{}-{}", l.name, l.version));
            if p.join("Cargo.toml").is_file() { return Ok(p) }
        }
    } else { bail!("{} is from {source}, which ruv doesn't support yet", l.name) }
    bail!("{} {} isn't downloaded", l.name, l.version)
}

fn find_package(d: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    if manifest::read(&d.join("Cargo.toml")).ok().and_then(|t| Some(t.get("package")?.get("name")?.as_str()? == name)) == Some(true) { return Some(d.into()) }
    if depth == 0 { return None }
    fs::read_dir(d).ok()?.flatten().filter(|e| e.path().is_dir() && e.file_name() != ".git").find_map(|e| find_package(&e.path(), name, depth - 1))
}

type Active = BTreeMap<(usize, bool), BTreeSet<String>>;

struct Features<'a> { pkgs: &'a [Pkg], split: bool, /** Those whose dependencies for development count. */ dev: Vec<usize>, on: Active, deps: BTreeSet<(usize, bool, String)>, waiting: BTreeMap<(usize, bool, String), BTreeSet<String>>, tool: &'a Toolchain }

impl Features<'_> {
    fn is_macro(&self, p: usize) -> bool { self.pkgs[p].manifest.targets.iter().any(|t| t.kind == "proc-macro") }

    fn edges(&self, p: usize, host: bool, name: Option<&str>) -> Result<Vec<(Dep, usize, bool)>> {
        for (d, what) in &self.pkgs[p].missing {
            let wanted = name.map_or(!d.optional, |n| n == d.name) && (d.kind != Kind::Dev || self.dev.contains(&p));
            if wanted && d.target.as_ref().map_or(Ok(true), |t| cfg::matches(t, &self.tool.host, &self.tool.cfg))? { bail!("{what} isn't downloaded") }
        }
        let mut out = vec![];
        for (d, to) in &self.pkgs[p].links {
            if (d.kind == Kind::Dev && !self.dev.contains(&p)) || name.is_some_and(|n| n != d.name) { continue }
            if let Some(t) = &d.target && !cfg::matches(t, &self.tool.host, &self.tool.cfg)? { continue }
            out.push((d.clone(), *to, self.split && (host || d.kind == Kind::Build || self.is_macro(*to))));
        }
        Ok(out)
    }
    fn package(&mut self, p: usize, host: bool) -> Result<()> {
        if self.on.contains_key(&(p, host)) { return Ok(()) }
        self.on.insert((p, host), BTreeSet::new());
        for (d, to, h) in self.edges(p, host, None)? { if !d.optional { self.follow(&d, to, h)? } }
        Ok(())
    }
    fn follow(&mut self, d: &Dep, to: usize, host: bool) -> Result<()> {
        self.package(to, host)?;
        if d.default { self.feature(to, host, "default")? }
        for f in &d.features { self.value(to, host, f)? }
        Ok(())
    }
    fn feature(&mut self, p: usize, host: bool, f: &str) -> Result<()> {
        let Some(list) = self.pkgs[p].manifest.features.get(f).cloned() else {
            if f == "default" { return Ok(()) }
            bail!("{} has no feature `{f}`", self.pkgs[p].manifest.name)
        };
        if !self.on.entry((p, host)).or_default().insert(f.to_owned()) { return Ok(()) }
        for v in list { self.value(p, host, &v)? }
        Ok(())
    }
    fn value(&mut self, p: usize, host: bool, v: &str) -> Result<()> {
        if let Some(d) = v.strip_prefix("dep:") { return self.dep(p, host, d) }
        let Some((d, f)) = v.split_once('/') else { return self.feature(p, host, v) };
        let (d, weak) = d.strip_suffix('?').map_or((d, false), |d| (d, true));
        let on = |s: &Self| s.deps.contains(&(p, host, d.to_owned()));
        // The same dependency can be optional on one platform and required on another, so only this one's counts.
        if !weak && self.edges(p, host, Some(d))?.iter().any(|e| e.0.optional) {
            self.dep(p, host, d)?;
            if self.pkgs[p].manifest.features.contains_key(d) { self.feature(p, host, d)? }
        } else if weak && !on(self) && self.edges(p, host, Some(d))?.iter().any(|e| e.0.optional) {
            self.waiting.entry((p, host, d.to_owned())).or_default().insert(f.to_owned());
        }
        for (e, to, h) in self.edges(p, host, Some(d))? {
            if e.optional && !self.deps.contains(&(p, host, d.to_owned())) { continue }
            self.package(to, h)?;
            self.value(to, h, f)?;
        }
        Ok(())
    }
    fn dep(&mut self, p: usize, host: bool, name: &str) -> Result<()> {
        if !self.deps.insert((p, host, name.to_owned())) { return Ok(()) }
        let extra = self.waiting.remove(&(p, host, name.to_owned())).unwrap_or_default();
        for (d, to, h) in self.edges(p, host, Some(name))? {
            self.follow(&d, to, h)?;
            for f in &extra { self.value(to, h, f)? }
        }
        Ok(())
    }
}

fn profile(tables: &[&Table], release: bool, pkg: &Pkg, host: bool) -> Profile {
    let mut p = Profile { opt: if release { "3" } else { "0" }.into(), debug: if release { "0" } else { "2" }.into(), debug_assertions: !release, overflow_checks: !release,
        incremental: !release, panic: "unwind".into(), codegen_units: None, lto: "false".into(), strip: "none".into(), split_debuginfo: None };
    let text = |v: &Value| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string());
    let mut apply = |t: &Table, base: bool| {
        for (k, v) in t {
            match k.as_str() {
                "opt-level" => p.opt = text(v),
                "debug" => p.debug = match text(v).as_str() { "true" | "full" => "2".into(), "false" | "none" => "0".into(), "limited" => "1".into(), s => s.into() },
                "debug-assertions" => p.debug_assertions = v.as_bool().unwrap_or(p.debug_assertions),
                "overflow-checks" => p.overflow_checks = v.as_bool().unwrap_or(p.overflow_checks),
                "incremental" => p.incremental = v.as_bool().unwrap_or(p.incremental),
                "codegen-units" => p.codegen_units = v.as_integer(),
                "split-debuginfo" => p.split_debuginfo = v.as_str().map(str::to_owned),
                "strip" => p.strip = match text(v).as_str() { "true" => "symbols".into(), "false" => "none".into(), s => s.into() },
                "panic" if base => p.panic = text(v),
                "lto" if base => p.lto = text(v),
                _ => {}
            }
        }
    };
    let none = Table::new();
    for t in tables { apply(t, true) }
    if host {
        apply(&Table::from_iter([("opt-level".into(), Value::Integer(0)), ("debug".into(), Value::Integer(0))]), false);
        for t in tables { apply(t.get("build-override").and_then(Value::as_table).unwrap_or(&none), false) }
    }
    for t in tables {
        let Some(o) = t.get("package").and_then(Value::as_table) else { continue };
        if !pkg.member { apply(o.get("*").and_then(Value::as_table).unwrap_or(&none), false) }
        for (spec, v) in o { let (n, ver) = spec.split_once(['@', ':']).map_or((spec.as_str(), None), |x| (x.0, Some(x.1))); if n == pkg.manifest.name && ver.is_none_or(|v| v == pkg.manifest.version) { apply(v.as_table().unwrap_or(&none), false) } }
    }
    if host { p.panic = "unwind".into(); p.lto = "false".into() }
    if pkg.source.is_some() { p.incremental = false }
    p
}

fn named_test(o: &Options, n: &str) -> bool { o.only.as_deref().and_then(|x| x.strip_prefix("test=")) == Some(n) }

struct Builder<'a> { pkgs: &'a [Pkg], features: Features<'a>, tables: Vec<&'a Table>, opt: &'a Options, units: Vec<Unit>, seen: HashMap<(usize, usize, Mode, bool), usize>, same: HashMap<(Key, Vec<(String, usize)>), usize>, debug: HashMap<(usize, usize, Mode, Vec<String>), String> }

impl Builder<'_> {
    fn target(&self, p: usize, f: impl Fn(&str) -> bool) -> Option<usize> { self.pkgs[p].manifest.targets.iter().position(|t| f(t.kind)) }

    /// `host` is for build scripts and macros: always really compiled, and with their own profile.
    fn unit(&mut self, p: usize, target: usize, mode: Mode, host: bool) -> Result<usize> {
        if let Some(i) = self.seen.get(&(p, target, mode, host)) { return Ok(*i) }
        let split = host && self.features.split;
        let features: Vec<String> = self.features.on.get(&(p, split)).with_context(|| format!("{} was never activated", self.pkgs[p].manifest.name))?.iter().cloned().collect();
        let script = self.pkgs[p].manifest.targets[target].kind == "custom-build";
        let mut key = Key { pkg: p, target, mode, host, features, profile: profile(&self.tables, self.opt.release, &self.pkgs[p], host || (script && mode == Mode::Build)) };
        // The test runner has to catch a failing test.
        if matches!(mode, Mode::Test | Mode::CheckTest) || self.opt.test { key.profile.panic = "unwind".into() }
        // Build tools go without debug info, unless the app needs the same crate anyway: then one does for both.
        if host && let Some(d) = self.debug.get(&(p, target, mode, key.features.clone())) { key.profile.debug = d.clone() }
        let mut deps = vec![];
        let kind = self.pkgs[p].manifest.targets[target].kind;
        let edges = self.features.edges(p, split, None)?;
        let lib_mode = |host: bool| if host || !matches!(mode, Mode::Check | Mode::CheckTest) { Mode::Build } else { Mode::Check };
        // Only what isn't shipped may use them.
        let dev = matches!(mode, Mode::Test | Mode::CheckTest) || matches!(kind, "example" | "test" | "bench");
        for (d, to, _) in edges {
            if d.optional && !self.features.deps.contains(&(p, split, d.name.clone())) { continue }
            if (d.kind == Kind::Build) != script || (d.kind == Kind::Dev && !dev) { continue }
            let Some(lib) = self.target(to, |k| k == "lib" || k == "proc-macro") else { continue };
            let h = host || script || self.features.is_macro(to);
            if mode == Mode::RunScript { continue }
            let u = self.unit(to, lib, lib_mode(h), h)?;
            deps.push((if d.renamed { d.name.replace('-', "_") } else { self.pkgs[to].manifest.targets[lib].name.replace('-', "_") }, u));
        }
        if mode == Mode::RunScript {
            deps.push(("build_script".into(), self.unit(p, target, Mode::Build, host)?));
            for (d, to, _) in self.features.edges(p, split, None)? {
                if d.kind != Kind::Normal || (d.optional && !self.features.deps.contains(&(p, split, d.name.clone()))) || !self.pkgs[to].manifest.package.contains_key("links") { continue }
                if let Some(s) = self.target(to, |k| k == "custom-build") { let u = self.unit(to, s, Mode::RunScript, host || self.features.is_macro(to))?; deps.push(("links".into(), u)) }
            }
        } else if !script {
            if let Some(s) = self.target(p, |k| k == "custom-build") { let u = self.unit(p, s, Mode::RunScript, host)?; deps.push(("build_script_run".into(), u)) }
            if matches!(kind, "bin" | "example" | "test" | "bench") && let Some(l) = self.target(p, |k| k == "lib" || (k == "proc-macro" && kind != "bin")) { let u = self.unit(p, l, if self.features.is_macro(p) { Mode::Build } else { lib_mode(host) }, host || self.features.is_macro(p))?; deps.push((self.pkgs[p].manifest.targets[l].name.replace('-', "_"), u)) }
        }
        deps.sort();
        deps.dedup();
        // The same work for both sides is done once. The same features aren't enough: a dependency's may differ.
        let same = (Key { host: false, ..key.clone() }, deps.clone());
        let i = match self.same.get(&same) { Some(i) => *i, None => { self.units.push(Unit { key, deps }); self.same.insert(same, self.units.len() - 1); self.units.len() - 1 } };
        self.seen.insert((p, target, mode, host), i);
        Ok(i)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Saved { stamps: Vec<(PathBuf, String)>, pkgs: Vec<Pkg>, units: Vec<Unit>, roots: Vec<usize>, ws_root: PathBuf }

/// What a plan depends on, without reading it: a file's time and size, the names in a folder, or that it's not there.
fn stamp(p: &Path) -> String {
    let Ok(m) = fs::metadata(p) else { return String::new() };
    // Of sources only whether they exist matters here. Their content is looked at when compiling.
    if p.extension().is_some_and(|x| x == "rs") { return "there".into() }
    if !m.is_dir() { return format!("{:?} {}", m.modified().ok(), m.len()) }
    let mut v: Vec<_> = fs::read_dir(p).into_iter().flatten().flatten().map(|e| {
        let has = |f| if e.path().join(f).is_file() { f } else { "" };
        format!("{}:{}{}", e.file_name().to_string_lossy(), has("main.rs"), has("Cargo.toml"))
    }).collect();
    v.sort();
    v.join("/")
}

/// Not kept, see `Options::profile`.
pub fn trial(cwd: &Path, opt: &Options, flags: &[String]) -> Result<Graph> { Ok(solve(cwd, opt, toolchain(flags)?)?.graph) }

/// Planning means reading hundreds of manifests, so a plan is kept until something it came from changes.
pub fn load(cwd: &Path, opt: &Options, flags: &[String]) -> Result<Graph> {
    let tool = toolchain(flags)?;
    let me = std::env::current_exe().map(|p| stamp(&p)).unwrap_or_default();
    let file = root().join("plans").join(hash(&format!("{me} {cwd:?} {opt:?} {flags:?} {} {:?} {:?}", tool.version, tool.cfg, config::cargo_home())));
    if let Some(s) = fs::read(&file).ok().and_then(|b| postcard::from_bytes::<Saved>(&b).ok())
        && s.stamps.iter().all(|(p, v)| stamp(p) == *v) && s.pkgs.iter().all(|p| p.manifest.dir.is_dir()) {
        return Ok(Graph { pkgs: s.pkgs, units: s.units, roots: s.roots, ws_root: s.ws_root, tool, config: config::load(cwd)? })
    }
    let before = std::time::SystemTime::now();
    let g = match solve(cwd, opt, tool.clone()) {
        Ok(g) => g,
        Err(e) => {
            let mut e = format!("{e:#}");
            if e.contains("out of date") { update(cwd, &tool, true)?; e = match solve(cwd, opt, tool.clone()) { Ok(_) => String::new(), Err(e) => format!("{e:#}") } }
            if e.contains("isn't downloaded") { fetch(cwd, &tool)? }
            solve(cwd, opt, tool)?
        }
    };
    let mut paths = vec![g.ws_root.join("Cargo.lock")];
    let homes = [config::cargo_home()];
    for d in cwd.ancestors().map(|d| d.join(".cargo")).chain(homes) { paths.extend([d.join("config"), d.join("config.toml")]) }
    for d in cwd.ancestors().chain(g.ws_root.ancestors()) { paths.push(d.join("Cargo.toml")) }
    for d in &g.local {
        paths.extend(["Cargo.toml", "build.rs", "src/lib.rs", "src/main.rs", "src/bin", "examples", "tests", "benches"].map(|f| d.join(f)));
        paths.extend(d.ancestors().skip(1).take_while(|a| a.starts_with(&g.ws_root)).map(|a| a.join("Cargo.toml")));
        if let Ok((w, _)) = manifest::workspace(d) { paths.push(w.join("Cargo.toml")) }
    }
    paths.extend(g.globs.iter().cloned());
    paths.sort(); paths.dedup();
    // Something saved while it was being read may be half in the plan. Then it's not kept.
    let fresh = |p: &PathBuf| p.extension().is_none_or(|x| x != "rs") && fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t >= before);
    let mut s = Saved { stamps: paths.iter().map(|p| (p.clone(), stamp(p))).collect(), pkgs: g.graph.pkgs, units: g.graph.units, roots: g.graph.roots, ws_root: g.ws_root };
    let mut place = vec![None; s.pkgs.len()];
    let mut used = vec![false; s.pkgs.len()];
    for u in &s.units { used[u.key.pkg] = true }
    let mut n = 0;
    for (i, u) in used.iter().enumerate() { if *u { place[i] = Some(n); n += 1 } }
    let mut it = used.iter();
    s.pkgs.retain(|_| *it.next().unwrap());
    for u in &mut s.units { u.key.pkg = place[u.key.pkg].unwrap() }
    for p in &mut s.pkgs {
        p.manifest.deps.clear();
        for f in p.manifest.features.values_mut() { f.clear() }
        p.manifest.package.retain(|k, _| matches!(k.as_str(), "authors" | "description" | "homepage" | "repository" | "license" | "license-file" | "rust-version" | "readme" | "links"));
    }
    if !paths.iter().any(fresh) { write_atomic(&file, &postcard::to_stdvec(&s)?)? }
    Ok(Graph { pkgs: s.pkgs, units: s.units, roots: s.roots, ws_root: s.ws_root, tool: g.graph.tool, config: g.graph.config })
}

struct Solved { graph: Graph, ws_root: PathBuf, local: Vec<PathBuf>, globs: Vec<PathBuf> }

struct Locals { ws: (PathBuf, Table), members: Vec<PathBuf>, local: BTreeMap<PathBuf, Manifest> }

/// The crates that are folders: the members, what they point to, and patches.
fn locals(here: &Path) -> Result<Locals> {
    let ws = manifest::workspace(here)?;
    let members = members(&ws.0, &ws.1)?;
    let mut local: BTreeMap<PathBuf, Manifest> = BTreeMap::new();
    let mut todo = members.clone();
    todo.extend(resolve::patches(&ws.0, &ws.1));
    while let Some(d) = todo.pop() {
        let d = d.canonicalize().with_context(|| d.display().to_string())?;
        if local.contains_key(&d) { continue }
        let m = if members.contains(&d) { manifest::load(&d, Some(&ws))? } else { manifest::load(&d, Some(&manifest::workspace(&d)?))? };
        todo.extend(m.deps.iter().filter(|x| x.kind != Kind::Dev || members.contains(&d)).filter_map(|x| x.path.clone()));
        local.insert(d, m);
    }
    Ok(Locals { ws, members, local })
}

pub fn member_names(here: &Path) -> Result<Vec<(String, PathBuf)>> { let l = locals(here)?; Ok(l.members.iter().map(|m| (l.local[m].name.clone(), m.clone())).collect()) }

fn here(cwd: &Path) -> Result<&Path> { cwd.ancestors().find(|d| d.join("Cargo.toml").is_file()).context("there's no Cargo.toml here or above") }

fn resolver(ws: &Table, edition: Option<&str>) -> String {
    ws.get("workspace").and_then(|w| w.get("resolver")).or(ws.get("package").and_then(|p| p.get("resolver"))).and_then(Value::as_str).map(str::to_owned)
        .unwrap_or(match edition { Some(e) if e >= "2024" => "3", Some("2021") => "2", _ => "1" }.into())
}

/// Picks versions and writes `Cargo.lock`. Those locked before stay if `keep`.
pub fn update(cwd: &Path, tool: &Toolchain, keep: bool) -> Result<Vec<Locked>> {
    let (new, old, file, text) = plan_update(cwd, tool, keep)?;
    if new != old { write_atomic(&file, resolve::write(&new, &text).as_bytes())? }
    Ok(new)
}

/// The new versions, the old ones, and the lock file with its text.
pub fn plan_update(cwd: &Path, tool: &Toolchain, keep: bool) -> Result<(Vec<Locked>, Vec<Locked>, PathBuf, String)> {
    let l = locals(here(cwd)?)?;
    let file = l.ws.0.join("Cargo.lock");
    let text = fs::read_to_string(&file).unwrap_or_default();
    let old = if text.is_empty() { vec![] } else { read_lock(&l.ws.0)? };
    let mut fixed = HashMap::new();
    for (i, x) in old.iter().enumerate().filter(|(_, x)| x.source.as_deref().is_some_and(|s| s.starts_with("git+"))) { if let Ok(d) = source_dir(x) { fixed.insert(i, manifest::load(&d, Some(&manifest::workspace(&d)?))?); } }
    let edition = l.local.get(&l.ws.0).map(|m| m.edition.clone());
    // Newer ones prefer crates that work with the project's Rust, or the one that's here.
    let rust = (resolver(&l.ws.1, edition.as_deref()) == "3").then(|| l.members.iter().filter_map(|m| crate::registry::rust_version(l.local[m].package.get("rust-version")?)).min()
        .or_else(|| semver::Version::parse(tool.version.split_whitespace().nth(1)?.split('-').next()?).ok())).flatten();
    let kept: Vec<Locked> = if keep { old.clone() } else { old.iter().enumerate().map(|(i, x)| if fixed.contains_key(&i) { x.clone() } else { Locked { name: String::new(), ..x.clone() } }).collect() };
    let new = resolve::resolve(&resolve::Input { members: &l.members, patches: resolve::patches(&l.ws.0, &l.ws.1), local: &l.local, old: &kept, fixed, rust, here: &|t| cfg::matches(t, &tool.host, &tool.cfg).unwrap_or(true) })?;
    Ok((new, old, file, text))
}

/// Downloads what this computer needs of what's locked. One manifest says which ones are next.
pub fn fetch(cwd: &Path, tool: &Toolchain) -> Result<()> {
    let l = locals(here(cwd)?)?;
    let lock = read_lock(&l.ws.0)?;
    let ui = crate::ui::Ui::new(&l.ws.0, false, false, std::time::Instant::now());
    let (count, size) = (&crate::registry::GOT.0, &crate::registry::GOT.1);
    let next = |x: &Locked, m: &Manifest, member: bool| -> Result<Vec<usize>> {
        let mut v = vec![];
        for d in &m.deps {
            if (d.kind == Kind::Dev && !member) || !d.target.as_ref().map_or(Ok(true), |t| cfg::matches(t, &tool.host, &tool.cfg))? { continue }
            v.extend(lock.iter().enumerate().filter(|(_, y)| y.name == d.package && x.deps.iter().any(|z| { let mut w = z.split(' '); w.next() == Some(&y.name) && w.next().is_none_or(|v| v == y.version) })).map(|x| x.0));
        }
        Ok(v)
    };
    let mut first = vec![];
    for (d, m) in &l.local { if let Some(x) = lock.iter().find(|x| x.source.is_none() && x.name == m.name && x.version == m.version) { first.extend(next(x, m, l.members.contains(d))?) } }
    first.sort(); first.dedup();
    use std::sync::atomic::Ordering::Relaxed;
    let stop = std::sync::atomic::AtomicBool::new(false);
    let r = std::thread::scope(|s| {
        let painter = s.spawn(|| while !stop.load(Relaxed) { std::thread::park_timeout(ui.frame()); ui.tick() });
        let r = crate::registry::spread(first, |i| {
            let x = &lock[*i];
            if x.source.is_none() { return Ok(vec![]) }
            if source_dir(x).is_err() && x.source.as_deref() == Some(crate::registry::SOURCE) {
                ui.begin(*i, "Downloading", &x.name, &x.version);
                let n = crate::registry::download(&x.name, &x.version, x.checksum.as_deref().context("Cargo.lock has no checksum for a crate")?);
                ui.end(*i, n.is_ok(), false);
                n?;
            }
            next(x, &manifest::load(&source_dir(x)?, None).or_else(|_| { let d = source_dir(x)?; manifest::load(&d, Some(&manifest::workspace(&d)?)) })?, false)
        });
        stop.store(true, Relaxed);
        painter.thread().unpark();
        r
    });
    ui.wipe();
    r?;
    if count.load(Relaxed) > 0 { ui.done("Downloaded", &format!("{} crates, {}", count.load(Relaxed), crate::clean::bytes(size.load(Relaxed))), &crate::ui::time(ui.elapsed())) }
    Ok(())
}

fn solve(cwd: &Path, opt: &Options, tool: Toolchain) -> Result<Solved> {
    let here = here(cwd)?;
    let Locals { ws, members: member_dirs, local } = locals(here)?;
    let config = config::load(cwd)?;
    let lock = read_lock(&ws.0)?;

    let mut pkgs = vec![];
    let mut slot = vec![None; lock.len()];
    for (i, l) in lock.iter().enumerate() {
        let manifest = match &l.source {
            None => local.values().find(|m| m.name == l.name && m.version == l.version).cloned().with_context(|| format!("Cargo.lock has {} {}, which isn't in the workspace. The lock file is out of date", l.name, l.version))?,
            // Crates only other platforms need may not be there. It's an error once something needs it.
            Some(_) => { let Ok(d) = source_dir(l) else { continue }; manifest::load(&d, if l.source.as_deref().unwrap_or_default().starts_with("git+") { Some(manifest::workspace(&d)?) } else { None }.as_ref())? }
        };
        slot[i] = Some(pkgs.len());
        pkgs.push(Pkg { member: member_dirs.contains(&manifest.dir), manifest, source: l.source.clone(), checksum: l.checksum.clone(), links: vec![], missing: vec![] });
    }
    for (i, l) in lock.iter().enumerate() {
        let Some(me) = slot[i] else { continue };
        let targets: Vec<usize> = l.deps.iter().filter_map(|d| {
            let mut w = d.split(' ');
            let (n, v, s) = (w.next()?, w.next(), w.next().map(|s| s.trim_matches(['(', ')'])));
            lock.iter().position(|x| x.name == n && v.is_none_or(|v| v == x.version) && s.is_none_or(|s| x.source.as_deref().is_some_and(|y| y.split('#').next() == s.split('#').next())))
        }).collect();
        let (mut links, mut missing) = (vec![], vec![]);
        for d in pkgs[me].manifest.deps.clone() {
            let req = d.req.as_deref().map(semver::VersionReq::parse).transpose().with_context(|| format!("{}: {}", l.name, d.name))?;
            let fits = |x: &&usize| { let t = &lock[**x]; t.name == d.package && req.as_ref().is_none_or(|r| semver::Version::parse(&t.version).is_ok_and(|v| r.matches(&v))) && (d.path.is_none() || t.source.is_none() || l.source.is_some()) };
            let active = d.kind != Kind::Dev && d.target.as_ref().map_or(Ok(true), |t| cfg::matches(t, &tool.host, &tool.cfg))?;
            match targets.iter().find(fits) {
                Some(t) => match slot[*t] { Some(s) => links.push((d, s)), None => missing.push((d, format!("{} {}", lock[*t].name, lock[*t].version))) },
                None if active && !d.optional => bail!("Cargo.lock has no {} for {}. The lock file is out of date", d.package, l.name),
                None => {}
            }
        }
        pkgs[me].links = links;
        pkgs[me].missing = missing;
    }

    let index = |d: &Path| pkgs.iter().position(|p| p.source.is_none() && p.manifest.dir == d);
    let named = |n: &str| pkgs.iter().position(|p| p.member && p.manifest.name == n).with_context(|| format!("no package `{n}` in this workspace"));
    let chosen: Vec<usize> = if !opt.packages.is_empty() { opt.packages.iter().map(|n| named(n)).collect::<Result<_>>()? }
        else if opt.workspace { member_dirs.iter().filter_map(|d| index(d)).collect() }
        else if let Some(i) = index(&here.canonicalize()?) { vec![i] }
        else {
            let d = manifest::list(ws.1.get("workspace").and_then(|w| w.get("default-members")));
            let dirs = if d.is_empty() { member_dirs.clone() } else { d.iter().map(|d| Ok(ws.0.join(d).canonicalize()?)).collect::<Result<_>>()? };
            dirs.iter().filter_map(|d| index(d)).collect()
        };

    let edition = ws.1.get("package").and_then(|_| index(&ws.0)).map(|i| pkgs[i].manifest.edition.clone());
    let resolver = resolver(&ws.1, edition.as_deref());
    let mut features = Features { pkgs: &pkgs, split: resolver != "1", dev: if opt.test || opt.all_targets { chosen.clone() } else { vec![] }, on: BTreeMap::new(), deps: BTreeSet::new(), waiting: BTreeMap::new(), tool: &tool };
    for &p in &chosen {
        features.package(p, false)?;
        if !opt.no_default { features.feature(p, false, "default")? }
        if opt.all_features { for f in pkgs[p].manifest.features.keys() { features.feature(p, false, f)? } }
        for f in &opt.features { if f.contains('/') || chosen.len() == 1 || pkgs[p].manifest.features.contains_key(f) { features.value(p, false, f)? } }
    }

    let names: &[&str] = match (opt.release, opt.test || opt.all_targets && !opt.check) { (true, _) => &["release"], (_, true) => &["dev", "test"], _ => &["dev"] };
    let from = match &opt.profile { Some((a, b)) => [Some(a), Some(b)], None => [&ws.1, &config].map(|t| t.get("profile").and_then(Value::as_table)) };
    let tables: Vec<&Table> = names.iter().flat_map(|n| from.into_iter().flatten().filter_map(move |t| t.get(*n)?.as_table())).collect();
    let mut b = Builder { pkgs: &pkgs, features, tables, opt, units: vec![], seen: HashMap::new(), same: HashMap::new(), debug: HashMap::new() };
    let mut wanted = vec![];
    for &p in &chosen {
        for (i, t) in pkgs[p].manifest.targets.iter().enumerate() {
            let one = opt.bin.is_some() || opt.example.is_some() || opt.only.is_some();
            let has = t.required.iter().all(|f| b.features.on[&(p, false)].contains(f));
            if opt.test || opt.all_targets {
                let (plain, tested) = if opt.test { (Mode::Build, Mode::Test) } else { (Mode::Check, Mode::CheckTest) };
                let named = |o: &Option<String>| o.as_deref() == Some(&t.name);
                let mut modes = vec![];
                match t.kind {
                    "lib" | "proc-macro" => { if t.test && (!one || opt.only.as_deref() == Some("lib")) { modes.push(tested) } if opt.all_targets || (t.doctest && t.crate_types.iter().any(|c| c == "lib" || c == "rlib") && (!one || opt.only.as_deref() == Some("doc"))) { modes.push(plain) } }
                    // Tests in their own files may start the programs.
                    "bin" => { if t.test && (!one || named(&opt.bin)) { modes.push(tested) } if opt.all_targets || (pkgs[p].manifest.targets.iter().any(|x| x.kind == "test" && (!one || named_test(opt, &x.name))) && !matches!(opt.only.as_deref(), Some("lib" | "doc"))) { modes.push(plain) } }
                    "example" => if !one || named(&opt.example) { modes.push(if t.test && opt.test { tested } else { plain }) },
                    "test" => if !one || named_test(opt, &t.name) { modes.push(tested) },
                    "bench" => if opt.all_targets { modes.push(tested) },
                    _ => {}
                }
                if has { wanted.extend(modes.into_iter().map(|m| (p, i, m))) } else if one && !modes.is_empty() { bail!("`{}` needs the features {}", t.name, t.required.join(", ")) }
                continue
            }
            let want = match t.kind { "bin" => opt.bin.as_ref().map_or(!one, |b| *b == t.name), "example" => opt.example.as_ref() == Some(&t.name), "lib" | "proc-macro" => !one, _ => false };
            if want && !has && one { bail!("`{}` needs the features {}", t.name, t.required.join(", ")) }
            if want && has { wanted.push((p, i, if opt.check { Mode::Check } else { Mode::Build })) }
        }
    }
    // Once to see what the app itself needs, then with that known.
    let side = |p: usize, i: usize| pkgs[p].manifest.targets[i].kind == "proc-macro" && opt.test;
    for &(p, i, mode) in &wanted { b.unit(p, i, mode, side(p, i))?; }
    b.debug = b.units.iter().filter(|u| !u.key.host).map(|u| ((u.key.pkg, u.key.target, u.key.mode, u.key.features.clone()), u.key.profile.debug.clone())).collect();
    (b.units, b.seen, b.same) = (vec![], HashMap::new(), HashMap::new());
    let roots = wanted.iter().map(|&(p, i, mode)| b.unit(p, i, mode, side(p, i))).collect::<Result<Vec<_>>>()?;
    let units = b.units;
    if roots.is_empty() { bail!("there's nothing to build") }
    let globs = manifest::list(ws.1.get("workspace").and_then(|w| w.get("members"))).iter().filter_map(|m| Some(ws.0.join(m.split_once('*')?.0.rsplit_once('/').map_or("", |x| x.0)))).collect();
    Ok(Solved { ws_root: ws.0.clone(), local: local.into_keys().collect(), globs, graph: Graph { units, roots, ws_root: ws.0, tool, config, pkgs } })
}
