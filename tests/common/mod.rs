//! Helpers for tests that run the real program.
#![allow(dead_code)] // each test file uses a part of this

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub struct Server {
    pub process: Child,
    pub address: SocketAddr,
}

impl Server {
    pub fn start(db: &Path) -> Self {
        let mut process = Command::new(env!("CARGO_BIN_EXE_hookjar"))
            .args(["listen", "--port", "0", "--db"])
            .arg(db)
            .stderr(Stdio::piped())
            .spawn()
            .expect("hookjar should start");

        let mut log = BufReader::new(process.stderr.take().unwrap());
        let mut seen = String::new();
        let address = loop {
            let mut line = String::new();
            let n = log.read_line(&mut line).unwrap();
            assert_ne!(n, 0, "hookjar stopped early:\n{seen}");
            if let Some((_, address)) = line.trim().split_once("listening on http://") {
                break address.parse().unwrap();
            }
            seen.push_str(&line);
        };
        // Keep reading, or hookjar would block once the pipe is full.
        std::thread::spawn(move || std::io::copy(&mut log, &mut std::io::sink()));

        Self { process, address }
    }

    /// `kill -9`: no chance to clean up.
    pub fn kill(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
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
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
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
