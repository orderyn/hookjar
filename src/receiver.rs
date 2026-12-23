//! Accepts webhooks over HTTP and replies once they are saved.
//!
//! This uses hyper directly, because axum's own server can't time out clients
//! that connect and never finish their request.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Incoming};
use hyper::header::{ALLOW, HeaderMap, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::{GracefulShutdown, Watcher};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep, timeout};

use crate::forwarder::INSTANCE;
use crate::output::one_line;
use crate::path;
use crate::time::now_ms;
use crate::writer::{NewEvent, Writer};

pub const MAX_BODIES_IN_MEMORY: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Settings {
    /// Webhooks that arrive on these paths, or below them, are sent first.
    pub priority: Vec<String>,
    /// Sent along with every webhook, to notice when one comes back.
    pub instance: String,
    pub max_body: usize,
    /// All bodies that are being received or saved, together.
    pub bodies_in_memory: usize,
    pub connections: usize,
    /// How long a new connection has to send its first request's headers.
    pub first_request: Duration,
    /// How long a connection may wait for its next request. This must be longer
    /// than the proxy in front keeps connections open (Caddy: 2 minutes).
    /// Otherwise we could close one just as the proxy sends a webhook on it.
    pub idle: Duration,
    pub body: Duration,
    pub save: Duration,
    pub shutdown: Duration,
}

impl Settings {
    pub fn new(priority: Vec<String>, instance: String, max_body: usize) -> Self {
        Self {
            priority,
            instance,
            max_body,
            bodies_in_memory: MAX_BODIES_IN_MEMORY,
            connections: 512,
            first_request: Duration::from_secs(10),
            idle: Duration::from_secs(150),
            body: Duration::from_secs(30),
            save: Duration::from_secs(5),
            shutdown: Duration::from_secs(10),
        }
    }
}

struct Receiver {
    writer: Writer,
    settings: Settings,
    memory: Arc<Semaphore>,
}

/// Runs until `stop` finishes, then lets running requests end.
pub async fn serve(
    listener: TcpListener,
    writer: Writer,
    settings: Settings,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let connections = Arc::new(Semaphore::new(settings.connections));
    let receiver = Arc::new(Receiver {
        memory: Arc::new(Semaphore::new(settings.bodies_in_memory)),
        writer: writer.clone(),
        settings: settings.clone(),
    });
    let graceful = GracefulShutdown::new();
    tokio::pin!(stop);

    loop {
        let accept = async {
            let slot = connections.clone().acquire_owned().await;
            (slot, listener.accept().await)
        };
        let (slot, stream) = tokio::select! {
            () = &mut stop => break,
            () = writer.stopped() => bail!("the database writer stopped unexpectedly"),
            (slot, accepted) = accept => match accepted {
                Ok((stream, _)) => (slot, stream),
                Err(error) => {
                    // For example, too many open files. Waiting gives others time to close.
                    tracing::error!("could not accept a connection: {error}");
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };

        let receiver = receiver.clone();
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            let _slot = slot;
            receiver.connection(stream, watcher).await;
        });
    }

    drop(listener);
    if timeout(settings.shutdown, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("some requests did not finish in time");
    }
    Ok(())
}

impl Receiver {
    async fn connection(self: Arc<Self>, stream: TcpStream, watcher: Watcher) {
        let started = Arc::new(AtomicBool::new(false));
        let first_request = self.settings.first_request;

        let service = service_fn({
            let started = started.clone();
            let receiver = self.clone();
            move |request| {
                started.store(true, Ordering::Relaxed);
                let receiver = receiver.clone();
                async move { Ok::<_, Infallible>(receiver.handle(request).await) }
            }
        });
        let connection = watcher.watch(
            http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(self.settings.idle)
                .max_buf_size(64 * 1024)
                .serve_connection(TokioIo::new(stream), service),
        );
        tokio::pin!(connection);

        // Errors here mean that the client went away or didn't speak HTTP.
        tokio::select! {
            _ = &mut connection => return,
            () = sleep(first_request) => {}
        }
        if started.load(Ordering::Relaxed) {
            let _ = connection.await;
        }
    }

    async fn handle(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        let method = request.method().clone();
        // Never log the query string. It can contain secrets.
        let path = request.uri().path().to_owned();

        if path == "/_hookjar" || path.starts_with("/_hookjar/") {
            return self.own_page(&method, &path).await;
        }

        let path = one_line(&path);
        match self.receive(request).await {
            Ok((id, bytes)) => {
                tracing::info!("saved #{id} {method} {path} ({bytes} bytes)");
                reply(StatusCode::OK, "")
            }
            Err(refusal) => {
                let (status, reason) = refusal.reply();
                tracing::warn!("refused {method} {path}: {} {reason}", status.as_u16());
                let mut response = reply(status, reason);
                if status == StatusCode::METHOD_NOT_ALLOWED {
                    let allowed = HeaderValue::from_static("POST, PUT, PATCH");
                    response.headers_mut().insert(ALLOW, allowed);
                }
                response
            }
        }
    }

    async fn receive(&self, request: Request<Incoming>) -> Result<(i64, usize), Refusal> {
        let received_at = now_ms();
        if ![Method::POST, Method::PUT, Method::PATCH].contains(request.method()) {
            return Err(Refusal::Method);
        }
        if !path::is_safe(request.uri().path()) {
            return Err(Refusal::UnsafePath);
        }
        if self.sent_this(request.headers()) {
            return Err(Refusal::Loop);
        }

        let (parts, body) = request.into_parts();
        let (body, memory) = timeout(self.settings.body, self.read(body))
            .await
            .map_err(|_| Refusal::TooSlow)??;
        let bytes = body.len();

        let event = NewEvent {
            received_at,
            important: self.is_important(parts.uri.path()),
            method: parts.method.to_string(),
            path: match parts.uri.path_and_query() {
                Some(path) => path.to_string(),
                None => parts.uri.path().to_owned(),
            },
            headers: header_lines(&parts.headers),
            body,
            _memory: memory,
        };
        match timeout(self.settings.save, self.writer.save(event)).await {
            Ok(Ok(id)) => Ok((id, bytes)),
            Ok(Err(_)) | Err(_) => Err(Refusal::NotSaved),
        }
    }

    fn is_important(&self, path: &str) -> bool {
        let priority = &self.settings.priority;
        priority.iter().any(|folder| path::is_under(path, folder))
    }

    /// If `--forward` leads back to hookjar, each webhook would become a new one,
    /// without end.
    fn sent_this(&self, headers: &HeaderMap) -> bool {
        let mut senders = headers
            .get_all(INSTANCE)
            .iter()
            .flat_map(|value| value.as_bytes().split(|&byte| byte == b','));
        senders.any(|id| id.trim_ascii() == self.settings.instance.as_bytes())
    }

    /// Fails unless the whole body arrived.
    async fn read(
        &self,
        mut body: Incoming,
    ) -> Result<(Vec<u8>, Option<OwnedSemaphorePermit>), Refusal> {
        if body.size_hint().lower() > self.settings.max_body as u64 {
            return Err(Refusal::TooLarge);
        }

        let mut bytes = Vec::new();
        let mut memory: Option<OwnedSemaphorePermit> = None;
        while let Some(frame) = body.frame().await {
            let Ok(data) = frame.map_err(|_| Refusal::Incomplete)?.into_data() else {
                continue; // trailers
            };
            if bytes.len() + data.len() > self.settings.max_body {
                return Err(Refusal::TooLarge);
            }
            // Count what really arrived. Counting the announced size would let
            // a few clients reserve all memory without sending anything.
            let more = u32::try_from(data.len())
                .ok()
                .and_then(|n| self.memory.clone().try_acquire_many_owned(n).ok())
                .ok_or(Refusal::Overloaded)?;
            match &mut memory {
                Some(memory) => memory.merge(more),
                None => memory = Some(more),
            }
            bytes.extend_from_slice(&data);
        }
        Ok((bytes, memory))
    }

    async fn own_page(&self, method: &Method, path: &str) -> Response<Full<Bytes>> {
        if path != "/_hookjar/health" || ![Method::GET, Method::HEAD].contains(method) {
            return reply(StatusCode::NOT_FOUND, "not found");
        }
        match timeout(self.settings.save, self.writer.check()).await {
            Ok(Ok(())) => reply(StatusCode::OK, "ok"),
            Ok(Err(_)) | Err(_) => reply(StatusCode::SERVICE_UNAVAILABLE, "can't save webhooks"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Refusal {
    UnsafePath,
    Loop,
    Incomplete,
    Method,
    TooSlow,
    TooLarge,
    Overloaded,
    NotSaved,
}

impl Refusal {
    fn reply(self) -> (StatusCode, &'static str) {
        match self {
            Self::UnsafePath => (StatusCode::BAD_REQUEST, "unsafe path"),
            Self::Loop => (
                StatusCode::LOOP_DETECTED,
                "this hookjar sent it. --forward must lead to your app",
            ),
            Self::Incomplete => (StatusCode::BAD_REQUEST, "the body ended early"),
            Self::Method => (StatusCode::METHOD_NOT_ALLOWED, "send webhooks with POST"),
            Self::TooSlow => (StatusCode::REQUEST_TIMEOUT, "the body arrived too slowly"),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "the body is too large"),
            Self::Overloaded => (StatusCode::SERVICE_UNAVAILABLE, "too busy, try again"),
            Self::NotSaved => (
                StatusCode::SERVICE_UNAVAILABLE,
                "could not save it, try again",
            ),
        }
    }
}

fn reply(status: StatusCode, text: &'static str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from_static(text.as_bytes())));
    *response.status_mut() = status;
    response
}

/// One `name: value` line per header. A value can't contain a line break.
fn header_lines(headers: &HeaderMap) -> Vec<u8> {
    let mut lines = Vec::new();
    for (name, value) in headers {
        lines.extend_from_slice(name.as_str().as_bytes());
        lines.extend_from_slice(b": ");
        lines.extend_from_slice(value.as_bytes());
        lines.extend_from_slice(b"\r\n");
    }
    lines
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::path::PathBuf;

    use rusqlite::Connection;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;
    use tokio::time::Instant;

    use super::*;
    use crate::db;

    struct TestServer {
        address: SocketAddr,
        file: PathBuf,
        stop: oneshot::Sender<()>,
        done: JoinHandle<Result<()>>,
        _dir: TempDir,
    }

    fn small() -> Settings {
        Settings {
            max_body: 1000,
            bodies_in_memory: 1500,
            ..Settings::new(Vec::new(), "me".into(), 0)
        }
    }

    async fn start(settings: Settings, prepare: impl FnOnce(&Connection)) -> TestServer {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hookjar.db");
        let db = db::open(&file).unwrap();
        prepare(&db);
        let (writer, _) = Writer::start(db);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let done = tokio::spawn(serve(listener, writer, settings, async {
            let _ = stopped.await;
        }));
        TestServer {
            address,
            file,
            stop,
            done,
            _dir: dir,
        }
    }

    impl TestServer {
        async fn connect(&self) -> TcpStream {
            TcpStream::connect(self.address).await.unwrap()
        }

        /// Sends raw bytes and returns the status and the rest of the reply.
        async fn send(&self, request: impl AsRef<[u8]>) -> (u16, String) {
            let mut stream = self.connect().await;
            stream.write_all(request.as_ref()).await.unwrap();
            read_reply(&mut stream).await
        }

        fn saved(&self) -> i64 {
            self.query("SELECT count(*) FROM events")
        }

        fn query<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
            let db = db::open(&self.file).unwrap();
            db.query_row(sql, [], |row| row.get(0)).unwrap()
        }
    }

    async fn read_reply(stream: &mut TcpStream) -> (u16, String) {
        let mut reply = Vec::new();
        let mut buffer = [0; 1024];
        // Every reply is short and starts with its status line.
        while !reply.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buffer).await.unwrap();
            assert_ne!(n, 0, "closed without a full reply: {reply:?}");
            reply.extend_from_slice(&buffer[..n]);
        }
        let reply = String::from_utf8(reply).unwrap();
        (reply[9..12].parse().unwrap(), reply[12..].to_lowercase())
    }

    fn post(path: &str, body: &str) -> String {
        let length = body.len();
        format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {length}\r\n\r\n{body}")
    }

    #[tokio::test]
    async fn saves_exactly_what_was_sent() {
        let server = start(small(), |_| {}).await;
        let mut request = b"PUT /hook/a%20b?x=1&y=%2F HTTP/1.1\r\nHost: example.com\r\n\
            X-Twice: one\r\nX-Twice: two\r\nX-Bytes: caf\xe9\r\nContent-Encoding: gzip\r\n\
            Content-Length: 6\r\n\r\n"
            .to_vec();
        request.extend_from_slice(b"\x00\xff\r\n\x1f\x8b");

        assert_eq!(server.send(request).await.0, 200);

        assert_eq!(server.query::<String>("SELECT method FROM events"), "PUT");
        assert_eq!(
            server.query::<String>("SELECT path FROM events"),
            "/hook/a%20b?x=1&y=%2F"
        );
        assert_eq!(
            server.query::<Vec<u8>>("SELECT body FROM events"),
            b"\x00\xff\r\n\x1f\x8b"
        );
        let headers = server.query::<Vec<u8>>("SELECT headers FROM events");
        let mut lines: Vec<_> = headers.split_inclusive(|&b| b == b'\n').collect();
        assert_eq!(lines.len(), 6);
        lines.retain(|line| line.starts_with(b"x-"));
        assert_eq!(
            lines,
            [
                &b"x-twice: one\r\n"[..],
                b"x-twice: two\r\n",
                b"x-bytes: caf\xe9\r\n"
            ]
        );
    }

    #[tokio::test]
    async fn accepts_empty_and_chunked_bodies() {
        let server = start(small(), |_| {}).await;

        assert_eq!(server.send(post("/", "")).await.0, 200);
        let chunked = "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n\
            3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        assert_eq!(server.send(chunked).await.0, 200);

        assert_eq!(server.saved(), 2);
        assert_eq!(
            server.query::<Vec<u8>>("SELECT body FROM events WHERE id = 2"),
            b"abcde"
        );
    }

    #[tokio::test]
    async fn refuses_what_it_should_not_save() {
        let server = start(small(), |_| {}).await;
        let too_long = "x".repeat(1001);

        let (status, rest) = server.send("GET /stripe HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert_eq!(status, 405);
        assert!(rest.contains("allow: post, put, patch"), "{rest}");

        assert_eq!(server.send(post("/../admin", "x")).await.0, 400);
        assert_eq!(server.send(post("/_hookjar/health", "x")).await.0, 404);
        assert_eq!(server.send(post("/_hookjar/other", "x")).await.0, 404);
        assert_eq!(server.send(post("/", &too_long)).await.0, 413);
        let chunked = format!(
            "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n3e9\r\n{too_long}\r\n0\r\n\r\n"
        );
        assert_eq!(server.send(chunked).await.0, 413);
        let many_headers = "X-Many: 1\r\n".repeat(101);
        let request = format!("POST / HTTP/1.1\r\n{many_headers}Content-Length: 0\r\n\r\n");
        assert_eq!(server.send(request).await.0, 431);
        assert_eq!(server.saved(), 0);

        assert_eq!(server.send(post("/", &too_long[1..])).await.0, 200);
        assert_eq!(server.saved(), 1);
    }

    #[tokio::test]
    async fn half_a_webhook_is_never_saved() {
        let server = start(small(), |_| {}).await;
        for start in [
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\nonly this",
            "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nonly\r\n",
        ] {
            let mut stream = server.connect().await;
            stream.write_all(start.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();

            let mut reply = String::new();
            let _ = stream.read_to_string(&mut reply).await;
            assert!(!reply.starts_with("HTTP/1.1 200"), "{reply}");
        }
        assert_eq!(server.saved(), 0);
    }

    #[tokio::test]
    async fn a_body_that_stalls_gets_408() {
        let settings = Settings {
            body: Duration::from_millis(300),
            ..small()
        };
        let server = start(settings, |_| {}).await;
        let stalled = "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\nonly this";

        assert_eq!(server.send(stalled).await.0, 408);
        assert_eq!(server.saved(), 0);
    }

    #[tokio::test]
    async fn a_client_that_never_finishes_its_headers_is_cut_off() {
        let settings = Settings {
            first_request: Duration::from_millis(300),
            ..small()
        };
        let server = start(settings, |_| {}).await;
        for start in ["", "POST / HTTP/1.1\r\nHost: x\r\n"] {
            let mut stream = server.connect().await;
            stream.write_all(start.as_bytes()).await.unwrap();

            let started = Instant::now();
            let closed = timeout(Duration::from_secs(5), stream.read(&mut [0; 100])).await;
            assert!(matches!(closed, Ok(Ok(0) | Err(_))), "{closed:?}");
            assert!(started.elapsed() >= Duration::from_millis(200));
        }
    }

    #[tokio::test]
    async fn a_reused_connection_may_be_idle_for_longer() {
        let settings = Settings {
            first_request: Duration::from_millis(500),
            ..small()
        };
        let server = start(settings, |_| {}).await;
        let mut stream = server.connect().await;
        for _ in 0..2 {
            stream.write_all(post("/", "x").as_bytes()).await.unwrap();
            assert_eq!(read_reply(&mut stream).await.0, 200);
            sleep(Duration::from_millis(700)).await; // longer than first_request
        }
        assert_eq!(server.saved(), 2);
    }

    #[tokio::test]
    async fn too_many_bodies_in_memory_get_503() {
        let server = start(small(), |_| {}).await;
        // Two unfinished uploads hold 1400 of the 1500 bytes.
        let mut uploads = Vec::new();
        for _ in 0..2 {
            let mut stream = server.connect().await;
            let start = "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 701\r\n\r\n";
            stream.write_all(start.as_bytes()).await.unwrap();
            stream.write_all(&[b'x'; 700]).await.unwrap();
            uploads.push(stream);
        }

        // The uploads may need a moment to arrive.
        let mut accepted = 0;
        while server.send(post("/", &"x".repeat(200))).await.0 != 503 {
            accepted += 1;
            assert!(accepted < 100, "never got 503");
            sleep(Duration::from_millis(20)).await;
        }

        for stream in &mut uploads {
            stream.write_all(b"x").await.unwrap();
            assert_eq!(read_reply(stream).await.0, 200);
        }
        // Their memory is free again.
        assert_eq!(server.send(post("/", &"x".repeat(1000))).await.0, 200);
        assert_eq!(server.saved(), accepted + 3);
    }

    #[tokio::test]
    async fn never_says_200_when_saving_fails() {
        let server = start(small(), |db| {
            db.pragma_update(None, "query_only", true).unwrap();
        })
        .await;

        assert_eq!(server.send(post("/", "x")).await.0, 503);
        let health = "GET /_hookjar/health HTTP/1.1\r\nHost: x\r\n\r\n";
        assert_eq!(server.send(health).await.0, 503);
        assert_eq!(server.saved(), 0);
    }

    #[tokio::test]
    async fn health_check_saves_nothing() {
        let server = start(small(), |_| {}).await;
        let health = "GET /_hookjar/health HTTP/1.1\r\nHost: x\r\n\r\n";

        assert_eq!(server.send(health).await.0, 200);
        assert_eq!(server.saved(), 0);
    }

    #[tokio::test]
    async fn stopping_lets_a_running_request_finish() {
        let server = start(small(), |_| {}).await;
        let mut idle = server.connect().await;
        idle.write_all(post("/", "x").as_bytes()).await.unwrap();
        assert_eq!(read_reply(&mut idle).await.0, 200);

        let mut running = server.connect().await;
        let request = post("/", "abc");
        let (first, last) = request.as_bytes().split_at(request.len() - 1);
        running.write_all(first).await.unwrap();
        sleep(Duration::from_millis(50)).await;
        server.stop.send(()).unwrap();
        sleep(Duration::from_millis(50)).await;
        running.write_all(last).await.unwrap();

        assert_eq!(read_reply(&mut running).await.0, 200);
        // The idle connection must not hold it up until the limit.
        let done = timeout(Duration::from_secs(5), server.done).await;
        done.expect("should stop quickly").unwrap().unwrap();
        assert!(TcpStream::connect(server.address).await.is_err());
    }
}
