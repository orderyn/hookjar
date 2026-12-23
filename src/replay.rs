//! `hookjar replay`: sends stored webhooks again.
//!
//! A replay is only a new row in the database. The running server finds it within
//! a second and treats it like any other webhook. `--to` is different: there, this
//! command sends the webhook itself.

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::cli::ReplayArgs;
use crate::db;
use crate::forwarder::{self, Forwarder, Reply, Unreachable};
use crate::listen::CONNECT_TIMEOUT;
use crate::output::{self, one_line, one_paragraph};
use crate::reader::read_event;
use crate::target::Target;
use crate::time::{now_ms, short};
use crate::writer::{self, Attempt, Next};

/// How long the app has to reply to a test send.
const TIMEOUT: Duration = Duration::from_secs(30);
/// How many failed webhooks are replayed in one commit. The server can't save
/// anything during a commit, so they have to be short.
const BATCH: usize = 200;

/// What has to happen so that a webhook is sent again.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Replayed {
    /// It was finished, so it got a new delivery.
    Again,
    /// It was still being retried. The next try would have been in so many ms.
    Sooner(i64),
    AlreadyDue,
}

/// The delivery that decides about a webhook's state. Test sends don't count.
struct Newest {
    id: i64,
    state: String,
    important: bool,
    next_attempt_at: i64,
}

pub fn run(args: ReplayArgs) -> Result<()> {
    let path = args.db.path()?;
    let mut db = db::open_to_change(&path)?;
    match (args.id, args.to) {
        (Some(id), Some(to)) => send_once(&mut db, &path, id, to),
        (Some(id), None) => replay_one(&mut db, &path, id),
        (None, _) => replay_failed(&mut db, &path, args.yes),
    }
}

fn replay_one(db: &mut Connection, path: &Path, id: i64) -> Result<()> {
    let now = now_ms();
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(newest) = newest(&tx, id)? else {
        bail!("there is no webhook {id} in {}", path.display());
    };
    let replayed = replay(&tx, id, &newest, now).context("can't save the replay")?;
    tx.commit().context("can't save the replay")?;

    let what = match replayed {
        Replayed::Again => format!("Webhook {id} will be sent again."),
        Replayed::Sooner(ms) => format!(
            "Webhook {id} is still being retried. The next try is now, not in {}.",
            short(ms)
        ),
        Replayed::AlreadyDue => format!("Webhook {id} is already waiting to be sent."),
    };
    let when = when(db, path, &format!("hookjar show {id}"))?;
    output::print(|out| writeln!(out, "{what} {when}"))
}

fn replay_failed(db: &mut Connection, path: &Path, yes: bool) -> Result<()> {
    let count = |n| match n {
        1 => "1 failed webhook".to_owned(),
        n => format!("{n} failed webhooks"),
    };
    let failed = failed(db)?;
    if failed.is_empty() {
        return output::print(|out| writeln!(out, "No failed webhooks in {}", path.display()));
    }
    let question = format!("Send {} again? [y/N] ", count(failed.len()));
    if !yes && !confirm(&question, io::stdin().lock())? {
        return output::print(|out| writeln!(out, "Nothing was replayed."));
    }

    let mut replayed = 0;
    for ids in failed.chunks(BATCH) {
        let started = Instant::now();
        replayed += replay_if_failed(db, ids, now_ms()).context("can't save the replays")?;
        if failed.len() > BATCH {
            // Leaves most of the time to the server.
            sleep((3 * started.elapsed()).max(Duration::from_millis(20)));
        }
    }
    let when = when(db, path, "hookjar status")?;
    output::print(|out| writeln!(out, "Sending {} again. {when}", count(replayed)))
}

/// Says when the replay happens, or how to find out how it went.
fn when(db: &Connection, path: &Path, look: &str) -> Result<String> {
    if !db::server_is_running(path)? {
        return Ok("The server isn't running, so this happens once it starts.".into());
    }
    let down: bool = db.query_row("SELECT EXISTS (SELECT 1 FROM targets)", [], |row| {
        row.get(0)
    })?;
    if down {
        return Ok("Your app is down, so this happens once it is back.".into());
    }
    Ok(format!("See how it went: {look}"))
}

fn confirm(question: &str, mut answers: impl BufRead) -> Result<bool> {
    let mut err = io::stderr();
    let _ = write!(err, "{question}").and_then(|()| err.flush());

    let mut answer = String::new();
    if answers.read_line(&mut answer)? == 0 {
        eprintln!();
        bail!("nobody answered. Use --yes to replay without a question");
    }
    Ok(["y", "yes"].contains(&answer.trim().to_lowercase().as_str()))
}

fn newest(db: &Connection, event_id: i64) -> rusqlite::Result<Option<Newest>> {
    db.prepare_cached(
        "SELECT id, state, priority, next_attempt_at FROM deliveries
         WHERE event_id = ? AND sent_to IS NULL
         ORDER BY id DESC LIMIT 1",
    )?
    .query_row([event_id], |row| {
        Ok(Newest {
            id: row.get(0)?,
            state: row.get(1)?,
            important: row.get(2)?,
            next_attempt_at: row.get(3)?,
        })
    })
    .optional()
}

fn replay(db: &Connection, event_id: i64, newest: &Newest, now: i64) -> rusqlite::Result<Replayed> {
    if newest.state != "pending" {
        db.prepare_cached(
            "INSERT INTO deliveries (event_id, kind, priority, next_attempt_at)
             VALUES (?, 'replay', ?, ?)",
        )?
        .execute((event_id, newest.important, now))?;
        return Ok(Replayed::Again);
    }
    // A second delivery would send it twice.
    if newest.next_attempt_at <= now {
        return Ok(Replayed::AlreadyDue);
    }
    db.execute(
        "UPDATE deliveries SET next_attempt_at = ? WHERE id = ?",
        (now, newest.id),
    )?;
    Ok(Replayed::Sooner(newest.next_attempt_at - now))
}

/// The oldest comes first.
fn failed(db: &Connection) -> rusqlite::Result<Vec<i64>> {
    db.prepare(&format!("{} ORDER BY d.event_id", db::FAILED))?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// Skips those that someone else has replayed in the meantime. Returns how many are left.
fn replay_if_failed(db: &mut Connection, event_ids: &[i64], now: i64) -> rusqlite::Result<usize> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut replayed = 0;
    for &id in event_ids {
        if let Some(newest) = newest(&tx, id)?
            && newest.state == "failed"
        {
            replay(&tx, id, &newest, now)?;
            replayed += 1;
        }
    }
    tx.commit()?;
    Ok(replayed)
}

/// Sends a webhook to another address, without retries.
fn send_once(db: &mut Connection, path: &Path, id: i64, to: Target) -> Result<()> {
    let Some(event) = read_event(db, id).optional()? else {
        bail!("there is no webhook {id} in {}", path.display());
    };
    let instance = forwarder::new_instance();
    let forwarder = Forwarder::new(to.clone(), &instance, CONNECT_TIMEOUT, TIMEOUT)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("can't start")?;
    let sent = runtime.block_on(forwarder.send(event, id, 1, || {}));
    // Doesn't wait for looking up the name, which can take very long.
    runtime.shutdown_background();

    let reply = match sent {
        Ok(reply) => reply,
        Err(Unreachable(error)) => bail!("can't reach {}: {}", to.origin(), one_line(&error)),
    };
    let success = reply.outcome.is_success();
    output::print(|out| {
        writeln!(out, "{}", one_line(&reply.outcome.to_string()))?;
        match one_paragraph(&reply.start) {
            text if text.is_empty() => Ok(()),
            text => writeln!(out, "  {text}"),
        }
    })?;
    save_test(db, id, &to, reply).context("it was sent, but the result can't be saved")?;
    if !success {
        bail!("{} didn't accept webhook {id}", to.origin());
    }
    Ok(())
}

/// Keeps a test send in the webhook's history. It is never `pending` on disk, so
/// the server doesn't send it.
fn save_test(db: &mut Connection, id: i64, to: &Target, reply: Reply) -> rusqlite::Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO deliveries (event_id, kind, sent_to, next_attempt_at)
         VALUES (?, 'replay', ?, ?)",
        (id, to.to_string(), reply.started_at),
    )?;
    let attempt = Attempt {
        delivery_id: tx.last_insert_rowid(),
        started_at: reply.started_at,
        next: if reply.outcome.is_success() {
            Next::Delivered
        } else {
            Next::Failed
        },
        outcome: reply.outcome,
        reply: reply.start,
    };
    writer::record(&tx, &attempt)?;
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1: delivered. 2: failed, important. 3: retried later. 4: due. 5: failed, and
    /// a later test send worked. 6: failed twice. 7: failed, then replayed and
    /// delivered. 8: delivered, and a later test send failed.
    fn example() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        drop(db::open(&path).unwrap());
        let db = db::open_to_change(&path).unwrap();
        db.execute_batch(
            "INSERT INTO events (id, received_at, method, path, headers, body)
               SELECT value, 0, 'POST', '/', x'', x'' FROM json_each('[1,2,3,4,5,6,7,8]');
             INSERT INTO deliveries
               (id, event_id, kind, priority, state, attempts, next_attempt_at, sent_to) VALUES
               (1,  1, 'auto',   0, 'delivered', 1,  0,   NULL),
               (2,  2, 'auto',   1, 'failed',    20, 0,   NULL),
               (3,  3, 'auto',   0, 'pending',   4,  900, NULL),
               (4,  4, 'auto',   0, 'pending',   4,  100, NULL),
               (5,  5, 'auto',   0, 'failed',    20, 0,   NULL),
               (6,  5, 'replay', 0, 'delivered', 1,  0,   'http://localhost:9999'),
               (7,  6, 'auto',   0, 'failed',    20, 0,   NULL),
               (8,  6, 'replay', 0, 'failed',    20, 0,   NULL),
               (9,  7, 'auto',   0, 'failed',    20, 0,   NULL),
               (10, 7, 'replay', 0, 'delivered', 1,  0,   NULL),
               (11, 8, 'auto',   0, 'delivered', 1,  0,   NULL),
               (12, 8, 'replay', 0, 'failed',    1,  0,   'http://localhost:9999');",
        )
        .unwrap();
        (dir, db)
    }

    fn one(db: &Connection, id: i64) -> Replayed {
        let newest = newest(db, id).unwrap().unwrap();
        replay(db, id, &newest, 500).unwrap()
    }

    /// All deliveries of a webhook, such as "auto failed 20 at 0, replay ...".
    fn deliveries(db: &Connection, event_id: i64) -> String {
        db.query_row(
            "SELECT group_concat(kind || ' ' || state || ' ' || attempts || ' at '
                      || next_attempt_at || iif(priority, ' important', ''), ', ')
             FROM (SELECT * FROM deliveries WHERE event_id = ? ORDER BY id)",
            [event_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn a_finished_webhook_gets_a_new_delivery() {
        let (_dir, db) = example();

        assert_eq!(one(&db, 1), Replayed::Again);
        assert_eq!(
            deliveries(&db, 1),
            "auto delivered 1 at 0, replay pending 0 at 500"
        );
        assert_eq!(one(&db, 2), Replayed::Again);
        assert_eq!(
            deliveries(&db, 2),
            "auto failed 20 at 0 important, replay pending 0 at 500 important"
        );
        // Asking again changes nothing.
        assert_eq!(one(&db, 2), Replayed::AlreadyDue);
        assert_eq!(deliveries(&db, 2).matches("replay").count(), 1);

        assert!(newest(&db, 9).unwrap().is_none());
    }

    #[test]
    fn a_webhook_that_is_retried_is_not_sent_twice() {
        let (_dir, db) = example();

        assert_eq!(one(&db, 3), Replayed::Sooner(400));
        assert_eq!(deliveries(&db, 3), "auto pending 4 at 500");
        assert_eq!(one(&db, 4), Replayed::AlreadyDue);
        assert_eq!(deliveries(&db, 4), "auto pending 4 at 100");
    }

    #[test]
    fn only_failed_ones_are_replayed_together() {
        let (_dir, mut db) = example();
        let failed_ones = failed(&db).unwrap();
        assert_eq!(failed_ones, [2, 5, 6]);

        // Meanwhile, someone else has replayed one, and removed another.
        one(&db, 5);
        db.execute("DELETE FROM events WHERE id = 6", []).unwrap();
        assert_eq!(replay_if_failed(&mut db, &failed_ones, 600).unwrap(), 1);

        assert!(deliveries(&db, 2).ends_with("replay pending 0 at 600 important"));
        assert_eq!(deliveries(&db, 5).matches("pending").count(), 1);
        assert!(failed(&db).unwrap().is_empty());
        for untouched in [1, 3, 4, 7, 8] {
            let deliveries = deliveries(&db, untouched);
            assert!(!deliveries.contains("at 600"), "{deliveries}");
        }
    }

    #[test]
    fn only_a_clear_yes_counts() {
        for (answer, expected) in [
            ("y\n", true),
            ("Yes\r\n", true),
            (" y ", true),
            ("n\n", false),
            ("\n", false),
            ("yeah\n", false),
        ] {
            assert_eq!(confirm("", answer.as_bytes()).unwrap(), expected);
        }
        let error = confirm("", &b""[..]).unwrap_err().to_string();
        assert!(error.contains("--yes"), "{error}");
    }

    #[test]
    fn a_test_send_is_kept_but_changes_nothing() {
        let (_dir, mut db) = example();
        let to: Target = "http://localhost:3000/x".parse().unwrap();

        let reply = Reply::error(700, Duration::from_millis(9), "no reply within 30s".into());
        save_test(&mut db, 1, &to, reply).unwrap();

        let saved: (String, String, i64, i64, String) = db
            .query_row(
                "SELECT d.sent_to, d.state, d.attempts, d.finished_at, a.error
                 FROM deliveries d JOIN attempts a ON a.delivery_id = d.id",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        let (sent_to, error) = ("http://localhost:3000/x", "no reply within 30s");
        assert_eq!(
            saved,
            (sent_to.into(), "failed".into(), 1, 709, error.into())
        );
        assert_eq!(newest(&db, 1).unwrap().unwrap().id, 1);
        assert_eq!(failed(&db).unwrap(), [2, 5, 6]);
    }
}
