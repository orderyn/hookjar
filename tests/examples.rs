//! Runs the apps in `examples/` behind hookjar. They have to be built first, so these
//! tests only run if you ask for them. See examples/README.md.

mod common;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

use aws_lc_rs::hmac;
use common::{Server, free_address, post_with, wait_up_to};

const SECRET: &str = "It's a Secret to Everybody";

#[test]
#[ignore = "needs Node, see examples/README.md"]
fn node() {
    works_behind_hookjar(|| {
        let mut command = Command::new("node");
        command.arg("examples/node/app.js");
        command
    });
}

#[test]
#[ignore = "needs Java, see examples/README.md"]
fn spring_boot() {
    works_behind_hookjar(|| {
        let mut command = Command::new("java");
        command.args(["-jar", "examples/spring-boot/target/webhooks.jar"]);
        command
    });
}

struct App {
    process: Child,
    address: String,
}

impl App {
    fn start(mut command: Command, address: &str, dir: &Path, secret: &str) -> Self {
        let (_, port) = address.split_once(':').unwrap();
        let process = command
            .env("PORT", port)
            .env("WEBHOOK_SECRET", secret)
            .env("DATABASE", dir.join("app.db"))
            .spawn()
            .expect("it should be installed");
        let app = Self {
            process,
            address: address.into(),
        };
        wait("the app is ready", || app.get("/pushes").is_ok());
        app
    }

    /// With HTTP/1.0, the body ends where the connection ends.
    fn get(&self, path: &str) -> std::io::Result<String> {
        let mut stream = TcpStream::connect(&self.address)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        write!(stream, "GET {path} HTTP/1.0\r\nHost: test\r\n\r\n")?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        assert!(head.contains(" 200"), "{head}");
        Ok(body.into())
    }

    /// How often the app has done its work for each repository.
    fn pushes(&self) -> BTreeMap<String, u32> {
        serde_json::from_str(&self.get("/pushes").unwrap()).unwrap()
    }
}

impl Drop for App {
    /// `kill -9`: no chance to finish anything.
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Starting an app and noticing that it is back can take a while.
fn wait(what: &str, done: impl Fn() -> bool) {
    wait_up_to(Duration::from_secs(90), what, done);
}

/// Sends what GitHub would send.
fn send(server: &Server, event: &str, id: &str, content_type: &str, body: &[u8]) {
    let key = hmac::Key::new(hmac::HMAC_SHA256, SECRET.as_bytes());
    let mut signature = String::new();
    for byte in hmac::sign(&key, body).as_ref() {
        signature += &format!("{byte:02x}");
    }
    let headers = format!(
        "Content-Type: {content_type}\r\nX-GitHub-Event: {event}\r\n\
         X-GitHub-Delivery: {id}\r\nX-Hub-Signature-256: sha256={signature}\r\n"
    );
    let status = post_with(server.address, "/github", &headers, body).unwrap();
    assert_eq!(status, 200);
}

fn push(server: &Server, id: &str, repository: &str) {
    let body = format!(r#"{{"repository":{{"full_name":"{repository}"}}}}"#);
    send(server, "push", id, "application/json", body.as_bytes());
}

fn hookjar(db: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_hookjar"))
        .args(args)
        .arg("--db")
        .arg(db)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// State, tries and last status of each webhook, the oldest first.
fn list(db: &Path) -> Vec<(String, u64, Option<u64>)> {
    let json = hookjar(db, &["list", "--json", "--limit", "10000"]);
    let list: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    let row = |webhook: &serde_json::Value| {
        (
            webhook["state"].as_str().unwrap().to_owned(),
            webhook["tries"].as_u64().unwrap(),
            webhook["last_result"]["status"].as_u64(),
        )
    };
    list.iter().rev().map(row).collect()
}

fn works_behind_hookjar(command: impl Fn() -> Command) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hookjar.db");
    let address = free_address();
    let forward = format!("http://{address}/webhooks");
    let start_server = || Server::start_with(&db, &["--forward", &forward]);
    let start_app = |secret| App::start(command(), &address, dir.path(), secret);
    let all_delivered = || list(&db).iter().all(|(state, ..)| state == "delivered");

    // The app is down, and then it has the wrong secret. Nothing is lost.
    let mut server = start_server();
    push(&server, "id-1", "octo/one");
    push(&server, "id-2", "octo/two");
    let app = start_app("wrong");
    wait("the app refuses both", || {
        list(&db).iter().all(|(.., status)| *status == Some(401))
    });
    assert!(app.pushes().is_empty());
    drop(app);
    let app = start_app(SECRET);
    wait("both are delivered", all_delivered);
    let mut expected = BTreeMap::from([("octo/one".to_owned(), 1), ("octo/two".to_owned(), 1)]);
    assert_eq!(app.pushes(), expected);

    // The sender sends one again, and so do we. The app does its work only once.
    push(&server, "id-1", "octo/one");
    wait("it is delivered", all_delivered);
    hookjar(&db, &["replay", "2"]);
    wait("it is delivered", all_delivered);
    assert_eq!(app.pushes(), expected);

    // The signature is still valid, whatever is in the body. Frameworks like to read
    // forms themselves, and to limit how large a body can be.
    let before = list(&db).len();
    let every_byte: Vec<u8> = (0..=255).collect();
    let large = [b"a=".as_slice(), &vec![b'x'; 3_000_000]].concat();
    let form = "application/x-www-form-urlencoded";
    let bodies: [(&str, &[u8]); 8] = [
        ("application/json", "{ \"é\" : 1.0,\r\n\"é\":2 }".as_bytes()),
        ("application/json; charset=utf-16", b"{\"a\":\"\xff\"}"),
        ("application/json", b""),
        ("text/plain", b"caf\xe9\n"),
        ("application/octet-stream", &every_byte),
        (form, b"payload=%7b%22a%22%3a1%7d&b=1+2%20~*&c&c=&=d"),
        (form, &large),
        ("application/json", &large),
    ];
    for (n, (content_type, body)) in bodies.iter().enumerate() {
        send(&server, "ping", &format!("ping-{n}"), content_type, body);
    }
    wait("the app has replied to all", || {
        list(&db).iter().all(|(_, tries, _)| *tries > 0)
    });
    for (result, (content_type, _)) in list(&db)[before..].iter().zip(bodies) {
        assert_eq!(
            *result,
            ("delivered".into(), 1, Some(200)),
            "{content_type}"
        );
    }

    // If the work fails, the app must not remember the ID, or the next try would look
    // like a duplicate.
    let broken = list(&db).len()..list(&db).len() + 2;
    send(&server, "push", "no-name", "application/json", b"{}");
    send(&server, "push", "no-json", "application/json", b"{");
    wait("both were tried twice", || {
        list(&db)[broken.clone()].iter().all(|row| row.1 >= 2)
    });
    for (state, _, status) in &list(&db)[broken] {
        assert_eq!((state.as_str(), *status), ("pending", Some(500)));
    }
    assert_eq!(app.pushes(), expected);

    // Many are waiting, some of them twice. Then everything crashes while they are
    // delivered, several at the same time.
    drop(app);
    let count = 500;
    thread::scope(|scope| {
        for worker in 0..5 {
            let server = &server;
            scope.spawn(move || {
                for n in (worker..count).step_by(5) {
                    for _ in 0..if n % 10 < 5 { 2 } else { 1 } {
                        push(server, &format!("many-{n}"), &format!("many/{n}"));
                    }
                }
            });
        }
    });
    let app = start_app(SECRET);
    wait("some are delivered", || app.pushes().len() >= 50);
    let done = app.pushes().len();
    drop(app);
    server.kill();
    assert!(done < count, "it was too fast for this test");

    let app = start_app(SECRET);
    let _server = start_server();
    wait("all are delivered", || {
        list(&db).iter().filter(|row| row.0 != "delivered").count() == 2
    });
    expected.extend((0..count).map(|n| (format!("many/{n}"), 1)));
    assert_eq!(app.pushes(), expected);
}
