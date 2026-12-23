//! Runs `hookjar listen` in front of an app.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{App, Server, free_address, post, wait_until};
use rusqlite::Connection;

/// State, tries and last result of each webhook, the oldest first.
fn list(db: &Path) -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_hookjar"))
        .args(["list", "--db"])
        .arg(db)
        .output()
        .unwrap();
    assert!(out.status.success());
    let table = String::from_utf8(out.stdout).unwrap();
    let rows = table.lines().skip(1).map(|line| {
        let words: Vec<_> = line.split_whitespace().skip(5).collect();
        let text = words.join(" ");
        // Without the time, which is always different.
        text.split(" in ").next().unwrap().to_owned()
    });
    let mut rows: Vec<_> = rows.collect();
    rows.reverse();
    rows
}

#[test]
fn a_webhook_reaches_the_app_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let app = App::start("127.0.0.1:0", |_| 200);
    let server = Server::start_with(&db, &["--forward", &app.url()]);

    let body = b"\x00\xff{\"secret\":\"body\"}\r\n";
    let path = "/stripe/x%20y?secret=query&b='{1}'";
    assert_eq!(post(server.address, path, body).unwrap(), 200);
    wait_until("it is delivered", || list(&db) == ["delivered 1 200"]);

    let requests = app.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, body);
    let mut head = requests[0].head.clone();
    assert_eq!(
        head.remove(0),
        "POST /webhooks/stripe/x%20y?secret=query&b='{1}' HTTP/1.1"
    );
    head.retain(|line| !line.starts_with("hookjar-instance: "));
    head.sort();
    assert_eq!(
        head,
        [
            "content-length: 21".to_owned(),
            "hookjar-attempt: 1".into(),
            "hookjar-event-id: 1".into(),
            format!("host: {}", app.address),
            "x-forwarded-host: test".into(),
            "x-test: secret-header".into(),
        ]
    );

    wait_until("it is in the log", || server.log().contains("delivered #1"));
    let log = server.log();
    assert!(
        log.contains("saved #1 POST /stripe/x%20y (21 bytes)"),
        "{log}"
    );
    assert!(!log.contains("secret"), "{log}");

    // Characters that change how a line looks are printed as codes.
    let path = "/a\u{9b}2J\u{202e}b";
    assert_eq!(post(server.address, path, b"x").unwrap(), 200);
    wait_until("it is in the log", || server.log().contains("saved #2 "));
    let log = server.log();
    assert!(log.contains("POST /a\\u009b2J\\u202eb (1 bytes)"), "{log}");
}

#[test]
fn webhooks_wait_while_the_app_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let address = free_address();
    let url = format!("http://{address}/webhooks");
    let server = Server::start_with(&db, &["--forward", &url]);
    for _ in 0..20 {
        assert_eq!(post(server.address, "/", b"x").unwrap(), 200);
    }
    wait_until("it noticed that", || {
        list(&db) == ["pending 0 app is down"; 20]
    });

    let app = App::start(&address, |_| 200);
    wait_until("all are delivered", || list(&db) == ["delivered 1 200"; 20]);
    assert_eq!(app.requests().len(), 20);

    let down = format!("can't reach http://{address}: ");
    let back = format!("http://{address} is back after ");
    wait_until("it is in the log", || server.log().contains(&back));
    let log = server.log();
    assert_eq!(log.matches(&down).count(), 1, "{log}");
    assert_eq!(log.matches(&back).count(), 1, "{log}");
}

#[test]
fn a_webhook_that_is_not_accepted_comes_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let count = Arc::new(AtomicU32::new(0));
    let app = App::start("127.0.0.1:0", move |_| {
        match count.fetch_add(1, Ordering::Relaxed) {
            0 => 500,
            _ => 200,
        }
    });
    let server = Server::start_with(&db, &["--forward", &app.url()]);

    let started = Instant::now();
    assert_eq!(post(server.address, "/", b"x").unwrap(), 200);
    wait_until("it was tried", || list(&db) == ["pending 1 500"]);
    wait_until("it is delivered", || list(&db) == ["delivered 2 200"]);
    // 2 seconds, changed by up to 20%.
    let waited = started.elapsed().as_secs_f64();
    assert!((1.6..4.0).contains(&waited), "{waited}");

    let shown = Command::new(env!("CARGO_BIN_EXE_hookjar"))
        .args(["show", "1", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let shown = String::from_utf8(shown.stdout).unwrap();
    assert!(shown.contains("\n    from the app\n"), "{shown}");
}

#[test]
fn options_can_be_environment_variables() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::start("127.0.0.1:0", |_| {
        sleep(Duration::from_secs(5));
        200
    });
    let server = Server::run(
        Command::new(env!("CARGO_BIN_EXE_hookjar"))
            .arg("listen")
            .env("HOOKJAR_DB", dir.path().join("hookjar.db"))
            .env("HOOKJAR_PORT", "0")
            .env("HOOKJAR_FORWARD", app.url())
            .env("HOOKJAR_TIMEOUT", "1s")
            .env("HOOKJAR_CONCURRENCY", "1")
            .env("HOOKJAR_MAX_ATTEMPTS", "1")
            .env("HOOKJAR_PRIORITY", "/a,/b"),
    );
    assert_eq!(post(server.address, "/first", b"x").unwrap(), 200);
    wait_until("the only slot is taken", || app.requests().len() == 1);
    for path in ["/c", "/b/x"] {
        assert_eq!(post(server.address, path, b"x").unwrap(), 200);
    }

    wait_until("the next one is sent", || app.requests().len() == 2);
    assert_eq!(app.requests()[1].head[0], "POST /webhooks/b/x HTTP/1.1");
    let gave_up = "gave up on #1 after 1 tries: no reply within 1s";
    wait_until("it is in the log", || server.log().contains(gave_up));
}

#[test]
fn forwarding_to_itself_does_not_multiply_webhooks() {
    let dir = tempfile::tempdir().unwrap();
    let address = free_address();
    let port = address.rsplit(':').next().unwrap();
    // One that leads to itself, and two that lead to each other.
    let (first, second) = (dir.path().join("1.db"), dir.path().join("2.db"));
    let one = Server::run(
        Command::new(env!("CARGO_BIN_EXE_hookjar"))
            .args(["listen", "--port", port, "--db"])
            .arg(&first)
            .args(["--forward", &format!("http://{address}/webhooks")]),
    );
    assert_eq!(post(one.address, "/", b"x").unwrap(), 200);
    wait_until("it was refused", || list(&first) == ["pending 1 508"]);
    drop(one);

    std::fs::remove_file(&first).unwrap();
    let two = Server::start_with(&second, &["--forward", &format!("http://{address}/a")]);
    let one = Server::run(
        Command::new(env!("CARGO_BIN_EXE_hookjar"))
            .args(["listen", "--port", port, "--db"])
            .arg(&first)
            .args(["--forward", &format!("http://{}/b", two.address)]),
    );
    assert_eq!(post(one.address, "/", b"x").unwrap(), 200);
    wait_until("it was refused", || list(&second) == ["pending 1 508"]);
    wait_until("the first one is done", || {
        list(&first) == ["delivered 1 200"]
    });
}

#[cfg(unix)]
#[test]
fn stopping_lets_a_running_delivery_finish() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let app = App::start("127.0.0.1:0", |_| {
        sleep(Duration::from_millis(500));
        200
    });
    let mut server = Server::start_with(&db, &["--forward", &app.url()]);
    assert_eq!(post(server.address, "/", b"x").unwrap(), 200);
    wait_until("it is running", || app.requests().len() == 1);

    assert_eq!(server.stop(), Some(0));
    assert_eq!(list(&db), ["delivered 1 200"]);
}

#[test]
fn https_works_only_with_a_certificate_that_the_system_trusts() {
    let dir = tempfile::tempdir().unwrap();
    let certificate = rcgen::generate_simple_self_signed(["localhost".into()]).unwrap();
    let trusted = dir.path().join("trusted.pem");
    std::fs::write(&trusted, certificate.cert.pem()).unwrap();

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let key = certificate.signing_key.serialize_der();
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.cert.into()], key.try_into().unwrap())
        .unwrap();
    let tls = Arc::new(tls);
    let app = App::start_on(
        "127.0.0.1:0",
        |_| 200,
        move |stream| {
            let tls = rustls::ServerConnection::new(tls.clone()).unwrap();
            Some(rustls::StreamOwned::new(tls, stream))
        },
    );

    let start = |db: &Path, host: &str| {
        let forward = format!("https://{host}:{}/webhooks", app.address.port());
        let server = Server::run(
            Command::new(env!("CARGO_BIN_EXE_hookjar"))
                .args(["listen", "--port", "0", "--forward", &forward, "--db"])
                .arg(db)
                .env("SSL_CERT_FILE", &trusted),
        );
        assert_eq!(post(server.address, "/", b"x").unwrap(), 200);
        server
    };

    let db = dir.path().join("right.db");
    let _right = start(&db, "localhost");
    wait_until("it is delivered", || list(&db) == ["delivered 1 200"]);

    // The same app, but under a name that isn't in its certificate.
    let db = dir.path().join("wrong.db");
    let wrong = start(&db, "127.0.0.1");
    wait_until("it noticed that", || list(&db) == ["pending 0 app is down"]);
    let why = "invalid peer certificate";
    wait_until("it is in the log", || wrong.log().contains(why));
    assert_eq!(app.requests().len(), 1);
}

#[test]
fn the_database_remembers_how_each_try_went() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let app = App::start("127.0.0.1:0", |_| 404);
    let server = Server::start_with(&db, &["--forward", &app.url(), "--max-attempts", "1"]);
    assert_eq!(post(server.address, "/", b"x").unwrap(), 200);
    wait_until("it failed", || list(&db) == ["failed 1 404"]);

    let row: (i64, Option<String>, Vec<u8>) = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT status_code, error, response_body FROM attempts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(row, (404, None, b"from the app\n".to_vec()));
}
