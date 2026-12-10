//! osc-os2l-bridge-cli: djay Pro 6 OSC -> SoundSwitch OS2L, headless.

use bridge::bridge::{join_threads, lock};
use bridge::discovery::Pick;
use bridge::{osc, replay, Bridge, Discovery, DjayLibrary, Status};
use std::net::UdpSocket;
use std::process::exit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: osc-os2l-bridge-cli [--os2l HOST:PORT | [--service NAME]] [--osc-port 8000] [--decks 4] [--db PATH]
                           [--no-placeholder-paths] [--no-title-length-match] [--light-offset MS]
                           [--replay FILE.jsonl [--realtime]]
OSC is received on UDP 0.0.0.0:<osc-port> (all interfaces, so djay can run on another machine).
--os2l HOST:PORT   connect to this fixed address.
(no --os2l)        find SoundSwitch by DNS-SD (mDNS service _os2l._tcp) and follow it across restarts: its port
                   changes on every launch, so the address is looked up again on every connect attempt.
                   If several services exist, one whose name starts with \"SoundSwitch\" is preferred.
--service NAME     with discovery: only use a service whose name contains NAME (case-insensitive).
--no-placeholder-paths  do not send a made-up file path for tracks with no local file (on by default).
--no-title-length-match  never pick a file by title and length alone when the artist differs.
--light-offset MS  shift the lights against the music: positive delays beats, negative sends them earlier
                   (-200..500, default 0). Live and --realtime replays only; a fast replay ignores it.";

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
    os2l: Option<String>,
    service: Option<String>,
    decks: usize,
    db: Option<String>,
    replay: Option<String>,
    realtime: bool,
    placeholder_paths: bool,
    title_length: bool,
    light_offset: i32,
}

fn parse() -> Result<Args, String> {
    let mut a = Args {
        osc_port: 8000,
        os2l: None,
        service: None,
        decks: 4,
        db: None,
        replay: None,
        realtime: false,
        placeholder_paths: true,
        title_length: true,
        light_offset: 0,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or(format!("{k} needs a value"));
        match k.as_str() {
            "--osc-port" => a.osc_port = val()?.parse().map_err(|_| "bad --osc-port")?,
            "--os2l" => a.os2l = Some(val()?),
            "--service" => a.service = Some(val()?),
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0);
            }
            "--decks" => {
                a.decks = val()?
                    .parse()
                    .ok()
                    .filter(|n| (1..=4).contains(n))
                    .ok_or("--decks must be 1..4")?
            }
            "--db" => a.db = Some(val()?),
            "--replay" => a.replay = Some(val()?),
            "--realtime" => a.realtime = true,
            "--light-offset" => {
                a.light_offset = val()?
                    .parse()
                    .ok()
                    .filter(|v| (-200..=500).contains(v))
                    .ok_or("--light-offset must be -200..500")?
            }
            "--no-placeholder-paths" => a.placeholder_paths = false,
            "--no-title-length-match" => a.title_length = false,
            "--placeholder-paths" => {} // now the default; accepted so old scripts keep working
            _ => return Err(format!("unknown argument {k}")),
        }
    }
    if let Some(o) = &a.os2l {
        if !o
            .rsplit_once(':')
            .is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok())
        {
            return Err(format!("--os2l must look like HOST:PORT, got {o:?}"));
        }
        if a.service.is_some() {
            return Err("--service only applies without --os2l (discovery)".into());
        }
    }
    Ok(a)
}

fn status_line(s: &Status, disc: Option<&Discovery>) -> String {
    let osc = match s.last_osc {
        Some(t) if t.elapsed() < Duration::from_secs(2) => {
            format!("yes ({:.1}s ago)", t.elapsed().as_secs_f64())
        }
        Some(t) => format!("no ({:.0}s ago)", t.elapsed().as_secs_f64()),
        None => "no".into(),
    };
    format!(
        "osc: {osc} ({} dropped) | os2l: {} | bpm {:.1} | section: {} | sent: {} beats, {} changes | last warning: {}",
        s.osc_dropped,
        os2l_text(s, disc.is_some(), || disc.and_then(|d| d.pick())),
        s.bpm,
        if s.section.is_empty() { "-" } else { &s.section },
        s.beats_sent,
        s.changes_sent,
        if s.warning.is_empty() { "-" } else { &s.warning },
    )
}

fn os2l_text(s: &Status, discovering: bool, pick: impl FnOnce() -> Option<Pick>) -> String {
    let searching = discovering && (s.os2l_addr.is_empty() || s.os2l_error == os2l::NO_SERVICE);
    if searching {
        return "searching for SoundSwitch on the network...".into();
    }
    let target = match pick() {
        Some(p) if p.addr == s.os2l_addr => p.describe(),
        _ => s.os2l_addr.clone(),
    };
    let target = if target.is_empty() {
        String::new()
    } else {
        format!(" @ {target}")
    };
    match (s.os2l_connected, s.os2l_error.as_str()) {
        (true, _) => format!("connected{target}"),
        (false, "") => format!("disconnected{target}"),
        (false, e) => format!("disconnected{target} ({e})"),
    }
}

fn main() {
    let a = parse().unwrap_or_else(|e| {
        eprintln!("error: {e}\n{USAGE}");
        exit(2);
    });
    install_ctrlc();
    let db =
        a.db.map(Into::into)
            .unwrap_or_else(bridge::djaylib::default_db);
    let library = Arc::new(DjayLibrary::new(db));
    library.set_title_length(a.title_length);
    let (t0, mut said) = (Instant::now(), false);
    while library.index_info().building && !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(20));
        if !said && t0.elapsed() > Duration::from_millis(300) {
            eprintln!("preparing library index...");
            said = true;
        }
    }
    if STOP.load(Ordering::SeqCst) {
        return; // Ctrl-C while preparing: nothing has started yet
    }
    let cfg = os2l::Config::default();
    let disc = match &a.os2l {
        Some(_) => None,
        None => Some(Arc::new(
            Discovery::start(a.service.clone()).unwrap_or_else(|e| {
                eprintln!("error: {e}");
                exit(1);
            }),
        )),
    };
    let client = match (&a.os2l, &disc) {
        (Some(addr), _) => os2l::Client::connect(addr, cfg),
        (None, Some(d)) => {
            let d = d.clone();
            os2l::Client::connect_with(move || d.current(), cfg)
        }
        _ => unreachable!(),
    };
    let mut b = Bridge::new(client, a.decks, library);
    b.placeholder_paths = a.placeholder_paths;
    if a.replay.is_none() || a.realtime {
        b.offset_ms.store(a.light_offset, Ordering::SeqCst);
    }
    let status = b.status();
    let stop = Arc::new(AtomicBool::new(false));

    if let Some(file) = a.replay {
        let events = replay::load(&file).unwrap_or_else(|e| {
            eprintln!("error: {e}");
            exit(1);
        });
        b.inline_resolve = !a.realtime;
        if !b.wait_subscribe(Duration::from_secs(10), &STOP) && !STOP.load(Ordering::SeqCst) {
            eprintln!("warning: no subscribe from SoundSwitch within 10 s, replaying anyway");
        }
        let realtime = a.realtime;
        let (tx, rx) = mpsc::channel(); // replay is lossless: no drops
        std::thread::spawn(move || replay::feed(events, &tx, realtime));
        b.run(&rx, &STOP);
        std::thread::sleep(Duration::from_millis(300)); // shortcut: let the client queue drain; it has no flush
        let snapshot = lock(&status).clone();
        eprintln!("{}", status_line(&snapshot, disc.as_deref()));
        return;
    }

    let sock = UdpSocket::bind(("0.0.0.0", a.osc_port)).unwrap_or_else(|e| {
        eprintln!("error: cannot bind UDP port {}: {e}", a.osc_port);
        exit(1);
    });
    let (tx, rx) = mpsc::sync_channel(4096);
    let epoch = Instant::now();
    if let Some(tr) = bridge::trace::init() {
        tr.set_osc_epoch(epoch);
    }
    let reader = osc::spawn_reader(sock, tx, b.osc_drops.clone(), epoch, stop.clone());
    let stop2 = stop.clone();
    let worker = std::thread::spawn(move || b.run(&rx, &stop2));
    let mut last = Instant::now();
    while !STOP.load(Ordering::SeqCst) && !worker.is_finished() {
        std::thread::sleep(Duration::from_millis(100));

        if last.elapsed() >= Duration::from_secs(1) {
            last = Instant::now();
            let snapshot = lock(&status).clone();
            eprintln!("{}", status_line(&snapshot, disc.as_deref()));
        }
    }
    stop.store(true, Ordering::SeqCst);
    if let Err(e) = join_threads(worker, reader) {
        eprintln!("error: {e}");
        exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(addr: &str, err: &str, connected: bool) -> Status {
        Status {
            os2l_addr: addr.into(),
            os2l_error: err.into(),
            os2l_connected: connected,
            ..Default::default()
        }
    }

    #[test]
    fn os2l_text_shows_the_error() {
        let s = st("10.0.0.2:5000", os2l::REFUSED, false);
        assert_eq!(
            os2l_text(&s, false, || None),
            "disconnected @ 10.0.0.2:5000 (connection refused)"
        );
        assert_eq!(
            os2l_text(&st("10.0.0.2:5000", "", true), false, || None),
            "connected @ 10.0.0.2:5000"
        );
        assert_eq!(
            os2l_text(&st("", "", false), false, || None),
            "disconnected"
        );
        assert!(status_line(&s, None)
            .contains("os2l: disconnected @ 10.0.0.2:5000 (connection refused)"));
    }

    #[test]
    fn os2l_text_searching() {
        let searching = "searching for SoundSwitch on the network...";
        assert_eq!(
            os2l_text(&st("", "", false), true, || None),
            searching,
            "nothing dialed yet"
        );
        assert_eq!(
            os2l_text(&st("1.2.3.4:5", os2l::NO_SERVICE, false), true, || None),
            searching,
            "service vanished"
        );
        // without discovery the same state is a plain failure
        assert_eq!(
            os2l_text(&st("", "", false), false, || None),
            "disconnected"
        );
        let pick = || {
            Some(Pick {
                name: "SoundSwitch @ Mac".into(),
                host: "h.local.".into(),
                addr: "1.2.3.4:5".into(),
            })
        };
        assert_eq!(
            os2l_text(&st("1.2.3.4:5", "", true), true, pick),
            "connected @ SoundSwitch @ Mac (h.local.) 1.2.3.4:5"
        );
    }
}
