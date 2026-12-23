//! The main promise: once hookjar says 200, the webhook is on disk, and it stays
//! there until the app has accepted it.
//!
//! Set HOOKJAR_CRASH_ROUNDS for a longer run.

mod common;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use common::{App, NO_APP, Request, Server, post, wait_until};
use rusqlite::Connection;

const SENDERS: usize = 8;
const FIRST_TRY: &str = "hookjar-attempt: 1";

/// Kills hookjar again and again while webhooks arrive. Returns the numbers of
/// those that it confirmed.
fn crash(db: &Path, forward: &str) -> HashSet<u64> {
    let rounds: u64 = std::env::var("HOOKJAR_CRASH_ROUNDS")
        .map_or(10, |n| n.parse().expect("HOOKJAR_CRASH_ROUNDS is a number"));
    let next = AtomicU64::new(1);
    let mut confirmed = HashSet::new();
    let mut interrupted = 0;

    for round in 0..rounds {
        let mut server = Server::start_with(db, &["--forward", forward]);
        let address = server.address;
        let (results, received) = mpsc::channel();

        let first = std::thread::scope(|scope| {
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
            // On a slow disk, this can take longer than the wait below.
            let first = received.recv().unwrap();
            // A different moment each round.
            std::thread::sleep(Duration::from_millis(60 + round * 37 % 150));
            server.kill();
            first
        });

        let before = confirmed.len();
        for (n, status) in std::iter::once(first).chain(received) {
            match status {
                Ok(200) => _ = confirmed.insert(n),
                Ok(status) => panic!("webhook {n} got {status}"),
                Err(_) => interrupted += 1,
            }
        }
        assert!(confirmed.len() > before, "round {round} confirmed nothing");
    }
    assert!(interrupted > 0, "no request was running when hookjar died");

    let check: String = Connection::open(db)
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    println!(
        "{rounds} rounds: {} confirmed, {interrupted} interrupted",
        confirmed.len()
    );
    confirmed
}

#[test]
fn kill_9_never_loses_a_confirmed_webhook() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let confirmed = crash(&db, NO_APP);

    // Each stored webhook is whole and has exactly one delivery waiting.
    let db = Connection::open(&db).unwrap();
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
        let n = number(&bytes);
        assert_eq!(bytes, body(n), "webhook {n} is damaged");
        assert_eq!(waiting, 1, "webhook {n}");
        stored.insert(n);
    }

    let lost: Vec<_> = confirmed.difference(&stored).collect();
    println!("{} stored, {} lost", stored.len(), lost.len());
    assert!(lost.is_empty(), "lost after a 200: {lost:?}");
}

#[test]
fn kill_9_while_delivering_only_causes_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    // Some webhooks are accepted only at the second try.
    let accepts = |request: &Request| {
        let first = request.head.contains(&FIRST_TRY.to_owned());
        !(first && number(&request.body).is_multiple_of(50))
    };
    let app = App::start("127.0.0.1:0", move |request| {
        // Slow enough that hookjar always dies while the app is busy.
        std::thread::sleep(Duration::from_millis(3));
        if accepts(request) { 200 } else { 500 }
    });
    let confirmed = crash(&db, &app.url());

    // The last run delivers everything that is left.
    let _server = Server::start_with(&db, &["--forward", &app.url()]);
    let db = Connection::open(&db).unwrap();
    let count = |state: &str| -> i64 {
        db.query_row(
            "SELECT count(*) FROM deliveries WHERE state = ?",
            [state],
            |row| row.get(0),
        )
        .unwrap()
    };
    wait_until("nothing is waiting", || count("pending") == 0);
    assert_eq!(count("failed"), 0);

    let mut accepted: HashMap<u64, u32> = HashMap::new();
    for request in app.requests() {
        let n = number(&request.body);
        assert_eq!(request.body, body(n), "webhook {n} is damaged");
        if accepts(&request) {
            *accepted.entry(n).or_default() += 1;
        }
    }
    let lost: Vec<_> = confirmed
        .iter()
        .filter(|n| !accepted.contains_key(n))
        .collect();
    let twice = accepted.values().filter(|&&times| times > 1).count();
    println!(
        "the app accepted {}, {twice} of them more than once, {} lost",
        accepted.len(),
        lost.len()
    );
    assert!(lost.is_empty(), "the app never accepted {lost:?}");
    assert!(twice > 0, "hookjar never died while the app was busy");
}

/// Starts with the number and has a length that depends on it.
fn body(n: u64) -> Vec<u8> {
    let mut body = format!("{n:020}").into_bytes();
    body.resize(20 + (n as usize * 131) % 9000, b'.');
    body
}

fn number(body: &[u8]) -> u64 {
    std::str::from_utf8(&body[..20]).unwrap().parse().unwrap()
}
