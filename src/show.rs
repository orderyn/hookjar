//! `hookjar show`: everything about one webhook.

use std::io::{self, Write};
use std::path::Path;

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension};

use crate::cli::ShowArgs;
use crate::db;
use crate::output::{self, Outcome, is_json, one_line, write_json, write_text};
use crate::time::{ago, now_ms};

/// Header names that contain one of these have a secret as their value.
/// Signatures aren't secret, and they help when a check fails.
const SECRET: [&str; 7] = [
    "authorization",
    "cookie",
    "token",
    "secret",
    "password",
    "api-key",
    "apikey",
];
const HIDDEN: &str = "(hidden, use --secrets to see it)";

#[derive(Debug)]
struct Webhook {
    id: i64,
    received_at: String,
    received_ms: i64,
    method: String,
    path: String,
    headers: Vec<u8>,
    body: Vec<u8>,
    state: String,
    tries: i64,
    /// When each try started, and how it ended.
    history: Vec<(String, Outcome)>,
}

pub fn run(args: ShowArgs) -> Result<()> {
    let path = args.db.path()?;
    let webhook = load(&path, args.id)?;

    if args.raw {
        return output::print(|out| out.write_all(&webhook.body));
    }
    output::print(|out| write(out, &webhook, args.secrets, now_ms()))
}

fn load(path: &Path, id: i64) -> Result<Webhook> {
    let mut db = db::open_to_read(path)?;
    // One transaction, so that a server can't change something in between.
    let tx = db.transaction()?;
    let Some(mut webhook) = read(&tx, id)? else {
        bail!("there is no webhook {id} in {}", path.display());
    };
    webhook.history = tx
        .prepare(
            "SELECT strftime('%Y-%m-%d %H:%M:%S UTC', a.started_at / 1000, 'unixepoch'),
                    a.duration_ms, a.status_code, a.error
             FROM deliveries d JOIN attempts a ON a.delivery_id = d.id
             WHERE d.event_id = ?
             ORDER BY a.id",
        )?
        .query_map([id], |row| {
            let outcome = Outcome {
                duration_ms: row.get(1)?,
                status: row.get(2)?,
                error: row.get(3)?,
            };
            Ok((row.get(0)?, outcome))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(webhook)
}

fn read(db: &Connection, id: i64) -> rusqlite::Result<Option<Webhook>> {
    db.query_row(
        "SELECT strftime('%Y-%m-%d %H:%M:%S UTC', e.received_at / 1000, 'unixepoch'),
                e.received_at, e.method, e.path, e.headers, e.body, d.state, d.attempts
         FROM events e
         JOIN deliveries d ON d.id =
           (SELECT max(id) FROM deliveries WHERE event_id = e.id AND sent_to IS NULL)
         WHERE e.id = ?",
        [id],
        |row| {
            Ok(Webhook {
                id,
                received_at: row.get(0)?,
                received_ms: row.get(1)?,
                method: row.get(2)?,
                path: row.get(3)?,
                headers: row.get(4)?,
                body: row.get(5)?,
                state: row.get(6)?,
                tries: row.get(7)?,
                history: Vec::new(),
            })
        },
    )
    .optional()
}

/// The body comes last, so nothing in it can look like it came from hookjar.
fn write(out: &mut impl Write, webhook: &Webhook, secrets: bool, now: i64) -> io::Result<()> {
    let path = match webhook.path.split_once('?') {
        Some((path, _)) if !secrets => format!("{}?{HIDDEN}", one_line(path)),
        _ => one_line(&webhook.path),
    };
    let tries = match webhook.tries {
        0 => "not tried yet".into(),
        1 => "1 try".into(),
        n => format!("{n} tries"),
    };
    let age = ago(webhook.received_ms, now);
    writeln!(out, "Webhook   {}", webhook.id)?;
    writeln!(out, "Received  {} ({age})", webhook.received_at)?;
    writeln!(out, "Request   {} {path}", webhook.method)?;
    writeln!(out, "State     {}, {tries}", webhook.state)?;

    writeln!(out, "\nHeaders")?;
    let headers = String::from_utf8_lossy(&webhook.headers);
    for header in headers.split_terminator("\r\n") {
        let (name, value) = header.split_once(": ").unwrap_or((header, ""));
        let hide = !secrets && SECRET.iter().any(|secret| name.contains(secret));
        let value = if hide { HIDDEN.into() } else { one_line(value) };
        writeln!(out, "  {}: {value}", one_line(name))?;
    }

    if !webhook.history.is_empty() {
        writeln!(out, "\nTries")?;
        for (started, outcome) in &webhook.history {
            writeln!(out, "  {started}  {}", one_line(&outcome.to_string()))?;
        }
    }

    writeln!(out, "\nBody ({} bytes)", webhook.body.len())?;
    match std::str::from_utf8(&webhook.body) {
        Ok("") => Ok(()),
        Ok(text) if is_json(text) => {
            write_json(out, text)?;
            writeln!(out)
        }
        Ok(text) if !text.contains('\0') => {
            write_text(out, text)?;
            if text.ends_with('\n') {
                Ok(())
            } else {
                writeln!(out)
            }
        }
        _ => {
            let id = webhook.id;
            writeln!(
                out,
                "(not text, save it with: hookjar show {id} --raw > file)"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn webhook(headers: &[u8], body: &[u8]) -> Webhook {
        Webhook {
            id: 42,
            received_at: "2026-12-23 14:54:12 UTC".into(),
            received_ms: 1_000,
            method: "POST".into(),
            path: "/stripe?token=abc".into(),
            headers: headers.to_vec(),
            body: body.to_vec(),
            state: "pending".into(),
            tries: 0,
            history: Vec::new(),
        }
    }

    fn shown(webhook: &Webhook, secrets: bool) -> String {
        let mut out = Vec::new();
        write(&mut out, webhook, secrets, 4_000).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn everything_in_order() {
        let mut webhook = webhook(b"host: x\r\nx-empty: \r\n", br#"{"a":1}"#);
        webhook.state = "delivered".into();
        webhook.tries = 2;
        for (status, error) in [(None, Some("timed out\n")), (Some(200), None)] {
            let outcome = Outcome {
                status,
                error: error.map(String::from),
                duration_ms: 38,
            };
            let started = "2026-12-23 14:54:13 UTC".into();
            webhook.history.push((started, outcome));
        }

        assert_eq!(
            shown(&webhook, true),
            r#"Webhook   42
Received  2026-12-23 14:54:12 UTC (3s ago)
Request   POST /stripe?token=abc
State     delivered, 2 tries

Headers
  host: x
  x-empty: 
"#
            .to_owned()
                + r#"
Tries
  2026-12-23 14:54:13 UTC  timed out\u000a
  2026-12-23 14:54:13 UTC  200 in 38ms

Body (7 bytes)
{
  "a": 1
}
"#
        );
    }

    #[test]
    fn secrets_are_hidden_unless_asked_for() {
        let headers = b"authorization: Bearer abc\r\ncookie: id=abc\r\nx-gitlab-token: abc\r\n\
            x-api-key: abc\r\nstripe-signature: t=1,v1=5257\r\n";
        let webhook = webhook(headers, b"");

        let safe = shown(&webhook, false);
        assert!(!safe.contains("abc"), "{safe}");
        assert!(safe.contains("Request   POST /stripe?(hidden"), "{safe}");
        assert!(safe.contains("stripe-signature: t=1,v1=5257"), "{safe}");

        let full = shown(&webhook, true);
        assert_eq!(full.matches("abc").count(), 5, "{full}");
        assert!(!full.contains("hidden"), "{full}");
    }

    #[test]
    fn bodies_that_are_not_json() {
        for (body, expected) in [
            (&b"a=1&b=2"[..], "Body (7 bytes)\na=1&b=2\n"),
            (b"line\r\n", "Body (6 bytes)\nline\n"),
            (b"\x1b[2J", "Body (4 bytes)\n\\u001b[2J\n"),
            (b"", "Body (0 bytes)\n"),
            (
                b"\x1f\x8b\xff",
                "Body (3 bytes)\n(not text, save it with: hookjar show 42 --raw > file)\n",
            ),
        ] {
            let shown = shown(&webhook(b"", body), false);
            assert!(shown.ends_with(&format!("\n\n{expected}")), "{shown}");
        }
    }

    #[test]
    fn strange_headers_are_safe_to_print() {
        let shown = shown(&webhook(b"x-a: \xc2\x9b2J\xff\r\n", b""), false);
        assert!(shown.contains("  x-a: \\u009b2J\u{fffd}\n"), "{shown}");
    }
}
