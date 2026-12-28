use std::io::{BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

pub const LIMIT: Duration = Duration::from_secs(10);
pub const LOOPBACK: &str = "127.0.0.1";

// Drain both pipes concurrently, bound waits and reap nn even on assertion failure.
pub struct Nn {
    pub child: Child,
    pub stdout: Receiver<Vec<u8>>,
    pub stderr: Receiver<String>,
}

impl Drop for Nn {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Nn {
    pub fn start(args: &[&str]) -> Self {
        Self::start_with_stdin(args, Stdio::piped())
    }

    pub fn start_with_stdin(args: &[&str], stdin: Stdio) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nn"))
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let (data, stdout) = mpsc::channel();
        let (log, stderr) = mpsc::channel();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            out.read_to_end(&mut bytes).unwrap();
            let _ = data.send(bytes);
        });
        thread::spawn(move || {
            for line in BufReader::new(err).lines() {
                if log.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdout,
            stderr,
        }
    }

    pub fn listen(args: &[&str]) -> (Self, SocketAddr) {
        let server = Self::start(args);
        let addr = server.listening_addr();
        (server, addr)
    }

    pub fn listening_addr(&self) -> SocketAddr {
        let ready = self.stderr.recv_timeout(LIMIT).unwrap();
        let port = ready
            .strip_prefix("Listening on 127.0.0.1 ")
            .unwrap_or_else(|| panic!("expected a listening address, got {ready:?}"))
            .parse()
            .unwrap();
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    pub fn send(&mut self, data: &[u8]) {
        self.child.stdin.as_mut().unwrap().write_all(data).unwrap();
    }

    pub fn eof(&mut self) {
        drop(self.child.stdin.take());
    }

    pub fn finish(self) -> (Vec<u8>, String) {
        self.finish_with_code(0)
    }

    pub fn finish_with_code(mut self, code: i32) -> (Vec<u8>, String) {
        let start = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(start.elapsed() < LIMIT, "nn did not exit");
            thread::sleep(Duration::from_millis(10));
        };
        let bytes = self.stdout.recv_timeout(LIMIT).unwrap();
        let log = self.stderr.iter().collect::<Vec<_>>().join("\n");
        assert_eq!(status.code(), Some(code), "{status}: {log}");
        (bytes, log)
    }
}
