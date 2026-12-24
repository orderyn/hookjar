//! Deletes old webhooks while the real program runs.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::{App, NO_APP, Server, post, wait_until};
use rusqlite::Connection;

fn hookjar(db: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hookjar"))
        .args(args)
        .arg("--db")
        .arg(db)
        .output()
        .unwrap()
}

/// ID and state of each webhook, the newest first.
fn list(db: &Path) -> Vec<String> {
    let out = hookjar(db, &["list"]);
    assert!(out.status.success());
    let table = String::from_utf8(out.stdout).unwrap();
    let rows = table.lines().skip(1).map(|line| {
        let words: Vec<_> = line.split_whitespace().collect();
        format!("{} {}", words[0], words[5])
    });
    rows.collect()
}

/// Lets an app accept or refuse webhooks, then moves them back in time.
fn finished(db: &Path, webhooks: &[(&str, &[u8], i64)]) {
    let app = App::start("127.0.0.1:0", |request| {
        if request.head[0].contains("/bad") {
            500
        } else {
            200
        }
    });
    let options = ["--forward", &app.url(), "--max-attempts", "1"];
    let mut server = Server::start_with(db, &options);
    for (path, body, _) in webhooks {
        assert_eq!(post(server.address, path, body).unwrap(), 200);
    }
    wait_until("all are done", || {
        !list(db).iter().any(|row| row.ends_with(" pending"))
    });
    server.kill();

    let file = Connection::open(db).unwrap();
    for (id, (_, _, days)) in (1..).zip(webhooks) {
        let ms = days * 24 * 60 * 60 * 1000;
        for sql in [
            "UPDATE events SET received_at = received_at - ? WHERE id = ?",
            "UPDATE deliveries SET finished_at = finished_at - ? WHERE event_id = ?",
        ] {
            assert_eq!(file.execute(sql, [ms, id]).unwrap(), 1);
        }
    }
}

#[test]
fn old_webhooks_are_deleted_but_never_waiting_ones() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let large = vec![b'x'; 5_000_000];
    finished(
        &db,
        &[
            ("/good", &large, 8),
            ("/bad", b"x", 31),
            ("/good", b"x", 6),
            ("/bad", b"x", 29),
            ("/good", b"x", 100),
        ],
    );
    // A very old one that waits again.
    let out = hookjar(&db, &["replay", "5"]);
    assert!(out.status.success());
    assert!(std::fs::metadata(&db).unwrap().len() > 5_000_000);

    let server = Server::start(&db);
    assert_eq!(post(server.address, "/", b"new").unwrap(), 200);
    wait_until("it is in the log", || {
        server.log().contains("deleted 2 old webhook(s)")
    });
    assert_eq!(
        list(&db),
        ["6 pending", "5 pending", "4 failed", "3 delivered"]
    );
    wait_until("the space of the large one is free", || {
        std::fs::metadata(&db).unwrap().len() < 1_000_000
    });

    for args in [
        &["show", "1"][..],
        &["replay", "1"],
        &["replay", "1", "--to", NO_APP],
    ] {
        let out = hookjar(&db, args);
        assert_eq!(out.status.code(), Some(1));
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("webhook 1 was old, so it was deleted"),
            "{error}"
        );
    }
}

#[test]
fn the_time_can_be_chosen() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    finished(
        &db,
        &[("/good", b"x", 50), ("/bad", b"x", 50), ("/good", b"x", 70)],
    );

    // Each time, exactly one is too old.
    for (options, variables, left) in [
        (
            &[][..],
            &[("HOOKJAR_KEEP", "60d"), ("HOOKJAR_KEEP_FAILED", "60d")][..],
            &["2 failed", "1 delivered"][..],
        ),
        (
            &["--keep", "1199h", "--keep-failed", "1201h"],
            &[],
            &["2 failed"],
        ),
        (&["--keep-failed", "49d"], &[], &[]),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hookjar"));
        command
            .args(["listen", "--port", "0", "--forward", NO_APP, "--db"])
            .arg(&db)
            .args(options)
            .envs(variables.iter().copied());
        let server = Server::run(&mut command);
        wait_until("one is deleted", || {
            server.log().contains("deleted 1 old webhook(s)")
        });
        assert_eq!(list(&db), left);
    }
}
