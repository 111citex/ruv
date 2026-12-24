//! Picks a version of every crate, and writes `Cargo.lock`.
//!
//! One version for each range that's compatible with itself, as high as everyone who wants it allows. What was locked
//! stays, unless it doesn't fit anymore.
use crate::{graph::Locked, manifest::{Dep, Kind, Manifest}, registry};
use anyhow::{Context, Result, bail};
use semver::{Version, VersionReq};
use std::{collections::{BTreeMap, BTreeSet, HashMap, HashSet}, path::{Path, PathBuf}};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
enum Node { Local(PathBuf), Fixed(usize), Crate(String, Version) }

pub struct Input<'a> { pub members: &'a [PathBuf], pub local: &'a BTreeMap<PathBuf, Manifest>, /** Folders that stand in for crates. */ pub patches: Vec<PathBuf>, pub old: &'a [Locked], /** Manifests of the locked ones from git. */ pub fixed: HashMap<usize, Manifest>, /** Crates that need newer Rust are avoided. */ pub rust: Option<Version>, /** If a condition is true on this computer. */ pub here: &'a (dyn Fn(&str) -> bool + 'a) }

fn range(v: &Version) -> (u64, u64, u64) { if v.major > 0 { (v.major, 0, 0) } else if v.minor > 0 { (0, v.minor, 0) } else { (0, 0, v.patch) } }
type Range = (String, (u64, u64, u64));

struct Run<'a> { i: &'a Input<'a>, chosen: HashMap<Range, Version>, wants: HashMap<Range, Vec<(VersionReq, String)>>, on: HashSet<(Node, String)>, deps: HashSet<(Node, String)>, seen: HashSet<Node>, edges: BTreeMap<Node, BTreeSet<Node>>, /** Not asked about yet. */ missing: BTreeSet<String>, /** Those of the edges that count on this computer. */ here: BTreeMap<Node, BTreeSet<Node>> }

/// Not an error, but a better choice to start again with.
enum Stop { Again(Range, Version), Skip, Error(anyhow::Error) }
impl From<anyhow::Error> for Stop { fn from(e: anyhow::Error) -> Self { Stop::Error(e) } }
type Step<T = ()> = std::result::Result<T, Stop>;

impl Run<'_> {
    fn name(&self, n: &Node) -> String { match n { Node::Local(p) => self.i.local[p].name.clone(), Node::Fixed(i) => self.i.old[*i].name.clone(), Node::Crate(n, v) => format!("{n} {v}") } }

    fn with<T>(&self, n: &Node, f: impl FnOnce(&[Dep], &BTreeMap<String, Vec<String>>) -> T) -> Result<T> {
        Ok(match n {
            Node::Local(p) => { let m = &self.i.local[p]; f(&m.deps, &m.features) }
            Node::Fixed(i) => { let m = &self.i.fixed[i]; f(&m.deps, &m.features) }
            Node::Crate(n, v) => { let r = registry::releases(n)?.context("a crate is gone")?; let r = r.iter().find(|r| r.version == *v).context("a version is gone")?; f(&r.deps, &r.features) }
        })
    }

    fn pick(&mut self, who: &Node, d: &Dep, pins: &HashMap<Range, Version>) -> Step<Node> {
        let req = d.req.as_deref().map(VersionReq::parse).transpose().with_context(|| format!("{}: the version of {}", self.name(who), d.name))?.unwrap_or(VersionReq::STAR);
        if let Some(p) = &d.path { return Ok(Node::Local(p.canonicalize().with_context(|| p.display().to_string())?)) }
        if let Some(g) = &d.git && !matches!(who, Node::Crate(..)) {
            let url = g.trim_end_matches('/').trim_end_matches(".git");
            return match self.i.old.iter().enumerate().find(|(i, l)| l.name == d.package && self.i.fixed.contains_key(i) && l.source.as_deref().is_some_and(|s| s.contains(url))) { Some((i, _)) => Ok(Node::Fixed(i)), None => Err(anyhow::anyhow!("{} is from git, and ruv can't download from there yet", d.package).into()) }
        }
        if let Some(p) = self.i.patches.iter().find(|p| self.i.local.get(*p).is_some_and(|m| m.name == d.package && Version::parse(&m.version).is_ok_and(|v| req.matches(&v)))) { return Ok(Node::Local(p.clone())) }
        // Go on without it, to find out what else is missing, and ask for all of that at once.
        if !registry::is_known(&d.package) { self.missing.insert(d.package.clone()); return Err(Stop::Skip) }
        let all = registry::releases(&d.package)?.with_context(|| format!("{} needs {}, which isn't on crates.io", self.name(who), d.package))?;
        let locked: Vec<&Version> = self.i.old.iter().filter(|l| l.name == d.package && l.source.as_deref() == Some(registry::SOURCE)).filter_map(|l| all.iter().map(|r| &r.version).find(|v| v.to_string() == l.version)).collect();
        let fits: Vec<&registry::Release> = all.iter().filter(|r| req.matches(&r.version) && (!r.yanked || locked.contains(&&r.version))).collect();
        if fits.is_empty() { return Err(anyhow::anyhow!("{} needs {} {req}, and there's no such version", self.name(who), d.package).into()) }
        let key = |v: &Version| (d.package.clone(), range(v));
        let old_enough = |r: &registry::Release| match (&r.rust, &self.i.rust) { (Some(a), Some(b)) => a <= b, _ => true };
        let best = |f: &dyn Fn(&registry::Release) -> bool| fits.iter().rev().find(|r| f(r) && old_enough(r)).or_else(|| fits.iter().rev().find(|r| f(r))).map(|r| r.version.clone());
        // What this very crate was locked to comes first, others may be locked to another one that would fit too.
        let me = match who { Node::Local(p) => (self.i.local[p].name.clone(), self.i.local[p].version.clone()), Node::Fixed(i) => (self.i.old[*i].name.clone(), self.i.old[*i].version.clone()), Node::Crate(n, v) => (n.clone(), v.to_string()) };
        let before: Vec<&str> = self.i.old.iter().find(|l| (&l.name, &l.version) == (&me.0, &me.1)).into_iter().flat_map(|l| &l.deps).filter_map(|x| { let mut w = x.split(' '); (w.next() == Some(d.package.as_str())).then(|| w.next().unwrap_or("")) }).collect();
        let free = |v: &Version| [&self.chosen, pins].iter().all(|m| m.get(&key(v)).is_none_or(|c| c == v));
        let mine = |r: &registry::Release| locked.contains(&&r.version) && before.iter().any(|b| b.is_empty() || *b == r.version.to_string()) && free(&r.version);
        // One that's already in is better than a second one.
        let v = best(&mine).or_else(|| best(&|r| self.chosen.get(&key(&r.version)) == Some(&r.version))).or_else(|| best(&|r| pins.get(&key(&r.version)) == Some(&r.version))).or_else(|| best(&|r| locked.contains(&&r.version)))
            .or_else(|| best(&|r| !self.chosen.contains_key(&key(&r.version)))).unwrap_or_else(|| fits.last().unwrap().version.clone());
        let k = key(&v);
        let asks = self.name(who);
        self.wants.entry(k.clone()).or_default().push((req.clone(), asks));
        if let Some(c) = self.chosen.get(&k) && *c != v {
            // Two of them want different ones of the same range. There has to be one that's right for all.
            let w = &self.wants[&k];
            let ok = |r: &&registry::Release| range(&r.version) == k.1 && (!r.yanked || locked.contains(&&r.version)) && w.iter().all(|(q, _)| q.matches(&r.version));
            return Err(match all.iter().rev().filter(ok).find(|r| old_enough(r)).or_else(|| all.iter().rev().find(ok)) {
                Some(r) => Stop::Again(k, r.version.clone()),
                None => anyhow::anyhow!("nothing fits everyone who needs {}: {}", d.package, w.iter().map(|(q, n)| format!("{n} wants {q}")).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")).into(),
            })
        }
        self.chosen.insert(k, v.clone());
        Ok(Node::Crate(d.package.clone(), v))
    }

    fn visit(&mut self, n: &Node, pins: &HashMap<Range, Version>) -> Step {
        if !self.seen.insert(n.clone()) { return Ok(()) }
        self.edges.entry(n.clone()).or_default();
        let member = matches!(n, Node::Local(p) if self.i.members.contains(p));
        for d in self.with(n, |d, _| d.iter().filter(|d| !d.optional && (member || d.kind != Kind::Dev)).cloned().collect::<Vec<_>>())? { self.follow(n, &d, pins)? }
        Ok(())
    }
    fn follow(&mut self, n: &Node, d: &Dep, pins: &HashMap<Range, Version>) -> Step {
        let to = match self.pick(n, d, pins) { Err(Stop::Skip) => return Ok(()), r => r? };
        self.edges.entry(n.clone()).or_default().insert(to.clone());
        if d.kind != Kind::Dev && d.target.as_ref().is_none_or(|t| (self.i.here)(t)) { self.here.entry(n.clone()).or_default().insert(to.clone()); }
        self.visit(&to, pins)?;
        if d.default { self.feature(&to, "default", n, pins)? }
        for f in &d.features { self.value(&to, f, n, pins)? }
        Ok(())
    }
    fn feature(&mut self, n: &Node, f: &str, who: &Node, pins: &HashMap<Range, Version>) -> Step {
        let Some(l) = self.with(n, |_, m| m.get(f).cloned())? else {
            if f == "default" { return Ok(()) }
            return Err(anyhow::anyhow!("{} wants the feature `{f}` of {}, which it doesn't have", self.name(who), self.name(n)).into())
        };
        if !self.on.insert((n.clone(), f.into())) { return Ok(()) }
        for v in l { self.value(n, &v, n, pins)? }
        Ok(())
    }
    fn value(&mut self, n: &Node, v: &str, who: &Node, pins: &HashMap<Range, Version>) -> Step {
        if let Some(d) = v.strip_prefix("dep:") { return self.enable(n, d, None, pins) }
        let Some((d, f)) = v.split_once('/') else { return self.feature(n, v, who, pins) };
        // Even for `d?/f`: cargo locks it either way, and a lock file should be the same from both.
        let (d, weak) = d.strip_suffix('?').map_or((d, false), |d| (d, true));
        self.enable(n, d, Some(f), pins)?;
        if !weak && self.with(n, |x, m| x.iter().any(|x| x.name == d && x.optional) && m.contains_key(d))? { self.feature(n, d, who, pins)? }
        Ok(())
    }
    fn enable(&mut self, n: &Node, name: &str, feature: Option<&str>, pins: &HashMap<Range, Version>) -> Step {
        let member = matches!(n, Node::Local(p) if self.i.members.contains(p));
        for d in self.with(n, |d, _| d.iter().filter(|d| d.name == name && (member || d.kind != Kind::Dev)).cloned().collect::<Vec<_>>())? {
            if d.optional && self.deps.insert((n.clone(), name.into())) { }
            self.follow(n, &d, pins)?;
            if let Some(f) = feature { match self.pick(n, &d, pins) { Err(Stop::Skip) => {} r => { let to = r?; self.value(&to, f, n, pins)? } } }
        }
        Ok(())
    }
}

pub fn resolve(i: &Input) -> Result<Vec<Locked>> {
    // Ask for what will likely be needed all at once. One after another would be slow.
    let first = i.local.values().flat_map(|m| m.deps.iter().filter(|d| d.path.is_none() && d.git.is_none()).map(|d| d.package.clone())).collect::<BTreeSet<_>>().into_iter().chain(i.old.iter().filter(|l| l.source.as_deref() == Some(registry::SOURCE)).map(|l| l.name.clone())).collect::<BTreeSet<_>>();
    registry::ask(first.into_iter().collect());

    let mut pins: HashMap<Range, Version> = HashMap::new();
    let mut tries = 0;
    while tries < 500 {
        let then = registry::news();
        let mut r = Run { i, chosen: HashMap::new(), wants: HashMap::new(), on: HashSet::new(), deps: HashSet::new(), seen: HashSet::new(), edges: BTreeMap::new(), missing: BTreeSet::new(), here: BTreeMap::new() };
        let go = |r: &mut Run| -> Step {
            for m in i.members {
                let n = Node::Local(m.clone());
                r.visit(&n, &pins)?;
                for f in i.local[m].features.keys() { r.feature(&n, f, &n, &pins)? }
            }
            Ok(())
        };
        let done = go(&mut r);
        // Whatever came out of it, it was without these.
        if !r.missing.is_empty() {
            registry::ask(r.missing.iter().cloned().collect());
            // What's needed so far will hardly change anymore, so it can be on its way.
            let (mut seen, mut todo) = (BTreeSet::new(), i.members.iter().map(|m| Node::Local(m.clone())).collect::<Vec<_>>());
            while let Some(n) = todo.pop() { if seen.insert(n.clone()) { todo.extend(r.here.get(&n).into_iter().flatten().cloned()) } }
            registry::start(seen.iter().filter_map(|n| { let Node::Crate(n, v) = n else { return None }; Some((n.clone(), v.to_string(), registry::releases(n).ok()??.iter().find(|r| r.version == *v)?.checksum.clone())) }));
            registry::wait(then)?;
            // More often comes in together.
            std::thread::sleep(std::time::Duration::from_millis(5));
            continue
        }
        tries += 1;
        match done {
            Ok(()) => return finish(i, &r),
            Err(Stop::Again(k, v)) => { pins.insert(k, v); }
            Err(Stop::Skip) => {}
            Err(Stop::Error(e)) => return Err(e),
        }
    }
    bail!("the versions of the dependencies keep contradicting each other")
}

fn finish(i: &Input, r: &Run) -> Result<Vec<Locked>> {
    let of = |n: &Node| -> Result<Locked> { Ok(match n {
        Node::Local(p) => { let m = &i.local[p]; Locked { name: m.name.clone(), version: m.version.clone(), source: None, checksum: None, deps: vec![] } }
        Node::Fixed(x) => Locked { deps: vec![], ..i.old[*x].clone() },
        Node::Crate(n, v) => Locked { name: n.clone(), version: v.to_string(), source: Some(registry::SOURCE.into()), checksum: Some(registry::releases(n)?.and_then(|r| r.iter().find(|r| r.version == *v).map(|r| r.checksum.clone())).context("a version is gone")?), deps: vec![] },
    }) };
    let nodes: BTreeMap<&Node, Locked> = r.edges.keys().map(|n| Ok((n, of(n)?))).collect::<Result<_>>()?;
    let label = |l: &Locked| {
        let same: Vec<_> = nodes.values().filter(|x| x.name == l.name).collect();
        if same.len() == 1 { l.name.clone() } else if same.iter().filter(|x| x.version == l.version).count() == 1 { format!("{} {}", l.name, l.version) }
        else { l.source.as_ref().map_or(format!("{} {}", l.name, l.version), |s| format!("{} {} ({})", l.name, l.version, s.split('#').next().unwrap_or(s))) }
    };
    let mut out: Vec<Locked> = r.edges.iter().map(|(n, to)| {
        let mut to: Vec<&Locked> = to.iter().map(|t| &nodes[t]).collect();
        to.sort_by_key(|l| (l.name.clone(), Version::parse(&l.version).ok()));
        Locked { deps: to.into_iter().map(label).collect(), ..nodes[n].clone() }
    }).collect();
    out.sort_by_key(|l| (l.name.clone(), Version::parse(&l.version).ok(), l.source.as_deref().is_some_and(|s| s.starts_with("git")), l.source.clone()));
    Ok(out)
}

pub fn write(lock: &[Locked], old: &str) -> String {
    let version = old.lines().find_map(|l| l.strip_prefix("version = ")?.trim().parse::<u32>().ok()).filter(|v| *v >= 3).unwrap_or(4);
    let mut s = format!("# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = {version}\n");
    for l in lock {
        s += &format!("\n[[package]]\nname = \"{}\"\nversion = \"{}\"\n", l.name, l.version);
        if let Some(x) = &l.source { s += &format!("source = \"{x}\"\n") }
        if let Some(x) = &l.checksum { s += &format!("checksum = \"{x}\"\n") }
        if !l.deps.is_empty() { s += "dependencies = [\n"; for d in &l.deps { s += &format!(" \"{d}\",\n") } s += "]\n" }
    }
    // Patches nobody uses are noted at the end.
    if let Some(i) = old.find("\n[[patch.unused]]") { s += &old[i..] }
    s
}

pub fn patches(ws: &Path, t: &toml::Table) -> Vec<PathBuf> {
    t.get("patch").and_then(|p| p.as_table()).into_iter().flatten().filter_map(|(_, v)| v.as_table()).flatten().filter_map(|(_, v)| ws.join(v.get("path")?.as_str()?).canonicalize().ok()).collect()
}
