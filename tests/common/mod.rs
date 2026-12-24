//! Helpers for tests that run the real program.
#![allow(dead_code)] // each test file uses a part of this

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Nothing listens there, so webhooks stay in the database.
pub const NO_APP: &str = "http://127.0.0.1:1/webhooks";

pub struct Server {
    pub process: Child,
    pub address: SocketAddr,
    log: Arc<Mutex<String>>,
}

impl Server {
    pub fn start(db: &Path) -> Self {
        Self::start_with(db, &["--forward", NO_APP])
    }

    pub fn start_with(db: &Path, options: &[&str]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hookjar"));
        command.args(["listen", "--port", "0", "--db"]).arg(db);
        Self::run(command.args(options))
    }

    pub fn run(command: &mut Command) -> Self {
        let mut process = command
            .stderr(Stdio::piped())
            .spawn()
            .expect("hookjar should start");

        let mut lines = BufReader::new(process.stderr.take().unwrap());
        let mut seen = String::new();
        let address = loop {
            let n = lines.read_line(&mut seen).unwrap();
            assert_ne!(n, 0, "hookjar stopped early:\n{seen}");
            if let Some((_, address)) = seen.trim().split_once("listening on http://") {
                break address.parse().unwrap();
            }
        };
        let log = Arc::new(Mutex::new(seen));
        // Keep reading, or hookjar would block once the pipe is full.
        thread::spawn({
            let log = log.clone();
            move || {
                for line in lines.lines().map_while(Result::ok) {
                    *log.lock().unwrap() += &(line + "\n");
                }
            }
        });

        Self {
            process,
            address,
            log,
        }
    }

    pub fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    /// `kill -9`: no chance to clean up.
    pub fn kill(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }

    /// Asks it to stop, and returns its exit code.
    #[cfg(unix)]
    pub fn stop(&mut self) -> Option<i32> {
        let pid = self.process.id().to_string();
        assert!(Command::new("kill").arg(&pid).status().unwrap().success());
        self.process.wait().unwrap().code()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Returns the reply's status, or an error if there was no complete reply.
pub fn post(address: SocketAddr, path: &str, body: &[u8]) -> std::io::Result<u16> {
    post_with(address, path, "X-Test: secret-header\r\n", body)
}

/// Each of the headers ends with a line break.
pub fn post_with(
    address: SocketAddr,
    path: &str,
    headers: &str,
    body: &[u8],
) -> std::io::Result<u16> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: test\r\n{headers}\
         Connection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;

    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    reply
        .strip_prefix("HTTP/1.1 ")
        .and_then(|rest| rest.get(..3)?.parse().ok())
        .ok_or_else(|| std::io::ErrorKind::UnexpectedEof.into())
}

/// The app that webhooks are for. It is down again when this is dropped.
pub struct App {
    pub address: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

#[derive(Clone, Debug, Default)]
pub struct Request {
    /// The first line and the headers.
    pub head: Vec<String>,
    pub body: Vec<u8>,
}

impl App {
    /// `reply` gets each request and returns the status to answer with.
    pub fn start(address: &str, reply: impl Fn(&Request) -> u16 + Send + Sync + 'static) -> Self {
        Self::start_on(address, reply, Some)
    }

    /// `wrap` can add encryption to a connection.
    pub fn start_on<S: Read + Write>(
        address: &str,
        reply: impl Fn(&Request) -> u16 + Send + Sync + 'static,
        wrap: impl Fn(TcpStream) -> Option<S> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind(address).unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new((reply, wrap, requests.clone()));
        let thread = thread::spawn({
            let stop = stop.clone();
            move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let (stream, shared) = (stream.unwrap(), shared.clone());
                    thread::spawn(move || {
                        let (reply, wrap, requests) = &*shared;
                        if let Some(mut stream) = wrap(stream) {
                            // An error means that hookjar went away.
                            let _ = serve_one(&mut stream, reply, requests);
                        }
                    });
                }
            }
        });
        Self {
            address,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}/webhooks", self.address)
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes the thread up, so that it stops listening.
        let _ = TcpStream::connect(self.address);
        let _ = self.thread.take().unwrap().join();
    }
}

fn serve_one(
    stream: &mut (impl Read + Write),
    reply: &impl Fn(&Request) -> u16,
    requests: &Mutex<Vec<Request>>,
) -> std::io::Result<()> {
    let mut request = Request::default();
    let mut length = 0;
    {
        let mut input = BufReader::new(&mut *stream);
        loop {
            let mut line = String::new();
            input.read_line(&mut line)?;
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("content-length: ") {
                length = value.parse().unwrap();
            }
            request.head.push(line.to_owned());
        }
        request.body.resize(length, 0);
        input.read_exact(&mut request.body)?;
    }
    if request.head.is_empty() {
        return Ok(());
    }
    requests.lock().unwrap().push(request.clone());
    let status = reply(&request);
    write!(
        stream,
        "HTTP/1.1 {status} x\r\nConnection: close\r\nContent-Length: 13\r\n\r\nfrom the app\n"
    )?;
    stream.flush()
}

/// An address where nothing listens yet. Picking any free port could give one that
/// another test gets in the meantime. The system never gives out these low ones.
pub fn free_address() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let n = std::process::id() * 10 + NEXT.fetch_add(1, Ordering::Relaxed);
        let address = format!("127.0.0.1:{}", 20_000 + n % 5_000);
        if TcpListener::bind(&address).is_ok() {
            return address;
        }
    }
}

pub fn wait_until(what: &str, done: impl Fn() -> bool) {
    wait_up_to(Duration::from_secs(20), what, done);
}

pub fn wait_up_to(limit: Duration, what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < end, "waited too long until {what}");
        thread::sleep(Duration::from_millis(10));
    }
}
