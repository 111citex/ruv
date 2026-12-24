//! `.cargo/config.toml` files, merged as cargo does: the closest folder wins, lists are joined.
use anyhow::{Context, Result};
use std::{env, fs, path::{Path, PathBuf}};
use toml::{Table, Value};

pub fn cargo_home() -> PathBuf {
    env::var_os("CARGO_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env::var_os("HOME").expect("HOME is not set")).join(".cargo"))
}

/// Fills in what `near` doesn't have from `far`.
fn merge(near: &mut Table, far: Table) {
    for (k, v) in far {
        match (near.get_mut(&k), v) {
            (Some(Value::Table(a)), Value::Table(b)) => merge(a, b),
            (Some(Value::Array(a)), Value::Array(mut b)) => { b.append(a); *a = b }
            (Some(_), _) => {}
            (None, v) => { near.insert(k, v); }
        }
    }
}

pub fn load(cwd: &Path) -> Result<Table> {
    let mut dirs: Vec<PathBuf> = cwd.ancestors().map(|d| d.join(".cargo")).collect();
    if !dirs.contains(&cargo_home()) { dirs.push(cargo_home()) }
    let mut out = Table::new();
    for d in dirs {
        let Some(p) = ["config", "config.toml"].iter().map(|f| d.join(f)).find(|p| p.is_file()) else { continue };
        merge(&mut out, fs::read_to_string(&p)?.parse().with_context(|| format!("reading {}", p.display()))?);
    }
    Ok(out)
}

/// ruv's own settings: the project's `ruv-config.toml` over `~/.config/ruv/config.toml`.
pub fn ours(project: &Path) -> Table {
    let home = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".config"));
    let mut out = Table::new();
    for p in [project.join("ruv-config.toml"), home.join("ruv/config.toml")] {
        if let Some(t) = fs::read_to_string(p).ok().and_then(|s| s.parse().ok()) { merge(&mut out, t) }
    }
    out
}
