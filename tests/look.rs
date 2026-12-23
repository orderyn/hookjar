//! Runs `hookjar list` and `hookjar show` the way a user would.

mod common;

use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::{Server, post, wait_until};

fn hookjar(db: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hookjar"));
    command.args(args).arg("--db").arg(db);
    command
}

fn run(db: &Path, args: &[&str]) -> Output {
    hookjar(db, args).output().unwrap()
}

/// Checks that it worked and returns what it printed.
fn stdout(db: &Path, args: &[&str]) -> String {
    let out = run(db, args);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {errors}");
    assert!(errors.is_empty(), "{args:?}: {errors}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn look_while_the_server_runs_and_after_it_was_killed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let mut server = Server::start(&db);
    assert!(stdout(&db, &["list"]).starts_with("No webhooks in "));

    let body = b"{\"hello\":\"world\"}";
    assert_eq!(post(server.address, "/stripe?a=1", body).unwrap(), 200);
    let binary = b"\x00\xff\r\n\x1f\x8b";
    assert_eq!(post(server.address, "/github", binary).unwrap(), 200);
    wait_until("it noticed that there is no app", || {
        stdout(&db, &["list"]).contains("app is down")
    });

    for running in [true, false] {
        if !running {
            server.kill();
        }

        let table = stdout(&db, &["list"]);
        let lines: Vec<Vec<_>> = table
            .lines()
            .map(|line| line.split_whitespace().collect())
            .collect();
        assert_eq!(lines.len(), 3, "{table}");
        assert_eq!(lines[1][0], "2", "{table}");
        for (line, path) in [(1, "/github"), (2, "/stripe")] {
            let expected = ["POST", path, "pending", "0", "app", "is", "down"];
            assert_eq!(lines[line][3..], expected);
        }

        let json: serde_json::Value =
            serde_json::from_str(&stdout(&db, &["list", "--json", "--limit", "1"])).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 1);
        assert_eq!(json[0]["id"], 2);
        assert_eq!(stdout(&db, &["list", "--failed", "--json"]).trim(), "[]");

        let shown = stdout(&db, &["show", "1"]);
        assert!(shown.contains("POST /stripe?(hidden"), "{shown}");
        assert!(shown.contains("The app is down: "), "{shown}");
        assert!(shown.ends_with("{\n  \"hello\": \"world\"\n}\n"), "{shown}");
        assert_eq!(run(&db, &["show", "2", "--raw"]).stdout, binary);
    }

    // Looking at it must not get in the way of the next server.
    let server = Server::start(&db);
    assert_eq!(post(server.address, "/", b"x").unwrap(), 200);
    assert!(stdout(&db, &["list"]).contains("\n3 "));
}

#[test]
fn mistakes_are_explained() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");

    let out = run(&db, &["list"]);
    assert_eq!(out.status.code(), Some(1));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("there is no database at"), "{error}");
    assert!(!db.exists());

    let _server = Server::start(&db);
    let out = run(&db, &["show", "7"]);
    assert_eq!(out.status.code(), Some(1));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("there is no webhook 7"), "{error}");

    for wrong in [
        &["show"][..],
        &["show", "abc"],
        &["show", "0"],
        &["list", "--limit", "0"],
        &["list", "--failed", "--pending"],
        &["show", "1", "--raw", "--secrets"],
    ] {
        assert_eq!(run(&db, wrong).status.code(), Some(2), "{wrong:?}");
    }
}

#[test]
fn a_reader_that_stops_early_is_fine() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let server = Server::start(&db);
    // More than a pipe can hold.
    let body = "line\n".repeat(200_000);
    assert_eq!(post(server.address, "/", body.as_bytes()).unwrap(), 200);

    let mut show = hookjar(&db, &["show", "1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    show.stdout.take().unwrap().read_exact(&mut [0; 7]).unwrap();

    let out = show.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(out.status.code(), Some(0));
}
