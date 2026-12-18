//! What came from a Yard, made safe to print. Much of it is shaped, in the end, inside a sandbox,
//! where a confused or hostile agent writes: a task's message, deckhand's refusals, a log line, an
//! egress host, an agent's screen. A terminal acts on control characters (ESC starts a sequence
//! that can retitle it, hide text or rewrite a line; BEL, CR and backspace move or sound), so
//! every string in an answer is cleaned once, as the answer arrives ([`value()`]), before yard adds
//! colour of its own. `-o json` prints the answer's bytes as they came, as it says.
//!
//! A control character is shown, not acted on: C0 and DEL as their control pictures (ESC as ␛,
//! BEL as ␇, CR as ␍), the C1 range (which some terminals take as CSI, OSC and the rest) as �.
//! Tab is kept, and newline where a field is meant to have them: a task's prompt. Anywhere else a
//! newline is shown as ␊, so a message can't forge a line of yard's own (`t1: done`).

use std::borrow::Cow;

use serde_json::{Map, Value};

/// The fields whose strings may hold newlines. Everything else is a line.
const MULTILINE: &[&str] = &["prompt"];

/// `s` with its control characters shown, keeping tab and newline.
pub fn text(s: &str) -> Cow<'_, str> {
    clean(s, true)
}

/// `s` as one line: its control characters shown, newline included; tab kept.
pub fn line(s: &str) -> Cow<'_, str> {
    clean(s, false)
}

/// Every string in an answer (and every key) cleaned in place: as [`line()`], or [`text()`] for a
/// field that's meant to hold newlines.
pub fn value(v: &mut Value) {
    walk(v, false);
}

fn walk(v: &mut Value, multiline: bool) {
    match v {
        Value::String(s) => {
            if let Cow::Owned(c) = clean(s, multiline) {
                *s = c;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|x| walk(x, multiline)),
        Value::Object(o) => {
            if o.keys().any(|k| matches!(line(k), Cow::Owned(_))) {
                *o = std::mem::take(o).into_iter().map(|(k, x)| (line(&k).into_owned(), x)).collect::<Map<_, _>>();
            }
            for (k, x) in o.iter_mut() {
                walk(x, MULTILINE.contains(&k.as_str()));
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn clean(s: &str, newlines: bool) -> Cow<'_, str> {
    let acted_on = |c: char| match c {
        '\t' => false,
        '\n' => !newlines,
        c => c.is_control(),
    };
    if !s.chars().any(acted_on) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(s.chars().map(|c| if acted_on(c) { shown(c) } else { c }).collect())
}

/// How a control character shows.
fn shown(c: char) -> char {
    match c as u32 {
        n @ 0..=0x1f => char::from_u32(0x2400 + n).unwrap_or('\u{fffd}'),
        0x7f => '\u{2421}',
        _ => '\u{fffd}',
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A retitle (OSC 0 … BEL) and a clear screen (CSI 2 J): what a hostile sandbox would send.
    const EVIL: &str = "\u{1b}]0;pwned\u{7}\u{1b}[2Jhello";

    fn harmless(s: &str) -> bool {
        !s.chars().any(|c| c.is_control() && c != '\n' && c != '\t')
    }

    #[test]
    fn control_characters_are_shown_not_acted_on() {
        assert_eq!(line(EVIL), "␛]0;pwned␇␛[2Jhello");
        assert_eq!(line("a\rb\u{8}c\u{7f}d"), "a␍b␈c␡d");
        // The C1 range: CSI and OSC in a byte of their own, for terminals that take them.
        assert_eq!(line("a\u{9b}31mb\u{9d}0;x\u{9c}"), "a\u{fffd}31mb\u{fffd}0;x\u{fffd}");
        // Text keeps newline and tab; a line keeps tab and shows newline.
        assert_eq!(text("one\n\ttwo"), "one\n\ttwo");
        assert_eq!(line("one\n\ttwo"), "one␊\ttwo");
        // Nothing to do: nothing copied.
        assert!(matches!(line("plain, café ✓"), Cow::Borrowed(_)));
    }

    #[test]
    fn every_string_in_an_answer_is_cleaned_and_a_prompt_keeps_its_lines() {
        let mut v = serde_json::json!({
            "message": EVIL,
            "prompt": "Fix it.\nThen \u{1b}[8mhide this",
            "lines": [EVIL, "fine"],
            "decisions": [{"host": EVIL, "port": 443}],
            "labels": {"k\u{1b}": "v\nw"},
            "error": {"code": "invalid_request", "message": EVIL},
        });
        value(&mut v);
        let all = v.to_string();
        assert!(!all.contains("\\u001b") && !all.contains("\\u0007"), "{all}");
        assert_eq!(v["message"], "␛]0;pwned␇␛[2Jhello");
        assert_eq!(v["prompt"], "Fix it.\nThen ␛[8mhide this");
        assert_eq!(v["lines"][0], "␛]0;pwned␇␛[2Jhello");
        assert_eq!(v["decisions"][0]["host"], "␛]0;pwned␇␛[2Jhello");
        assert_eq!(v["decisions"][0]["port"], 443);
        assert_eq!(v["labels"]["k␛"], "v␊w");
        assert!(harmless(v["error"]["message"].as_str().unwrap()));
        // An agent's screen, as deckhand answers it: each line cleaned.
        let mut screen = serde_json::json!({"lines": ["$ make", EVIL]});
        value(&mut screen);
        assert!(screen["lines"].as_array().unwrap().iter().all(|l| harmless(l.as_str().unwrap()) && !l.as_str().unwrap().contains('\n')));
    }
}
