//! Runs `hookjar replay` and `hookjar status` the way a user would.

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

use common::{App, NO_APP, Server, free_address, post, wait_until};

/// Runs a command and answers its question.
fn answer(db: &Path, args: &[&str], answer: &str) -> Output {
    let mut process = Command::new(env!("CARGO_BIN_EXE_hookjar"))
        .args(args)
        .arg("--db")
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // It doesn't read this if it has no question.
    let _ = process.stdin.take().unwrap().write_all(answer.as_bytes());
    process.wait_with_output().unwrap()
}

/// Checks that it worked and returns what it printed.
fn ok(db: &Path, args: &[&str]) -> String {
    let out = answer(db, args, "");
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {errors}");
    assert!(errors.is_empty(), "{args:?}: {errors}");
    String::from_utf8(out.stdout).unwrap()
}

/// Checks that it failed and returns the error.
fn error(db: &Path, args: &[&str]) -> String {
    let out = answer(db, args, "");
    assert_eq!(out.status.code(), Some(1), "{args:?}");
    String::from_utf8(out.stderr).unwrap()
}

/// The state of each webhook, the oldest first.
fn states(db: &Path) -> Vec<String> {
    let json: serde_json::Value = serde_json::from_str(&ok(db, &["list", "--json"])).unwrap();
    let mut states: Vec<_> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|webhook| webhook["state"].as_str().unwrap().to_owned())
        .collect();
    states.reverse();
    states
}

/// An app whose replies can be changed.
fn app(status: u16) -> (App, Arc<AtomicU16>) {
    let status = Arc::new(AtomicU16::new(status));
    let reply = status.clone();
    let app = App::start("127.0.0.1:0", move |_| reply.load(Ordering::Relaxed));
    (app, status)
}

#[test]
fn failed_webhooks_arrive_after_the_app_is_fixed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let (app, status) = app(500);
    let server = Server::start_with(&db, &["--forward", &app.url(), "--max-attempts", "1"]);
    for body in ["one", "two", "three"] {
        assert_eq!(
            post(server.address, "/a?b=c", body.as_bytes()).unwrap(),
            200
        );
    }
    wait_until("all have failed", || states(&db) == ["failed"; 3]);
    let shown = ok(&db, &["status"]);
    assert!(shown.starts_with("Server    running\n"), "{shown}");
    assert!(shown.contains("ago: 500 in "), "{shown}");
    assert!(shown.contains("Waiting   0\nFailed    3, see "), "{shown}");

    // Without a yes, nothing happens.
    let out = answer(&db, &["replay", "--failed"], "n\n");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "Send 3 failed webhooks again? [y/N] "
    );
    assert_eq!(out.stdout, b"Nothing was replayed.\n");
    let unanswered = error(&db, &["replay", "--failed"]);
    assert!(unanswered.contains("nobody answered"), "{unanswered}");
    assert_eq!(states(&db), ["failed"; 3]);

    status.store(200, Ordering::Relaxed);
    let shown = ok(&db, &["replay", "2"]);
    assert_eq!(
        shown,
        "Webhook 2 will be sent again. See how it went: hookjar show 2\n"
    );
    wait_until("the second one is delivered", || {
        states(&db) == ["failed", "delivered", "failed"]
    });
    let shown = ok(&db, &["show", "2"]);
    assert!(shown.contains("\nState     delivered, 1 try\n"), "{shown}");
    let (_, tries) = shown.split_once("\nTries\n").unwrap();
    let (first, again) = tries.split_once("\nTries after a replay\n").unwrap();
    assert!(first.contains("500 in "), "{shown}");
    assert!(again.contains("200 in "), "{shown}");

    let shown = ok(&db, &["replay", "--failed", "--yes"]);
    assert!(
        shown.starts_with("Sending 2 failed webhooks again. "),
        "{shown}"
    );
    wait_until("all are delivered", || states(&db) == ["delivered"; 3]);
    assert!(ok(&db, &["status"]).ends_with("Waiting   0\nFailed    0\n"));
    let shown = ok(&db, &["replay", "--failed"]);
    assert!(shown.starts_with("No failed webhooks in "), "{shown}");

    // A replay is the same webhook, so the app can tell that it has seen it.
    let requests = app.requests();
    assert_eq!(requests.len(), 6);
    let mut again: Vec<_> = requests[3..]
        .iter()
        .map(|request| {
            assert_eq!(request.head[0], "POST /webhooks/a?b=c HTTP/1.1");
            let id = |line: &&String| line.starts_with("hookjar-event-id: ");
            let id = request.head.iter().find(id).unwrap().clone();
            (id, String::from_utf8(request.body.clone()).unwrap())
        })
        .collect();
    again.sort();
    let expected = [("1", "one"), ("2", "two"), ("3", "three")];
    let expected = expected.map(|(id, body)| (format!("hookjar-event-id: {id}"), body.into()));
    assert_eq!(again, expected);
}

#[test]
fn a_replay_waits_for_the_server_and_the_app() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let (first, _) = app(200);
    let mut server = Server::start_with(&db, &["--forward", &first.url()]);
    assert_eq!(post(server.address, "/", b"x").unwrap(), 200);
    wait_until("it is delivered", || states(&db) == ["delivered"]);

    server.kill();
    let shown = ok(&db, &["status"]);
    assert!(shown.starts_with("Server    NOT RUNNING, "), "{shown}");
    let shown = ok(&db, &["replay", "1"]);
    assert_eq!(
        shown,
        "Webhook 1 will be sent again. \
         The server isn't running, so this happens once it starts.\n"
    );
    assert_eq!(states(&db), ["pending"]);

    let address = free_address();
    let url = format!("http://{address}");
    let _server = Server::start_with(&db, &["--forward", &url]);
    wait_until("it noticed that the app is down", || {
        ok(&db, &["status"]).contains("\nApp       DOWN for ")
    });
    assert!(ok(&db, &["status"]).contains(&format!("s, can't reach {url}: ")));
    let shown = ok(&db, &["replay", "1"]);
    assert_eq!(
        shown,
        "Webhook 1 is already waiting to be sent. \
         Your app is down, so this happens once it is back.\n"
    );
    assert!(ok(&db, &["status"]).contains("\nWaiting   1, the oldest came "));

    let app = App::start(&address, |_| 200);
    wait_until("it is delivered", || states(&db) == ["delivered"]);
    assert_eq!(app.requests().len(), 1);
    assert!(ok(&db, &["status"]).contains("\nApp       last try "));
}

#[test]
fn a_webhook_that_is_retried_can_be_tried_sooner() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let (app, status) = app(500);
    let server = Server::start_with(&db, &["--forward", &app.url()]);
    assert_eq!(post(server.address, "/", b"x").unwrap(), 200);
    // As if it had been tried often already. Not while it is being sent.
    let later = "UPDATE deliveries SET next_attempt_at = next_attempt_at + 3600000
                 WHERE attempts > 0 AND next_attempt_at > 1000 * unixepoch('subsec')";
    let file = rusqlite::Connection::open(&db).unwrap();
    wait_until("the next try is in an hour", || {
        file.execute(later, []).unwrap() == 1
    });
    let tries = app.requests().len();

    status.store(200, Ordering::Relaxed);
    let shown = ok(&db, &["replay", "1"]);
    let expected = "Webhook 1 is still being retried. The next try is now, not in 1h. ";
    assert!(shown.starts_with(expected), "{shown}");
    wait_until("it is delivered", || states(&db) == ["delivered"]);
    assert_eq!(app.requests().len(), tries + 1);
}

#[test]
fn a_test_send_goes_to_another_address_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    // It works while the server is running, and also without it.
    let mut server = Server::start_with(&db, &["--forward", NO_APP]);
    assert_eq!(post(server.address, "/stripe?a=1", b"hello").unwrap(), 200);

    let (app, status) = app(200);
    let to = format!("http://{}/test", app.address);
    let shown = ok(&db, &["replay", "1", "--to", &to]);
    assert!(shown.starts_with("200 in "), "{shown}");
    assert!(shown.ends_with("ms\n  from the app\n"), "{shown}");
    assert_eq!(states(&db), ["pending"]);
    server.kill();

    status.store(404, Ordering::Relaxed);
    let out = answer(&db, &["replay", "1", "--to", &to], "");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.starts_with(b"404 in "));
    let errors = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        errors,
        format!("error: http://{} didn't accept webhook 1\n", app.address)
    );
    assert_eq!(states(&db), ["pending"]);

    let requests = app.requests();
    assert_eq!(requests.len(), 2, "no retries");
    for request in requests {
        assert_eq!(request.head[0], "POST /test/stripe?a=1 HTTP/1.1");
        assert!(request.head.contains(&"x-test: secret-header".into()));
        assert_eq!(request.body, b"hello");
    }

    let shown = ok(&db, &["show", "1"]);
    assert!(
        shown.contains("\nState     pending, not tried yet"),
        "{shown}"
    );
    let title = format!("\nTest, sent to {to}\n");
    assert_eq!(shown.matches(&title).count(), 2, "{shown}");
    let shown = ok(&db, &["status"]);
    assert!(shown.contains("nothing was sent to it yet"), "{shown}");
    assert!(shown.contains("\nFailed    0\n"), "{shown}");

    let unreachable = error(&db, &["replay", "1", "--to", NO_APP]);
    assert!(
        unreachable.contains("can't reach http://127.0.0.1:1: "),
        "{unreachable}"
    );
}

#[test]
fn mistakes_are_explained() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    for args in [
        &["status"][..],
        &["replay", "1"],
        &["replay", "1", "--to", NO_APP],
        &["replay", "--failed", "--yes"],
    ] {
        let error = error(&db, args);
        assert!(error.contains("there is no database at"), "{error}");
        assert!(!db.exists());
    }

    drop(Server::start(&db));
    for args in [&["replay", "7"][..], &["replay", "7", "--to", NO_APP]] {
        let error = error(&db, args);
        assert!(error.contains("there is no webhook 7 in "), "{error}");
    }

    for wrong in [
        &["replay"][..],
        &["replay", "0"],
        &["replay", "abc"],
        &["replay", "1", "--failed"],
        &["replay", "1", "--yes"],
        &["replay", "1", "--to", "localhost:3000"],
        &["replay", "--to", NO_APP],
        &["replay", "--failed", "--to", NO_APP],
        &["status", "1"],
    ] {
        let out = answer(&db, wrong, "");
        assert_eq!(out.status.code(), Some(2), "{wrong:?}");
    }
}
