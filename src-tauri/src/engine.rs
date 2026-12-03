//! Runs the headless bridge for the UI and turns what it exposes into a serializable snapshot.
//!
//! The bridge's `Status` has no per-deck data, so the OSC stream is tapped on its way in (a thread between the
//! UDP reader and the bridge) and the path resolver is wrapped to see whether lookups succeed. Nothing in
//! `crates/` is changed for that.

use crate::section_colors;
use crate::settings::{Settings, Target};
use bridge::bridge::{join_threads, lock};
use bridge::{osc, Bridge, Discovery, DjayLibrary, PathResolver, Status};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use translator::Arg;

#[derive(Default, Clone)]
struct Deck {
    title: String,
    artist: String,
    playing: bool,
    bpm: f64,
    level: f64,
    section: String,
}

#[derive(Default)]
struct Tap {
    decks: [Deck; 4],
    last_osc: Option<Instant>,
    window_count: u32,
    msgs_per_sec: u32,
    ever_connected: bool,
    was_connected: bool,
    reconnects: u32,
    last_error: String,
}

fn num(args: &[Arg]) -> Option<f64> {
    match args.first() {
        Some(Arg::F(f)) if f.is_finite() => Some(*f as f64),
        _ => None,
    }
}

impl Tap {
    fn observe(&mut self, address: &str, args: &[Arg]) {
        self.last_osc = Some(Instant::now());
        self.window_count += 1;
        let Some((n, key)) = deck_key(address) else {
            return;
        };
        let d = &mut self.decks[n - 1];
        match (key, args.first()) {
            ("song/title", Some(Arg::S(s))) => {
                if *s != d.title {
                    d.section.clear(); // a new track: the old section no longer applies
                }
                d.title = s.clone();
            }
            ("song/artist", Some(Arg::S(s))) => d.artist = s.clone(),
            ("song/loaded", _) if num(args).is_some_and(|v| v < 0.5) => {
                d.title.clear();
                d.artist.clear();
                d.bpm = 0.0;
                d.section.clear();
            }
            ("playback/segment/type", Some(Arg::S(s))) => d.section = s.clone(),
            ("playback/segment/type", _) => d.section.clear(),
            ("playback/playing", _) => d.playing = num(args).is_some_and(|v| v > 0.5),
            ("playback/bpm", _) => d.bpm = num(args).map_or(d.bpm, |v| v.max(0.0)),
            ("lineFader", _) => d.level = num(args).map_or(d.level, |v| v.clamp(0.0, 1.0)),
            _ => {}
        }
    }

    /// Called every ~100 ms with the bridge's connection flag and error text.
    fn tick(&mut self, connected: bool, error: &str, window_over: bool) {
        if connected && !self.was_connected && self.ever_connected {
            self.reconnects += 1;
        }
        self.ever_connected |= connected;
        self.was_connected = connected;
        if connected {
            self.last_error.clear(); // healed: an old error must not keep showing
        } else if !error.is_empty() && error != os2l::NO_SERVICE {
            self.last_error = error.to_string();
        }
        if window_over {
            self.msgs_per_sec = std::mem::take(&mut self.window_count);
        }
    }
}

/// "/djay/turntableN/<key>" or "/djay/mixer/turntableN/lineFader" -> (deck 1-4, key)
fn deck_key(address: &str) -> Option<(usize, &str)> {
    let rest = address.strip_prefix("/djay/")?;
    let (deck, key) = match rest.strip_prefix("mixer/") {
        Some(m) => m.split_once('/').filter(|(_, k)| *k == "lineFader")?,
        None => rest.split_once('/')?,
    };
    let n = deck
        .strip_prefix("turntable")?
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=4).contains(n))?;
    Some((n, key))
}

/// Wraps the library lookup to remember which (title, artist) pairs resolved to a file.
struct Tracked {
    inner: DjayLibrary,
    results: Mutex<HashMap<(String, String), bool>>,
}

impl PathResolver for Tracked {
    fn resolve(&self, title: &str, artist: &str, duration: f64) -> Option<String> {
        let r = self.inner.resolve(title, artist, duration);
        self.results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((title.into(), artist.into()), r.is_some());
        r
    }
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeckSnap {
    pub deck: usize,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub bpm: f64,
    pub path_resolved: bool,
    pub level: f64,
    pub section: String,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// stopped | searching | connected | reconnecting
    pub state: &'static str,
    pub running: bool,
    /// Auto-discovery (vs a manual address): decides whether "searching" means looking for a service.
    pub discovering: bool,
    /// "host:port" currently dialed or connected (empty while unknown).
    pub target: String,
    /// Discovered service name, when it matches `target`.
    pub service: String,
    pub osc_msgs_per_sec: u32,
    pub last_osc_age_secs: Option<f64>,
    pub decks: Vec<DeckSnap>,
    pub reconnects: u32,
    pub last_error: String,
    pub warning: String,
    /// Section name -> "#rrggbb" for colors the user customised in djay (defaults are absent).
    pub section_colors: BTreeMap<String, String>,
}

impl Snapshot {
    pub fn stopped(last_error: String) -> Snapshot {
        Snapshot {
            state: "stopped",
            running: false,
            discovering: false,
            target: String::new(),
            service: String::new(),
            osc_msgs_per_sec: 0,
            last_osc_age_secs: None,
            decks: vec![],
            reconnects: 0,
            last_error,
            warning: String::new(),
            section_colors: BTreeMap::new(),
        }
    }
}

pub struct Engine {
    pub(crate) stop: Arc<AtomicBool>,
    worker: JoinHandle<()>,
    reader: JoinHandle<()>,
    tap_thread: JoinHandle<()>,
    status: Arc<Mutex<Status>>,
    tap: Arc<Mutex<Tap>>,
    resolver: Arc<Tracked>,
    disc: Option<Arc<Discovery>>,
    decks: usize,
    db_warning: String,
    section_colors: Mutex<section_colors::Cache>,
    /// Manual mode: the fixed address, shown before the client has dialed it.
    manual_addr: String,
    /// Tests: makes the join slow so lock behavior around it is observable.
    #[cfg(test)]
    pub(crate) stop_delay: Duration,
}

impl Engine {
    /// Binds the OSC port first so a failure leaves nothing running.
    pub fn start(s: &Settings) -> Result<Engine, String> {
        s.validate()?;
        let sock = UdpSocket::bind(("0.0.0.0", s.osc_port)).map_err(|e| match e.kind() {
            std::io::ErrorKind::AddrInUse => format!("OSC port {} is already in use", s.osc_port),
            _ => format!("cannot listen on UDP port {}: {e}", s.osc_port),
        })?;
        let db = if s.db_path.trim().is_empty() {
            bridge::djaylib::default_db()
        } else {
            s.db_path.trim().into()
        };
        let db_warning = if db.is_file() {
            String::new()
        } else {
            "djay library database not found; file paths cannot be resolved".into()
        };
        let cfg = os2l::Config::default();
        let (disc, client) = match s.target {
            Target::Manual => (None, os2l::Client::connect(s.manual_addr.trim(), cfg)),
            Target::Auto => {
                let filter = Some(s.service_filter.trim().to_string()).filter(|f| !f.is_empty());
                let d = Arc::new(Discovery::start(filter)?);
                let d2 = d.clone();
                (
                    Some(d),
                    os2l::Client::connect_with(move || d2.current(), cfg),
                )
            }
        };
        let decks = s.decks as usize;
        let resolver = Arc::new(Tracked {
            inner: DjayLibrary::new(db),
            results: Default::default(),
        });
        let mut b = Bridge::new(client, decks, resolver.clone());
        let status = b.status();
        let drops: Arc<AtomicU64> = b.osc_drops.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let tap: Arc<Mutex<Tap>> = Default::default();

        let (tx_in, rx_in) = mpsc::sync_channel(4096);
        let (tx_out, rx_out) = mpsc::sync_channel(4096);
        let reader = osc::spawn_reader(sock, tx_in, drops.clone(), Instant::now(), stop.clone());
        let worker_stop = stop.clone();
        let worker = std::thread::spawn(move || b.run(&rx_out, &worker_stop));
        let tap_thread = {
            let (tap, stop, status) = (tap.clone(), stop.clone(), status.clone());
            std::thread::spawn(move || {
                let mut window = Instant::now();
                while !stop.load(Ordering::SeqCst) {
                    match rx_in.recv_timeout(Duration::from_millis(100)) {
                        Ok(e) => {
                            guard(&tap).observe(&e.address, &e.args);
                            if let Err(TrySendError::Full(_)) = tx_out.try_send(e) {
                                drops.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    let (connected, error) = {
                        let st = lock(&status);
                        (st.os2l_connected, st.os2l_error.clone())
                    };
                    let over = window.elapsed() >= Duration::from_secs(1);
                    if over {
                        window = Instant::now();
                    }
                    guard(&tap).tick(connected, &error, over);
                }
            })
        };
        Ok(Engine {
            stop,
            worker,
            reader,
            tap_thread,
            status,
            tap,
            resolver,
            disc,
            decks,
            db_warning,
            section_colors: Mutex::default(),
            #[cfg(test)]
            stop_delay: Duration::ZERO,
            manual_addr: if s.target == Target::Manual {
                s.manual_addr.trim().into()
            } else {
                String::new()
            },
        })
    }

    /// True once a thread has died (panic); the UI then shows the error and the engine should be stopped.
    pub fn failed(&self) -> bool {
        self.worker.is_finished() || self.reader.is_finished() || self.tap_thread.is_finished()
    }

    pub fn snapshot(&self) -> Snapshot {
        let st = lock(&self.status).clone();
        let tap = guard(&self.tap);
        let results = guard(&self.resolver.results);
        let state = if st.os2l_connected {
            "connected"
        } else if tap.ever_connected {
            "reconnecting"
        } else {
            "searching"
        };
        let service = self
            .disc
            .as_ref()
            .and_then(|d| d.pick())
            .filter(|p| p.addr == st.os2l_addr)
            .map(|p| p.name)
            .unwrap_or_default();
        let decks = tap.decks[..self.decks]
            .iter()
            .enumerate()
            .map(|(i, d)| DeckSnap {
                deck: i + 1,
                title: d.title.clone(),
                artist: d.artist.clone(),
                playing: d.playing,
                bpm: d.bpm,
                path_resolved: results
                    .get(&(d.title.clone(), d.artist.clone()))
                    .copied()
                    .unwrap_or(false)
                    && !d.title.is_empty(),
                level: d.level,
                section: d.section.clone(),
            })
            .collect();
        let warning = [self.db_warning.as_str(), st.warning.as_str()]
            .into_iter()
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        Snapshot {
            state,
            running: true,
            discovering: self.disc.is_some(),
            target: if st.os2l_addr.is_empty() {
                self.manual_addr.clone()
            } else {
                st.os2l_addr
            },
            service,
            osc_msgs_per_sec: tap.msgs_per_sec,
            last_osc_age_secs: tap.last_osc.map(|t| t.elapsed().as_secs_f64()),
            decks,
            reconnects: tap.reconnects,
            last_error: tap.last_error.clone(),
            warning,
            section_colors: guard(&self.section_colors).get(&section_colors::default_plist()),
        }
    }

    /// Stops all threads and drops the OS2L client and discovery. Returns the last error text, if a thread panicked.
    pub fn stop(self) -> Option<String> {
        self.stop.store(true, Ordering::SeqCst);
        #[cfg(test)]
        std::thread::sleep(self.stop_delay);
        let r = join_threads(self.worker, self.reader).err();
        let t = self
            .tap_thread
            .join()
            .err()
            .map(|_| "the OSC tap thread panicked".to_string());
        drop(self.disc);
        r.or(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use os2l::mock::MockSoundSwitch;
    use rosc::{encoder, OscMessage, OscPacket, OscType};

    #[test]
    fn deck_key_parsing() {
        assert_eq!(
            deck_key("/djay/turntable2/song/title"),
            Some((2, "song/title"))
        );
        assert_eq!(
            deck_key("/djay/mixer/turntable3/lineFader"),
            Some((3, "lineFader"))
        );
        assert_eq!(deck_key("/djay/mixer/crossfader"), None);
        assert_eq!(deck_key("/djay/turntable5/song/title"), None);
        assert_eq!(deck_key("/other/turntable1/x"), None);
    }

    #[test]
    fn tap_tracks_deck_state() {
        let mut t = Tap::default();
        t.observe("/djay/turntable1/song/title", &[Arg::S("T".into())]);
        t.observe("/djay/turntable1/playback/playing", &[Arg::F(1.0)]);
        t.observe("/djay/turntable1/playback/bpm", &[Arg::F(128.0)]);
        t.observe("/djay/mixer/turntable1/lineFader", &[Arg::F(0.5)]);
        let d = &t.decks[0];
        assert_eq!(
            (d.title.as_str(), d.playing, d.bpm, d.level),
            ("T", true, 128.0, 0.5)
        );
        t.observe("/djay/turntable1/song/loaded", &[Arg::F(0.0)]);
        assert!(t.decks[0].title.is_empty());
        assert_eq!(t.window_count, 5);
    }

    #[test]
    fn tap_tracks_section() {
        let seg = "/djay/turntable1/playback/segment/type";
        let mut t = Tap::default();
        t.observe("/djay/turntable1/song/title", &[Arg::S("A".into())]);
        t.observe(seg, &[Arg::S("Intro".into())]);
        assert_eq!(t.decks[0].section, "Intro");
        t.observe(seg, &[Arg::S("Chorus".into())]);
        assert_eq!(t.decks[0].section, "Chorus");
        t.observe(
            "/djay/turntable2/playback/segment/type",
            &[Arg::S("Verse".into())],
        );
        assert_eq!(
            (t.decks[0].section.as_str(), t.decks[1].section.as_str()),
            ("Chorus", "Verse")
        );
        t.observe("/djay/turntable1/song/title", &[Arg::S("A".into())]);
        assert_eq!(t.decks[0].section, "Chorus", "same title keeps it");
        t.observe("/djay/turntable1/song/title", &[Arg::S("B".into())]);
        assert!(t.decks[0].section.is_empty(), "new track clears");
        t.observe(seg, &[Arg::S("Outro".into())]);
        t.observe(seg, &[]);
        assert!(t.decks[0].section.is_empty(), "no arg clears");
        t.observe(seg, &[Arg::S("Outro".into())]);
        t.observe("/djay/turntable1/song/loaded", &[Arg::F(0.0)]);
        assert!(t.decks[0].section.is_empty(), "eject clears");
        assert_eq!(t.decks[1].section, "Verse");
    }

    #[test]
    fn tick_counts_reconnects_and_ignores_no_service() {
        let mut t = Tap::default();
        t.tick(false, os2l::NO_SERVICE, false);
        assert_eq!((t.reconnects, t.last_error.as_str()), (0, ""));
        t.tick(true, "", false);
        t.tick(false, "connection reset", false);
        t.tick(true, "", true);
        assert_eq!(
            (t.reconnects, t.last_error.as_str()),
            (1, ""),
            "cleared once connected again"
        );
        t.tick(false, "connection reset", false);
        assert_eq!(t.last_error, "connection reset");
    }

    #[test]
    fn msgs_per_sec_is_a_window_total_not_a_per_call_count() {
        let mut t = Tap::default();
        for i in 0..25 {
            t.observe("/djay/turntable1/playback/bpm", &[Arg::F(120.0)]);
            if i % 3 == 0 {
                t.tick(true, "", false); // sub-second ticks never reset the window
            }
        }
        assert_eq!(t.msgs_per_sec, 0);
        t.tick(true, "", true);
        assert_eq!((t.msgs_per_sec, t.window_count), (25, 0));
        t.tick(true, "", true);
        assert_eq!(t.msgs_per_sec, 0);
    }

    #[test]
    fn port_in_use_is_an_error_not_a_panic() {
        let held = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let s = Settings {
            osc_port: port,
            target: Target::Manual,
            manual_addr: "127.0.0.1:9".into(),
            ..Default::default()
        };
        assert!(Engine::start(&s).err().unwrap().contains("already in use"));
    }

    #[test]
    fn end_to_end_with_mock_soundswitch() {
        let mock = MockSoundSwitch::start();
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let s = Settings {
            osc_port: port,
            decks: 2,
            target: Target::Manual,
            manual_addr: mock.addr().to_string(),
            db_path: "/nonexistent/db".into(),
            ..Default::default()
        };
        let e = Engine::start(&s).unwrap();
        let send = |addr: &str, arg: OscType| {
            let p = encoder::encode(&OscPacket::Message(OscMessage {
                addr: addr.into(),
                args: vec![arg],
            }))
            .unwrap();
            UdpSocket::bind("127.0.0.1:0")
                .unwrap()
                .send_to(&p, ("127.0.0.1", port))
                .unwrap();
        };
        send(
            "/djay/turntable1/song/title",
            OscType::String("Some Title".into()),
        );
        send("/djay/turntable1/playback/playing", OscType::Float(1.0));
        send("/djay/turntable4/playback/playing", OscType::Float(1.0)); // above --decks: not shown
        let end = Instant::now() + Duration::from_secs(10);
        let mut snap = e.snapshot();
        while Instant::now() < end && !(snap.state == "connected" && snap.decks[0].playing) {
            std::thread::sleep(Duration::from_millis(50));
            snap = e.snapshot();
        }
        assert_eq!(snap.state, "connected");
        assert_eq!(snap.decks.len(), 2);
        assert_eq!(
            (
                snap.decks[0].title.as_str(),
                snap.decks[0].playing,
                snap.decks[0].path_resolved
            ),
            ("Some Title", true, false)
        );
        assert!(snap.warning.contains("database not found"));
        assert!(snap.last_osc_age_secs.is_some());
        assert!(!e.failed());
        assert_eq!(e.stop(), None);
    }
}
