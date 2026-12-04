//! OS2L TCP client (acts like VirtualDJ). Threads + std::net only.
//!
//! Threading: a supervisor thread dials, then writes queued messages; a reader thread per connection decodes input.
//! Outbound queue: bounded (`QUEUE_CAP`); when full, `send` drops the NEW message and returns false (the bridge
//! resends state on change and beats are perishable, so dropping beats blocking). Messages queued while
//! disconnected are discarded on (re)connect, because the fresh `subscribe` must be answered with current values.

use crate::{codec, Decoder, Message};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const QUEUE_CAP: usize = 1024;
const POLL: Duration = Duration::from_millis(50);
const DIAL_SLICE: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// `Status::last_error` while a connect provider has nothing to dial (shared with the CLI status line).
pub const NO_SERVICE: &str = "no OS2L service found";
/// `Status::last_error` when the dial hit `io::ErrorKind::ConnectionRefused` (nothing listening: often a stale advert).
pub const REFUSED: &str = "connection refused";

#[derive(Debug, Clone)]
pub struct Config {
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    pub connect_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            backoff_min: Duration::from_millis(250),
            backoff_max: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub connected: bool,
    pub last_error: Option<String>,
    /// Successful connections after the first one.
    pub reconnects: u32,
    /// Objects received that could not be decoded (unknown evt, malformed).
    pub decode_errors: u32,
    /// "host:port" of the current or last dial (None until the provider has returned one).
    pub addr: Option<String>,
}

pub struct Client {
    out: SyncSender<Message>,
    incoming: Receiver<Message>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Client {
    /// Starts dialing `addr` ("host:port") in the background; returns immediately. Retries until dropped/shutdown.
    pub fn connect(addr: &str, cfg: Config) -> Client {
        let a = addr.to_string();
        Client::connect_with(move || Some(a.clone()), cfg)
    }

    /// Like `connect`, but asks `provider` for the "host:port" before EVERY dial (so a service that moves port
    /// between launches is followed). `None` = nothing found yet: sets `last_error` "no OS2L service found",
    /// backs off and asks again. The provider runs on the client thread; keep it quick and non-blocking.
    pub fn connect_with(
        provider: impl Fn() -> Option<String> + Send + 'static,
        cfg: Config,
    ) -> Client {
        Client::connect_gated(provider, cfg, Arc::new(AtomicBool::new(true)))
    }

    /// Like `connect_with`, but does not dial (nor touch the status or backoff) until `ready` is true.
    pub fn connect_gated(
        provider: impl Fn() -> Option<String> + Send + 'static,
        cfg: Config,
        ready: Arc<AtomicBool>,
    ) -> Client {
        let (out, out_rx) = mpsc::sync_channel(QUEUE_CAP);
        let (in_tx, incoming) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (s, st) = (status.clone(), stop.clone());
        let thread = Some(thread::spawn(move || {
            run(provider, cfg, out_rx, in_tx, s, st, ready)
        }));
        Client {
            out,
            incoming,
            status,
            stop,
            thread,
        }
    }

    /// Non-blocking. Returns false if the queue is full (message dropped).
    pub fn send(&self, msg: Message) -> bool {
        !matches!(
            self.out.try_send(msg),
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_))
        )
    }

    /// Messages from SoundSwitch (e.g. `Subscribe`, once per connection).
    pub fn incoming(&self) -> &Receiver<Message> {
        &self.incoming
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    /// Stops all threads. Takes up to ~1 s (write timeout) if a write is stuck on a peer that stopped reading,
    /// otherwise ~250 ms. A write timeout is treated as a dead connection. Also run on drop.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run(
    provider: impl Fn() -> Option<String>,
    cfg: Config,
    out_rx: Receiver<Message>,
    in_tx: mpsc::Sender<Message>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
) {
    let mut backoff = cfg.backoff_min;
    let mut ever = false;
    while !stop.load(Ordering::SeqCst) {
        if !ready.load(Ordering::SeqCst) {
            thread::sleep(POLL);
            continue;
        }
        let dialed = match provider() {
            Some(addr) => {
                status.lock().unwrap().addr = Some(addr.clone());
                dial(&addr, cfg.connect_timeout, &stop)
            }
            None => Err(NO_SERVICE.to_string()),
        };
        match dialed {
            Ok(stream) => {
                backoff = cfg.backoff_min;
                status.lock().unwrap().last_error = None;
                while out_rx.try_recv().is_ok() {} // drop stale state
                {
                    let mut s = status.lock().unwrap();
                    s.connected = true;
                    if ever {
                        s.reconnects += 1;
                    }
                }
                ever = true;
                let err = session(stream, &out_rx, &in_tx, &status, &stop);
                let mut s = status.lock().unwrap();
                s.connected = false;
                if let Some(e) = err {
                    s.last_error = Some(e);
                }
            }
            Err(e) => status.lock().unwrap().last_error = Some(e),
        }
        // sleep the backoff in slices so shutdown stays prompt
        let mut left = backoff;
        while left > Duration::ZERO && !stop.load(Ordering::SeqCst) {
            let d = left.min(POLL);
            thread::sleep(d);
            left -= d;
        }
        backoff = (backoff * 2).min(cfg.backoff_max);
    }
}

/// Dials in short slices so `stop` is noticed within ~DIAL_SLICE (DNS resolution of a hostname can still block).
fn dial(addr: &str, timeout: Duration, stop: &AtomicBool) -> Result<TcpStream, String> {
    let sa = addr
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("no address")?;
    let start = std::time::Instant::now();
    loop {
        match TcpStream::connect_timeout(&sa, DIAL_SLICE.min(timeout)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                // a peer that stops reading must not wedge write_all (and so shutdown) forever
                let _ = s.set_write_timeout(Some(WRITE_TIMEOUT));
                return Ok(s);
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    && start.elapsed() < timeout
                    && !stop.load(Ordering::SeqCst) => {}
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                return Err(REFUSED.to_string())
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Runs until the connection dies or stop is set; returns the error, if any.
fn session(
    stream: TcpStream,
    out_rx: &Receiver<Message>,
    in_tx: &mpsc::Sender<Message>,
    status: &Arc<Mutex<Status>>,
    stop: &Arc<AtomicBool>,
) -> Option<String> {
    let dead = Arc::new(Mutex::new(None::<String>));
    let done = Arc::new(AtomicBool::new(false));
    let mut rd = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => return Some(e.to_string()),
    };
    let _ = rd.set_read_timeout(Some(POLL));
    let (in_tx, status2, stop2, dead2, done2) = (
        in_tx.clone(),
        status.clone(),
        stop.clone(),
        dead.clone(),
        done.clone(),
    );
    let reader = thread::spawn(move || {
        let (mut dec, mut buf) = (Decoder::new(), [0u8; 4096]);
        while !stop2.load(Ordering::SeqCst) && !done2.load(Ordering::SeqCst) {
            match rd.read(&mut buf) {
                Ok(0) => return *dead2.lock().unwrap() = Some("connection closed by peer".into()),
                Ok(n) => {
                    for r in dec.push(&buf[..n]) {
                        match r {
                            Ok(m) => {
                                let _ = in_tx.send(m);
                            }
                            Err(_) => status2.lock().unwrap().decode_errors += 1,
                        }
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return *dead2.lock().unwrap() = Some(e.to_string()),
            }
        }
    });
    let mut wr = stream;
    let mut err = None;
    while !stop.load(Ordering::SeqCst) && !reader.is_finished() {
        match out_rx.recv_timeout(POLL) {
            Ok(m) => {
                if let Err(e) = wr.write_all(&codec::encode(&m)) {
                    err = Some(e.to_string());
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    done.store(true, Ordering::SeqCst);
    let _ = reader.join();
    err.or_else(|| dead.lock().unwrap().take())
}
