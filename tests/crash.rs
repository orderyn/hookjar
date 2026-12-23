//! The main promise: once hookjar says 200, the webhook is on disk.
//!
//! Set HOOKJAR_CRASH_ROUNDS for a longer run.

mod common;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use common::{Server, post};
use rusqlite::Connection;

const SENDERS: usize = 8;

#[test]
fn kill_9_never_loses_a_confirmed_webhook() {
    let rounds: u64 = std::env::var("HOOKJAR_CRASH_ROUNDS")
        .map_or(10, |n| n.parse().expect("HOOKJAR_CRASH_ROUNDS is a number"));
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");

    let next = AtomicU64::new(1);
    let mut confirmed = HashSet::new();
    let mut interrupted = 0;

    for round in 0..rounds {
        let mut server = Server::start(&db);
        let address = server.address;
        let (results, received) = mpsc::channel();

        std::thread::scope(|scope| {
            for _ in 0..SENDERS {
                let (next, results) = (&next, results.clone());
                scope.spawn(move || {
                    loop {
                        let n = next.fetch_add(1, Ordering::Relaxed);
                        let status = post(address, "/crash", &body(n));
                        let alive = status.is_ok();
                        results.send((n, status)).unwrap();
                        if !alive {
                            return;
                        }
                    }
                });
            }
            drop(results);
            // A different moment each round.
            std::thread::sleep(Duration::from_millis(60 + round * 37 % 150));
            server.kill();
        });

        let before = confirmed.len();
        for (n, status) in received {
            match status {
                Ok(200) => _ = confirmed.insert(n),
                Ok(status) => panic!("webhook {n} got {status}"),
                Err(_) => interrupted += 1,
            }
        }
        assert!(confirmed.len() > before, "round {round} confirmed nothing");
    }
    assert!(interrupted > 0, "no request was running when hookjar died");

    let db = Connection::open(&db).unwrap();
    let check: String = db
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");

    // Each stored webhook is whole and has exactly one delivery waiting.
    let mut stored = HashSet::new();
    let mut query = db
        .prepare(
            "SELECT body, (SELECT count(*) FROM deliveries
                           WHERE event_id = events.id AND state = 'pending') FROM events",
        )
        .unwrap();
    let rows = query
        .query_map([], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get(1)?)))
        .unwrap();
    for row in rows {
        let (bytes, waiting): (Vec<u8>, i64) = row.unwrap();
        let n = std::str::from_utf8(&bytes[..20]).unwrap().parse().unwrap();
        assert_eq!(bytes, body(n), "webhook {n} is damaged");
        assert_eq!(waiting, 1, "webhook {n}");
        stored.insert(n);
    }

    let lost: Vec<_> = confirmed.difference(&stored).collect();
    println!(
        "{rounds} rounds: {} confirmed, {} stored, {interrupted} interrupted, {} lost",
        confirmed.len(),
        stored.len(),
        lost.len()
    );
    assert!(lost.is_empty(), "lost after a 200: {lost:?}");
}

/// Starts with the number and has a length that depends on it.
fn body(n: u64) -> Vec<u8> {
    let mut body = format!("{n:020}").into_bytes();
    body.resize(20 + (n as usize * 131) % 9000, b'.');
    body
}
