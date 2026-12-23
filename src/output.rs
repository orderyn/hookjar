//! Prints webhooks safely.
//!
//! Webhooks come from strangers. Printed as they are, they could contain codes
//! that make the terminal hide or change what it shows.

use std::io::{self, BufWriter, StdoutLock, Write};

use anyhow::{Context, Result};
use serde::de::IgnoredAny;

/// Deeper JSON isn't indented further, or a small body could print gigabytes.
const MAX_INDENT: usize = 32;
const MAX_REPLY_WIDTH: usize = 200;

pub fn print(write: impl FnOnce(&mut BufWriter<StdoutLock>) -> io::Result<()>) -> Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    match write(&mut out).and_then(|()| out.flush()) {
        // For example, `hookjar list | head` stops reading early.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result.context("can't write the output"),
    }
}

/// Makes text safe to print on a single line.
pub fn one_line(text: &str) -> String {
    let mut out = Vec::new();
    for c in text.chars() {
        write_char(&mut out, c).expect("writing to memory works");
    }
    String::from_utf8(out).expect("only characters were written")
}

pub fn shorten(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    text.chars().take(max - 1).chain(['…']).collect()
}

/// The start of what an app replied, on one line. Many apps say there what went wrong.
pub fn one_paragraph(reply: &[u8]) -> String {
    let text = String::from_utf8_lossy(reply);
    let words: Vec<&str> = text.split_whitespace().collect();
    shorten(one_line(&words.join(" ")), MAX_REPLY_WIDTH)
}

/// Keeps line breaks and tabs. It can also print JSON without changing its
/// meaning, because there `\u001b` stands for the same character.
pub fn write_text(out: &mut impl Write, text: &str) -> io::Result<()> {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\t' => write!(out, "{c}")?,
            '\r' if chars.peek() == Some(&'\n') => {}
            _ => write_char(out, c)?,
        }
    }
    Ok(())
}

fn write_char(out: &mut impl Write, c: char) -> io::Result<()> {
    // The two ranges change the direction of text, which can disguise it.
    let harmful = c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    if harmful {
        write!(out, "\\u{:04x}", u32::from(c))
    } else {
        write!(out, "{c}")
    }
}

pub fn is_json(text: &str) -> bool {
    text.trim_start().starts_with(['{', '[']) && serde_json::from_str::<IgnoredAny>(text).is_ok()
}

/// Adds line breaks and indents to valid JSON, and changes nothing else. Parsing
/// and printing it again could change long numbers or drop repeated names.
pub fn write_json(out: &mut impl Write, json: &str) -> io::Result<()> {
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut chars = json.chars().peekable();

    while let Some(c) = chars.next() {
        if in_string {
            write_char(out, c)?;
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            ' ' | '\t' | '\r' | '\n' => {}
            '{' | '[' => {
                write!(out, "{c}")?;
                while chars.next_if(char::is_ascii_whitespace).is_some() {}
                if let Some(end) = chars.next_if(|c| matches!(c, '}' | ']')) {
                    write!(out, "{end}")?;
                } else {
                    depth += 1;
                    new_line(out, depth)?;
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                new_line(out, depth)?;
                write!(out, "{c}")?;
            }
            ',' => {
                write!(out, ",")?;
                new_line(out, depth)?;
            }
            ':' => write!(out, ": ")?,
            _ => {
                in_string = c == '"';
                write_char(out, c)?;
            }
        }
    }
    Ok(())
}

fn new_line(out: &mut impl Write, depth: usize) -> io::Result<()> {
    write!(out, "\n{:1$}", "", 2 * depth.min(MAX_INDENT))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> String {
        let mut out = Vec::new();
        write_text(&mut out, text).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn json(text: &str) -> String {
        assert!(is_json(text), "{text}");
        let mut out = Vec::new();
        write_json(&mut out, text).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn terminal_codes_are_shown_but_not_obeyed() {
        let evil = "a\x1b[2Jb\u{9b}c\x7fd\re\u{202e}f\0";
        let shown = r"a\u001b[2Jb\u009bc\u007fd\u000de\u202ef\u0000";
        assert_eq!(one_line(evil), shown);
        assert_eq!(text(evil), shown);
        assert_eq!(json("[\"\u{9b}\u{7f}\"]"), "[\n  \"\\u009b\\u007f\"\n]");

        assert_eq!(one_line("a\nb\tc"), r"a\u000ab\u0009c");
        assert_eq!(text("a\r\nb\tc\n"), "a\nb\tc\n");
        assert_eq!(text("Xin chào 👋 עברית"), "Xin chào 👋 עברית");
    }

    #[test]
    fn a_long_reply_is_cut() {
        assert_eq!(one_paragraph(b""), "");
        assert_eq!(one_paragraph(b" \n "), "");
        let long = one_paragraph("é".repeat(2048).as_bytes());
        assert_eq!(long, format!("{}…", "é".repeat(199)));
    }

    #[test]
    fn json_only_gets_line_breaks_and_indents() {
        let input = r#" {"z":1, "a" : [ ] ,"list":[1,{}, "x"],
            "text":"a, b: {\"c\\\\\"} [","big":12345678901234567890.10,"a":null} "#;
        let expected = r#"{
  "z": 1,
  "a": [],
  "list": [
    1,
    {},
    "x"
  ],
  "text": "a, b: {\"c\\\\\"} [",
  "big": 12345678901234567890.10,
  "a": null
}"#;
        assert_eq!(json(input), expected);
        assert_eq!(json(expected), expected);
    }

    #[test]
    fn other_text_is_not_json() {
        for other in ["", "hello", "{", "{\"a\":1} x", "[1,]", "a=1&b=2", "<x/>"] {
            assert!(!is_json(other), "{other}");
        }
    }

    #[test]
    fn deeply_nested_json_does_not_explode() {
        let depth = 100_000;
        let input = "[".repeat(depth) + &"]".repeat(depth);
        assert!(json(&input).len() < input.len() * 80);
    }
}
