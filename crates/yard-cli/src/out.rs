//! Output: results on standard output, as a table for people or as the API's JSON as it came;
//! progress on standard error. Colour only on a terminal, and never with `NO_COLOR` set.

use std::io::{IsTerminal, Write};

use clap::ValueEnum;
use yard_types::{Phase, TaskPhase, Time};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// Columns for people.
    Table,
    /// The API's answer, exactly as it came.
    Json,
}

#[derive(Clone, Copy)]
pub struct Out {
    pub format: Format,
    color_out: bool,
    color_err: bool,
}

#[derive(Clone, Copy)]
pub enum Style {
    Good,
    Busy,
    Waiting,
    Quiet,
    Bad,
    Bold,
}

fn color_allowed() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()) && std::env::var("TERM").map_or(true, |t| t != "dumb")
}

impl Out {
    pub fn new(format: Format) -> Self {
        let allowed = color_allowed();
        Out { format, color_out: allowed && std::io::stdout().is_terminal(), color_err: allowed && std::io::stderr().is_terminal() }
    }

    pub fn json(&self) -> bool {
        self.format == Format::Json
    }

    /// The API's bytes as they came, ending with a newline.
    pub fn raw(&self, raw: &[u8]) {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(raw);
        if !raw.ends_with(b"\n") {
            let _ = o.write_all(b"\n");
        }
        let _ = o.flush();
    }

    pub fn line(&self, s: impl AsRef<str>) {
        let mut o = std::io::stdout().lock();
        let _ = writeln!(o, "{}", s.as_ref());
        let _ = o.flush();
    }

    /// A line of progress, on standard error.
    pub fn progress(&self, s: impl AsRef<str>) {
        eprintln!("{}", s.as_ref());
    }

    pub fn paint(&self, s: &str, style: Style) -> String {
        paint(self.color_out, s, style)
    }

    pub fn paint_err(&self, s: &str, style: Style) -> String {
        paint(self.color_err, s, style)
    }

    /// Columns, each as wide as its widest cell. The last column isn't padded.
    pub fn table(&self, header: &[&str], rows: &[Vec<String>]) {
        write_table(&mut std::io::stdout().lock(), self.color_out, header, rows);
    }

    /// The same, on standard error: a table that comes with an error.
    pub fn table_err(&self, header: &[&str], rows: &[Vec<String>]) {
        write_table(&mut std::io::stderr().lock(), self.color_err, header, rows);
    }

    /// `key  value` lines, for one thing.
    pub fn fields(&self, fields: &[(&str, String)]) {
        let w = fields.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
        let mut o = std::io::stdout().lock();
        for (k, v) in fields.iter().filter(|(_, v)| !v.is_empty()) {
            let _ = writeln!(o, "{}  {v}", paint(self.color_out, &format!("{k:<w$}"), Style::Bold));
        }
        let _ = o.flush();
    }

    pub fn phase(&self, p: Phase) -> String {
        self.paint(p.as_str(), phase_style(p))
    }

    pub fn task_phase(&self, p: TaskPhase) -> String {
        self.paint(p.as_str(), task_style(p))
    }
}

fn pad_row(cells: &[String], widths: &[usize]) -> String {
    let mut line = String::new();
    for (i, c) in cells.iter().enumerate() {
        if i + 1 < cells.len() {
            line.push_str(c);
            line.push_str(&" ".repeat(widths[i].saturating_sub(visible_len(c)) + 2));
        } else {
            line.push_str(c);
        }
    }
    line.trim_end().to_string()
}

/// The width a cell shows at: its characters, less any colour codes.
fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut in_escape = false;
    for c in s.chars() {
        match (in_escape, c) {
            (false, '\x1b') => in_escape = true,
            (true, 'm') => in_escape = false,
            (true, _) => {}
            (false, _) => n += 1,
        }
    }
    n
}

fn paint(on: bool, s: &str, style: Style) -> String {
    if !on {
        return s.to_string();
    }
    let code = match style {
        Style::Good => "32",
        Style::Busy => "33",
        Style::Waiting => "36",
        Style::Quiet => "2",
        Style::Bad => "31",
        Style::Bold => "1",
    };
    format!("\x1b[{code}m{s}\x1b[0m")
}

pub fn phase_style(p: Phase) -> Style {
    match p {
        Phase::Ready => Style::Good,
        Phase::Queued | Phase::Starting => Style::Busy,
        Phase::Paused | Phase::Released => Style::Quiet,
        Phase::Failed | Phase::Deleted => Style::Bad,
    }
}

pub fn task_style(p: TaskPhase) -> Style {
    match p {
        TaskPhase::Done => Style::Good,
        TaskPhase::Queued | TaskPhase::Starting | TaskPhase::Delivered | TaskPhase::Working => Style::Busy,
        TaskPhase::Waiting => Style::Waiting,
        TaskPhase::Failed | TaskPhase::Canceled => Style::Bad,
    }
}

/// How long ago, in one unit: `45s`, `12m`, `3h`, `6d`.
pub fn ago(t: Time) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    short(now.saturating_sub(t.0.as_second()).max(0) as u64)
}

/// Seconds as one unit: `45s`, `12m`, `3h`, `6d`.
pub fn short(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s}s"),
        s if s < 7200 => format!("{}m", s / 60),
        s if s < 172_800 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// `1.4s`, `2m10s`: how long something took.
pub fn took(d: std::time::Duration) -> String {
    let s = d.as_secs();
    if s < 60 { format!("{:.1}s", d.as_secs_f64()) } else { format!("{}m{:02}s", s / 60, s % 60) }
}

fn write_table(o: &mut dyn Write, color: bool, header: &[&str], rows: &[Vec<String>]) {
    let n = header.len();
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(n) {
            widths[i] = widths[i].max(visible_len(c));
        }
    }
    let head: Vec<String> = header.iter().map(|h| paint(color, h, Style::Bold)).collect();
    let _ = writeln!(o, "{}", pad_row(&head, &widths));
    for r in rows {
        let _ = writeln!(o, "{}", pad_row(r, &widths));
    }
    let _ = o.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up_past_colour() {
        assert_eq!(visible_len("\x1b[32mready\x1b[0m"), 5);
        assert_eq!(pad_row(&["a".into(), "\x1b[1mbb\x1b[0m".into(), "c".into()], &[3, 2, 1]), "a    \x1b[1mbb\x1b[0m  c");
        assert_eq!(short(59), "59s");
        assert_eq!(short(3600), "60m");
        assert_eq!(short(90_000), "25h");
        assert_eq!(short(200_000), "2d");
    }
}
