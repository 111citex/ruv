//! Runs the graph: reuses what the store has, compiles the rest, most blocking first.
use crate::{config, graph::{Graph, Mode, Unit}, hot, store, ui::Ui, util::*};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{collections::{BTreeMap, BTreeSet, HashMap}, env, fs, io::{BufRead, BufReader, Write}, path::{Path, PathBuf}, process::{Command, Stdio}, sync::{Condvar, Mutex, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant, SystemTime}};

pub struct Settings { pub flags: Vec<String>, pub linker: Option<String>, pub json: bool, pub clippy: Option<Vec<String>>, pub release: bool, pub quiet: bool, pub start: Instant, pub prelink: bool, /** Keep what programs are made of, to replace parts while they run. */ pub hot: bool }

/// A finished unit, or one whose metadata is ready while its code is still being made.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct Out { id: String, /** A macro that looks at the folder of the crate using it. */ nosy: bool, /** Variables from outside that went into it. */ vars: Vec<(String, Option<String>)>, /** What dependents see of it, by content. */ face: String, /** All of it, for linking. */ whole: String, rmeta: Option<PathBuf>, lib: Option<PathBuf>, script: Script }

#[derive(Clone, Default, Debug, serde::Serialize, serde::Deserialize)]
pub struct Script { dir: Option<PathBuf>, cfgs: Vec<String>, checks: Vec<String>, envs: Vec<(String, String)>, libs: Vec<String>, search: Vec<String>, args: Vec<(String, String)>, meta: Vec<(String, String)>, warnings: Vec<String>, errors: Vec<String>, files: Vec<String>, watch: Vec<String> }

#[derive(Default)]
struct State { out: Vec<Option<Out>>, done: Vec<bool>, failed: Vec<bool>, started: Vec<bool>, running: usize, reused: usize, built: usize, /** Those that will be the same as long as what they depend on is. */ fixed: Vec<bool>, why: BTreeMap<String, String>, times: BTreeMap<String, f64>, error: Option<anyhow::Error> }

pub struct Exec<'a> { g: &'a Graph, set: &'a Settings, pub idents: Vec<String>, /** Where each is worked on, see `[share]`: an ident of its own for each folder. */ pub homes: Vec<String>, share: bool, closure: Vec<Vec<usize>>, rank: Vec<f64>, state: Mutex<State>, wake: Condvar, jobs: jobserver::Client, rustc: PathBuf, pub ui: Ui, memory: u64 }

pub struct Test { pub name: String, /** What it was made from, and the programs it may start. */ pub id: String, /** Or it's documentation. */ pub program: Option<PathBuf>, pub harness: bool, pub dir: PathBuf, pub env: Vec<(String, String)>, pub doc: Vec<String> }

fn crate_name(s: &str) -> String { s.replace('-', "_") }

impl<'a> Exec<'a> {
    fn kind(&self, i: usize) -> &str { let k = &self.g.units[i].key; self.g.pkgs[k.pkg].manifest.targets[k.target].kind }
    fn libs(u: &Unit) -> impl Iterator<Item = &(String, usize)> { u.deps.iter().filter(|d| !matches!(d.0.as_str(), "build_script" | "build_script_run" | "links")) }
    fn dep(u: &Unit, name: &str) -> Option<usize> { u.deps.iter().find(|d| d.0 == name).map(|d| d.1) }
    fn links(&self, i: usize) -> bool {
        let k = &self.g.units[i].key;
        k.mode == Mode::Test || k.mode == Mode::Build && self.g.pkgs[k.pkg].manifest.targets[k.target].crate_types.iter().any(|t| t != "lib" && t != "rlib")
    }

    pub fn new(g: &'a Graph, set: &'a Settings) -> Result<Self> {
        let n = g.units.len();
        let threads = std::thread::available_parallelism()?.get();
        let mut e = Exec { g, set, idents: vec![], homes: vec![], share: config::ours(&g.ws_root).get("share").and_then(|s| s.get("folders")).and_then(|x| x.as_bool()).unwrap_or(true), closure: vec![], rank: vec![0.0; n], wake: Condvar::new(), jobs: jobserver::Client::new(threads)?, rustc: g.tool.sysroot.join("bin/rustc"), memory: hot::limit(&g.ws_root), ui: Ui::new(&g.ws_root, set.quiet, set.json, set.start),
            state: Mutex::new(State { out: vec![None; n], done: vec![false; n], failed: vec![false; n], started: vec![false; n], fixed: vec![false; n], ..Default::default() }) };
        // Dependencies come first in `units`, so one pass is enough.
        for u in &g.units {
            let (k, p) = (&u.key, &g.pkgs[u.key.pkg]);
            let deps: Vec<_> = u.deps.iter().map(|d| (&d.0, &e.idents[d.1])).collect();
            let mine = e.share && p.source.is_none() && p.manifest.dir.starts_with(&g.ws_root);
            let place = p.source.clone().unwrap_or_else(|| if mine { "any folder".into() } else { p.manifest.dir.display().to_string() });
            e.idents.push(hash(&format!("1 {} {} {place} {:?} {} {:?} {:?} {:?} {:?} {:?} {}", p.manifest.name, p.manifest.version, p.manifest.targets[k.target].name, p.manifest.targets[k.target].kind, k.mode, k.features, k.profile, deps, set.flags, g.tool.version))[..16].to_owned());
            let ident = e.idents.last().unwrap();
            e.homes.push(if mine { hash(&format!("{ident} {:?}", g.ws_root))[..16].to_owned() } else { ident.clone() });
            let mut c = BTreeSet::new();
            for (_, d) in Self::libs(u) { c.insert(*d); if e.kind(*d) != "proc-macro" { c.extend(e.closure[*d].iter().copied()) } }
            e.closure.push(c.into_iter().collect());
        }
        let times = read_json(&root().join("times")).unwrap_or_default();
        for i in (0..n).rev() {
            e.rank[i] += times[&e.idents[i]].as_f64().unwrap_or(1.0);
            for (_, d) in &g.units[i].deps { e.rank[*d] = e.rank[*d].max(e.rank[i]) }
        }
        Ok(e)
    }

    fn ready(&self, i: usize, s: &State) -> bool {
        let u = &self.g.units[i];
        let whole = self.links(i);
        u.deps.iter().all(|d| s.done[d.1] || (!whole && u.key.mode != Mode::RunScript && s.out[d.1].is_some())) && (!whole || self.closure[i].iter().all(|d| s.done[*d]))
    }

    fn known_file(&self) -> PathBuf { root().join("known").join(hash(&format!("3 {:?} {} {}", self.idents, self.set.release, self.set.linker.as_deref().unwrap_or_default()))) }

    /// Crates from a registry can't change. If all that one depends on is as it was, so is what came of it, and there's
    /// no need to look at its inputs again.
    fn recall(&self) -> Vec<Option<Out>> {
        let old: Vec<Option<Out>> = fs::read(self.known_file()).ok().and_then(|b| postcard::from_bytes(&b).ok()).unwrap_or_default();
        if old.len() != self.g.units.len() { return vec![] }
        let mut s = self.state.lock().unwrap();
        for (i, o) in old.iter().enumerate() {
            let Some(o) = o else { continue };
            // Everything it's made from comes before it.
            if !self.g.units[i].deps.iter().map(|d| d.1).chain(self.closure[i].iter().copied()).all(|d| s.fixed[d]) || !store::same_vars(&o.vars) || !store::touch(&o.id) { continue }
            (s.started[i], s.done[i], s.fixed[i], s.out[i]) = (true, true, true, Some(o.clone()));
            s.reused += 1;
        }
        old
    }

    /// True if everything worked.
    pub fn run(&self) -> Result<bool> {
        let n = self.g.units.len();
        let stop = AtomicBool::new(false);
        let old = self.recall();
        mark(&format!("recalled {} of {}", self.state.lock().unwrap().reused, self.g.units.len()));
        std::thread::scope(|scope| {
            let painter = scope.spawn(|| while !stop.load(Ordering::Relaxed) { std::thread::park_timeout(self.ui.frame()); self.ui.tick() });
            let workers: Vec<_> = (0..std::thread::available_parallelism().map_or(4, |x| x.get())).map(|_| {
                scope.spawn(|| {
                    let mut s = self.state.lock().unwrap();
                    loop {
                        for i in 0..n { if !s.started[i] && (self.g.units[i].deps.iter().any(|d| s.failed[d.1]) || self.closure[i].iter().any(|d| s.failed[*d])) { s.started[i] = true; s.failed[i] = true } }
                        if s.error.is_some() || s.started.iter().all(|x| *x) { self.wake.notify_all(); return }
                        let next = (0..n).filter(|i| !s.started[*i] && self.ready(*i, &s)).max_by(|a, b| self.rank[*a].total_cmp(&self.rank[*b]));
                        let Some(i) = next else { s = self.wake.wait(s).unwrap(); continue };
                        s.started[i] = true;
                        drop(s);
                        // The others would wait for it forever.
                        let mut r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.unit(i))).unwrap_or_else(|_| Err(anyhow::anyhow!("ruv itself failed on {}", self.g.pkgs[self.g.units[i].key.pkg].manifest.name)));
                        // Those that read files or variables of the system have to be looked at each time.
                        let fixed = self.g.pkgs[self.g.units[i].key.pkg].source.is_some() && match &mut r { Ok(Some(o)) => store::steady(&o.id).map(|v| o.vars = v).is_some(), _ => false };
                        s = self.state.lock().unwrap();
                        s.fixed[i] = fixed && self.g.units[i].deps.iter().map(|d| d.1).chain(self.closure[i].iter().copied()).all(|d| s.fixed[d]);
                        match r {
                            Ok(Some(o)) => { s.out[i] = Some(o); s.done[i] = true }
                            Ok(None) => s.failed[i] = true,
                            Err(e) => { s.failed[i] = true; s.error.get_or_insert(e); }
                        }
                        self.wake.notify_all();
                    }
                })
            }).collect();
            for w in workers { let _ = w.join(); }
            stop.store(true, Ordering::Relaxed);
            painter.thread().unpark();
        });
        mark("all done");
        let mut s = self.state.lock().unwrap();
        if let Some(e) = s.error.take() { self.ui.finish(false, s.built, s.reused); return Err(e) }
        let ok = !s.failed.iter().any(|x| *x);
        if s.built > 0 {
            let mut t = read_json(&root().join("times")).unwrap_or(json!({}));
            for (k, v) in &s.times { t[k] = json!(v) }
            write_atomic(&root().join("times"), t.to_string().as_bytes())?;
            write_atomic(&self.target_dir().join("why.json"), json!(s.why).to_string().as_bytes())?;
        }
        if ok {
            let new: Vec<Option<Out>> = s.out.iter().zip(&s.fixed).map(|(o, f)| o.clone().filter(|_| *f)).collect();
            let same = old.len() == new.len() && old.iter().zip(&new).all(|(a, b)| a.as_ref().map(|a| (&a.id, &a.vars)) == b.as_ref().map(|b| (&b.id, &b.vars)));
            if !same { write_atomic(&self.known_file(), &postcard::to_stdvec(&new)?)? }
        }
        if self.set.json { say(&json!({"reason": "build-finished", "success": ok})) }
        Ok(ok)
    }

    /// The store folders this build came from.
    pub fn used(&self) -> Vec<PathBuf> { self.state.lock().unwrap().out.iter().flatten().filter(|o| o.lib.is_some() || o.rmeta.is_some()).map(|o| store::dir(&o.id)).collect() }

    /// The parts of the first program, see `Settings::hot`.
    pub fn pieces(&self) -> Option<PathBuf> { let s = self.state.lock().unwrap(); self.g.roots.iter().filter(|i| matches!(self.kind(**i), "bin" | "example")).find_map(|i| Some(store::dir(&s.out[*i].as_ref()?.id).join("pieces"))) }

    pub fn target_dir(&self) -> PathBuf {
        let t = env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).or_else(|| Some(self.g.config.get("build")?.get("target-dir")?.as_str()?.into())).unwrap_or("target".into());
        self.g.ws_root.join(t).join("ruv")
    }

    /// The last line. Only once everything is in place, so its time is the real one.
    pub fn finish(&self, ok: bool) { let s = self.state.lock().unwrap(); self.ui.finish(ok, s.built, s.reused) }

    pub fn program_dir(&self) -> PathBuf { self.target_dir().join(if self.set.release { "release" } else { "debug" }) }

    /// Other tools know by this that everything in there can be made again.
    pub fn tag(&self) { let p = self.target_dir().join("CACHEDIR.TAG"); if !p.exists() { let _ = fs::create_dir_all(self.target_dir()).and_then(|_| fs::write(p, "Signature: 8a477f597d28d172789f06886806bc55\n# Made by ruv.\n")); } }

    /// Everything there is to run, after building it.
    pub fn tests(&self) -> Vec<Test> {
        let s = self.state.lock().unwrap();
        let native = |i: usize| -> Vec<String> { self.closure[i].iter().copied().chain([i]).filter_map(|c| Self::dep(&self.g.units[c], "build_script_run")).filter_map(|r| s.out[r].as_ref()).flat_map(|o| &o.script.search).map(|l| l.split_once('=').map_or(l.as_str(), |x| x.1).to_owned()).collect() };
        self.g.roots.iter().filter_map(|&i| {
            let u = &self.g.units[i];
            let (p, o) = (&self.g.pkgs[u.key.pkg], s.out[i].as_ref()?);
            let t = &p.manifest.targets[u.key.target];
            let env = || { let mut e = self.package_env(u); e.extend(native(i).into_iter().map(|l| ("+LIB".to_owned(), l))); if let Some(r) = Self::dep(u, "build_script_run") { let x = &s.out[r].as_ref().unwrap().script; e.extend(x.envs.iter().cloned()); if let Some(d) = &x.dir { e.push(("OUT_DIR".into(), d.display().to_string())) } } e };
            if u.key.mode == Mode::Test {
                let programs: String = if t.kind == "test" { self.g.roots.iter().filter(|r| self.g.units[**r].key.pkg == u.key.pkg && self.kind(**r) == "bin" && self.g.units[**r].key.mode == Mode::Build).filter_map(|r| Some(s.out[*r].as_ref()?.id.clone())).collect() } else { String::new() };
                return Some(Test { name: if t.kind == "lib" || t.kind == "proc-macro" { p.manifest.name.clone() } else { format!("{} {}", p.manifest.name, match t.kind { "bin" if t.name == p.manifest.name => "(program)", _ => &t.name }) }, id: o.id.clone() + &programs, program: Some(o.lib.clone()?), harness: t.harness, dir: p.manifest.dir.clone(), env: env(), doc: vec![] }) }
            if u.key.mode != Mode::Build || t.kind != "lib" || !t.doctest { return None }
            let mut a: Vec<String> = vec!["--test".into(), t.src.display().to_string(), "--crate-name".into(), crate_name(&t.name), format!("--edition={}", t.edition), "--test-run-directory".into(), p.manifest.dir.display().to_string()];
            for f in &u.key.features { a.extend(["--cfg".into(), format!("feature=\"{f}\"")]) }
            if let Some(r) = Self::dep(u, "build_script_run") { let x = &s.out[r].as_ref()?.script; for c in &x.cfgs { a.extend(["--cfg".into(), c.clone()]) } }
            // Of the flags only those that say what the code is, the rest is for making programs.
            let mut f = self.set.flags.iter();
            while let Some(x) = f.next() { if x == "--cfg" && let Some(v) = f.next() { a.extend([x.clone(), v.clone()]) } }
            for d in self.closure[i].iter().copied().chain([i]) { a.extend(["-L".into(), format!("dependency={}", store::dir(&s.out[d].as_ref()?.id).display())]) }
            for l in native(i) { a.extend(["-L".into(), format!("native={l}")]) }
            // It can use what its tests can.
            for (n, d) in Self::libs(u).map(|x| (x.0.clone(), x.1)).chain([(crate_name(&t.name), i)]).chain(self.g.units.iter().filter(|x| x.key.pkg == u.key.pkg && x.key.mode == Mode::Test).flat_map(|x| Self::libs(x).map(|x| (x.0.clone(), x.1)))).collect::<BTreeMap<_, _>>() {
                a.extend(["--extern".into(), format!("{n}={}", s.out[d].as_ref()?.lib.as_ref()?.display())]);
                a.extend(["-L".into(), format!("dependency={}", store::dir(&s.out[d].as_ref()?.id).display())]);
                for c in &self.closure[d] { a.extend(["-L".into(), format!("dependency={}", store::dir(&s.out[*c].as_ref()?.id).display())]) }
            }
            if let Some(l) = &self.set.linker { a.extend(["-C".into(), format!("linker={l}")]) }
            Some(Test { name: format!("{} docs", p.manifest.name), id: o.id.clone(), program: None, harness: true, dir: p.manifest.dir.clone(), env: env(), doc: a })
        }).collect()
    }

    /// Puts the programs in `target/ruv/`. They are links into the store, not copies.
    pub fn place(&self) -> Result<Vec<PathBuf>> {
        let mut out = vec![];
        // The daemon and others may do the same right now, and what's noted has to be about what's there.
        let _one = lock(&format!("place-{}", hash(&self.program_dir().display().to_string())))?;
        for &i in &self.g.roots {
            let k = &self.g.units[i].key;
            if k.mode != Mode::Build || !matches!(self.kind(i), "bin" | "example") { continue }
            let s = self.state.lock().unwrap();
            let made = s.out[i].as_ref().context("no program was made")?;
            let from = made.lib.clone().context("no program was made")?;
            let dir = self.target_dir().join(if self.set.release { "release" } else { "debug" }).join(if self.kind(i) == "example" { "examples" } else { "" });
            fs::create_dir_all(&dir)?;
            let to = dir.join(&self.g.pkgs[k.pkg].manifest.targets[k.target].name);
            // Left alone if it's the same one. Its size and time too, someone may have replaced it.
            let mark = dir.join(".placed").join(format!("program-{}", self.idents[i]));
            let state = |p: &Path| fs::metadata(p).ok().map(|m| format!("{} {} {:?}", made.id, m.len(), m.modified().ok()));
            let whole = fs::read_dir(from.with_file_name(".ruv")).into_iter().flatten().flatten().all(|l| dir.join(".ruv").join(l.file_name()).exists());
            if !whole || state(&to).is_none_or(|x| fs::read_to_string(&mark).ok() != Some(x)) {
                put(&from, &to)?;
                // Its prelinked dependencies are looked for beside it.
                for l in fs::read_dir(from.with_file_name(".ruv")).into_iter().flatten().flatten() {
                    let to = dir.join(".ruv").join(l.file_name());
                    fs::create_dir_all(dir.join(".ruv"))?;
                    let real = l.path().canonicalize()?;
                    if !to.exists() { put(&real, &to)? }
                }
                if let Some(x) = state(&to) { write_atomic(&mark, x.as_bytes())? }
            }
            out.push(to);
        }
        // What build scripts left next to their folders, for programs that look for it beside themselves.
        let dir = self.target_dir().join(if self.set.release { "release" } else { "debug" });
        let s = self.state.lock().unwrap();
        for (i, u) in self.g.units.iter().enumerate().filter(|u| u.1.key.mode == Mode::RunScript) {
            let Some(o) = &s.out[i] else { continue };
            let run = store::dir(&o.id).join("run");
            let extra: Vec<_> = fs::read_dir(&run)?.flatten().filter(|e| e.file_name() != "build").collect();
            let mark = dir.join(".placed").join(&self.idents[i]);
            if extra.is_empty() || fs::read_to_string(&mark).is_ok_and(|m| m == o.id) { continue }
            for e in extra { copy(&e.path(), &dir.join(e.file_name())).with_context(|| format!("placing what the build script of {} made", self.g.pkgs[u.key.pkg].manifest.name))? }
            write_atomic(&mark, o.id.as_bytes())?;
        }
        Ok(out)
    }

    fn package_env(&self, u: &Unit) -> Vec<(String, String)> {
        let m = &self.g.pkgs[u.key.pkg].manifest;
        let text = |k: &str| m.package.get(k).cloned().unwrap_or_default();
        let v = semver::Version::parse(&m.version).unwrap_or(semver::Version::new(0, 0, 0));
        let mut e: Vec<(String, String)> = [("NAME", m.name.clone()), ("VERSION", m.version.clone()), ("VERSION_MAJOR", v.major.to_string()), ("VERSION_MINOR", v.minor.to_string()), ("VERSION_PATCH", v.patch.to_string()), ("VERSION_PRE", v.pre.to_string()),
            ("AUTHORS", text("authors")), ("DESCRIPTION", text("description")), ("HOMEPAGE", text("homepage")), ("REPOSITORY", text("repository")), ("LICENSE", text("license")), ("LICENSE_FILE", text("license-file")), ("RUST_VERSION", text("rust-version")), ("README", text("readme"))]
            .into_iter().map(|(k, v)| (format!("CARGO_PKG_{k}"), v)).collect();
        e.push(("CARGO_MANIFEST_DIR".into(), m.dir.display().to_string()));
        e.push(("CARGO_MANIFEST_PATH".into(), m.dir.join("Cargo.toml").display().to_string()));
        e.push(("CARGO".into(), self.g.tool.sysroot.join("bin/cargo").display().to_string()));
        for (k, v) in self.g.config.get("env").and_then(|e| e.as_table()).into_iter().flatten() {
            let force = v.get("force").and_then(|x| x.as_bool()) == Some(true);
            if let Some(s) = v.as_str().or(v.get("value").and_then(|x| x.as_str())) && (force || env::var_os(k).is_none()) { e.push((k.clone(), s.to_owned())) }
        }
        e
    }

    fn unit(&self, i: usize) -> Result<Option<Out>> {
        let u = &self.g.units[i];
        let deps: HashMap<usize, Out> = {
            let s = self.state.lock().unwrap();
            u.deps.iter().map(|d| d.1).chain(self.closure[i].iter().copied()).chain(self.closure[i].iter().filter_map(|c| Self::dep(&self.g.units[*c], "build_script_run"))).filter_map(|d| Some((d, s.out[d].clone()?))).collect()
        };
        if u.key.mode == Mode::RunScript { self.script(i, &deps) } else { self.compile(i, &deps) }
    }

    /// Looks the inputs up. A miss comes with the reason, compared to the last time.
    fn lookup(&self, i: usize, inputs: &[(String, String)], envs: &HashMap<String, String>, folder: Option<&Path>) -> Result<(String, Result<String, String>)> {
        let u = &self.g.units[i];
        let m = &self.g.pkgs[u.key.pkg].manifest;
        let base = hash(&format!("{inputs:?}"));
        if let Some(f) = env::var_os("RUV_INPUTS") {
            // For finding out why two builds don't share: one line each, in one write.
            let l = json!({"crate": format!("{} {} {:?} {:?} {}", m.name, m.version, m.targets[u.key.target].kind, u.key.mode, self.idents[i]), "inputs": inputs}).to_string() + "\n";
            fs::File::options().create(true).append(true).open(&f)?.write_all(l.as_bytes())?;
        }
        let last = root().join("last").join(hash(&format!("{} {} {:?} {:?} {:?} {:?}", m.name, m.version, m.targets[u.key.target].name, u.key.mode, u.key.host, self.g.ws_root)));
        let r = match store::find(&base, envs, folder) {
            Ok(id) => Ok(id),
            Err(why) => Err(why.unwrap_or_else(|| match read_json(&last) {
                None => "first time building it".into(),
                Some(old) => {
                    let old: BTreeMap<&str, &str> = old.as_array().into_iter().flatten().filter_map(|x| Some((x[0].as_str()?, x[1].as_str()?))).collect();
                    inputs.iter().find(|(k, v)| old.get(k.as_str()) != Some(&hash(v).as_str())).map_or("a dependency was removed".into(), |(k, _)| format!("{k} changed"))
                }
            })),
        };
        if r.is_err() { write_atomic(&last, json!(inputs.iter().map(|(k, v)| json!([k, hash(v)])).collect::<Vec<_>>()).to_string().as_bytes())? }
        Ok((base, r))
    }

    fn begin(&self, i: usize, verb: &str, why: &str) {
        let m = &self.g.pkgs[self.g.units[i].key.pkg].manifest;
        let mut s = self.state.lock().unwrap();
        s.built += 1;
        let k = format!("{} {}{}", m.name, m.version, match (self.kind(i), self.g.units[i].key.mode) { ("custom-build", Mode::RunScript) => " (running its build script)", ("custom-build", _) => " (build script)", _ => "" });
        if env::var_os("RUV_TIMES").is_some() { self.ui.print(&format!("  {k}: {why}")) }
        s.why.insert(k, why.to_owned());
        self.ui.begin(i, verb, &m.name, &if self.kind(i) == "custom-build" { format!("{} build script", m.version) } else { m.version.clone() });
    }

    /// Waits for a free slot, and for memory if something else is still running and may give some back.
    fn slot(&self) -> Result<Slot<'_>> {
        let t = self.jobs.acquire()?;
        loop {
            let mut s = self.state.lock().unwrap();
            if s.running == 0 || !short_of_ram() { s.running += 1; break }
            drop(s);
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(Slot(self, t))
    }

    fn profile_args(&self, i: usize) -> Vec<String> {
        let p = &self.g.units[i].key.profile;
        let on = |b| if b { "on" } else { "off" };
        let mut a = vec![format!("opt-level={}", p.opt), format!("debug-assertions={}", on(p.debug_assertions)), format!("overflow-checks={}", on(p.overflow_checks))];
        if p.debug != "0" { a.push(format!("debuginfo={}", p.debug)) }
        if p.panic != "unwind" && self.kind(i) != "proc-macro" { a.push(format!("panic={}", p.panic)) }
        if let Some(n) = p.codegen_units { a.push(format!("codegen-units={n}")) }
        if let Some(s) = &p.split_debuginfo { a.push(format!("split-debuginfo={s}")) }
        if p.strip != "none" { a.push(format!("strip={}", p.strip)) } else if self.set.release && p.debug == "0" && self.links(i) { a.push("strip=debuginfo".into()) }
        match p.lto.as_str() {
            "false" | "off" => a.push("embed-bitcode=no".into()),
            l if self.links(i) && self.kind(i) != "proc-macro" => a.push(format!("lto={}", if l == "true" { "fat" } else { l })),
            _ => {}
        }
        a.into_iter().flat_map(|x| ["-C".into(), x]).collect()
    }

    fn compile(&self, i: usize, deps: &HashMap<usize, Out>) -> Result<Option<Out>> {
        let u = &self.g.units[i];
        let (k, p) = (&u.key, &self.g.pkgs[u.key.pkg]);
        let (m, t) = (&p.manifest, &p.manifest.targets[k.target]);
        let (name, ident, home, links, check) = (crate_name(&t.name), &self.idents[i], &self.homes[i], self.links(i), matches!(k.mode, Mode::Check | Mode::CheckTest));
        let clippy = self.set.clippy.as_ref().filter(|_| p.member && check);
        let (cwd, src) = match t.src.strip_prefix(&self.g.ws_root) { Ok(s) if p.source.is_none() => (&self.g.ws_root, s.to_owned()), _ => (&m.dir, t.src.clone()) };

        let mut a: Vec<String> = vec!["--crate-name".into(), name.clone(), format!("--edition={}", t.edition), src.display().to_string()];
        let tested = matches!(k.mode, Mode::Test | Mode::CheckTest);
        if tested && t.harness { a.push("--test".into()) } else if tested { a.extend(["--crate-type", "bin", "--cfg", "test"].map(String::from)) } else { for c in &t.crate_types { a.extend(["--crate-type".into(), c.clone()]) } }
        a.extend(self.profile_args(i));
        for f in &k.features { a.extend(["--cfg".into(), format!("feature=\"{f}\"")]) }
        a.extend(["--check-cfg".into(), "cfg(docsrs,test)".into(), "--check-cfg".into(), format!("cfg(feature, values({}))", m.features.keys().map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(", "))]);
        a.extend(["-C".into(), format!("metadata={ident}"), "-C".into(), format!("extra-filename=-{ident}")]);
        if let Some(l) = self.set.linker.as_ref().filter(|_| links) { a.extend(["-C".into(), format!("linker={l}")]) }
        if p.source.is_some() { a.extend(["--cap-lints".into(), "allow".into()]) } else { a.extend(m.lints.iter().cloned()) }
        if t.kind == "proc-macro" { a.extend(["--extern".into(), "proc_macro".into()]); if !check && !tested { a.extend(["-C".into(), "prefer-dynamic".into()]) } }

        let mut envs = self.package_env(u);
        envs.push(("CARGO_CRATE_NAME".into(), name.clone()));
        if matches!(t.kind, "bin" | "example") { envs.push(("CARGO_BIN_NAME".into(), t.name.clone())) }
        if matches!(t.kind, "test" | "bench") {
            let dir = self.program_dir();
            for b in m.targets.iter().filter(|b| b.kind == "bin") { envs.push((format!("CARGO_BIN_EXE_{}", b.name), dir.join(&b.name).display().to_string())) }
            envs.push(("CARGO_TARGET_TMPDIR".into(), self.target_dir().join("tmp").display().to_string()));
        }
        if self.g.roots.contains(&i) { envs.push(("CARGO_PRIMARY_PACKAGE".into(), "1".into())) }
        let mut inputs = vec![];
        if let Some(d) = Self::dep(u, "build_script_run") {
            let s = &deps[&d].script;
            for c in &s.cfgs { a.extend(["--cfg".into(), c.clone()]) }
            for c in &s.checks { a.extend(["--check-cfg".into(), c.clone()]) }
            for l in &s.search { a.extend(["-L".into(), l.clone()]) }
            if t.kind != "bin" && t.kind != "example" || !m.targets.iter().any(|t| t.kind == "lib") { for l in &s.libs { a.extend(["-l".into(), l.clone()]) } }
            if links { for (to, arg) in &s.args { if to.is_empty() || (to == "bins" && t.kind == "bin") || (to == "examples" && t.kind == "example") || (to == "cdylib" && t.crate_types.iter().any(|c| c == "cdylib")) || *to == format!("bin={}", t.name) { a.extend(["-C".into(), format!("link-arg={arg}")]) } } }
            envs.extend(s.envs.iter().cloned());
            if let Some(d) = &s.dir { envs.push(("OUT_DIR".into(), d.display().to_string())) }
            inputs.push(("its build script's result".to_owned(), deps[&d].id.clone()));
        }
        a.extend(self.set.flags.iter().cloned());
        if let Some(c) = clippy { envs.push(("CLIPPY_ARGS".into(), c.iter().map(|x| format!("{x}__CLIPPY_HACKERY__")).collect())) }

        let prelink = self.set.prelink && links && (tested || matches!(t.kind, "bin" | "example")) && k.profile.lto == "false";
        inputs.insert(0, ("the compiler".into(), format!("{} {}", self.g.tool.version, clippy.is_some())));
        // The same code in another folder is the same crate, as long as nothing in it knows where it is. What the compiler is
        // asked for is noted with the result, see `store::find`. Macros can look without anyone noticing.
        let folder = Some(self.g.ws_root.as_path()).filter(|w| self.share && !self.set.hot && p.source.is_none() && m.dir.starts_with(w) && !self.closure[i].iter().any(|d| deps[d].nosy));
        let placed = |k: &str| matches!(k, "CARGO_MANIFEST_DIR" | "CARGO_MANIFEST_PATH" | "CARGO_TARGET_TMPDIR") || k.starts_with("CARGO_BIN_EXE_");
        inputs.push(("its flags or features".into(), format!("{a:?} {:?} {check}", if folder.is_some() { Path::new("any folder") } else { cwd })));
        inputs.push(("its package details".into(), format!("{:?}", envs.iter().map(|(k, v)| (k, if folder.is_some() && placed(k) { "" } else { v })).collect::<Vec<_>>())));
        // Clippy looks for its settings from the crate's folder up, and doesn't say so if there are none.
        if clippy.is_some() && let Some(c) = m.dir.ancestors().flat_map(|d| [d.join(".clippy.toml"), d.join("clippy.toml")]).find(|c| c.is_file()) { inputs.push(("clippy's settings".into(), hash_file(&c).unwrap_or_default())) }
        // Where dependencies are doesn't matter, only what they are. Linking reads their code, the rest just their interface.
        // Sorted by name: their order in the graph differs from project to project.
        let mut from: Vec<(String, String)> = Self::libs(u).map(|(n, d)| (format!("the import {n}"), self.idents[*d].clone())).collect();
        for d in &self.closure[i] { let o = &deps[d]; let x = &self.g.pkgs[self.g.units[*d].key.pkg].manifest; from.push((format!("the dependency {} {}", x.name, x.version), if links { o.whole.clone() } else { o.face.clone() })) }
        from.sort();
        inputs.extend(from);

        // Only where it applies: anything added for all would make every build there is useless.
        if prelink { inputs.push(("prelinking".into(), "1".into())) }
        let pieces = self.set.hot && prelink;
        if pieces { inputs.push(("running hot".into(), "1".into())) }
        let set: HashMap<String, String> = envs.iter().cloned().collect();
        let (base, hit) = self.lookup(i, &inputs, &set, folder)?;
        let sound = |r: Result<String, String>| r.and_then(|id| if self.intact(i, &id) { Ok(id) } else { Err("the program was changed after it was made".to_owned()) });
        let hit = sound(hit);
        let (_lock, hit) = if hit.is_ok() { (None, hit) } else { let l = lock(&base)?; let again = store::find(&base, &set, folder).map_err(Option::unwrap_or_default); (Some(l), sound(again).or(hit)) };
        let why = match hit {
            Ok(id) => {
                let dir = store::dir(&id);
                for l in fs::read_to_string(dir.join("messages")).unwrap_or_default().lines() { if let Ok(v) = serde_json::from_str(l) { self.message(i, &v)? } }
                self.state.lock().unwrap().reused += 1;
                return Ok(Some(self.output(&id, i, &dir)?))
            }
            Err(w) => w,
        };

        let _slot = self.slot()?;
        self.begin(i, if clippy.is_some() || check { "Checking" } else { "Compiling" }, &why);
        let alone = if k.profile.incremental { Some(lock(home)?) } else { None };
        // Only the project's own: what it depends on is edited elsewhere.
        let mine = p.source.is_none() && m.dir.starts_with(&self.g.ws_root);
        let hot = mine && k.profile.incremental && hot::fits(home, self.memory);
        mark("place found");
        let id = format!("{}{}", if hot { "m" } else { "" }, hash(&format!("{base} {:?} {}", SystemTime::now(), std::process::id())));
        let dir = store::dir(&id);
        fs::create_dir_all(&dir)?;
        // rustc remakes all machine code if the output folder moves. So with incremental work kept, it stays the same
        // and results are moved to the store, never shared: the next build may write into the same files.
        let inc = if alone.is_some() { hot::work(home, hot)? } else { root().join("inc").join(home) };
        let work = if k.profile.incremental {
            let w = inc.join("out");
            let _ = fs::remove_dir_all(&w);
            fs::create_dir_all(&w)?;
            w
        } else { dir.clone() };
        let mut c = match clippy { Some(_) => { let mut c = Command::new(self.g.tool.sysroot.join("bin/clippy-driver")); c.arg(&self.rustc); c } None => Command::new(&self.rustc) };
        // Before the project's own flags, the last one that fits counts.
        if folder.is_some() { c.arg(format!("--remap-path-prefix={}=.", self.g.ws_root.display())); }
        c.args(&a).current_dir(cwd).envs(envs.iter().map(|(k, v)| (k, v))).arg("--out-dir").arg(&work);
        // The default name on purpose: a path in --emit counts as a changed setting, which costs all incremental work.
        let deps_file = dir.join(format!("{name}-{ident}.d"));
        c.arg(format!("--emit=dep-info{}{}", if (t.kind == "lib" && !tested) || check { ",metadata" } else { "" }, if check { "" } else { ",link" }));
        c.args(["--error-format=json", "--json=diagnostic-rendered-ansi,artifacts,future-incompat"]);
        if k.profile.incremental { c.arg("-C").arg(format!("incremental={}", inc.join("state").display())); }
        // The same goes for dependencies that change often: they are linked into a fixed folder.
        let near = inc.join("deps");
        let moves = |d: usize| { let p = &self.g.pkgs[self.g.units[d].key.pkg]; k.profile.incremental && p.source.is_none() && p.manifest.dir.starts_with(&self.g.ws_root) };
        if k.profile.incremental {
            let _ = fs::remove_dir_all(&near);
            fs::create_dir_all(&near)?;
            for d in self.closure[i].iter().filter(|d| moves(**d)) {
                for f in [&deps[d].rmeta, &deps[d].lib].into_iter().flatten() { let to = near.join(f.file_name().unwrap_or_default()); if fs::hard_link(f, &to).is_err() { std::os::unix::fs::symlink(f, &to)?; } }
            }
            c.arg("-L").arg(format!("dependency={}", near.display()));
        }
        for (n, d) in Self::libs(u) {
            let o = &deps[d];
            let f = if links { o.lib.as_ref().or(o.rmeta.as_ref()) } else { o.rmeta.as_ref().or(o.lib.as_ref()) };
            c.arg("--extern").arg(format!("{n}={}", { let f = f.with_context(|| format!("{n} has nothing to import"))?; if moves(*d) { near.join(f.file_name().unwrap_or_default()) } else { f.clone() } }.display()));
        }
        for d in self.closure[i].iter().filter(|d| !moves(**d)) { c.arg("-L").arg(format!("dependency={}", store::dir(&deps[d].id).display())); }
        if links { for d in &self.closure[i] { if let Some(r) = Self::dep(&self.g.units[*d], "build_script_run") { for l in &deps[&r].script.search { c.arg("-L").arg(l); } } } }
        if prelink && let Ok(me) = env::current_exe() && me.exists() {
            c.arg("-C").arg(format!("linker={}", me.display())).env("RUV_LINK", self.set.linker.as_deref().unwrap_or("cc")).env("RUV_LINK_SYSROOT", &self.g.tool.sysroot).env("RUV_LINK_NOTE", work.join("not-prelinked"))
                .envs(pieces.then(|| ("RUV_LINK_KEEP", work.join("pieces"))))
                .env("RUV_LINK_MINE", self.closure[i].iter().filter(|d| moves(**d)).filter_map(|d| Some(deps[d].lib.as_ref()?.file_name()?.to_string_lossy().into_owned())).collect::<Vec<_>>().join(" "));
        }
        self.jobs.configure(&mut c);

        if let Some(f) = env::var_os("RUV_COMMANDS") { writeln!(fs::File::options().create(true).append(true).open(f)?, "cd {:?} && {c:?}", cwd)? }
        let (start, clock) = (SystemTime::now(), Instant::now());
        mark("compiler starts");
        let mut child = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().with_context(|| format!("running {c:?}"))?;
        let mut messages = String::new();
        for l in BufReader::new(child.stderr.take().unwrap()).lines() {
            let l = l?;
            let Ok(v) = serde_json::from_str::<Value>(&l) else { self.ui.print(&l); continue };
            if v["$message_type"] == "artifact" || v.get("artifact").is_some() {
                // Others can go on with the interface while this one still makes machine code.
                if v["emit"] == "metadata" && !links && !check {
                    if work != dir { let f = Path::new(v["artifact"].as_str().context("rustc didn't say where the metadata is")?); fs::copy(f, dir.join(f.file_name().unwrap_or_default()))?; }
                    let o = self.output(&id, i, &dir)?;
                    self.state.lock().unwrap().out[i] = Some(o);
                    self.wake.notify_all();
                }
                continue
            }
            self.message(i, &v)?;
            messages += &l; messages.push('\n');
        }
        let status = child.wait()?;
        mark("compiler ended");
        if env::var_os("RUV_TIMES").is_some() { self.ui.print(&format!("  rustc on {name}: {:.0?}", clock.elapsed())) }
        self.ui.end(i, status.success(), t.kind != "custom-build");
        if !status.success() {
            if messages.is_empty() { self.ui.print(&format!("error: rustc failed on {} without saying why", m.name)) }
            let _ = fs::remove_dir_all(&dir);
            return Ok(None)
        }
        if work != dir {
            for e in fs::read_dir(&work)?.flatten() {
                let to = dir.join(e.file_name());
                // The early metadata may be in use, and is the same.
                if !to.exists() { fs::rename(e.path(), to)? }
            }
        }
        fs::write(dir.join("messages"), messages)?;
        fs::write(dir.join("info"), json!({"name": m.name, "ident": home, "dir": if p.source.is_none() { Some(&m.dir) } else { None }, "version": m.version, "source": p.source, "kind": t.kind, "check": check, "features": k.features, "opt": k.profile.opt, "debug": k.profile.debug,
            "assertions": k.profile.debug_assertions, "overflow": k.profile.overflow_checks, "units": k.profile.codegen_units, "flags": self.set.flags, "rustc": self.g.tool.version, "host": k.host, "seconds": clock.elapsed().as_secs_f64()}).to_string())?;
        // The program in `target` is the same file, so whoever changes that one changes this one. See `intact`.
        if let Some(n) = self.program(i, &dir).and_then(|p| fs::metadata(p).ok()) { fs::write(dir.join("size"), n.len().to_string())? }
        fs::write(dir.join("ok"), "")?;
        let o = self.output(&id, i, &dir)?;
        let (files, vars) = read_deps(&deps_file, cwd, p.source.is_some())?;
        store::record(&base, &id, &files, &vars, &set, start, folder)?;
        self.state.lock().unwrap().times.insert(ident.clone(), clock.elapsed().as_secs_f64());
        mark("recorded");
        if hot { hot::tidy(home) }
        mark("tidied");
        Ok(Some(o))
    }

    /// If that's what it is: tests and build scripts too.
    fn program(&self, i: usize, dir: &Path) -> Option<PathBuf> {
        let k = &self.g.units[i].key;
        let t = &self.g.pkgs[k.pkg].manifest.targets[k.target];
        Some(dir.join(format!("{}-{}", crate_name(&t.name), self.idents[i]))).filter(|p| k.mode == Mode::Test || k.mode == Mode::Build && matches!(t.kind, "bin" | "example" | "custom-build") && !p.is_dir())
    }

    /// Whether a program is still as it was made. Those from before its size was noted at least have to have something in them.
    fn intact(&self, i: usize, id: &str) -> bool {
        let dir = store::dir(id);
        let Some(p) = self.program(i, &dir) else { return true };
        let n = fs::metadata(p).map_or(0, |m| m.len());
        n > 0 && fs::read_to_string(dir.join("size")).ok().and_then(|s| s.parse().ok()).is_none_or(|s: u64| s == n)
    }

    fn output(&self, id: &str, i: usize, dir: &Path) -> Result<Out> {
        let k = &self.g.units[i].key;
        let t = &self.g.pkgs[k.pkg].manifest.targets[k.target];
        let stem = format!("{}-{}", crate_name(&t.name), self.idents[i]);
        let have = |f: String| Some(dir.join(f)).filter(|p| p.is_file());
        let rmeta = have(format!("lib{stem}.rmeta"));
        let lib = have(format!("lib{stem}.rlib")).or_else(|| have(format!("lib{stem}.so"))).or_else(|| have(stem));
        // Kept, reading big files again on every build adds up. By content, so making the same thing twice changes nothing.
        let kept = |name: &str, p: &Path| -> Result<String> { match fs::read_to_string(dir.join(name)) { Ok(s) => Ok(s), Err(_) => { let h = hash_file(p).context("a part of the build is gone")?; fs::write(dir.join(name), &h)?; Ok(h) } } };
        // Nothing depends on a program, and it's big.
        let last = matches!(t.kind, "bin" | "example") || k.mode == Mode::Test;
        // While it's still being made there's no code yet, and nobody who links asks before there is.
        let whole = match &lib { Some(p) if !last && dir.join("ok").exists() => kept("whole", p)?, _ => id.to_owned() };
        let face = match (&rmeta, &lib) { (Some(p), _) => kept("face", p)?, (None, Some(_)) => whole.clone(), _ => id.to_owned() };
        let nosy = match &lib { Some(p) if t.kind == "proc-macro" && dir.join("ok").exists() => match fs::read_to_string(dir.join("nosy")) { Ok(s) => s == "1", Err(_) => { let n = contains(p, b"CARGO_MANIFEST_"); fs::write(dir.join("nosy"), if n { "1" } else { "0" })?; n } }, _ => false };
        Ok(Out { id: id.into(), nosy, vars: vec![], face, whole, rmeta, lib, script: Script::default() })
    }

    fn message(&self, i: usize, v: &Value) -> Result<()> {
        let k = &self.g.units[i].key;
        let (m, member) = (&self.g.pkgs[k.pkg].manifest, self.g.pkgs[k.pkg].source.is_none());
        if v["level"] == "failure-note" || v["$message_type"] == "future_incompat" || (!member && v["level"] != "error") { return Ok(()) }
        let text = v["rendered"].as_str().unwrap_or_default();
        if self.set.json {
            let t = &m.targets[k.target];
            let mut v = v.clone();
            v["rendered"] = json!(plain(text));
            say(&json!({"reason": "compiler-message", "package_id": format!("path+file://{}#{}@{}", m.dir.display(), m.name, m.version), "manifest_path": m.dir.join("Cargo.toml"),
                "target": {"kind": [t.kind], "crate_types": t.crate_types, "name": t.name, "src_path": t.src, "edition": t.edition, "doc": true, "doctest": false, "test": true}, "message": v}));
        } else {
            if self.ui.colored() { self.ui.print(text) } else { self.ui.print(&plain(text)) }
        }
        Ok(())
    }

    fn script(&self, i: usize, deps: &HashMap<usize, Out>) -> Result<Option<Out>> {
        let u = &self.g.units[i];
        let (k, p) = (&u.key, &self.g.pkgs[u.key.pkg]);
        let m = &p.manifest;
        let exe = &deps[&Self::dep(u, "build_script").context("no build script")?];
        let mut e = self.package_env(u);
        let up = |s: &str| s.to_uppercase().replace('-', "_");
        for f in &k.features { e.push((format!("CARGO_FEATURE_{}", up(f)), "1".into())) }
        let mut cfgs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for c in &self.g.tool.cfg {
            if c == "debug_assertions" && !k.profile.debug_assertions { continue }
            let (n, v) = c.split_once('=').map_or((c.as_str(), None), |(n, v)| (n, Some(v.trim_matches('"').to_owned())));
            cfgs.entry(up(n)).or_default().extend(v);
        }
        if !k.features.is_empty() { cfgs.insert("FEATURE".into(), k.features.clone()); }
        for (n, v) in cfgs { e.push((format!("CARGO_CFG_{n}"), v.join(","))) }
        let threads = std::thread::available_parallelism()?.get();
        if let Some(l) = m.package.get("links") { e.push(("CARGO_MANIFEST_LINKS".into(), l.clone())) }
        for (n, v) in [("TARGET", self.g.tool.host.clone()), ("HOST", self.g.tool.host.clone()), ("OPT_LEVEL", k.profile.opt.clone()), ("PROFILE", if self.set.release { "release" } else { "debug" }.into()), ("DEBUG", (k.profile.debug != "0").to_string()),
            ("RUSTC", self.rustc.display().to_string()), ("RUSTDOC", self.g.tool.sysroot.join("bin/rustdoc").display().to_string()), ("CARGO_ENCODED_RUSTFLAGS", self.set.flags.join("\x1f"))] { e.push((n.into(), v)) }
        if let Some(l) = &self.set.linker { e.push(("RUSTC_LINKER".into(), l.clone())) }
        for (_, d) in u.deps.iter().filter(|d| d.0 == "links") {
            let l = up(self.g.pkgs[self.g.units[*d].key.pkg].manifest.package.get("links").map(String::as_str).unwrap_or_default());
            for (n, v) in &deps[d].script.meta { e.push((format!("DEP_{l}_{}", up(n)), v.clone())) }
        }
        // Shaped like cargo's `target/debug`: scripts walk up from OUT_DIR to put files next to the program. See `place`.
        let out = Path::new("run/build").join(format!("{}-{}", m.name, self.idents[i])).join("out");
        let inputs = vec![("ruv's folder layout".to_owned(), if p.source.is_some() { "2" } else { "3" }.to_owned()), ("its build script".to_owned(), exe.face.clone()), ("what its build script is told".to_owned(), format!("{e:?}"))];
        let set: HashMap<String, String> = e.iter().cloned().collect();
        let (base, hit) = self.lookup(i, &inputs, &set, None)?;
        let (_lock, hit) = if hit.is_ok() { (None, hit) } else { let l = lock(&base)?; let again = store::find(&base, &set, None); (Some(l), again.or(hit)) };
        let load = |id: &str, text: &str| Out { id: id.into(), face: id.into(), script: parse_script(text, &store::dir(id).join(&out)), ..Default::default() };
        let why = match hit {
            Ok(id) => {
                let o = load(&id, &fs::read_to_string(store::dir(&id).join("stdout"))?);
                self.warn(i, &o.script);
                self.state.lock().unwrap().reused += 1;
                return Ok(Some(o))
            }
            Err(w) => w,
        };
        let _slot = self.slot()?;
        self.begin(i, "Running", &why);
        let id = hash(&format!("{base} {:?} {}", SystemTime::now(), std::process::id()));
        let dir = store::dir(&id);
        fs::create_dir_all(dir.join(&out))?;
        let (start, clock) = (SystemTime::now(), Instant::now());
        let mut c = Command::new(exe.lib.as_ref().context("the build script is missing")?);
        c.current_dir(&m.dir).envs(e).env("OUT_DIR", dir.join(&out)).env("NUM_JOBS", threads.to_string()).stdin(Stdio::null());
        let old = env::var("LD_LIBRARY_PATH").unwrap_or_default();
        c.env("LD_LIBRARY_PATH", format!("{}/lib{}{old}", self.g.tool.sysroot.display(), if old.is_empty() { "" } else { ":" }));
        self.jobs.configure(&mut c);
        let r = c.output().with_context(|| format!("running the build script of {}", m.name))?;
        self.ui.end(i, r.status.success(), false);
        let text = String::from_utf8_lossy(&r.stdout).into_owned();
        let o = load(&id, &text);
        self.warn(i, &o.script);
        if !r.status.success() || !o.script.errors.is_empty() {
            for x in &o.script.errors { self.ui.print(&format!("error: {} {}: {x}", m.name, m.version)) }
            self.ui.print(&format!("error: the build script of {} {} failed ({})\n{}{}", m.name, m.version, r.status, text, String::from_utf8_lossy(&r.stderr)));
            let _ = fs::remove_dir_all(&dir);
            return Ok(None)
        }
        fs::write(dir.join("stdout"), &text)?;
        if p.source.is_none() { fs::write(dir.join("info"), json!({"name": m.name, "ident": self.homes[i], "dir": m.dir}).to_string())? }
        fs::write(dir.join("ok"), "")?;
        let mut files: Vec<PathBuf> = o.script.files.iter().map(|f| m.dir.join(f)).collect();
        // It didn't say what it reads: then it's everything in the crate, unless that can't change.
        if files.is_empty() && o.script.watch.is_empty() && p.source.is_none() { files.push(m.dir.clone()) }
        // If it did the same before, here or in another folder, that one stays in use, and nothing that depends on it has to be
        // made again. What it wants to be run again for doesn't change what it did.
        let did: Vec<_> = text.lines().filter(|l| !l.trim_start_matches("cargo:").trim_start_matches(':').starts_with("rerun-if-")).collect();
        let last = root().join("scripts").join(hash(&format!("{} {} {}", self.idents[i], did.join("\n").replace(&dir.display().to_string(), "."), hash_path(&dir.join("run")))));
        let o = match fs::read_to_string(&last).ok().filter(|l| *l != id && store::dir(l).join("ok").exists()) {
            Some(l) => { fs::remove_dir_all(&dir)?; load(&l, &text.replace(&dir.display().to_string(), &store::dir(&l).display().to_string())) }
            _ => { write_atomic(&last, id.as_bytes())?; o }
        };
        // It may name a file that isn't there and read another one. Then nothing tells when to run it again, so it's always, as
        // cargo does. What it makes is compared above, so nothing else is made again for it. Crates from a registry can't change.
        if p.source.is_some() || files.iter().all(|f| f.exists()) { store::record(&base, &o.id, &files, &o.script.watch, &set, start, None)?; }
        self.state.lock().unwrap().times.insert(self.idents[i].clone(), clock.elapsed().as_secs_f64());
        Ok(Some(o))
    }

    fn warn(&self, i: usize, s: &Script) {
        let p = &self.g.pkgs[self.g.units[i].key.pkg];
        if p.source.is_none() { for w in &s.warnings { self.ui.print(&format!("warning: {} {}: {w}", p.manifest.name, p.manifest.version)) } }
    }
}

/// For editors. If nobody reads it anymore, that's no reason to stop.
fn say(v: &Value) { let _ = writeln!(std::io::stdout().lock(), "{v}"); }

struct Slot<'a>(&'a Exec<'a>, #[allow(dead_code)] jobserver::Acquired);
impl Drop for Slot<'_> { fn drop(&mut self) { if let Ok(mut s) = self.0.state.lock() { s.running -= 1 } } }

fn copy(from: &Path, to: &Path) -> Result<()> {
    if !from.is_dir() { let _ = fs::remove_file(to); fs::copy(from, to)?; return Ok(()) }
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)?.flatten() { copy(&e.path(), &to.join(e.file_name()))? }
    Ok(())
}

fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() { if c == '\x1b' { for c in it.by_ref() { if c.is_ascii_alphabetic() { break } } } else { out.push(c) } }
    out
}

/// The files and variables rustc read. A crate from a registry can't change, so its own files are left out.
fn read_deps(p: &Path, cwd: &Path, fixed: bool) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let (mut files, mut vars) = (BTreeSet::new(), vec![]);
    let home = config::cargo_home();
    for l in fs::read_to_string(p)?.lines() {
        if let Some(v) = l.strip_prefix("# env-dep:") { vars.push(v.split('=').next().unwrap_or(v).to_owned()); continue }
        if l.starts_with('#') { continue }
        let Some((_, list)) = l.split_once(": ") else { continue };
        for f in list.replace("\\ ", "\0").split_whitespace() {
            let f = cwd.join(f.replace('\0', " "));
            if (fixed && f.starts_with(cwd)) || f.starts_with(home.join("registry")) || f.starts_with(root()) { continue }
            files.insert(f);
        }
    }
    vars.retain(|v| v != "OUT_DIR");
    Ok((files.into_iter().collect(), vars))
}

pub fn parse_script(text: &str, out: &Path) -> Script {
    let mut s = Script { dir: Some(out.into()), ..Default::default() };
    for l in text.lines() {
        let Some((new, l)) = l.strip_prefix("cargo::").map(|l| (true, l)).or(l.strip_prefix("cargo:").map(|l| (false, l))) else { continue };
        let Some((k, v)) = l.split_once('=') else { continue };
        let v = v.trim_end().to_owned();
        let pair = |v: &str| v.split_once('=').map(|(a, b)| (a.to_owned(), b.to_owned()));
        match k {
            "rustc-cfg" => s.cfgs.push(v),
            "rustc-check-cfg" => s.checks.push(v),
            "rustc-env" => s.envs.extend(pair(&v)),
            "rustc-link-lib" => s.libs.push(v),
            "rustc-link-search" => s.search.push(v),
            "rustc-flags" => { let mut w = v.split_whitespace(); while let Some(x) = w.next() { let (f, rest) = x.split_at(x.len().min(2)); let val = if rest.is_empty() { w.next().unwrap_or_default() } else { rest }; match f { "-l" => s.libs.push(val.into()), "-L" => s.search.push(val.into()), _ => {} } } }
            "rustc-link-arg" => s.args.push(("".into(), v)),
            "rustc-link-arg-bins" => s.args.push(("bins".into(), v)),
            "rustc-link-arg-examples" => s.args.push(("examples".into(), v)),
            "rustc-link-arg-cdylib" | "rustc-cdylib-link-arg" => s.args.push(("cdylib".into(), v)),
            "rustc-link-arg-bin" => s.args.extend(pair(&v).map(|(b, a)| (format!("bin={b}"), a))),
            "rustc-link-arg-tests" | "rustc-link-arg-benches" => {}
            "warning" => s.warnings.push(v),
            "error" if new => s.errors.push(v),
            "rerun-if-changed" => s.files.push(v),
            "rerun-if-env-changed" => s.watch.push(v),
            "metadata" if new => s.meta.extend(pair(&v)),
            _ if !new => s.meta.push((k.into(), v)),
            _ => {}
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scripts() {
        let s = parse_script("hi\ncargo:rustc-cfg=a\ncargo::metadata=x=1\ncargo:include=/y\ncargo:rustc-flags=-l z -L/q\ncargo::rustc-link-arg-bin=b=-s\n", Path::new("/o"));
        assert_eq!((s.cfgs, s.libs, s.search), (vec!["a".to_owned()], vec!["z".to_owned()], vec!["/q".to_owned()]));
        assert_eq!(s.meta, [("x".to_owned(), "1".to_owned()), ("include".to_owned(), "/y".to_owned())]);
        assert_eq!(s.args, [("bin=b".to_owned(), "-s".to_owned())]);
    }
    #[test]
    fn colors() { assert_eq!(plain("\x1b[1m\x1b[38;5;9merror\x1b[0m: x"), "error: x") }
}
