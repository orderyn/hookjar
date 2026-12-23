//! `hookjar show`: everything about one webhook.

use std::io::{self, Write};
use std::path::Path;

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension};

use crate::cli::ShowArgs;
use crate::db;
use crate::outcome::Outcome;
use crate::output::{self, is_json, one_line, one_paragraph, write_json, write_text};
use crate::time::{ago, now_ms, short};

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
    next_attempt_at: i64,
    history: Vec<Try>,
    /// Why the app can't be reached, if it can't.
    app_is_down: Option<String>,
}

#[derive(Debug)]
struct Try {
    delivery_id: i64,
    replay: bool,
    /// The address of a test send.
    sent_to: Option<String>,
    started_at: String,
    outcome: Outcome,
    /// The start of the app's reply.
    reply: Vec<u8>,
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
                    a.duration_ms, a.status_code, a.error, coalesce(a.response_body, x''),
                    d.id, d.kind = 'replay', d.sent_to
             FROM deliveries d JOIN attempts a ON a.delivery_id = d.id
             WHERE d.event_id = ?
             ORDER BY d.id, a.id",
        )?
        .query_map([id], |row| {
            let outcome = Outcome {
                duration_ms: row.get(1)?,
                status: row.get(2)?,
                error: row.get(3)?,
            };
            Ok(Try {
                started_at: row.get(0)?,
                outcome,
                reply: row.get(4)?,
                delivery_id: row.get(5)?,
                replay: row.get(6)?,
                sent_to: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    webhook.app_is_down = tx
        .query_row("SELECT last_error FROM targets", [], |row| row.get(0))
        .optional()?;
    Ok(webhook)
}

fn read(db: &Connection, id: i64) -> rusqlite::Result<Option<Webhook>> {
    db.query_row(
        "SELECT strftime('%Y-%m-%d %H:%M:%S UTC', e.received_at / 1000, 'unixepoch'),
                e.received_at, e.method, e.path, e.headers, e.body, d.state, d.attempts,
                d.next_attempt_at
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
                next_attempt_at: row.get(8)?,
                history: Vec::new(),
                app_is_down: None,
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
    let age = ago(webhook.received_ms, now);
    writeln!(out, "Webhook   {}", webhook.id)?;
    writeln!(out, "Received  {} ({age})", webhook.received_at)?;
    writeln!(out, "Request   {} {path}", webhook.method)?;
    writeln!(out, "State     {}", state(webhook, now))?;

    writeln!(out, "\nHeaders")?;
    let headers = String::from_utf8_lossy(&webhook.headers);
    for header in headers.split_terminator("\r\n") {
        let (name, value) = header.split_once(": ").unwrap_or((header, ""));
        let hide = !secrets && SECRET.iter().any(|secret| name.contains(secret));
        let value = if hide { HIDDEN.into() } else { one_line(value) };
        writeln!(out, "  {}: {value}", one_line(name))?;
    }

    for delivery in webhook
        .history
        .chunk_by(|a, b| a.delivery_id == b.delivery_id)
    {
        match &delivery[0] {
            Try {
                sent_to: Some(address),
                ..
            } => writeln!(out, "\nTest, sent to {}", one_line(address))?,
            Try { replay: true, .. } => writeln!(out, "\nTries after a replay")?,
            _ => writeln!(out, "\nTries")?,
        }
        for one in delivery {
            let outcome = one_line(&one.outcome.to_string());
            writeln!(out, "  {}  {outcome}", one.started_at)?;
            let reply = one_paragraph(&one.reply);
            if !one.outcome.is_success() && !reply.is_empty() {
                writeln!(out, "    {reply}")?;
            }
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

/// For example "pending, 3 tries, the next in 12s".
fn state(webhook: &Webhook, now: i64) -> String {
    let tries = match webhook.tries {
        0 => "not tried yet".into(),
        1 => "1 try".into(),
        n => format!("{n} tries"),
    };
    let mut text = format!("{}, {tries}", webhook.state);
    if webhook.state == "pending" {
        if let Some(error) = &webhook.app_is_down {
            text += &format!(". The app is down: {}", one_line(error));
        } else if webhook.next_attempt_at > now {
            text += &format!(", the next in {}", short(webhook.next_attempt_at - now));
        }
    }
    text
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
            next_attempt_at: 1_000,
            history: Vec::new(),
            app_is_down: None,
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
        webhook.app_is_down = Some("that doesn't matter anymore".into());
        let test = Some("http://localhost:3000/x".to_owned());
        for (delivery_id, replay, sent_to, status, error, reply) in [
            (1, false, None, None, Some("timed out\n"), &b""[..]),
            (
                1,
                false,
                None,
                Some(500),
                None,
                b"<pre>\r\n  No such\x1b[2J column</pre>\n",
            ),
            (2, true, test, Some(404), None, b"wrong page"),
            (3, true, None, Some(503), None, b""),
            (3, true, None, Some(200), None, b"ok"),
        ] {
            webhook.history.push(Try {
                delivery_id,
                replay,
                sent_to,
                started_at: "2026-12-23 14:54:13 UTC".into(),
                outcome: Outcome {
                    status,
                    error: error.map(String::from),
                    duration_ms: 38,
                },
                reply: reply.to_vec(),
            });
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
  2026-12-23 14:54:13 UTC  500 in 38ms
    <pre> No such\u001b[2J column</pre>

Test, sent to http://localhost:3000/x
  2026-12-23 14:54:13 UTC  404 in 38ms
    wrong page

Tries after a replay
  2026-12-23 14:54:13 UTC  503 in 38ms
  2026-12-23 14:54:13 UTC  200 in 38ms

Body (7 bytes)
{
  "a": 1
}
"#
        );
    }

    #[test]
    fn says_why_a_webhook_is_still_waiting() {
        let mut webhook = webhook(b"", b"");
        assert_eq!(state(&webhook, 4_000), "pending, not tried yet");
        webhook.app_is_down = Some("connection refused\n".into());
        let expected = "pending, not tried yet. The app is down: connection refused\\u000a";
        assert_eq!(state(&webhook, 4_000), expected);

        webhook.app_is_down = None;
        webhook.tries = 1;
        webhook.next_attempt_at = 8_000;
        assert_eq!(state(&webhook, 4_000), "pending, 1 try, the next in 4s");
        webhook.next_attempt_at = 4_000;
        assert_eq!(state(&webhook, 4_000), "pending, 1 try");
        webhook.tries = 20;
        webhook.state = "failed".into();
        webhook.next_attempt_at = 8_000;
        assert_eq!(state(&webhook, 4_000), "failed, 20 tries");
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
