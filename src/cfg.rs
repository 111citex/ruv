//! `cfg(...)` conditions, against what `rustc --print cfg` says.
use anyhow::{Result, bail};

/// `key` is a target like `x86_64-unknown-linux-gnu`, or `cfg(...)`.
pub fn matches(key: &str, host: &str, cfg: &[String]) -> Result<bool> {
    let Some(s) = key.trim().strip_prefix("cfg(").and_then(|s| s.strip_suffix(')')) else { return Ok(key == host) };
    let mut p = P { s, cfg };
    let v = p.expr()?;
    p.ws();
    if !p.s.is_empty() { bail!("can't read the condition {key}") }
    Ok(v)
}

struct P<'a> { s: &'a str, cfg: &'a [String] }

impl P<'_> {
    fn ws(&mut self) { self.s = self.s.trim_start() }
    fn eat(&mut self, c: char) -> bool {
        self.ws();
        let r = self.s.strip_prefix(c);
        if let Some(r) = r { self.s = r }
        r.is_some()
    }
    fn expr(&mut self) -> Result<bool> {
        self.ws();
        let n = self.s.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(self.s.len());
        let (word, rest) = self.s.split_at(n);
        if word.is_empty() { bail!("can't read the condition at `{}`", self.s) }
        self.s = rest;
        if self.eat('(') {
            let mut v = vec![];
            while !self.eat(')') {
                v.push(self.expr()?);
                if !self.eat(',') && !self.s.trim_start().starts_with(')') { bail!("can't read the condition at `{}`", self.s) }
            }
            return Ok(match word {
                "all" => v.iter().all(|x| *x),
                "any" => v.iter().any(|x| *x),
                "not" if v.len() == 1 => !v[0],
                _ => bail!("unknown condition `{word}`"),
            });
        }
        if self.eat('=') {
            self.ws();
            let Some((val, rest)) = self.s.strip_prefix('"').and_then(|s| s.split_once('"')) else { bail!("expected a quoted value at `{}`", self.s) };
            self.s = rest;
            let want = format!("{word}=\"{val}\"");
            return Ok(self.cfg.iter().any(|c| *c == want));
        }
        Ok(match word { "true" => true, "false" => false, _ => self.cfg.iter().any(|c| c == word) })
    }
}

#[cfg(test)]
mod tests {
    use super::matches;
    #[test]
    fn conditions() {
        let cfg: Vec<String> = ["unix", "target_os=\"linux\""].map(String::from).into();
        let m = |s| matches(s, "x86_64-unknown-linux-gnu", &cfg).unwrap();
        assert!(m("cfg(unix)") && m("x86_64-unknown-linux-gnu") && m("cfg(all())"));
        assert!(m("cfg(all(unix, not(target_os = \"macos\"),))"));
        assert!(!m("cfg(any(windows, target_os = \"macos\"))") && !m("cfg(any())"));
        assert!(matches("cfg(unix", "x", &cfg).is_ok_and(|v| !v));
        assert!(matches("cfg(all(unix)", "x", &cfg).is_err());
    }
}
