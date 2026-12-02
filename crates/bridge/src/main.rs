//! osc-os2l-bridge-cli: djay Pro 6 OSC -> SoundSwitch OS2L, headless.

use bridge::{osc, replay, Bridge, DjayLibrary, Status};
use std::net::UdpSocket;
use std::process::exit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: osc-os2l-bridge-cli --os2l HOST:PORT [--osc-port 8000] [--decks 4] [--db PATH]
                           [--replay FILE.jsonl [--realtime]]
OSC is received on UDP 0.0.0.0:<osc-port> (all interfaces, so djay can run on another machine).";

static STOP: AtomicBool = AtomicBool::new(false);

/// shortcut: raw `signal(2)` instead of a crate; unix only (elsewhere Ctrl-C just kills the process, which is also clean).
#[cfg(unix)]
fn install_ctrlc() {
    extern "C" fn on_sigint(_: i32) {
        STOP.store(true, Ordering::SeqCst);
    }
    extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    unsafe {
        signal(2, on_sigint);
    }
}
#[cfg(not(unix))]
fn install_ctrlc() {}

struct Args {
    osc_port: u16,
    os2l: String,
    decks: usize,
    db: Option<String>,
    replay: Option<String>,
    realtime: bool,
}

fn parse() -> Result<Args, String> {
    let mut a = Args { osc_port: 8000, os2l: String::new(), decks: 4, db: None, replay: None, realtime: false };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or(format!("{k} needs a value"));
        match k.as_str() {
            "--osc-port" => a.osc_port = val()?.parse().map_err(|_| "bad --osc-port")?,
            "--os2l" => a.os2l = val()?,
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            "--decks" => a.decks = val()?.parse().ok().filter(|n| (1..=4).contains(n)).ok_or("--decks must be 1..4")?,
            "--db" => a.db = Some(val()?),
            "--replay" => a.replay = Some(val()?),
            "--realtime" => a.realtime = true,
            _ => return Err(format!("unknown argument {k}")),
        }
    }
    if a.os2l.is_empty() {
        return Err("--os2l HOST:PORT is required".into());
    }
    if !a.os2l.rsplit_once(':').is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok()) {
        return Err(format!("--os2l must look like HOST:PORT, got {:?}", a.os2l));
    }
    Ok(a)
}

fn status_line(s: &Status) -> String {
    let osc = match s.last_osc {
        Some(t) if t.elapsed() < Duration::from_secs(2) => format!("yes ({:.1}s ago)", t.elapsed().as_secs_f64()),
        Some(t) => format!("no ({:.0}s ago)", t.elapsed().as_secs_f64()),
        None => "no".into(),
    };
    format!(
        "osc: {osc} ({} dropped) | os2l: {} | bpm {:.1} | section: {} | sent: {} beats, {} changes | last warning: {}",
        s.osc_dropped,
        match (s.os2l_connected, s.os2l_error.as_str()) {
            (true, _) => "connected".to_string(),
            (false, "") => "disconnected".to_string(),
            (false, e) => format!("disconnected ({e})"),
        },
        s.bpm,
        if s.section.is_empty() { "-" } else { &s.section },
        s.beats_sent,
        s.changes_sent,
        if s.warning.is_empty() { "-" } else { &s.warning },
    )
}

fn main() {
    let a = parse().unwrap_or_else(|e| {
        eprintln!("error: {e}\n{USAGE}");
        exit(2);
    });
    install_ctrlc();
    let db = a.db.map(Into::into).unwrap_or_else(bridge::djaylib::default_db);
    let client = os2l::Client::connect(&a.os2l, os2l::Config::default());
    let mut b = Bridge::new(client, a.decks, Arc::new(DjayLibrary::new(db)));
    let status = b.status();
    let stop = Arc::new(AtomicBool::new(false));

    if let Some(file) = a.replay {
        let events = replay::load(&file).unwrap_or_else(|e| {
            eprintln!("error: {e}");
            exit(1);
        });
        b.inline_resolve = !a.realtime;
        if !b.wait_subscribe(Duration::from_secs(10), &STOP) {
            eprintln!("warning: no subscribe from SoundSwitch within 10 s, replaying anyway");
        }
        let realtime = a.realtime;
        let (tx, rx) = mpsc::channel(); // replay is lossless: no drops
        std::thread::spawn(move || replay::feed(events, &tx, realtime));
        b.run(&rx, &STOP);
        std::thread::sleep(Duration::from_millis(300)); // shortcut: let the client queue drain; it has no flush
        let snapshot = status.lock().unwrap().clone();
        eprintln!("{}", status_line(&snapshot));
        return;
    }

    let sock = UdpSocket::bind(("0.0.0.0", a.osc_port)).unwrap_or_else(|e| {
        eprintln!("error: cannot bind UDP port {}: {e}", a.osc_port);
        exit(1);
    });
    let (tx, rx) = mpsc::sync_channel(4096);
    let reader = osc::spawn_reader(sock, tx, b.osc_drops.clone(), Instant::now(), stop.clone());
    let stop2 = stop.clone();
    let worker = std::thread::spawn(move || b.run(&rx, &stop2));
    let mut last = Instant::now();
    while !STOP.load(Ordering::SeqCst) && !worker.is_finished() {
        std::thread::sleep(Duration::from_millis(100));

        if last.elapsed() >= Duration::from_secs(1) {
            last = Instant::now();
            let snapshot = status.lock().unwrap().clone();
            eprintln!("{}", status_line(&snapshot));
        }
    }
    stop.store(true, Ordering::SeqCst);
    let crashed = worker.join().is_err();
    let _ = reader.join();
    if crashed {
        eprintln!("error: the bridge thread panicked");
        exit(1);
    }
}
