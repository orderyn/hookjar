//! Sends one webhook to your app and says what came back.
//!
//! This uses hyper's client, because it sends the address exactly as given.
//! reqwest, for example, would change `{` to `%7B`.

use std::error::Error;
use std::io::ErrorKind;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{CONNECTION, CONTENT_LENGTH, HOST, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::{Connect, HttpConnector, capture_connection};
use hyper_util::client::legacy::{Client, ResponseFuture};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use tokio::time::{Instant, timeout, timeout_at};

use crate::outcome::Outcome;
use crate::reader::Event;
use crate::target::Target;
use crate::time::now_ms;

/// How much of the app's reply is kept.
const MAX_REPLY: usize = 4096;
/// Apps close connections that are idle, some after only 2 seconds. A webhook
/// sent at that very moment would fail, so we close them first.
const MAX_IDLE: Duration = Duration::from_secs(1);

/// These headers are about one connection, not about the webhook.
const CONNECTION_ONLY: [&str; 10] = [
    "connection",
    "expect",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
/// Which hookjars have sent this webhook. It lets each of them notice when one
/// comes back.
pub const INSTANCE: HeaderName = HeaderName::from_static("hookjar-instance");

pub fn new_instance() -> String {
    format!("{:016x}", fastrand::u64(..))
}

/// There was no connection, so the app never saw the webhook.
#[derive(Debug)]
pub struct Unreachable(pub String);

/// The app replied, or something went wrong after it was connected.
#[derive(Debug)]
pub struct Reply {
    pub started_at: i64,
    pub outcome: Outcome,
    pub start: Vec<u8>,
}

impl Reply {
    pub fn error(started_at: i64, duration: Duration, error: String) -> Self {
        Self {
            started_at,
            outcome: Outcome {
                status: None,
                error: Some(error),
                duration_ms: duration.as_millis() as i64,
            },
            start: Vec::new(),
        }
    }
}

pub struct Forwarder {
    client: AnyClient,
    target: Target,
    instance: HeaderValue,
    /// How long the app has to accept a connection.
    connect: Duration,
    /// How long it has to reply after that.
    timeout: Duration,
}

enum AnyClient {
    Http(Client<HttpConnector, Full<Bytes>>),
    Https(Client<HttpsConnector<HttpConnector>, Full<Bytes>>),
}

impl Forwarder {
    pub fn new(
        target: Target,
        instance: &str,
        connect: Duration,
        timeout: Duration,
    ) -> Result<Self> {
        let mut http = HttpConnector::new();
        http.set_nodelay(true);
        // Shared between all addresses of the host, so one that doesn't answer
        // can't use up the whole time.
        http.set_connect_timeout(Some(connect));

        let client = if target.is_https() {
            http.enforce_http(false);
            let https = HttpsConnectorBuilder::new()
                .with_provider_and_native_roots(rustls::crypto::aws_lc_rs::default_provider())
                .context("can't read this system's certificates, which https needs")?
                .https_only()
                .enable_http1()
                .wrap_connector(http);
            AnyClient::Https(client(https))
        } else {
            AnyClient::Http(client(http))
        };
        Ok(Self {
            client,
            instance: HeaderValue::from_str(instance)?,
            target,
            connect,
            timeout,
        })
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    /// `connected` is called as soon as there is a connection.
    pub async fn send(
        &self,
        event: Event,
        event_id: i64,
        number: u32,
        connected: impl FnOnce(),
    ) -> Result<Reply, Unreachable> {
        let started_at = now_ms();
        let started = Instant::now();
        let failed = |error: String| Ok(Reply::error(started_at, started.elapsed(), error));

        let mut request = match self.request(event, event_id, number) {
            Ok(request) => request,
            Err(error) => return failed(format!("can't be sent: {error:#}")),
        };
        let mut connection = capture_connection(&mut request);
        let reply = self.client.request(request);
        tokio::pin!(reply);

        let connecting = async {
            tokio::select! {
                // Check for a reply first. It also means that there is a connection.
                biased;
                reply = &mut reply => Some(reply),
                _ = connection.wait_for_connection_metadata() => None,
            }
        };
        let Ok(early) = timeout(self.connect, connecting).await else {
            return Err(Unreachable(self.no_connection()));
        };
        if !matches!(early, Some(Err(_))) {
            connected();
        }

        let deadline = Instant::now() + self.timeout;
        let reply = match early {
            Some(reply) => Ok(reply),
            None => timeout_at(deadline, reply).await,
        };
        let reply = match reply {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if error.is_connect() => {
                return Err(Unreachable(match cause(&error) {
                    (Some(ErrorKind::ConnectionRefused), _) => "connection refused".into(),
                    (Some(ErrorKind::TimedOut), _) => self.no_connection(),
                    // What rustls says when the app answers in plain HTTP.
                    (_, text) if text.contains("InvalidContentType") => {
                        "it doesn't speak https".into()
                    }
                    (_, text) => text,
                }));
            }
            Ok(Err(error)) => return failed(format!("no reply: {}", cause(&error).1)),
            Err(_) => {
                let limit = self.timeout.as_secs_f64();
                return failed(format!("no reply within {limit}s"));
            }
        };

        let status = reply.status().as_u16();
        let start = read_start(reply, deadline).await;
        Ok(Reply {
            started_at,
            outcome: Outcome {
                status: Some(status),
                error: None,
                duration_ms: started.elapsed().as_millis() as i64,
            },
            start,
        })
    }

    fn no_connection(&self) -> String {
        format!("no connection within {}s", self.connect.as_secs_f64())
    }

    fn request(&self, event: Event, event_id: i64, number: u32) -> Result<Request<Full<Bytes>>> {
        let mut headers = passed_on(&event.headers)?;
        // hyper would leave this out for an empty body, but some apps insist on it.
        headers.insert(CONTENT_LENGTH, event.body.len().into());
        headers.insert("hookjar-event-id", event_id.into());
        headers.insert("hookjar-attempt", number.into());
        headers.append(INSTANCE, self.instance.clone());

        let mut request = Request::builder()
            .method(Method::from_bytes(event.method.as_bytes())?)
            .uri(self.target.join(&event.path)?)
            .body(Full::new(event.body.into()))?;
        *request.headers_mut() = headers;
        Ok(request)
    }
}

impl AnyClient {
    fn request(&self, request: Request<Full<Bytes>>) -> ResponseFuture {
        match self {
            Self::Http(client) => client.request(request),
            Self::Https(client) => client.request(request),
        }
    }
}

fn client<C: Connect + Clone>(connector: C) -> Client<C, Full<Bytes>> {
    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(MAX_IDLE)
        .build(connector)
}

/// The sender's headers, without those that must not reach the app. The client
/// adds `Host`.
fn passed_on(lines: &[u8]) -> Result<HeaderMap> {
    let text = |line: &[u8]| String::from_utf8_lossy(line).into_owned();
    let mut headers = HeaderMap::new();
    let mut rest = lines;
    while let Some(end) = rest.windows(2).position(|pair| pair == b"\r\n") {
        let (line, after) = (&rest[..end], &rest[end + 2..]);
        rest = after;
        let split = line.windows(2).position(|pair| pair == b": ");
        let split = split.with_context(|| format!("damaged header {:?}", text(line)))?;
        headers.append(
            HeaderName::from_bytes(&line[..split])?,
            HeaderValue::from_bytes(&line[split + 2..])?,
        );
    }

    // `Connection` can name more headers that are only for this connection.
    let named: Vec<String> = headers
        .get_all(CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .map(|name| text(name.trim_ascii()))
        .collect();
    for name in named.iter().map(String::as_str).chain(CONNECTION_ONLY) {
        headers.remove(name);
    }
    let ours: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("hookjar-") && **name != INSTANCE)
        .cloned()
        .collect();
    for name in ours {
        headers.remove(name);
    }

    if let Some(host) = headers.remove(HOST) {
        headers.entry(X_FORWARDED_HOST).or_insert(host);
    }
    Ok(headers)
}

/// Reads the whole reply, so that the app can finish it undisturbed, but keeps
/// only the start. The status has decided already, so errors don't matter here.
async fn read_start(reply: Response<Incoming>, deadline: Instant) -> Vec<u8> {
    let mut start = Vec::new();
    let mut body = reply.into_body();
    let reading = async {
        while let Some(Ok(frame)) = body.frame().await {
            if let Some(data) = frame.data_ref() {
                let missing = MAX_REPLY - start.len();
                start.extend_from_slice(&data[..data.len().min(missing)]);
            }
        }
    };
    let _ = timeout_at(deadline, reading).await;
    start
}

/// The last error of the chain says what really happened.
fn cause(error: &(dyn Error + 'static)) -> (Option<ErrorKind>, String) {
    let mut cause = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    let kind = cause.downcast_ref().map(std::io::Error::kind);
    (kind, cause.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpSocket, TcpStream};
    use tokio::sync::mpsc;

    use super::*;

    /// Answers every connection with fixed bytes, and passes on what it received.
    async fn app(reply: &'static [u8]) -> (String, mpsc::UnboundedReceiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (requests, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;
                if requests.send(request).is_err() {
                    return;
                }
                let _ = stream.write_all(reply).await;
            }
        });
        (address, received)
    }

    async fn read_request(stream: &mut TcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        loop {
            let text = String::from_utf8_lossy(&request).to_lowercase();
            if let Some((head, _)) = text.split_once("\r\n\r\n") {
                let length = head.split_once("content-length: ").unwrap().1;
                let length: usize = length.lines().next().unwrap().parse().unwrap();
                let start = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                if request.len() >= start + length {
                    return request;
                }
            }
            let mut buffer = [0; 4096];
            let n = stream.read(&mut buffer).await.unwrap();
            assert_ne!(n, 0, "closed early: {text}");
            request.extend_from_slice(&buffer[..n]);
        }
    }

    /// For apps that reply, and for those that don't.
    const LONG: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(300);

    fn forwarder(address: &str, limit: Duration) -> Forwarder {
        Forwarder::new(address.parse().unwrap(), "me", limit, limit).unwrap()
    }

    fn event(headers: &[u8], body: &[u8]) -> Event {
        Event {
            method: "POST".into(),
            path: "/hook?a=1".into(),
            headers: headers.to_vec(),
            body: body.to_vec(),
        }
    }

    async fn send(address: &str, limit: Duration) -> Result<Reply, Unreachable> {
        let event = event(b"", b"x");
        forwarder(address, limit).send(event, 42, 1, || {}).await
    }

    #[tokio::test]
    async fn the_app_gets_what_was_sent() {
        let (address, mut received) = app(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
        let headers = b"host: example.com\r\nstripe-signature: t=1,v1=5257\r\nx-twice: one\r\n\
            x-twice: two\r\nx-bytes: caf\xe9\r\nx-empty: \r\ncontent-encoding: gzip\r\n\
            content-length: 99\r\ntransfer-encoding: chunked\r\nexpect: 100-continue\r\n\
            connection: close, X-Private\r\nx-private: a\r\nkeep-alive: timeout=5\r\n\
            hookjar-event-id: 7\r\nhookjar-anything: x\r\nhookjar-instance: other\r\n";
        let body = b"\x00\xff\r\n\x1f\x8b";
        let mut event = event(headers, body);
        event.method = "PUT".into();
        event.path = "/a{b}%20c?x='1'&y=%2F".into();

        let reply = forwarder(&format!("{address}/webhooks"), LONG)
            .send(event, 42, 3, || {})
            .await
            .unwrap();

        assert_eq!(reply.outcome.status, Some(200));
        assert_eq!(reply.outcome.error, None);
        assert_eq!(reply.start, b"ok");

        let request = received.recv().await.unwrap();
        let end = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        assert_eq!(&request[end + 4..], body);
        let mut lines: Vec<&[u8]> = request[..end]
            .split(|&byte| byte == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
            .collect();
        assert_eq!(
            lines.remove(0),
            b"PUT /webhooks/a{b}%20c?x='1'&y=%2F HTTP/1.1"
        );
        lines.sort();
        let host = format!("host: {}", address.strip_prefix("http://").unwrap());
        let expected: [&[u8]; 13] = [
            b"content-encoding: gzip",
            b"content-length: 6",
            b"hookjar-attempt: 3",
            b"hookjar-event-id: 42",
            b"hookjar-instance: me",
            b"hookjar-instance: other",
            host.as_bytes(),
            b"stripe-signature: t=1,v1=5257",
            b"x-bytes: caf\xe9",
            b"x-empty: ",
            b"x-forwarded-host: example.com",
            b"x-twice: one",
            b"x-twice: two",
        ];
        assert_eq!(lines, expected);
    }

    #[tokio::test]
    async fn an_empty_body_has_a_length_and_an_earlier_proxy_is_believed() {
        let (address, mut received) = app(b"HTTP/1.1 204 No Content\r\n\r\n").await;
        let headers = b"host: inner\r\nx-forwarded-host: example.com\r\n";

        let reply = forwarder(&address, LONG)
            .send(event(headers, b""), 1, 1, || {})
            .await;
        assert!(reply.unwrap().outcome.is_success());

        let request = String::from_utf8(received.recv().await.unwrap()).unwrap();
        assert!(request.contains("content-length: 0\r\n"), "{request}");
        assert!(
            request.contains("x-forwarded-host: example.com"),
            "{request}"
        );
        assert!(!request.contains("inner"), "{request}");
    }

    #[tokio::test]
    async fn only_2xx_is_a_success() {
        for (reply, status, success) in [
            (
                &b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"[..],
                200,
                true,
            ),
            (b"HTTP/1.1 299 x\r\ncontent-length: 0\r\n\r\n", 299, true),
            // Not followed, because that could turn a POST into a GET.
            (
                b"HTTP/1.1 302 Found\r\nlocation: /other\r\ncontent-length: 0\r\n\r\n",
                302,
                false,
            ),
            (b"HTTP/1.1 404 x\r\ncontent-length: 0\r\n\r\n", 404, false),
            (b"HTTP/1.1 500 x\r\ncontent-length: 0\r\n\r\n", 500, false),
            // The connection ends in the middle of the reply. The status counts.
            (b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nab", 200, true),
        ] {
            let (address, mut received) = app(reply).await;
            let outcome = send(&address, LONG).await.unwrap().outcome;
            assert_eq!(outcome.status, Some(status));
            assert_eq!(outcome.is_success(), success, "{status}");
            assert!(received.recv().await.is_some());
            assert!(received.try_recv().is_err(), "{status} was sent twice");
        }
    }

    #[tokio::test]
    async fn a_long_or_compressed_reply_is_kept_as_it_is_up_to_a_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            let head =
                "HTTP/1.1 500 x\r\ncontent-encoding: gzip\r\ncontent-length: 30000000\r\n\r\n";
            stream.write_all(head.as_bytes()).await.unwrap();
            // The app must be able to send all of it.
            stream.write_all(&vec![b'e'; 30_000_000]).await.unwrap();
        });

        let reply = send(&address, LONG).await.unwrap();

        assert_eq!(reply.outcome.status, Some(500));
        assert_eq!(reply.start, [b'e'; 4096]);
        app.await.unwrap();
    }

    #[tokio::test]
    async fn no_connection_means_unreachable() {
        let error = send("http://127.0.0.1:1", SHORT).await.unwrap_err().0;
        // Windows takes 2 seconds to say so, which is longer than this test waits.
        let slow = cfg!(windows) && error == "no connection within 0.3s";
        assert!(slow || error == "connection refused", "{error}");

        assert!(send("http://no-such-host.invalid", LONG).await.is_err());
    }

    #[tokio::test]
    async fn https_for_an_app_without_it_is_explained() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("https://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 16 * 1024];
            assert_ne!(stream.read(&mut buffer).await.unwrap(), 0);
            let reply = b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n";
            stream.write_all(reply).await.unwrap();
            // Until hookjar closes the connection.
            let _ = stream.read(&mut buffer).await;
        });

        let error = send(&address, LONG).await.unwrap_err().0;
        assert_eq!(error, "it doesn't speak https");
    }

    #[tokio::test]
    async fn a_host_that_does_not_answer_is_unreachable() {
        // On Linux, a full queue of new connections ignores further ones.
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let address = listener.local_addr().unwrap();
        let mut queue = Vec::new();
        for _ in 0..8 {
            let connect = TcpStream::connect(address);
            queue.push(timeout(Duration::from_millis(50), connect).await);
        }

        let started = Instant::now();
        let address = format!("http://{address}");
        let error = send(&address, SHORT).await.unwrap_err().0;
        if cfg!(target_os = "linux") {
            assert_eq!(error, "no connection within 0.3s");
        }
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn https_that_never_starts_is_unreachable() {
        // It accepts connections, but doesn't say anything.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("https://{}", listener.local_addr().unwrap());

        let started = Instant::now();
        let error = send(&address, SHORT).await.unwrap_err().0;
        assert_eq!(error, "no connection within 0.3s");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn an_app_that_breaks_off_or_hangs_was_connected() {
        let connections = AtomicU32::new(0);
        let count = || _ = connections.fetch_add(1, Ordering::Relaxed);

        let (address, _received) = app(b"").await;
        let sent = forwarder(&address, LONG)
            .send(event(b"", b"x"), 1, 1, count)
            .await;
        let error = sent.unwrap().outcome.error.unwrap();
        assert!(error.starts_with("no reply: "), "{error}");
        assert_eq!(connections.load(Ordering::Relaxed), 1);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let sent = forwarder(&address, SHORT)
            .send(event(b"", b"x"), 1, 1, count)
            .await;
        let outcome = sent.unwrap().outcome;
        assert_eq!(outcome.error.unwrap(), "no reply within 0.3s");
        assert!((300..2000).contains(&outcome.duration_ms));
        assert_eq!(connections.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn what_cannot_be_sent_is_an_error_and_not_a_crash() {
        let mut bad = event(b"no colon\r\n", b"x");
        let forwarder = forwarder("http://127.0.0.1:1", LONG);
        for _ in 0..2 {
            let reply = forwarder.send(bad, 1, 1, || {}).await.unwrap();
            let error = reply.outcome.error.unwrap();
            assert!(error.starts_with("can't be sent: "), "{error}");
            bad = event(b"", b"x");
            bad.path = "/".to_owned() + &"x".repeat(70_000);
        }
    }
}
