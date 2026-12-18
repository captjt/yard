//! scripted: a stand-in agent for Yard's conformance suite on the local kind cluster. Test only:
//! it's in the `yard-fixture` image, never in an image Yard ships.
//!
//! Run in a Rex pane as a task's agent, it draws a screen deckhand reads as an agent's (an input
//! box under a rule), takes a pasted prompt and Enter, and reports its state to Rex with the
//! program status protocol (OSC 7501), as a real agent does. It does nothing by itself: a test
//! moves it from step to step.
//!
//!   scripted                          the agent, for the task in $YARD_TASK
//!   scripted --resume TASK            the agent again, as Rex brings it back after a restart
//!   scripted ctl TASK STEP            asks the task's agent to take a step, and waits until it has
//!
//! Steps:
//!
//!   working     at work: status `working`, "esc to interrupt" on screen
//!   child       at work, with a program of its own running (`sleep`, in its process group, as
//!               an agent's tool would be), until its next step
//!   front       at work, with a program of its own that has the terminal (`sleep`, in a process
//!               group of its own that it makes the terminal's foreground, as a shell's job or a
//!               pager would), until its next step: meanwhile the agent reads no keys
//!   waiting     waiting on a person: status `blocked`, a dialog on screen
//!   idle        the turn over, back at an empty prompt: status `done` after a turn, else `idle`
//!   error       stopped with an error: status `error`
//!   commit      an empty commit in its directory (a task's worktree, on its branch)
//!   survives    tells Rex how to resume it (OSC 7577), so a restart brings it back where it was
//!   forgotten   takes that back
//!   prompts     (ctl only) prints how many prompts it has taken
//!
//! Escape or Ctrl-C interrupts it: back at the prompt, status `idle`. Ctrl-D at an empty prompt
//! quits. Taking a prompt, it reports `idle` again (a fresh report, as a real agent's turn
//! starting would be), and does nothing more until told.
//!
//! Its files are under ~/.yard/scripted/TASK/: `ctl` (the last step asked, numbered), `ack` (the
//! last number taken, and how it went), `state` (its step, for a resume) and `prompts` (a line per
//! prompt taken, with its length: never its text). A test that cuts a delivery short holds it
//! with a file `hold` there, made before the task starts: `start` keeps its prompt from showing
//! (deckhand waits to type), and `slow N` takes keys N seconds after they come (deckhand's
//! typing takes that long). Removing the file lets it go.

use std::{
    collections::VecDeque,
    fs,
    io::{Read as _, Write as _},
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use sha2::{Digest as _, Sha256};

const APP: &str = "scripted";
/// How long `ctl` waits for the agent to take a step.
const CTL_WAIT: Duration = Duration::from_secs(10);

/// A test's hold on the agent: see the file `hold` above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    No,
    Start,
    Slow(Duration),
}

impl Hold {
    fn parse(s: &str) -> Hold {
        let mut w = s.split_whitespace();
        match (w.next(), w.next().and_then(|n| n.parse::<u64>().ok())) {
            (Some("start"), _) => Hold::Start,
            (Some("slow"), Some(n)) => Hold::Slow(Duration::from_secs(n.min(600))),
            _ => Hold::No,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Ready,
    Working,
    Waiting,
    Error,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Step::Ready => "ready",
            Step::Working => "working",
            Step::Waiting => "waiting",
            Step::Error => "error",
        }
    }

    fn parse(s: &str) -> Option<Step> {
        [Step::Ready, Step::Working, Step::Waiting, Step::Error].into_iter().find(|x| x.name() == s)
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["ctl", task, step] => ctl(task, step),
        ["--resume", task] => Agent::run(task, true),
        [] => match std::env::var("YARD_TASK") {
            Ok(task) => Agent::run(&task, false),
            Err(_) => Err("no task: run as a task's agent (YARD_TASK set), or `scripted ctl TASK STEP`".into()),
        },
        _ => Err("usage: scripted | scripted --resume TASK | scripted ctl TASK STEP".into()),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("scripted: {e}");
            ExitCode::FAILURE
        }
    }
}

fn valid_task(t: &str) -> bool {
    !t.is_empty() && t.len() <= 128 && !t.starts_with(['.', '-']) && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn dir(task: &str) -> Result<PathBuf, String> {
    if !valid_task(task) {
        return Err(format!("{task:?} isn't a task ID"));
    }
    let home = std::env::var("HOME").map_err(|_| "no HOME")?;
    Ok(Path::new(&home).join(".yard/scripted").join(task))
}

/// Written whole or not at all.
fn put(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, path)).map_err(|e| format!("{}: {e}", path.display()))
}

fn seq_in(path: &Path) -> u64 {
    fs::read_to_string(path).ok().and_then(|s| s.split_whitespace().next()?.parse().ok()).unwrap_or(0)
}

// ---- ctl ----

fn ctl(task: &str, step: &str) -> Result<(), String> {
    let d = dir(task)?;
    if !d.is_dir() {
        return Err(format!("no scripted agent has run for task {task}"));
    }
    if step == "prompts" {
        let n = fs::read_to_string(d.join("prompts")).map(|s| s.lines().count()).unwrap_or(0);
        println!("{n}");
        return Ok(());
    }
    if !matches!(step, "working" | "child" | "front" | "waiting" | "idle" | "error" | "commit" | "survives" | "forgotten") {
        return Err(format!("no step {step}: working, child, front, waiting, idle, error, commit, survives, forgotten or prompts"));
    }
    let seq = seq_in(&d.join("ctl")).max(seq_in(&d.join("ack"))) + 1;
    put(&d.join("ctl"), &format!("{seq} {step}\n"))?;
    let deadline = Instant::now() + CTL_WAIT;
    loop {
        if let Ok(ack) = fs::read_to_string(d.join("ack")) {
            let mut words = ack.splitn(3, ' ');
            if words.next().and_then(|n| n.parse::<u64>().ok()) == Some(seq) {
                return match words.next().map(str::trim) {
                    Some("ok") => Ok(()),
                    _ => Err(format!("the agent didn't take {step}: {}", words.next().unwrap_or("").trim())),
                };
            }
        }
        if Instant::now() > deadline {
            return Err(format!("the agent for task {task} didn't take {step} within {}s", CTL_WAIT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---- the terminal ----

/// The terminal in raw mode, given back as it was on drop.
struct Raw(Option<libc::termios>);

impl Raw {
    fn on() -> Raw {
        // SAFETY: termios calls on stdin with a zeroed struct of the right type; failure leaves it unchanged.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Raw(None);
            }
            let was = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Raw(Some(was))
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(t) = self.0 {
            // SAFETY: restores the attributes read in `on`.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
        }
    }
}

fn size() -> (usize, usize) {
    // SAFETY: TIOCGWINSZ fills a winsize; on failure it's left zeroed and the default is used.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) };
    if ws.ws_row < 8 || ws.ws_col < 20 { (24, 80) } else { (ws.ws_row as usize, ws.ws_col as usize) }
}

/// Whether stdin has bytes within `ms`.
fn readable(ms: i32) -> bool {
    let mut p = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, for stdin.
    unsafe { libc::poll(&mut p, 1, ms) > 0 && p.revents & (libc::POLLIN | libc::POLLHUP) != 0 }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A program status report (OSC 7501) for the root record.
fn status(state: &str, kind: Option<&str>, msg: Option<&str>) -> String {
    let mut body = format!("state={state}:app={APP}");
    if let Some(k) = kind {
        body.push_str(&format!(":kind={k}"));
    }
    if let Some(m) = msg {
        body.push_str(&format!(":msg={}", B64.encode(m)));
    }
    format!("\x1b]7501;{body}\x1b\\")
}

/// A program resume report (OSC 7577): `argv` to bring it back, or `None` to take that back. Its
/// `mac` is SHA-256 of the body, `:` and the token; the token itself is never sent.
fn resume(token: &str, pid: u32, time: u64, argv: Option<&[&str]>, cwd: Option<&str>) -> String {
    let mut body = format!("pid={pid}:time={time}");
    match argv {
        Some(argv) => {
            body.push_str(":argv=");
            body.push_str(&argv.iter().map(|a| B64.encode(a)).collect::<Vec<_>>().join(","));
            if let Some(c) = cwd {
                body.push_str(&format!(":cwd={}", B64.encode(c)));
            }
        }
        None => body.push_str(":clear=1"),
    }
    let mac = Sha256::digest(format!("{body}:{token}").as_bytes());
    let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7577;{body}:mac={hex}\x1b\\")
}

// ---- keys ----

#[derive(Debug, PartialEq)]
enum Key {
    Text(Vec<u8>),
    Enter,
    Backspace,
    Interrupt,
    Quit,
}

/// Bytes from the terminal, as keys: a bracketed paste is text, whatever it holds.
#[derive(Default)]
struct Keys {
    pending: Vec<u8>,
    pasting: bool,
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

impl Keys {
    /// The keys in what's pending. `lone_esc` says no more bytes came after a trailing Escape,
    /// so it's the key and not the start of a sequence.
    fn take(&mut self, lone_esc: bool) -> Vec<Key> {
        let mut out = vec![];
        let mut text = vec![];
        let flush = |text: &mut Vec<u8>, out: &mut Vec<Key>| {
            if !text.is_empty() {
                out.push(Key::Text(std::mem::take(text)));
            }
        };
        let b = std::mem::take(&mut self.pending);
        let mut i = 0;
        while i < b.len() {
            let rest = &b[i..];
            if self.pasting {
                if rest.starts_with(PASTE_END) {
                    self.pasting = false;
                    i += PASTE_END.len();
                } else if PASTE_END.starts_with(rest) {
                    break;
                } else {
                    text.push(if rest[0] == b'\r' || rest[0] == b'\n' { b' ' } else { rest[0] });
                    i += 1;
                }
                continue;
            }
            match rest[0] {
                0x1b if rest.starts_with(PASTE_START) => {
                    self.pasting = true;
                    i += PASTE_START.len();
                }
                0x1b if rest.len() == 1 && lone_esc => {
                    flush(&mut text, &mut out);
                    out.push(Key::Interrupt);
                    i += 1;
                }
                0x1b if rest.len() == 1 || PASTE_START.starts_with(rest) => break,
                0x1b if rest.get(1) == Some(&b'[') => {
                    // A sequence (an arrow, a focus report): skipped to its final byte.
                    let end = rest.iter().skip(2).position(|c| (0x40..=0x7e).contains(c));
                    match end {
                        Some(e) => i += e + 3,
                        None => break,
                    }
                }
                0x1b => {
                    flush(&mut text, &mut out);
                    out.push(Key::Interrupt);
                    i += 1;
                }
                b'\r' | b'\n' => {
                    flush(&mut text, &mut out);
                    out.push(Key::Enter);
                    i += 1;
                }
                0x7f | 0x08 => {
                    flush(&mut text, &mut out);
                    out.push(Key::Backspace);
                    i += 1;
                }
                0x03 => {
                    flush(&mut text, &mut out);
                    out.push(Key::Interrupt);
                    i += 1;
                }
                0x04 => {
                    flush(&mut text, &mut out);
                    out.push(Key::Quit);
                    i += 1;
                }
                c if c < 0x20 => i += 1,
                c => {
                    text.push(c);
                    i += 1;
                }
            }
        }
        self.pending = b[i..].to_vec();
        flush(&mut text, &mut out);
        out
    }
}

// ---- the agent ----

struct Agent {
    task: String,
    dir: PathBuf,
    cwd: String,
    step: Step,
    /// A turn was under way: its end is `done`, not `idle`.
    turn: bool,
    input: Vec<u8>,
    note: String,
    token: Option<String>,
    survives: bool,
    acked: u64,
    /// Held at its start: no prompt yet.
    starting: bool,
    /// The program of its own it runs (`child`, `front`), until its next step.
    tool: Option<std::process::Child>,
    /// That program has the terminal (`front`): the agent leaves the keys to it.
    tool_in_front: bool,
    out: std::io::Stdout,
}

impl Agent {
    fn run(task: &str, resumed: bool) -> Result<(), String> {
        let d = dir(task)?;
        fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
        let saved = fs::read_to_string(d.join("state")).unwrap_or_default();
        let field = |k: &str| saved.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).map(str::to_string);
        let mut a = Agent {
            task: task.into(),
            cwd,
            step: Step::Ready,
            turn: false,
            input: vec![],
            note: String::new(),
            // Kept to sign its own reports, and given to nothing it starts.
            token: std::env::var("OSC7577_TOKEN").ok().filter(|t| !t.is_empty()),
            survives: resumed && field("survives").as_deref() == Some("true"),
            acked: seq_in(&d.join("ack")),
            starting: false,
            tool: None,
            tool_in_front: false,
            dir: d,
            out: std::io::stdout(),
        };
        let _raw = Raw::on();
        a.emit("\x1b[?2004h");
        if resumed {
            // Back after a restart: still waiting on its question, or at rest.
            match field("step").as_deref().and_then(Step::parse) {
                Some(Step::Waiting) => a.set(Step::Waiting),
                _ => a.set(Step::Ready),
            }
            a.note = "Resumed after a restart.".into();
            if a.survives {
                a.offer_resume();
            }
        } else {
            a.emit(&status("idle", None, None));
        }
        a.save();
        a.draw();
        let mut keys = Keys::default();
        let mut buf = [0u8; 4096];
        let mut shown = size();
        // What came from the terminal, and when: a `slow` hold takes it late.
        let mut inbox: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
        let mut held = Hold::No;
        loop {
            let h = fs::read_to_string(a.dir.join("hold")).map(|s| Hold::parse(&s)).unwrap_or(Hold::No);
            if h != held {
                held = h;
                a.starting = held == Hold::Start;
                a.draw();
            }
            if held == Hold::Start || a.tool_in_front {
                // Keys wait in the terminal until it's let go, or until it has the terminal back
                // (a read now, out of the foreground, would stop it with SIGTTIN).
                std::thread::sleep(Duration::from_millis(100));
            } else if readable(100) {
                let n = std::io::stdin().read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                inbox.push_back((Instant::now(), buf[..n].to_vec()));
            }
            let delay = if let Hold::Slow(d) = held { d } else { Duration::ZERO };
            let mut came = false;
            while let Some((_, bytes)) = inbox.pop_front_if(|(at, _)| at.elapsed() >= delay) {
                keys.pending.extend_from_slice(&bytes);
                came = true;
            }
            if came {
                let lone = keys.pending == [0x1b] && inbox.is_empty() && !readable(40);
                let mut quit = false;
                for k in keys.take(lone) {
                    quit |= a.key(k);
                }
                if quit {
                    break;
                }
                a.draw();
            }
            if a.control() || size() != shown {
                shown = size();
                a.draw();
            }
        }
        a.emit("\x1b[?2004l\x1b[2J\x1b[H");
        Ok(())
    }

    fn emit(&mut self, s: &str) {
        let _ = self.out.write_all(s.as_bytes());
        let _ = self.out.flush();
    }

    /// To a step, reporting it. Back at the prompt after a turn is `done`; otherwise `idle`.
    fn set(&mut self, step: Step) {
        if let Some(mut tool) = self.tool.take() {
            let _ = tool.kill();
            let _ = tool.wait();
        }
        if std::mem::take(&mut self.tool_in_front) {
            // The terminal back (SIGTTOU is ignored since it gave it away).
            unsafe { libc::tcsetpgrp(0, libc::getpgrp()) };
        }
        let report = match step {
            Step::Working => status("working", None, None),
            Step::Waiting => status("blocked", Some("permission"), Some("Run the tests?")),
            Step::Error => status("error", None, Some("told to fail")),
            Step::Ready if self.turn => status("done", None, None),
            Step::Ready => status("idle", None, None),
        };
        self.turn = matches!(step, Step::Working | Step::Waiting);
        self.step = step;
        self.emit(&report);
        self.save();
    }

    fn save(&self) {
        let _ = put(&self.dir.join("state"), &format!("step={}\nsurvives={}\n", self.step.name(), self.survives));
    }

    fn offer_resume(&mut self) {
        if let Some(t) = self.token.clone() {
            let r = resume(&t, std::process::id(), now_secs(), Some(&[APP, "--resume", &self.task]), Some(&self.cwd.clone()));
            self.emit(&r);
        }
    }

    /// A key: true to quit.
    fn key(&mut self, k: Key) -> bool {
        match k {
            Key::Text(t) => self.input.extend_from_slice(&t),
            Key::Backspace => {
                let s = String::from_utf8_lossy(&self.input).into_owned();
                let mut cs: Vec<char> = s.chars().collect();
                cs.pop();
                self.input = cs.into_iter().collect::<String>().into_bytes();
            }
            Key::Enter if !self.input.is_empty() => {
                let len = std::mem::take(&mut self.input).len();
                let line = format!("{} {len}\n", now_secs());
                let _ = fs::OpenOptions::new().create(true).append(true).open(self.dir.join("prompts")).and_then(|mut f| f.write_all(line.as_bytes()));
                self.note = format!("Took a prompt ({len} bytes).");
                if self.step == Step::Ready {
                    self.emit(&status("idle", None, None));
                }
            }
            Key::Enter => {}
            Key::Interrupt => {
                if matches!(self.step, Step::Working | Step::Waiting) {
                    self.turn = false;
                    self.set(Step::Ready);
                    self.note = "Interrupted by user".into();
                } else {
                    self.input.clear();
                }
            }
            Key::Quit if self.input.is_empty() => return true,
            Key::Quit => {}
        }
        false
    }

    /// A step asked for by `ctl`, if there's a new one: true when it changed something.
    fn control(&mut self) -> bool {
        let Ok(c) = fs::read_to_string(self.dir.join("ctl")) else { return false };
        let mut words = c.split_whitespace();
        let (Some(seq), Some(step)) = (words.next().and_then(|n| n.parse::<u64>().ok()), words.next()) else { return false };
        if seq <= self.acked {
            return false;
        }
        let r = self.take(step);
        let ack = match &r {
            Ok(()) => format!("{seq} ok\n"),
            Err(e) => format!("{seq} err {}\n", e.replace('\n', " ")),
        };
        let _ = put(&self.dir.join("ack"), &ack);
        self.acked = seq;
        true
    }

    fn take(&mut self, step: &str) -> Result<(), String> {
        match step {
            "working" => self.set(Step::Working),
            "child" => {
                self.set(Step::Working);
                // In its process group (no job control), with the terminal's stdin left to it.
                let tool = Command::new("sleep").arg("3600").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("sleep: {e}"))?;
                self.tool = Some(tool);
                self.note = "Running a tool.".into();
            }
            "front" => {
                self.set(Step::Working);
                // As a shell runs a job: a process group of its own, made the terminal's
                // foreground. Out of it, the agent would be stopped by SIGTTOU when it draws or
                // takes the terminal back, so it ignores that, as a shell does.
                unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
                let tool = Command::new("sleep")
                    .arg("3600")
                    .process_group(0)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("sleep: {e}"))?;
                let pgid = tool.id() as libc::pid_t;
                self.tool = Some(tool);
                if unsafe { libc::tcsetpgrp(0, pgid) } != 0 {
                    return Err(format!("tcsetpgrp: {}", std::io::Error::last_os_error()));
                }
                self.tool_in_front = true;
                self.note = "Running a tool in front.".into();
            }
            "waiting" => self.set(Step::Waiting),
            "idle" => {
                self.set(Step::Ready);
                self.note = "Done.".into();
            }
            "error" => {
                self.set(Step::Error);
                self.note = "API Error: told to fail".into();
            }
            "commit" => {
                let out = Command::new("git")
                    .args(["-c", "user.name=scripted", "-c", "user.email=scripted@example.invalid", "commit", "--quiet", "--allow-empty", "-m", "scripted: an empty commit"])
                    .current_dir(&self.cwd)
                    .env_remove("OSC7577_TOKEN")
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("git: {e}"))?;
                if !out.status.success() {
                    return Err(format!("git commit: {}", String::from_utf8_lossy(&out.stderr).trim()));
                }
                self.note = "Committed.".into();
            }
            "survives" => {
                if self.token.is_none() {
                    return Err("no OSC7577_TOKEN: this terminal doesn't offer resume".into());
                }
                self.survives = true;
                self.offer_resume();
                self.save();
            }
            "forgotten" => {
                self.survives = false;
                if let Some(t) = self.token.clone() {
                    self.emit(&resume(&t, std::process::id(), now_secs(), None, None));
                }
                self.save();
            }
            other => return Err(format!("no step {other}")),
        }
        Ok(())
    }

    /// The whole screen: what it's doing at the top, the input box (or a dialog) at the bottom.
    fn draw(&mut self) {
        let (rows, cols) = size();
        let fit = |s: &str| s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(cols.saturating_sub(1)).collect::<String>();
        let rule = "─".repeat(cols.min(120));
        let mut s = String::from("\x1b[2J\x1b[H");
        let mut line = |row: usize, text: &str| s.push_str(&format!("\x1b[{row};1H\x1b[2K{}", fit(text)));
        line(1, &format!("✻ scripted agent · task {}", self.task));
        if self.starting {
            line(3, "Starting…");
            self.emit(&s);
            return;
        }
        if !self.note.is_empty() {
            line(3, &format!("⎿ {}", self.note));
        }
        let cursor = if self.step == Step::Waiting {
            line(rows - 5, "Do you want to run the tests?");
            line(rows - 4, "❯ 1. Yes");
            line(rows - 3, "  2. No");
            line(rows - 1, "Esc to cancel");
            (rows - 4, 3)
        } else {
            if self.step == Step::Working {
                line(rows - 4, "✻ Working… (esc to interrupt)");
            }
            let typed = String::from_utf8_lossy(&self.input).into_owned();
            line(rows - 2, &rule);
            line(rows - 1, &format!("❯ {typed}"));
            line(rows, &rule);
            (rows - 1, 3 + typed.chars().count().min(cols.saturating_sub(4)))
        };
        s.push_str(&format!("\x1b[{};{}H", cursor.0, cursor.1));
        self.emit(&s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resume_report_is_signed_as_the_protocol_says() {
        // The protocol's own example: SHA-256 of `pid=74877:time=1795543200:clear=1:dummy-token-replace-me`.
        let r = resume("dummy-token-replace-me", 74877, 1795543200, None, None);
        assert_eq!(r, "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\");
        let r = resume("t0ken-t0ken-t0ken-t0ken", 7, 9, Some(&["scripted", "--resume", "t1"]), Some("/home/agent/work"));
        assert!(r.starts_with("\x1b]7577;pid=7:time=9:argv=c2NyaXB0ZWQ=,LS1yZXN1bWU=,dDE=:cwd=L2hvbWUvYWdlbnQvd29yaw==:mac="));
        assert!(!r.contains("t0ken"), "the token is never sent");
    }

    #[test]
    fn a_status_report_is_one_line_of_pairs() {
        assert_eq!(status("working", None, None), "\x1b]7501;state=working:app=scripted\x1b\\");
        assert_eq!(status("blocked", Some("permission"), Some("Run?")), "\x1b]7501;state=blocked:app=scripted:kind=permission:msg=UnVuPw==\x1b\\");
    }

    fn keys(chunks: &[(&[u8], bool)]) -> Vec<Key> {
        let mut k = Keys::default();
        let mut out = vec![];
        for (bytes, lone) in chunks {
            k.pending.extend_from_slice(bytes);
            out.extend(k.take(*lone));
        }
        out
    }

    #[test]
    fn a_paste_is_text_whatever_it_holds() {
        assert_eq!(keys(&[(b"\x1b[200~Say hello.\x1b[201~\r", false)]), vec![Key::Text(b"Say hello.".to_vec()), Key::Enter]);
        assert_eq!(keys(&[(b"\x1b[200~two\rlines \x1b", false), (b"[201~", false)]), vec![Key::Text(b"two lines ".to_vec())]);
        assert_eq!(keys(&[(b"\x1b[200~a\x03b\x1b[201~", false)]), vec![Key::Text(b"a\x03b".to_vec())], "a control byte in a paste isn't a key");
    }

    #[test]
    fn escape_alone_interrupts_and_a_sequence_doesnt() {
        assert_eq!(keys(&[(b"\x1b", false), (b"", true)]), vec![Key::Interrupt]);
        assert_eq!(keys(&[(b"\x1b[A", false)]), vec![]);
        assert_eq!(keys(&[(b"ab\x7f\x03", false)]), vec![Key::Text(b"ab".to_vec()), Key::Backspace, Key::Interrupt]);
        assert_eq!(keys(&[(b"\x04", false)]), vec![Key::Quit]);
    }

    #[test]
    fn a_hold_is_start_or_slow() {
        assert_eq!(Hold::parse("start\n"), Hold::Start);
        assert_eq!(Hold::parse("slow 8"), Hold::Slow(Duration::from_secs(8)));
        assert_eq!(Hold::parse("slow"), Hold::No);
        assert_eq!(Hold::parse(""), Hold::No);
    }

    #[test]
    fn task_ids_cant_climb_out() {
        for bad in ["", "..", "../x", "a/b", "-x", ".x"] {
            assert!(!valid_task(bad), "{bad}");
        }
        assert!(valid_task("conf-1a2b"));
    }

    #[test]
    fn ctl_waits_for_its_step_to_be_taken() {
        let home = std::env::temp_dir().join(format!("scripted-ctl-{}", std::process::id()));
        let d = home.join(".yard/scripted/t1");
        fs::create_dir_all(&d).unwrap();
        // SAFETY: this test is the only one that reads HOME.
        unsafe { std::env::set_var("HOME", &home) };
        let agent = {
            let d = d.clone();
            std::thread::spawn(move || {
                for _ in 0..100 {
                    if let Ok(c) = fs::read_to_string(d.join("ctl")) {
                        let seq = c.split_whitespace().next().unwrap().to_string();
                        put(&d.join("ack"), &format!("{seq} ok\n")).unwrap();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
        };
        assert_eq!(ctl("t1", "working"), Ok(()));
        agent.join().unwrap();
        assert_eq!(fs::read_to_string(d.join("ctl")).unwrap(), "1 working\n");
        put(&d.join("ack"), "2 err no OSC7577_TOKEN\n").unwrap();
        put(&d.join("ctl"), "1 working\n").unwrap();
        assert!(ctl("t1", "dance").is_err());
        assert!(ctl("../x", "working").is_err());
        let _ = fs::remove_dir_all(&home);
    }
}
