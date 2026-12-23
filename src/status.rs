//! `hookjar status`: did I miss anything?

use std::io::{self, Write};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

use crate::cli::StatusArgs;
use crate::db;
use crate::outcome::Outcome;
use crate::output::{self, one_line};
use crate::time::{ago, now_ms, short};

#[derive(Debug)]
struct Status {
    down: Option<Down>,
    /// When the newest try ended, and how.
    last_try: Option<(i64, Outcome)>,
    waiting: i64,
    /// When the oldest one that is waiting was received.
    oldest: Option<i64>,
    failed: i64,
}

#[derive(Debug)]
struct Down {
    origin: String,
    since: i64,
    error: String,
}

pub fn run(args: StatusArgs) -> Result<()> {
    let path = args.db.path()?;
    let status = load(&mut db::open_to_read(&path)?)?;
    let running = db::server_is_running(&path)?;
    output::print(|out| write(out, &status, running, now_ms()))
}

fn load(db: &mut Connection) -> rusqlite::Result<Status> {
    // One transaction, so that all numbers are from the same moment.
    let tx = db.transaction()?;
    let down = tx
        .query_row(
            "SELECT origin, down_since, last_error FROM targets",
            [],
            |row| {
                Ok(Down {
                    origin: row.get(0)?,
                    since: row.get(1)?,
                    error: row.get(2)?,
                })
            },
        )
        .optional()?;
    let last_try = tx
        .query_row(
            "SELECT a.started_at + a.duration_ms, a.duration_ms, a.status_code, a.error
             FROM attempts a JOIN deliveries d ON d.id = a.delivery_id
             WHERE d.sent_to IS NULL
             ORDER BY a.id DESC LIMIT 1",
            [],
            |row| {
                let outcome = Outcome {
                    duration_ms: row.get(1)?,
                    status: row.get(2)?,
                    error: row.get(3)?,
                };
                Ok((row.get(0)?, outcome))
            },
        )
        .optional()?;
    let (waiting, oldest) = tx.query_row(
        "SELECT count, (SELECT received_at FROM events WHERE id = oldest)
         FROM (SELECT count(*) AS count, min(event_id) AS oldest
               FROM deliveries WHERE state = 'pending')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let failed = tx.query_row(
        &format!("SELECT count(*) FROM ({})", db::FAILED),
        [],
        |row| row.get(0),
    )?;
    Ok(Status {
        down,
        last_try,
        waiting,
        oldest,
        failed,
    })
}

fn write(out: &mut impl Write, status: &Status, running: bool, now: i64) -> io::Result<()> {
    let server = if running {
        "running"
    } else {
        "NOT RUNNING, so webhooks are neither received nor delivered"
    };
    writeln!(out, "Server    {server}")?;

    let app = match (&status.down, &status.last_try) {
        // Without a server, nobody knows whether this is still true.
        (Some(down), _) if running => {
            let error = one_line(&down.error);
            let time = short(now - down.since);
            format!("DOWN for {time}, can't reach {}: {error}", down.origin)
        }
        (_, Some((ended_at, outcome))) => {
            let outcome = one_line(&outcome.to_string());
            format!("last try {}: {outcome}", ago(*ended_at, now))
        }
        (_, None) => "nothing was sent to it yet".into(),
    };
    writeln!(out, "App       {app}")?;

    write!(out, "Waiting   {}", status.waiting)?;
    if let Some(oldest) = status.oldest {
        write!(out, ", the oldest came {}", ago(oldest, now))?;
    }
    write!(out, "\nFailed    {}", status.failed)?;
    if status.failed > 0 {
        write!(out, ", see them with: hookjar list --failed")?;
    }
    writeln!(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(db: &mut Connection, running: bool) -> String {
        let mut out = Vec::new();
        write(&mut out, &load(db).unwrap(), running, 1_000_000).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn everything_at_a_glance() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = db::open(&dir.path().join("hookjar.db")).unwrap();
        assert_eq!(
            shown(&mut db, true),
            "Server    running\n\
             App       nothing was sent to it yet\n\
             Waiting   0\n\
             Failed    0\n"
        );

        // 1: failed, with a later test send. 2 and 3: waiting. 4: failed, replayed
        // and delivered.
        db.execute_batch(
            "INSERT INTO events (id, received_at, method, path, headers, body) VALUES
               (1, 100000, 'POST', '/', x'', x''),
               (2, 700000, 'POST', '/', x'', x''),
               (3, 800000, 'POST', '/', x'', x''),
               (4, 850000, 'POST', '/', x'', x'');
             INSERT INTO deliveries
               (id, event_id, kind, state, attempts, next_attempt_at, sent_to) VALUES
               (1, 1, 'auto',   'failed',    1, 0, NULL),
               (2, 3, 'auto',   'pending',   0, 0, NULL),
               (3, 2, 'auto',   'pending',   0, 5, NULL),
               (4, 4, 'auto',   'failed',    1, 0, NULL),
               (5, 4, 'replay', 'delivered', 1, 0, NULL),
               (6, 1, 'replay', 'delivered', 1, 0, 'http://localhost:9999');
             INSERT INTO attempts (delivery_id, started_at, duration_ms, status_code) VALUES
               (1, 100000, 5,    500),
               (5, 938000, 2000, 204),
               (6, 999000, 5,    200);",
        )
        .unwrap();
        let rest = "Waiting   2, the oldest came 5m ago\n\
                    Failed    1, see them with: hookjar list --failed\n";
        assert_eq!(
            shown(&mut db, true),
            format!("Server    running\nApp       last try 1m ago: 204 in 2000ms\n{rest}")
        );

        db.execute(
            "INSERT INTO targets VALUES ('http://localhost:8080', 760000, 'refused' || char(27))",
            [],
        )
        .unwrap();
        assert_eq!(
            shown(&mut db, true),
            format!(
                "Server    running\n\
                 App       DOWN for 4m, can't reach http://localhost:8080: refused\\u001b\n{rest}"
            )
        );
        assert_eq!(
            shown(&mut db, false),
            format!(
                "Server    NOT RUNNING, so webhooks are neither received nor delivered\n\
                 App       last try 1m ago: 204 in 2000ms\n{rest}"
            )
        );
    }
}
