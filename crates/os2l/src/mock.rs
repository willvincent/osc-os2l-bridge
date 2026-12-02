//! Mock SoundSwitch (OS2L TCP server) for tests. Loopback only.

use crate::{codec, Decoder, Message};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Shared {
    received: Mutex<Vec<Message>>,
    connections: AtomicUsize,
    accepting: AtomicBool,
    stop: AtomicBool,
    /// Bumped by `drop_connection`; connection threads exit when it changes.
    epoch: AtomicU64,
}

pub struct MockSoundSwitch {
    addr: SocketAddr,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// The real `subscribe` request from the capture.
pub fn real_subscribe() -> Message {
    include_str!("../../../tests/data/os2l/subscribe_exchange.jsonl")
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|v| v["dir"] == "lighting->dj")
        .map(|v| serde_json::from_value(v["msg"].clone()).unwrap())
        .expect("fixture has a subscribe")
}

impl MockSoundSwitch {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Shared { accepting: AtomicBool::new(true), ..Default::default() });
        let s = shared.clone();
        let thread = Some(thread::spawn(move || accept_loop(addr, Some(listener), s)));
        MockSoundSwitch { addr, shared, thread }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Every message received so far, across connections.
    pub fn received(&self) -> Vec<Message> {
        self.shared.received.lock().unwrap().clone()
    }

    /// Total connections accepted.
    pub fn connection_count(&self) -> usize {
        self.shared.connections.load(Ordering::SeqCst)
    }

    /// Polls until `pred` holds over the received messages, or `timeout`.
    pub fn wait_for(&self, timeout: Duration, pred: impl Fn(&[Message]) -> bool) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if pred(&self.shared.received.lock().unwrap()) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// Closes the current connection (the listener keeps accepting).
    pub fn drop_connection(&self) {
        self.shared.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Simulates SoundSwitch quitting: closes the listener and the current connection.
    pub fn stop_accepting(&self) {
        self.shared.accepting.store(false, Ordering::SeqCst);
        self.drop_connection();
    }

    /// Simulates SoundSwitch restarting: rebinds the same port.
    pub fn resume_accepting(&self) {
        self.shared.accepting.store(true, Ordering::SeqCst);
    }
}

impl Drop for MockSoundSwitch {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn accept_loop(addr: SocketAddr, mut listener: Option<TcpListener>, sh: Arc<Shared>) {
    let mut conns: Vec<JoinHandle<()>> = Vec::new();
    while !sh.stop.load(Ordering::SeqCst) {
        if !sh.accepting.load(Ordering::SeqCst) {
            listener = None;
        } else if listener.is_none() {
            listener = TcpListener::bind(addr).ok(); // retried next tick if the port is not free yet
        }
        if let Some(l) = &listener {
            l.set_nonblocking(true).unwrap();
            if let Ok((s, _)) = l.accept() {
                sh.connections.fetch_add(1, Ordering::SeqCst);
                let sh2 = sh.clone();
                conns.push(thread::spawn(move || serve(s, sh2)));
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    for c in conns {
        let _ = c.join();
    }
}

fn serve(mut s: TcpStream, sh: Arc<Shared>) {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(Duration::from_millis(20)));
    let epoch = sh.epoch.load(Ordering::SeqCst);
    if s.write_all(&codec::encode(&real_subscribe())).is_err() {
        return;
    }
    let (mut dec, mut buf) = (Decoder::new(), [0u8; 4096]);
    while !sh.stop.load(Ordering::SeqCst) && sh.epoch.load(Ordering::SeqCst) == epoch {
        match s.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => sh.received.lock().unwrap().extend(dec.push(&buf[..n]).into_iter().flatten()),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
}
