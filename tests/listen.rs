//! Runs `hookjar listen` the way a user would.

mod common;

use std::process::Command;

use common::{Server, post};

#[test]
fn webhooks_are_still_there_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");

    for expected in 1..=2 {
        let server = Server::start(&db);
        assert_eq!(post(server.address, "/stripe", b"{}").unwrap(), 200);

        let count: i64 = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row("SELECT count(*) FROM events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, expected);
    }
}

#[test]
fn a_second_server_on_the_same_file_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let _first = Server::start(&db);

    let second = Command::new(env!("CARGO_BIN_EXE_hookjar"))
        .args(["listen", "--port", "0", "--db"])
        .arg(&db)
        .output()
        .unwrap();

    assert_eq!(second.status.code(), Some(1));
    let error = String::from_utf8_lossy(&second.stderr);
    assert!(
        error.contains("another hookjar is already using"),
        "{error}"
    );
}

#[test]
fn a_port_in_use_is_explained() {
    let dir = tempfile::tempdir().unwrap();
    let first = Server::start(&dir.path().join("first.db"));

    let second = Command::new(env!("CARGO_BIN_EXE_hookjar"))
        .args([
            "listen",
            "--port",
            &first.address.port().to_string(),
            "--db",
        ])
        .arg(dir.path().join("second.db"))
        .output()
        .unwrap();

    assert_eq!(second.status.code(), Some(1));
    let error = String::from_utf8_lossy(&second.stderr);
    assert!(error.contains("can't listen on 127.0.0.1"), "{error}");
}

#[cfg(unix)]
#[test]
fn sigterm_stops_it_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(&dir.path().join("hookjar.db"));
    assert_eq!(post(server.address, "/", b"x").unwrap(), 200);

    let pid = server.process.id().to_string();
    assert!(Command::new("kill").arg(&pid).status().unwrap().success());

    assert_eq!(server.process.wait().unwrap().code(), Some(0));
}
