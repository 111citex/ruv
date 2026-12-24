//! What a build looks like. Finished crates scroll up, running ones stay at the bottom and move.
//!
//! All of it can be changed under `[appearance]`, in `ruv-config.toml` next to the project or `~/.config/ruv/config.toml`:
//!
//! ```toml
//! [appearance]
//! theme = "lagoon"          # lagoon, dusk, moss, ember, mono
//! spinner = "braille"     # braille, dot, line, or your own: ["a", "b"]
//! speed = 80              # milliseconds per frame
//! done = "●"
//! failed = "●"
//! gradient = true
//! finished = true         # keep a line for every finished crate
//! running = 8             # how many running crates to show at most
//! [appearance.colors]     # any of these over the theme's
//! from = "#4a86b8"        # the gradient moves between these two
//! to = "#6fcfc9"
//! ok = "#5fc2a6"
//! error = "#e67f86"
//! dim = "#7f8ea3"
//! ```
use crate::manifest;
use std::{env, io::{IsTerminal, Write}, path::Path, sync::Mutex, time::{Duration, Instant}};
use toml::Table;

type Rgb = (u8, u8, u8);
#[derive(Clone, Copy, PartialEq)]
enum Depth { None, Few, Full }

struct Look { frames: Vec<String>, speed: u64, done: String, failed: String, gradient: bool, finished: bool, running: usize, from: Rgb, to: Rgb, ok: Rgb, error: Rgb, dim: Rgb }

struct Row { id: usize, verb: String, name: String, version: String, since: Instant, shown: bool }

struct Live { rows: Vec<Row>, drawn: usize, done: usize }

pub struct Ui { look: Look, depth: Depth, live: bool, quiet: bool, start: Instant, state: Mutex<Live> }

fn hex(s: &str) -> Option<Rgb> {
    let s = s.strip_prefix('#').filter(|s| s.len() == 6 && s.is_ascii())?;
    let n = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).ok();
    Some((n(0)?, n(2)?, n(4)?))
}

fn look(project: &Path) -> Look {
    let home = env::var_os("XDG_CONFIG_HOME").map(Into::into).unwrap_or_else(|| Path::new(&env::var_os("HOME").unwrap_or_default()).join(".config"));
    // The project's comes last, so it wins.
    let files: Vec<Table> = [home.join("ruv/config.toml"), project.join("ruv-config.toml")].iter().filter(|p| p.is_file()).filter_map(|p| match manifest::read(p) {
        Ok(t) => t.get("appearance")?.as_table().cloned(),
        Err(e) => { eprintln!("warning: {e:#}"); None }
    }).collect();
    let get = |k: &str| files.iter().rev().find_map(|t| t.get(k));
    let text = |k: &str, or: &str| get(k).and_then(|v| v.as_str()).unwrap_or(or).to_owned();
    let theme = match text("theme", "lagoon").as_str() {
        "dusk" => ["#7480e0", "#d3a6ff", "#78d6a3", "#f27d8d", "#838aab"],
        "moss" => ["#4fa58a", "#c3e88d", "#86d993", "#ee8a7d", "#7f8f86"],
        "ember" => ["#d47a5a", "#ffcb8a", "#b7d17c", "#f2726a", "#96867d"],
        "mono" => ["#777777", "#d0d0d0", "#b0b0b0", "#e0e0e0", "#777777"],
        _ => ["#4a86b8", "#6fcfc9", "#5fc2a6", "#e67f86", "#7f8ea3"],
    };
    let color = |i: usize, k: &str| files.iter().rev().find_map(|t| hex(t.get("colors")?.get(k)?.as_str()?)).or_else(|| hex(theme[i])).unwrap_or((128, 128, 128));
    let own = manifest::list(get("spinner"));
    let frames: Vec<String> = if !own.is_empty() { own } else {
        match text("spinner", "braille").as_str() {
            "dot" => ["●", "●", "●", "●", " ", " ", " "].map(String::from).into(),
            "line" => ["|", "/", "-", "\\"].map(String::from).into(),
            _ => ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"].map(String::from).into(),
        }
    };
    let flag = |k: &str| get(k).and_then(|v| v.as_bool()).unwrap_or(true);
    let number = |k: &str, or: i64| get(k).and_then(|v| v.as_integer()).unwrap_or(or).max(1);
    Look { frames, speed: number("speed", 80) as u64, done: text("done", "●"), failed: text("failed", "●"), gradient: flag("gradient"), finished: flag("finished"), running: number("running", 8) as usize,
        from: color(0, "from"), to: color(1, "to"), ok: color(2, "ok"), error: color(3, "error"), dim: color(4, "dim") }
}

/// `6ms`, `1.24s`, `2m 05s`: three digits at most, in the unit that fits.
pub fn time(d: Duration) -> String {
    let n = d.as_nanos();
    match n {
        0..1_000 => format!("{n}ns"),
        1_000..1_000_000 => format!("{}µs", n / 1_000),
        1_000_000..1_000_000_000 => format!("{}ms", n / 1_000_000),
        1_000_000_000..10_000_000_000 => format!("{:.2}s", d.as_secs_f64()),
        10_000_000_000..60_000_000_000 => format!("{:.1}s", d.as_secs_f64()),
        _ => format!("{}m {:02}s", d.as_secs() / 60, d.as_secs() % 60),
    }
}

fn size() -> (usize, usize) {
    let mut w: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &mut w) } == 0 && w.ws_col > 0 && w.ws_row > 0;
    if ok { (w.ws_col as usize, w.ws_row as usize) } else { (80, 24) }
}

fn cut(s: &str, n: usize) -> String { if s.chars().count() <= n { s.into() } else { s.chars().take(n.saturating_sub(1)).chain(['…']).collect() } }

impl Ui {
    /// `start` is when ruv itself started, so the time at the end hides nothing.
    pub fn new(project: &Path, quiet: bool, plain: bool, start: Instant) -> Self {
        let set = |k: &str| env::var(k).unwrap_or_default();
        let tty = std::io::stderr().is_terminal() && set("TERM") != "dumb" && !plain;
        let depth = if !tty || !set("NO_COLOR").is_empty() { Depth::None } else if matches!(set("COLORTERM").as_str(), "truecolor" | "24bit") { Depth::Full } else { Depth::Few };
        Ui { look: look(project), depth, live: tty && !quiet, quiet, start, state: Mutex::new(Live { rows: vec![], drawn: 0, done: 0 }) }
    }

    fn paint(&self, s: &str, (r, g, b): Rgb) -> String {
        match self.depth {
            Depth::None => s.into(),
            Depth::Full => format!("\x1b[38;2;{r};{g};{b}m{s}\x1b[39m"),
            Depth::Few => { let q = |x: u8| (x as u16 * 5 + 127) / 255; format!("\x1b[38;5;{}m{s}\x1b[39m", 16 + 36 * q(r) + 6 * q(g) + q(b)) }
        }
    }

    /// A soft light that travels along the text.
    fn shimmer(&self, s: &str, from: usize) -> String {
        if self.depth != Depth::Full || !self.look.gradient { return self.paint(s, self.look.to) }
        let t = self.start.elapsed().as_secs_f64();
        let (a, b) = (self.look.from, self.look.to);
        s.chars().enumerate().map(|(i, c)| {
            let w = (0.5 + 0.5 * ((from + i) as f64 * 0.22 - t * 3.5).cos()).powi(2);
            let mix = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * w).round() as u8;
            self.paint(&c.to_string(), (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2)))
        }).collect()
    }

    fn line(&self, r: &Row, end: Option<bool>) -> String {
        let l = &self.look;
        match end {
            None => {
                let f = &l.frames[(self.start.elapsed().as_millis() as u64 / l.speed) as usize % l.frames.len()];
                let room = size().0.saturating_sub(4 + r.verb.len() + r.version.len() + f.chars().count());
                format!("{} {} {} {}", self.paint(f, l.to), self.shimmer(&r.verb, 0), self.shimmer(&cut(&r.name, room), r.verb.len() + 1), self.paint(&r.version, l.dim))
            }
            Some(ok) => format!("{} {} {} {} {}", self.paint(if ok { &l.done } else { &l.failed }, if ok { l.ok } else { l.error }), self.paint(&r.verb, l.dim), r.name, self.paint(&r.version, l.dim), self.paint(&time(r.since.elapsed()), if ok { l.from } else { l.error })),
        }
    }

    /// Replaces the moving part: `above` stays, the rest is drawn anew. One write, so it doesn't flicker.
    fn draw(&self, s: &mut Live, above: &str, rows: bool) {
        let mut o = String::from("\x1b[?2026h");
        if s.drawn > 0 { o += &format!("\r\x1b[{}A\x1b[J", s.drawn) }
        o += above;
        s.drawn = 0;
        if rows {
            let max = self.look.running.min(size().1.saturating_sub(3)).max(1);
            let shown: Vec<&Row> = s.rows.iter().filter(|r| r.shown).collect();
            for r in shown.iter().take(max) { o += &self.line(r, None); o.push('\n'); s.drawn += 1 }
            if shown.len() > max { o += &self.paint(&format!("  and {} more\n", shown.len() - max), self.look.dim); s.drawn += 1 }
        }
        o += "\x1b[?2026l";
        let _ = std::io::stderr().lock().write_all(o.as_bytes());
    }

    pub fn begin(&self, id: usize, verb: &str, name: &str, version: &str) {
        self.state.lock().unwrap().rows.push(Row { id, verb: verb.into(), name: name.into(), version: version.into(), since: Instant::now(), shown: true });
    }

    /// `keep`: leave a line behind. A failure always does.
    pub fn end(&self, id: usize, ok: bool, keep: bool) {
        let mut s = self.state.lock().unwrap();
        let Some(i) = s.rows.iter().position(|r| r.id == id) else { return };
        let r = s.rows.remove(i);
        s.done += 1;
        if self.quiet || (ok && (!keep || !self.look.finished)) { return }
        let l = self.line(&r, Some(ok)) + "\n";
        if self.live { self.draw(&mut s, &l, true) } else { let _ = write!(std::io::stderr(), "{l}"); }
    }

    /// Anything else, like warnings, above the moving part.
    pub fn print(&self, text: &str) {
        let nl = if text.ends_with('\n') { "" } else { "\n" };
        let mut s = self.state.lock().unwrap();
        if self.live { self.draw(&mut s, &format!("{text}{nl}"), true) } else { let _ = write!(std::io::stderr(), "{text}{nl}"); }
    }

    pub fn colored(&self) -> bool { self.depth != Depth::None }

    pub fn tick(&self) {
        if !self.live { return }
        let mut s = self.state.lock().unwrap();
        if s.drawn > 0 || !s.rows.is_empty() { self.draw(&mut s, "", true) }
    }
    pub fn frame(&self) -> Duration { Duration::from_millis(self.look.speed.min(50)) }

    pub fn elapsed(&self) -> Duration { self.start.elapsed() }
    /// Takes the moving part away.
    pub fn wipe(&self) { if self.live { let mut s = self.state.lock().unwrap(); s.rows.clear(); self.draw(&mut s, "", false) } }

    pub fn done(&self, what: &str, more: &str, time: &str) {
        eprintln!("{} {what} {} {}", self.paint(&self.look.done, self.look.ok), self.paint(more, self.look.dim), self.paint(time, self.look.to));
    }
    pub fn row(&self, what: &str, more: &str) { eprintln!("  {} {more}", self.paint(&format!("{what:<20}"), self.look.dim)) }
    pub fn bar(&self, part: f64) {
        let n = (part * 24.0).round() as usize;
        eprint!("\r\x1b[K{}{} hold", self.paint(&"━".repeat(n), self.look.to), self.paint(&"─".repeat(24 - n), self.look.dim));
        let _ = std::io::stderr().flush();
    }
    pub fn clear(&self) { eprint!("\r\x1b[K"); let _ = std::io::stderr().flush(); }
    pub fn alert(&self, s: &str) { eprintln!("{} {s}", self.paint(&self.look.failed, self.look.error)) }
    pub fn alert_over(&self, s: &str) { eprint!("\r\x1b[K{} {s}", self.paint(&self.look.failed, self.look.error)); let _ = std::io::stderr().flush(); }

    pub fn finish(&self, ok: bool, built: usize, reused: usize) {
        let mut s = self.state.lock().unwrap();
        s.rows.clear();
        let l = &self.look;
        let text = format!("{} {} {} {}\n", self.paint(if ok { &l.done } else { &l.failed }, if ok { l.ok } else { l.error }), if ok { "Finished" } else { "Failed" },
            self.paint(&format!("{built} built, {reused} reused"), l.dim), self.paint(&time(self.start.elapsed()), l.to));
        if self.live { self.draw(&mut s, if self.quiet { "" } else { &text }, false) } else if !self.quiet { let _ = write!(std::io::stderr(), "{text}"); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn times() {
        let t = |n| time(Duration::from_nanos(n));
        assert_eq!([t(9), t(4_200), t(70_000_000), t(1_239_000_000), t(23_670_000_000), t(125_000_000_000)], ["9ns", "4µs", "70ms", "1.24s", "23.7s", "2m 05s"]);
    }
    #[test]
    fn colors() { assert_eq!((hex("#b9aedc"), hex("b9aedc"), hex("#éé1")), (Some((185, 174, 220)), None, None)) }
}
