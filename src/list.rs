//! `hookjar list`: the newest webhooks and their state.

use std::io::{self, Write};

use anyhow::Result;
use rusqlite::{Connection, Row};
use serde::Serialize;

use crate::cli::ListArgs;
use crate::db;
use crate::output::{self, Outcome, one_line};
use crate::time::{ago, now_ms};

const MAX_PATH_WIDTH: usize = 40;

#[derive(Debug, Serialize)]
struct Webhook {
    id: i64,
    received_at: String,
    #[serde(skip)]
    received_ms: i64,
    method: String,
    /// Without the query string, because it can contain secrets.
    path: String,
    state: String,
    tries: i64,
    last_result: Option<Outcome>,
}

#[derive(Clone, Copy, Debug)]
enum Filter {
    All,
    Failed,
    Pending,
}

pub fn run(args: ListArgs) -> Result<()> {
    let filter = match (args.failed, args.pending) {
        (true, _) => Filter::Failed,
        (_, true) => Filter::Pending,
        _ => Filter::All,
    };
    let path = args.db.path()?;
    // Read everything before printing. The output may go to a pager, and a
    // database that stays open for reading can't clean up its log file.
    let webhooks = load(&db::open_to_read(&path)?, filter, args.limit)?;

    if args.json {
        let json = serde_json::to_string_pretty(&webhooks)?;
        return output::print(|out| {
            output::write_text(out, &json)?;
            writeln!(out)
        });
    }
    output::print(|out| {
        if webhooks.is_empty() {
            let kind = match filter {
                Filter::All => "",
                Filter::Failed => "failed ",
                Filter::Pending => "pending ",
            };
            return writeln!(out, "No {kind}webhooks in {}", path.display());
        }
        write_table(out, &webhooks, now_ms())
    })
}

/// An event's state is the state of its newest delivery, without test sends.
fn query(filter: Filter) -> String {
    // Finds the few that match through an index instead of checking every
    // webhook. SQLite only uses these indexes if the query repeats their WHERE.
    let only = match filter {
        Filter::All => "",
        Filter::Failed => {
            "WHERE d.state = 'failed' AND e.id IN
               (SELECT event_id FROM deliveries WHERE state = 'failed' AND state <> 'pending')"
        }
        Filter::Pending => {
            "WHERE d.state = 'pending' AND e.id IN
               (SELECT event_id FROM deliveries WHERE state = 'pending')"
        }
    };
    format!(
        "SELECT e.id, e.received_at,
                strftime('%Y-%m-%dT%H:%M:%fZ', e.received_at / 1000.0, 'unixepoch'),
                e.method, e.path, d.state, d.attempts,
                a.duration_ms, a.status_code, a.error
         FROM events e
         JOIN deliveries d ON d.id =
           (SELECT max(id) FROM deliveries WHERE event_id = e.id AND sent_to IS NULL)
         LEFT JOIN attempts a ON a.id =
           (SELECT max(id) FROM attempts WHERE delivery_id = d.id)
         {only}
         ORDER BY e.id DESC
         LIMIT ?"
    )
}

fn load(db: &Connection, filter: Filter, limit: u32) -> rusqlite::Result<Vec<Webhook>> {
    db.prepare(&query(filter))?
        .query_map([limit], read)?
        .collect()
}

fn read(row: &Row) -> rusqlite::Result<Webhook> {
    let mut path: String = row.get(4)?;
    path.truncate(path.find('?').unwrap_or(path.len()));
    let last_result = match row.get(7)? {
        Some(duration_ms) => Some(Outcome {
            duration_ms,
            status: row.get(8)?,
            error: row.get(9)?,
        }),
        None => None,
    };
    Ok(Webhook {
        id: row.get(0)?,
        received_ms: row.get(1)?,
        received_at: row.get(2)?,
        method: row.get(3)?,
        path,
        state: row.get(5)?,
        tries: row.get(6)?,
        last_result,
    })
}

fn write_table(out: &mut impl Write, webhooks: &[Webhook], now: i64) -> io::Result<()> {
    let titles = [
        "ID",
        "RECEIVED",
        "METHOD",
        "PATH",
        "STATE",
        "TRIES",
        "LAST RESULT",
    ];
    let mut lines = vec![titles.map(String::from)];
    lines.extend(webhooks.iter().map(|webhook| {
        [
            webhook.id.to_string(),
            ago(webhook.received_ms, now),
            webhook.method.clone(),
            shorten(one_line(&webhook.path)),
            webhook.state.clone(),
            webhook.tries.to_string(),
            match &webhook.last_result {
                Some(outcome) => one_line(&outcome.to_string()),
                None => "-".into(),
            },
        ]
    }));

    let mut widths = [0; 7];
    for line in &lines {
        for (width, cell) in widths.iter_mut().zip(line) {
            *width = cell.chars().count().max(*width);
        }
    }
    for line in &lines {
        let [columns @ .., last] = line;
        for (cell, width) in columns.iter().zip(widths) {
            write!(out, "{cell:<width$}  ")?;
        }
        writeln!(out, "{last}")?;
    }
    Ok(())
}

fn shorten(text: String) -> String {
    if text.chars().count() <= MAX_PATH_WIDTH {
        return text;
    }
    text.chars().take(MAX_PATH_WIDTH - 1).chain(['…']).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1: delivered at the second try. 2: failed. 3: failed, then replayed and
    /// waiting. 4: new. 5: failed, and a later test send worked.
    fn example() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let db = db::open(&dir.path().join("hookjar.db")).unwrap();
        db.execute_batch(
            "INSERT INTO events (id, received_at, method, path, headers, body) VALUES
               (1, 1798037652377, 'POST', '/stripe?key=abc', x'', x''),
               (2, 1798037653000, 'PUT',  '/a', x'', x''),
               (3, 1798037654000, 'POST', '/b', x'', x''),
               (4, 1798037655000, 'POST', '/c', x'', x''),
               (5, 1798037656000, 'POST', '/d', x'', x'');
             INSERT INTO deliveries
               (id, event_id, kind, state, attempts, next_attempt_at, finished_at, sent_to) VALUES
               (1, 1, 'auto',   'delivered', 2, 0, 1,    NULL),
               (2, 2, 'auto',   'failed',    1, 0, 1,    NULL),
               (3, 3, 'auto',   'failed',    1, 0, 1,    NULL),
               (4, 3, 'replay', 'pending',   0, 0, NULL, NULL),
               (5, 4, 'auto',   'pending',   0, 0, NULL, NULL),
               (6, 5, 'auto',   'failed',    1, 0, 1,    NULL),
               (7, 5, 'replay', 'delivered', 1, 0, 1,    'http://localhost:9999');
             INSERT INTO attempts (delivery_id, started_at, duration_ms, status_code, error) VALUES
               (1, 0, 12, 500,  NULL),
               (1, 0, 38, 200,  NULL),
               (2, 0, 30, NULL, 'timed out' || char(27) || '[2J'),
               (3, 0, 7,  500,  NULL),
               (6, 0, 8,  503,  NULL),
               (7, 0, 9,  200,  NULL);",
        )
        .unwrap();
        (dir, db)
    }

    fn ids(db: &Connection, filter: Filter, limit: u32) -> Vec<i64> {
        let webhooks = load(db, filter, limit).unwrap();
        webhooks.iter().map(|webhook| webhook.id).collect()
    }

    #[test]
    fn newest_first_and_filtered_by_the_newest_delivery() {
        let (_dir, db) = example();

        assert_eq!(ids(&db, Filter::All, 20), [5, 4, 3, 2, 1]);
        assert_eq!(ids(&db, Filter::All, 2), [5, 4]);
        assert_eq!(ids(&db, Filter::Failed, 20), [5, 2]);
        assert_eq!(ids(&db, Filter::Failed, 1), [5]);
        assert_eq!(ids(&db, Filter::Pending, 20), [4, 3]);
    }

    #[test]
    fn table() {
        let (_dir, db) = example();
        db.execute(
            "UPDATE events SET path = '/' || printf('%.*c', 60, 'x') WHERE id = 4",
            [],
        )
        .unwrap();

        let mut out = Vec::new();
        let webhooks = load(&db, Filter::All, 20).unwrap();
        write_table(&mut out, &webhooks, 1798037657000).unwrap();

        let long = format!("/{}…", "x".repeat(38));
        let gap = " ".repeat(38);
        let expected = format!(
            "ID  RECEIVED  METHOD  PATH{}  STATE      TRIES  LAST RESULT\n\
             5   1s ago    POST    /d{gap}  failed     1      503 in 8ms\n\
             4   2s ago    POST    {long}  pending    0      -\n\
             3   3s ago    POST    /b{gap}  pending    0      -\n\
             2   4s ago    PUT     /a{gap}  failed     1      timed out\\u001b[2J\n\
             1   4s ago    POST    /stripe{}  delivered  2      200 in 38ms\n",
            " ".repeat(36),
            " ".repeat(33),
        );
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }

    #[test]
    fn json() {
        let (_dir, db) = example();
        let webhooks = load(&db, Filter::All, 20).unwrap();

        assert_eq!(
            serde_json::to_string(&webhooks[4]).unwrap(),
            r#"{"id":1,"received_at":"2026-12-23T14:54:12.377Z","method":"POST","path":"/stripe","state":"delivered","tries":2,"last_result":{"status":200,"error":null,"duration_ms":38}}"#
        );
        assert_eq!(
            serde_json::to_value(&webhooks[1]).unwrap()["last_result"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn filters_use_an_index() {
        let (_dir, db) = example();
        for (filter, index) in [
            (Filter::Failed, "deliveries_done"),
            (Filter::Pending, "deliveries_due"),
        ] {
            let plan: Vec<String> = db
                .prepare(&format!("EXPLAIN QUERY PLAN {}", query(filter)))
                .unwrap()
                .query_map([20], |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let plan = plan.join("\n");
            assert!(plan.contains(index), "{plan}");
            assert!(!plan.contains("SCAN e"), "{plan}");
        }
    }
}
