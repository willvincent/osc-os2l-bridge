//! Runs the headless bridge for the UI and turns what it exposes into a serializable snapshot.
//!
//! The bridge's `Status` has no per-deck data, so the OSC stream is tapped on its way in (a thread between the
//! UDP reader and the bridge) and the path resolver is wrapped to see whether lookups succeed. Nothing in
//! `crates/` is changed for that.

use crate::midi::Hub;
use crate::section_colors;
use crate::settings::{Settings, Target};
use bridge::bridge::{join_threads, lock};
use bridge::scripted;
use bridge::{osc, Bridge, Discovery, DjayLibrary, Lookup, PathResolver, Status};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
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
    /// `song/bpm`: the track's tempo, used while `playback/bpm` is 0 or unseen.
    song_bpm: f64,
    /// Line fader as last seen; the translator assumes 1.0 until djay sends one.
    line: Option<f64>,
    /// Playhead and track length in seconds (`playback/time`, `song/duration`; 0 duration = unknown).
    time: f64,
    duration: f64,
    section: String,
    /// Its track resolved to a file carrying a SoundSwitch script tag (set from the lookup results, off the OSC path).
    scripted: bool,
}

impl Deck {
    /// The tempo that picks a BPM range table: the playing tempo, else the track's, in 0.1 steps (0 = unknown).
    fn effective_bpm(&self) -> f64 {
        let b = if self.bpm > 0.0 {
            self.bpm
        } else {
            self.song_bpm
        };
        (b * 10.0).round() / 10.0
    }

    /// Playhead as a 0..1 fraction of the track; None while the length is unknown.
    fn position(&self) -> Option<f64> {
        (self.duration > 0.0).then(|| (self.time / self.duration).clamp(0.0, 1.0))
    }
}

#[derive(Default)]
struct Tap {
    decks: [Deck; 4],
    crossfader: Option<f64>,
    driver: Option<usize>,
    /// Decks followed (the rest never drive).
    followed: usize,
    /// Section lighting, shared with the app (taken after the tap lock, never before).
    hub: Arc<Hub>,
    last_osc: Option<Instant>,
    window_count: u32,
    msgs_per_sec: u32,
    ever_connected: bool,
    was_connected: bool,
    reconnects: u32,
    last_error: String,
    /// Auto-discovery: a refused dial is then a stale advert, not a typo.
    auto: bool,
    /// The library index is still being built: state is tracked but nothing goes to the MIDI hub.
    held: bool,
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
        if address == "/djay/mixer/crossfader" {
            self.crossfader = num(args).or(self.crossfader);
            return self.relight();
        }
        let Some((n, key)) = deck_key(address) else {
            return;
        };
        let d = &mut self.decks[n - 1];
        match (key, args.first()) {
            ("song/title", Some(Arg::S(s))) => {
                if *s != d.title {
                    d.section.clear(); // a new track: the old section no longer applies
                    d.scripted = false; // until the lookup for the new track reports
                    d.time = 0.0;
                    d.duration = 0.0;
                }
                d.title = s.clone();
            }
            ("song/artist", Some(Arg::S(s))) => d.artist = s.clone(),
            ("song/loaded", _) if num(args).is_some_and(|v| v < 0.5) => {
                d.title.clear();
                d.artist.clear();
                d.bpm = 0.0;
                d.song_bpm = 0.0;
                d.time = 0.0;
                d.duration = 0.0;
                d.section.clear();
                d.scripted = false;
            }
            ("playback/time", _) => d.time = num(args).map_or(d.time, |v| v.max(0.0)),
            ("song/duration", _) => d.duration = num(args).map_or(d.duration, |v| v.max(0.0)),
            ("playback/segment/type", Some(Arg::S(s))) => d.section = s.clone(),
            ("playback/segment/type", _) => d.section.clear(),
            ("playback/playing", _) => d.playing = num(args).is_some_and(|v| v > 0.5),
            ("playback/bpm", _) => d.bpm = num(args).map_or(d.bpm, |v| v.max(0.0)),
            ("song/bpm", _) => d.song_bpm = num(args).map_or(d.song_bpm, |v| v.max(0.0)),
            ("lineFader", _) => {
                d.line = num(args).or(d.line);
            }
            _ => {}
        }
        if matches!(key, "playback/bpm" | "song/bpm") && self.driver == Some(n - 1) && !self.held {
            self.hub.set_tempo(self.decks[n - 1].effective_bpm());
        }
        if matches!(
            key,
            "playback/segment/type"
                | "playback/playing"
                | "lineFader"
                | "song/loaded"
                | "song/title"
        ) {
            self.relight();
        }
    }

    /// Picks the driving deck with the translator's beat-clock rule and sends its section if that changed.
    fn relight(&mut self) {
        let cross = self.crossfader.unwrap_or(0.5);
        let mut gains = [0.0; 4];
        for (i, (g, d)) in gains
            .iter_mut()
            .zip(&self.decks)
            .enumerate()
            .take(self.followed)
        {
            *g = translator::deck_gain(i, d.playing, d.line.unwrap_or(1.0), cross);
        }
        self.driver = translator::pick_driver(&gains[..self.followed], self.driver);
        // Free-run MIDI Clock sends Stop / Continue from this; it is ignored otherwise.
        self.hub
            .deck_playing(self.driver.is_some_and(|i| self.decks[i].playing));
        if self.held {
            return;
        }
        let scripted = self.driver.is_some_and(|i| self.decks[i].scripted);
        self.hub.section_scripted(
            self.driver.map(|i| (i, self.decks[i].section.as_str())),
            scripted,
            self.driver.map_or(0.0, |i| self.decks[i].effective_bpm()),
            Instant::now(),
        );
    }

    /// Takes each deck's scripted flag from the lookup results (they arrive on the bridge's worker thread) and
    /// relights if one changed.
    fn sync_scripted(&mut self, results: &HashMap<(String, String), (bool, bool)>) {
        let mut changed = false;
        for d in &mut self.decks {
            let s = !d.title.is_empty()
                && results
                    .get(&(d.title.clone(), d.artist.clone()))
                    .is_some_and(|r| r.1);
            changed |= std::mem::replace(&mut d.scripted, s) != s;
        }
        if changed {
            self.relight();
        }
    }

    /// The library index is ready: lights the current section once.
    fn release(&mut self) {
        self.held = false;
        self.hub.nudge(); // what `App::start` skips while preparing
        self.hub.forget_section(); // not the clock: beats may be flowing already
        if let Some(i) = self.driver {
            self.hub.set_tempo(self.decks[i].effective_bpm());
        }
        self.relight();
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
        } else if self.auto && error == os2l::REFUSED {
            self.last_error.clear(); // a stale advert: calm, and no older error may linger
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

/// Wraps the library lookup to remember which (title, artist) pairs resolved to a file, and whether that file
/// carries a SoundSwitch script tag. Lookups run on the bridge's worker thread, so the tag read does too.
struct Tracked {
    inner: Box<dyn PathResolver>,
    results: Mutex<HashMap<(String, String), (bool, bool)>>,
    /// Why each (title, artist) did or did not resolve, for the deck card.
    status: Mutex<HashMap<(String, String), PathStatus>>,
    tags: scripted::Cache,
}

impl PathResolver for Tracked {
    fn resolve(&self, title: &str, artist: &str, duration: f64) -> Option<String> {
        match self.resolve_detail(title, artist, duration) {
            Lookup::Matched(p) | Lookup::Approximate(p) => Some(p),
            _ => None,
        }
    }

    fn resolve_detail(&self, title: &str, artist: &str, duration: f64) -> Lookup {
        let r = self.inner.resolve_detail(title, artist, duration);
        let (status, scripted) = match &r {
            Lookup::Matched(p) | Lookup::Approximate(p) if !self.inner.exists(p) => {
                (PathStatus::MissingOnDisk, false)
            }
            Lookup::Matched(p) => (PathStatus::Matched, !self.tags.id(p).is_empty()),
            Lookup::Approximate(p) => (PathStatus::Approximate, !self.tags.id(p).is_empty()),
            Lookup::NoMatch => (PathStatus::NoMatch, false),
            Lookup::Ambiguous(n) => (PathStatus::Ambiguous { n: *n }, false),
            Lookup::StreamingOnly => (PathStatus::StreamingOnly, false),
            Lookup::Building => return r, // not an outcome: the deck card keeps showing Matching
        };
        let key = (title.to_string(), artist.to_string());
        guard(&self.status).insert(key.clone(), status);
        guard(&self.results).insert(
            key,
            (
                matches!(r, Lookup::Matched(_) | Lookup::Approximate(_)),
                scripted,
            ),
        );
        r
    }

    fn exists(&self, path: &str) -> bool {
        self.inner.exists(path)
    }

    fn index_info(&self) -> Option<bridge::IndexInfo> {
        self.inner.index_info()
    }

    fn rebuild_index(&self) {
        self.inner.rebuild_index();
    }

    fn stop_index(&self) {
        self.inner.stop_index();
    }
}

fn guard<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Library lookup state of a deck's track, as the deck card shows it.
#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PathStatus {
    Matching,
    Matched,
    /// Found by title and length only; the artist did not match.
    Approximate,
    NoMatch,
    Ambiguous {
        n: usize,
    },
    StreamingOnly,
    /// The library path does not exist on disk.
    MissingOnDisk,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeckSnap {
    pub deck: usize,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub bpm: f64,
    pub path_status: PathStatus,
    /// The track's file has a SoundSwitch script (SOUNDSWITCH_ID tag); false while unresolved.
    pub scripted: bool,
    /// Line fader 0..1; 1.0 until djay sends one (it only sends on movement).
    pub level: Option<f64>,
    /// Playhead as a 0..1 fraction of the track; None while the length is unknown.
    pub position: Option<f64>,
    pub section: String,
    /// This deck drives the beat clock and MIDI section lighting (`Tap::driver`).
    pub driving: bool,
}

/// Rounds UI-only values to `step` so unchanged-looking snapshots compare equal (the lighting logic sees raw values).
fn quantize(v: f64, step: f64) -> f64 {
    (v / step).round() * step
}

/// The djay library index, for Settings (`building`: a first build or a manual rebuild is running).
#[derive(Serialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IndexSnap {
    pub building: bool,
    pub entries: usize,
    pub millis: u64,
}

/// "Preparing" is shown only for a first build that takes longer than this.
const PREPARING_AFTER: Duration = Duration::from_millis(300);

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// stopped | preparing | searching | connected | reconnecting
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
    /// 0 = decks 1 and 3 side, 1 = decks 2 and 4 side; 0.5 until djay sends one while running, None when stopped.
    pub crossfader: Option<f64>,
    pub reconnects: u32,
    pub last_error: String,
    pub warning: String,
    /// A failed settings save (filled in by the app); shown in Settings, not as a banner.
    pub save_warning: String,
    /// Section name -> "#rrggbb" for colors the user customised in djay (defaults are absent).
    pub section_colors: BTreeMap<String, String>,
    /// Recent MIDI messages written to the port, newest last (filled in by the app).
    pub midi_log: Vec<String>,
    /// Automatic MIDI lighting is paused (filled in by the app).
    pub lighting_paused: bool,
    /// Automatic MIDI lighting is held back by the scripted-track skip (filled in by the app).
    pub lighting_skipped: bool,
    pub index: IndexSnap,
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
            crossfader: None,
            reconnects: 0,
            last_error,
            warning: String::new(),
            save_warning: String::new(),
            section_colors: BTreeMap::new(),
            midi_log: vec![],
            lighting_paused: false,
            lighting_skipped: false,
            index: IndexSnap::default(),
        }
    }
}

pub struct Engine {
    pub(crate) stop: Arc<AtomicBool>,
    /// False while the library index is first built (nothing is sent to SoundSwitch or MIDI until it is true).
    ready: Arc<AtomicBool>,
    started: Instant,
    gated: bool,
    worker: JoinHandle<()>,
    reader: JoinHandle<()>,
    tap_thread: JoinHandle<()>,
    clock_thread: JoinHandle<()>,
    status: Arc<Mutex<Status>>,
    tap: Arc<Mutex<Tap>>,
    /// The bridge's live light-timing offset (ms).
    offset_ms: Arc<AtomicI32>,
    resolver: Arc<Tracked>,
    disc: Option<Arc<Discovery>>,
    /// OS2L is off: the client never dials and `snapshot` reports state "midionly".
    midi_only: bool,
    decks: usize,
    db_warning: String,
    section_colors: Mutex<section_colors::Cache>,
    /// Manual mode: the fixed address, shown before the client has dialed it.
    manual_addr: String,
    /// Tests: makes the join slow so lock behavior around it is observable.
    #[cfg(test)]
    pub(crate) stop_delay: Duration,
}

fn clamp_offset(ms: i16) -> i32 {
    i32::from(ms).clamp(-200, 500)
}

/// The real library resolver, with the title-and-length last resort set as in the settings.
fn library(db: PathBuf, title_length: bool) -> Box<dyn PathResolver> {
    let lib = DjayLibrary::new(db);
    lib.set_title_length(title_length);
    Box::new(lib)
}

impl Engine {
    /// Applies a new light-timing offset to the running bridge at once.
    pub fn set_offset(&self, ms: i16) {
        self.offset_ms.store(clamp_offset(ms), Ordering::Relaxed);
    }

    /// Binds the OSC port first so a failure leaves nothing running.
    /// Section lighting goes through `hub`, which the app owns; the engine only feeds it sections.
    pub fn start(s: &Settings, hub: Arc<Hub>) -> Result<Engine, String> {
        let title_length = s.title_length_match;
        Engine::start_with(s, hub, move |db| library(db, title_length))
    }

    /// `start` with the library resolver supplied (tests): it is given the database path.
    fn start_with(
        s: &Settings,
        hub: Arc<Hub>,
        library: impl FnOnce(PathBuf) -> Box<dyn PathResolver>,
    ) -> Result<Engine, String> {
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
        // With no database there is no index to wait for: start at once, as before.
        let gated = db.is_file();
        let ready = Arc::new(AtomicBool::new(!gated));
        // MIDI-only: the client never gets a true gate, so it never dials. Not `ready`: that also gates MIDI.
        let os2l_gate = if s.midi_only {
            Arc::new(AtomicBool::new(false))
        } else {
            ready.clone()
        };
        let (disc, client) = match s.target {
            Target::Manual => {
                let addr = s.manual_addr.trim().to_string();
                (
                    None,
                    os2l::Client::connect_gated(move || Some(addr.clone()), cfg, os2l_gate),
                )
            }
            Target::Auto => {
                let filter = Some(s.service_filter.trim().to_string()).filter(|f| !f.is_empty());
                let d = (!s.midi_only)
                    .then(|| Discovery::start(filter).map(Arc::new))
                    .transpose()?;
                let d2 = d.clone();
                (
                    d,
                    os2l::Client::connect_gated(
                        move || d2.as_ref().and_then(|d| d.current()),
                        cfg,
                        os2l_gate,
                    ),
                )
            }
        };
        let decks = s.decks as usize;
        let resolver = Arc::new(Tracked {
            inner: library(db),
            results: Default::default(),
            status: Default::default(),
            tags: Default::default(),
        });
        let mut b = Bridge::new(client, decks, resolver.clone());
        b.placeholder_paths = s.placeholder_paths;
        b.ready = ready.clone();
        b.offset_ms
            .store(clamp_offset(s.light_offset_ms), Ordering::Relaxed);
        let offset_ms = b.offset_ms.clone();
        // MIDI Clock follows the beats the bridge sends, so it shares their light-timing offset and driving deck.
        let beat_hub = hub.clone();
        b.on_beat = Some(Box::new(move |bpm, pos| {
            beat_hub.beat(bpm, pos, Instant::now())
        }));
        let status = b.status();
        let drops: Arc<AtomicU64> = b.osc_drops.clone();
        let stop = Arc::new(AtomicBool::new(false));
        hub.clear_last();
        let tap = Arc::new(Mutex::new(Tap {
            followed: decks,
            hub,
            auto: s.target == Target::Auto,
            held: gated,
            ..Default::default()
        }));

        let (tx_in, rx_in) = mpsc::sync_channel(4096);
        let (tx_out, rx_out) = mpsc::sync_channel(4096);
        let epoch = Instant::now();
        if let Some(tr) = bridge::trace::init() {
            tr.set_osc_epoch(epoch); // the clock `Event::t` counts from
        }
        let reader = osc::spawn_reader(sock, tx_in, drops.clone(), epoch, stop.clone());
        let clock_thread = {
            let (hub, stop) = (guard(&tap).hub.clone(), stop.clone());
            std::thread::spawn(move || hub.run_clock(&stop))
        };
        let worker_stop = stop.clone();
        let worker = std::thread::spawn(move || b.run(&rx_out, &worker_stop));
        let tap_thread = {
            let (tap, stop, status, resolver, ready) = (
                tap.clone(),
                stop.clone(),
                status.clone(),
                resolver.clone(),
                ready.clone(),
            );
            let hub = guard(&tap).hub.clone();
            std::thread::spawn(move || {
                let mut window = Instant::now();
                while !stop.load(Ordering::SeqCst) {
                    hub.fire_due(Instant::now());
                    // wake in time for a delayed section send
                    let wait = hub.next_due().map_or(Duration::from_millis(100), |d| {
                        d.saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(100))
                    });
                    match rx_in.recv_timeout(wait) {
                        Ok(e) => {
                            guard(&tap).observe(&e.address, &e.args);
                            if let Err(TrySendError::Full(_)) = tx_out.try_send(e) {
                                drops.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    if !ready.load(Ordering::SeqCst)
                        && !resolver.index_info().is_some_and(|i| i.building)
                    {
                        // ready first: lookups that start now cannot relight a held tap, so `release` is the one relight
                        ready.store(true, Ordering::SeqCst);
                        guard(&tap).release();
                    }
                    let (connected, error) = {
                        let st = lock(&status);
                        (st.os2l_connected, st.os2l_error.clone())
                    };
                    let over = window.elapsed() >= Duration::from_secs(1);
                    if over {
                        window = Instant::now();
                    }
                    let mut t = guard(&tap);
                    t.tick(connected, &error, over);
                    t.sync_scripted(&guard(&resolver.results)); // lock order: tap, then results (as in snapshot)
                }
            })
        };
        Ok(Engine {
            stop,
            ready,
            started: Instant::now(),
            gated,
            worker,
            reader,
            tap_thread,
            clock_thread,
            status,
            tap,
            offset_ms,
            resolver,
            disc,
            midi_only: s.midi_only,
            decks,
            db_warning,
            section_colors: Mutex::default(),
            #[cfg(test)]
            stop_delay: Duration::ZERO,
            manual_addr: if s.target == Target::Manual && !s.midi_only {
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
        let statuses = guard(&self.resolver.status);
        let state =
            if !self.ready.load(Ordering::SeqCst) && self.started.elapsed() >= PREPARING_AFTER {
                "preparing" // not for a build that is done in a blink
            } else if self.midi_only {
                "midionly"
            } else if st.os2l_connected {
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
                path_status: statuses
                    .get(&(d.title.clone(), d.artist.clone()))
                    .filter(|_| !d.title.is_empty())
                    .map_or(PathStatus::Matching, |s| *s),
                scripted: d.scripted,
                // djay sends faders only when they move: assume full until seen, like the translator.
                level: Some(quantize(d.line.unwrap_or(1.0).clamp(0.0, 1.0), 0.01)),
                position: d.position().map(|p| quantize(p, 0.005)),
                section: d.section.clone(),
                driving: tap.driver == Some(i),
            })
            .collect();
        // st.warning (per-track path lookups) stays in the bridge log, not the window
        let index = self.resolver.index_info();
        let warning = if !self.db_warning.is_empty() {
            self.db_warning.clone()
        } else if index.is_some_and(|i| i.failed) {
            "djay library database could not be read; file paths cannot be resolved".into()
        } else {
            String::new()
        };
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
            last_osc_age_secs: tap.last_osc.map(|t| t.elapsed().as_secs_f64().floor()), // whole seconds: the UI only shows those
            decks,
            crossfader: Some(quantize(
                tap.crossfader.unwrap_or(0.5).clamp(0.0, 1.0),
                0.01,
            )), // centre until djay sends it
            reconnects: tap.reconnects,
            last_error: tap.last_error.clone(),
            warning,
            save_warning: String::new(),
            section_colors: guard(&self.section_colors).get(&section_colors::default_plist()),
            midi_log: vec![],
            lighting_paused: false,
            lighting_skipped: false,
            index: self
                .resolver
                .index_info()
                .map_or_else(IndexSnap::default, |i| IndexSnap {
                    building: i.building,
                    entries: i.entries,
                    millis: i.millis,
                }),
        }
    }

    /// Started while the library index was being built: MIDI is nudged once it is ready, not at start.
    pub fn gated(&self) -> bool {
        self.gated
    }

    /// Rebuilds the djay library index in the background; the old one keeps serving until the new one is ready.
    pub fn rebuild_index(&self) {
        self.resolver.rebuild_index();
    }

    /// Stops all threads and drops the OS2L client and discovery. Returns the last error text, if a thread panicked.
    pub fn stop(self) -> Option<String> {
        self.stop.store(true, Ordering::SeqCst);
        guard(&self.tap).hub.clear_clock(); // wakes the clock thread so it sees the stop
        #[cfg(test)]
        std::thread::sleep(self.stop_delay);
        let r = join_threads(self.worker, self.reader).err();
        let t = self
            .tap_thread
            .join()
            .err()
            .map(|_| "the OSC tap thread panicked".to_string());
        let c = self
            .clock_thread
            .join()
            .err()
            .map(|_| "the MIDI clock thread panicked".to_string());
        drop(self.disc);
        self.resolver.stop_index(); // no build thread outlives the engine, so a quick restart never overlaps one
        guard(&self.tap).hub.clear_last();
        r.or(t).or(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::midi::mock::{self, take};
    use crate::settings::SectionCfg;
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
            (d.title.as_str(), d.playing, d.bpm, d.line),
            ("T", true, 128.0, Some(0.5))
        );
        t.observe("/djay/turntable1/playback/time", &[Arg::F(30.0)]);
        t.observe("/djay/turntable1/song/duration", &[Arg::F(200.0)]);
        t.observe("/djay/turntable1/song/title", &[Arg::S("T".into())]);
        assert_eq!((t.decks[0].time, t.decks[0].duration), (30.0, 200.0));
        t.observe("/djay/turntable1/song/title", &[Arg::S("U".into())]);
        assert_eq!((t.decks[0].time, t.decks[0].duration), (0.0, 0.0));
        t.observe("/djay/turntable1/song/loaded", &[Arg::F(0.0)]);
        assert!(t.decks[0].title.is_empty());
        assert_eq!(t.window_count, 9);
    }

    #[test]
    fn quantize_snaps_to_steps() {
        assert_eq!(quantize(0.2512, 0.005), quantize(0.2524, 0.005));
        assert_ne!(quantize(0.25, 0.005), quantize(0.26, 0.005));
        assert_eq!(quantize(0.504, 0.01), quantize(0.5, 0.01));
        assert_eq!(quantize(1.0, 0.005), 1.0);
    }

    #[test]
    fn tap_tracks_position_and_crossfader() {
        let (time, dur) = (
            "/djay/turntable1/playback/time",
            "/djay/turntable1/song/duration",
        );
        let mut t = Tap::default();
        t.observe(time, &[Arg::F(30.0)]);
        assert_eq!(t.decks[0].position(), None); // length unknown
        t.observe(dur, &[Arg::F(120.0)]);
        assert_eq!(t.decks[0].position(), Some(0.25));
        t.observe(time, &[Arg::F(500.0)]);
        assert_eq!(t.decks[0].position(), Some(1.0));
        t.observe(time, &[Arg::F(-3.0)]);
        assert_eq!(t.decks[0].position(), Some(0.0));
        t.observe(time, &[Arg::F(60.0)]);
        t.observe("/djay/turntable1/song/loaded", &[Arg::F(0.0)]); // eject
        assert_eq!((t.decks[0].position(), t.decks[0].time), (None, 0.0));
        t.observe(dur, &[Arg::F(0.0)]);
        assert_eq!(t.decks[0].position(), None);
        assert_eq!(t.crossfader, None);
        t.observe("/djay/mixer/crossfader", &[Arg::F(0.35)]);
        assert_eq!(t.crossfader, Some(0.35_f32 as f64));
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

    /// A tap with section lighting: Verse = G1 100%, Chorus = G2 100% / G3 50%, Drop has no cells,
    /// Bridge = bank 2 only, Break = bank 3 plus G1, Trim = bank 3 with only loop 5. Other sections are left out.
    fn lit_tap() -> (Tap, mock::Log) {
        let (open, log, _) = mock::opener();
        let hub = Arc::new(Hub::new(open));
        let cfg = |bank, groups| SectionCfg {
            bank,
            groups,
            ..Default::default()
        };
        hub.apply(&Settings {
            midi_enabled: true,
            section_levels: BTreeMap::from([
                (
                    "Verse".into(),
                    cfg(None, [Some(100), Some(0), Some(0), Some(0)]),
                ),
                (
                    "Chorus".into(),
                    cfg(None, [Some(0), Some(100), Some(50), None]),
                ),
                ("Drop".into(), cfg(None, [None; 4])),
                ("Bridge".into(), cfg(Some(2), [None; 4])),
                ("Break".into(), cfg(Some(3), [Some(100), None, None, None])),
                (
                    "Trim".into(),
                    SectionCfg {
                        bank: Some(3),
                        loops: vec![5],
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        });
        let t = Tap {
            followed: 4,
            hub,
            ..Default::default()
        };
        (t, log)
    }

    fn seg(n: usize, name: &str) -> (String, Vec<Arg>) {
        (
            format!("/djay/turntable{n}/playback/segment/type"),
            vec![Arg::S(name.into())],
        )
    }

    fn play(t: &mut Tap, n: usize, fader: f64) {
        t.observe(
            &format!("/djay/turntable{n}/playback/playing"),
            &[Arg::F(1.0)],
        );
        t.observe(
            &format!("/djay/mixer/turntable{n}/lineFader"),
            &[Arg::F(fader as f32)],
        );
    }

    #[test]
    fn offset_is_clamped() {
        assert_eq!(
            (clamp_offset(-1000), clamp_offset(0), clamp_offset(900)),
            (-200, 0, 500)
        );
    }

    #[test]
    fn delayed_section_press_fires_after_fire_due_not_before() {
        let (mut t, log) = lit_tap();
        t.hub.apply(&Settings {
            midi_enabled: true,
            light_offset_ms: 200,
            section_levels: BTreeMap::from([(
                "Bridge".into(),
                SectionCfg {
                    bank: Some(2),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        });
        play(&mut t, 1, 1.0);
        let (a, v) = seg(1, "Bridge");
        t.observe(&a, &v);
        assert!(take(&log).is_empty() && t.hub.next_due().is_some());
        t.hub.fire_due(Instant::now() + Duration::from_millis(300));
        assert!(mock::is_bank_press(&take(&log), 2));
    }

    #[test]
    fn driver_follows_the_louder_deck_with_a_sticky_margin_and_is_none_when_silent() {
        let (mut t, _log) = lit_tap();
        t.relight();
        assert_eq!(t.driver, None, "nothing audible");
        play(&mut t, 1, 0.8);
        assert_eq!(t.driver, Some(0));
        t.observe("/djay/mixer/turntable2/lineFader", &[Arg::F(0.82)]); // before playing: no unseen-fader 1.0
        play(&mut t, 2, 0.82);
        assert_eq!(t.driver, Some(0), "within the margin: sticks");
        play(&mut t, 2, 1.0);
        assert_eq!(t.driver, Some(1), "clearly louder: handover");
        t.observe("/djay/turntable2/playback/playing", &[Arg::F(0.0)]);
        t.observe("/djay/turntable1/playback/playing", &[Arg::F(0.0)]);
        assert_eq!(t.driver, None);
    }

    #[test]
    fn scripted_driver_sends_nothing_until_the_lookup_says_otherwise() {
        let (mut t, log) = lit_tap();
        let title = "/djay/turntable1/song/title";
        t.observe(title, &[Arg::S("T".into())]);
        play(&mut t, 1, 1.0);
        let mut results = HashMap::new();
        results.insert(("T".to_string(), String::new()), (true, true));
        t.sync_scripted(&results); // tag result arrives after the track loaded
        assert!(t.decks[0].scripted);
        let (a, v) = seg(1, "Verse");
        t.observe(&a, &v);
        assert!(take(&log).is_empty(), "scripted driver: nothing sent");
        t.observe("/djay/mixer/crossfader", &[Arg::F(1.0)]);
        play(&mut t, 2, 1.0);
        let (a2, v2) = seg(2, "Chorus");
        t.observe(&a2, &v2); // deck 2 has no resolved track: unscripted
        t.observe("/djay/turntable2/song/title", &[Arg::S("U".into())]);
        assert!(!t.decks[1].scripted);
        t.observe("/djay/turntable1/playback/playing", &[Arg::F(0.0)]); // handover to deck 2
        t.observe(&a2, &v2);
        assert_eq!(t.driver, Some(1));
        assert!(!take(&log).is_empty(), "unscripted driver lights normally");
        t.observe("/djay/turntable1/playback/playing", &[Arg::F(1.0)]);
        t.observe("/djay/mixer/crossfader", &[Arg::F(0.0)]); // back to the scripted deck
        assert!(take(&log).is_empty());
        t.observe("/djay/turntable1/song/loaded", &[Arg::F(0.0)]); // eject
        assert!(!t.decks[0].scripted);
        results.insert(("T".to_string(), String::new()), (true, false));
        t.sync_scripted(&results);
        assert!(!t.decks[0].scripted);
    }

    /// Override-press count (channel 2 note-ons) in a message log.
    fn overrides(m: &[[u8; 3]]) -> usize {
        m.iter().filter(|m| m[0] == 0x91).count()
    }

    fn load_title(t: &mut Tap, n: usize, title: &str) {
        t.observe(
            &format!("/djay/turntable{n}/song/title"),
            &[Arg::S(title.into())],
        );
    }

    fn eject(t: &mut Tap, n: usize) {
        t.observe(&format!("/djay/turntable{n}/song/loaded"), &[Arg::F(0.0)]);
    }

    fn mark(r: &mut HashMap<(String, String), (bool, bool)>, title: &str, scripted: bool) {
        r.insert((title.into(), String::new()), (true, scripted));
    }

    #[test]
    fn streaming_track_lights_the_same_on_every_deck() {
        let mut first = None;
        for n in 1..=4 {
            let (mut t, log) = lit_tap();
            load_title(&mut t, n, "Stream"); // never resolves: no lookup entry
            play(&mut t, n, 1.0);
            let mut sent = vec![];
            for s in ["Verse", "Chorus", "Verse"] {
                let (a, v) = seg(n, s);
                t.observe(&a, &v);
                sent.push(take(&log));
            }
            assert_eq!(t.driver, Some(n - 1), "deck {n}");
            assert!(sent.iter().all(|m| !m.is_empty()) && !t.hub.skipped());
            assert!(first.get_or_insert(sent.clone()) == &sent, "deck {n}");
        }
        // with djay reporting the crossfader full left (decks 1 and 3 side), decks 2 and 4 are silent by the rule
        for n in 1..=4 {
            let (mut t, log) = lit_tap();
            t.observe("/djay/mixer/crossfader", &[Arg::F(0.0)]);
            play(&mut t, n, 1.0);
            let (a, v) = seg(n, "Verse");
            t.observe(&a, &v);
            assert_eq!(t.driver.is_some(), n % 2 == 1, "deck {n}");
            assert_eq!(!take(&log).is_empty(), n % 2 == 1, "deck {n}");
        }
    }

    #[test]
    fn scripted_then_unscripted_on_deck_2_with_and_without_eject() {
        for eject_between in [true, false] {
            let (mut t, log) = lit_tap();
            let mut res = HashMap::new();
            play(&mut t, 2, 1.0);
            // an unscripted track engages override with its bank press
            load_title(&mut t, 2, "U1");
            let (a, v) = seg(2, "Bridge");
            t.observe(&a, &v);
            assert!(mock::is_bank_press(&take(&log), 2));
            if eject_between {
                eject(&mut t, 2);
            }
            // the scripted track: held, one release press, nothing for any section change
            load_title(&mut t, 2, "S");
            mark(&mut res, "S", true);
            t.sync_scripted(&res);
            assert!(t.decks[1].scripted && t.hub.skipped());
            let rel = take(&log);
            assert_eq!(overrides(&rel), 1, "{rel:?}");
            for s in ["Bridge", "Break", "Bridge"] {
                let (a, v) = seg(2, s);
                t.observe(&a, &v);
                t.sync_scripted(&res);
            }
            assert!(take(&log).is_empty() && t.hub.skipped());
            if eject_between {
                eject(&mut t, 2);
                assert!(!t.decks[1].scripted && !t.hub.skipped());
            }
            // the unscripted track: its lookup is late, then answers
            load_title(&mut t, 2, "U2");
            assert!(!t.decks[1].scripted && !t.hub.skipped(), "stale flag");
            t.sync_scripted(&res);
            assert!(!t.decks[1].scripted && !t.hub.skipped());
            let (a, v) = seg(2, "Bridge");
            t.observe(&a, &v);
            let m = take(&log);
            assert!(mock::is_bank_press(&m, 2), "one relight press: {m:?}");
            mark(&mut res, "U2", false);
            t.sync_scripted(&res);
            let (a, v) = seg(2, "Break");
            t.observe(&a, &v);
            let m = take(&log);
            assert!(
                mock::is_bank_press(&m[1..], 3) && overrides(&m) == 0,
                "{m:?}"
            );
        }
    }

    #[test]
    fn late_or_missing_lookup_for_a_direct_load_over_a_scripted_track() {
        // None: never resolves (streaming); Some(false/false): failed; Some(true/true): late scripted result
        for result in [
            None,
            Some((false, false)),
            Some((true, false)),
            Some((true, true)),
        ] {
            let (mut t, log) = lit_tap();
            let mut res = HashMap::new();
            play(&mut t, 2, 1.0);
            load_title(&mut t, 2, "U0");
            let (a, v) = seg(2, "Bridge");
            t.observe(&a, &v);
            take(&log);
            load_title(&mut t, 2, "S"); // direct load, no eject
            mark(&mut res, "S", true);
            t.sync_scripted(&res);
            assert_eq!(overrides(&take(&log)), 1);
            load_title(&mut t, 2, "N"); // direct load over the scripted one
            assert!(!t.decks[1].scripted && !t.hub.skipped(), "{result:?}");
            t.sync_scripted(&res); // the stale "S" entry must not come back
            assert!(!t.decks[1].scripted, "{result:?}");
            let (a, v) = seg(2, "Bridge");
            t.observe(&a, &v);
            assert!(mock::is_bank_press(&take(&log), 2), "{result:?}");
            if let Some(r) = result {
                res.insert(("N".into(), String::new()), r);
            }
            t.sync_scripted(&res);
            let m = take(&log);
            if result == Some((true, true)) {
                assert!(
                    t.hub.skipped() && m == [[0x91, 0, 127], [0x81, 0, 0]],
                    "{m:?}"
                );
                eject(&mut t, 2);
                assert!(!t.hub.skipped());
            } else {
                assert!(!t.hub.skipped() && m.is_empty(), "{result:?} {m:?}");
            }
        }
    }

    #[test]
    fn handovers_with_a_scripted_deck_press_override_once_per_hold() {
        let (mut t, log) = lit_tap();
        let mut res = HashMap::new();
        load_title(&mut t, 1, "U");
        load_title(&mut t, 2, "S");
        mark(&mut res, "S", true);
        t.sync_scripted(&res);
        play(&mut t, 1, 1.0);
        let (a, v) = seg(1, "Bridge");
        t.observe(&a, &v);
        assert!(mock::is_bank_press(&take(&log), 2));
        play(&mut t, 2, 0.5);
        let (a, v) = seg(2, "Bridge");
        t.observe(&a, &v);
        play(&mut t, 2, 1.0);
        assert_eq!(t.driver, Some(0), "within the margin: sticks");
        t.observe("/djay/mixer/turntable1/lineFader", &[Arg::F(0.85)]);
        assert_eq!((t.driver, t.hub.skipped()), (Some(1), true));
        assert_eq!(overrides(&take(&log)), 1, "released on the handover");
        for s in ["Break", "Bridge"] {
            let (a, v) = seg(2, s);
            t.observe(&a, &v);
        }
        t.observe("/djay/mixer/turntable2/lineFader", &[Arg::F(0.7)]);
        assert_eq!((t.driver, t.hub.skipped()), (Some(0), false));
        let m = take(&log);
        assert!(mock::is_bank_press(&m, 2), "one relight press: {m:?}");
        for x in [0.0, 0.2, 0.0] {
            t.observe("/djay/mixer/crossfader", &[Arg::F(x)]);
        }
        assert!(take(&log).is_empty());
        t.observe("/djay/mixer/crossfader", &[Arg::F(1.0)]); // deck 2 side only
        assert_eq!((t.driver, t.hub.skipped()), (Some(1), true));
        for x in [0.9, 1.0, 0.95] {
            t.observe("/djay/mixer/crossfader", &[Arg::F(x)]);
        }
        assert_eq!(overrides(&take(&log)), 1, "once for the hold");
        // a section without a bank never engages override, so no release either
        let (mut t, log) = lit_tap();
        load_title(&mut t, 2, "S");
        t.sync_scripted(&res);
        play(&mut t, 1, 1.0);
        let (a, v) = seg(1, "Verse");
        t.observe(&a, &v);
        play(&mut t, 2, 1.0);
        t.observe("/djay/mixer/turntable1/lineFader", &[Arg::F(0.0)]);
        assert_eq!((t.driver, t.hub.skipped()), (Some(1), true));
        assert_eq!(overrides(&take(&log)), 0);
    }

    #[test]
    fn override_bookkeeping_survives_pause_toggles_and_port_reopen() {
        let (open, log, _) = mock::opener();
        let hub = Arc::new(Hub::new(open));
        let mut s = Settings {
            midi_enabled: true,
            section_levels: BTreeMap::from([(
                "Bridge".into(),
                SectionCfg {
                    bank: Some(2),
                    groups: [None; 4],
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        hub.apply(&s);
        let mut t = Tap {
            followed: 4,
            hub: hub.clone(),
            ..Default::default()
        };
        let mut res = HashMap::new();
        mark(&mut res, "S", true);
        play(&mut t, 2, 1.0);
        load_title(&mut t, 2, "U");
        let (a, v) = seg(2, "Bridge");
        t.observe(&a, &v);
        assert!(mock::is_bank_press(&take(&log), 2));
        load_title(&mut t, 2, "S");
        t.sync_scripted(&res);
        assert_eq!(overrides(&take(&log)), 1);
        let (a, v) = seg(2, "Bridge"); // the script's own section, relit if lighting runs over it
        t.observe(&a, &v);
        // manual pause and resume in the middle of the script: still held, nothing sent
        hub.set_paused(true);
        hub.set_paused(false);
        assert!(take(&log).is_empty() && hub.skipped());
        // setting off then on: lights over the script, then one release again
        s.skip_scripted_tracks = false;
        hub.apply(&s);
        assert!(!hub.skipped());
        assert!(mock::is_bank_press(&take(&log), 2));
        s.skip_scripted_tracks = true;
        hub.apply(&s);
        assert_eq!(overrides(&take(&log)), 1);
        // port closed and reopened during the script: nothing sent, nothing to release
        s.midi_enabled = false;
        hub.apply(&s);
        s.midi_enabled = true;
        hub.apply(&s);
        assert!(take(&log).is_empty());
        // script ends while paused; resuming relights once
        hub.set_paused(true);
        eject(&mut t, 2);
        load_title(&mut t, 2, "U");
        let (a, v) = seg(2, "Bridge");
        t.observe(&a, &v);
        t.sync_scripted(&res);
        assert!(take(&log).is_empty());
        hub.set_paused(false);
        let m = take(&log);
        assert!(mock::is_bank_press(&m, 2) && !hub.skipped(), "{m:?}");
        hub.set_paused(true);
        assert_eq!(overrides(&take(&log)), 1, "the relight press re-armed it");
    }

    #[test]
    fn same_title_on_two_decks_shares_one_scripted_flag() {
        let (mut t, _log) = lit_tap();
        let mut res = HashMap::new();
        mark(&mut res, "T", true);
        load_title(&mut t, 1, "T");
        load_title(&mut t, 2, "T");
        t.sync_scripted(&res);
        assert!(t.decks[0].scripted && t.decks[1].scripted);
        mark(&mut res, "T", false); // the tag went away (or another file of that title answered last)
        t.sync_scripted(&res);
        assert!(!t.decks[0].scripted && !t.decks[1].scripted);
    }

    #[test]
    fn lighting_sends_on_change_only_and_ignores_case() {
        let (mut t, log) = lit_tap();
        play(&mut t, 1, 1.0);
        let (a, v) = seg(1, "VERSE");
        t.observe(&a, &v);
        assert_eq!(
            take(&log),
            [
                [0xB0, 102, 127],
                [0xB0, 103, 0],
                [0xB0, 104, 0],
                [0xB0, 105, 0]
            ]
        );
        t.observe(&a, &v);
        t.observe("/djay/turntable1/playback/bpm", &[Arg::F(120.0)]);
        assert!(take(&log).is_empty(), "same section again sends nothing");
        let (a, v) = seg(1, "chorus");
        t.observe(&a, &v);
        assert_eq!(
            take(&log),
            [[0xB0, 102, 0], [0xB0, 103, 127], [0xB0, 104, 64]],
            "blank G4 sends nothing"
        );
    }

    #[test]
    fn lighting_blank_cleared_and_unknown_send_nothing() {
        let (mut t, log) = lit_tap();
        play(&mut t, 1, 1.0);
        for name in ["Drop", "Intro", ""] {
            let (a, v) = seg(1, name);
            t.observe(&a, &v);
        }
        t.observe("/djay/turntable1/playback/segment/type", &[]);
        assert!(take(&log).is_empty());
        let (a, v) = seg(1, "Verse");
        t.observe(&a, &v);
        take(&log);
        t.observe("/djay/turntable1/playback/segment/type", &[]);
        assert!(take(&log).is_empty(), "clearing sends nothing");
        t.observe(&a, &v);
        assert_eq!(
            take(&log).len(),
            4,
            "the same section after a clear is a change"
        );
    }

    #[test]
    fn lighting_follows_only_the_driving_deck() {
        let (mut t, log) = lit_tap();
        play(&mut t, 1, 1.0); // deck 1 (crossfader 0.5: full gain)
        let (a, v) = seg(1, "Verse");
        t.observe(&a, &v);
        take(&log);
        let (a, v) = seg(2, "Chorus"); // deck 2 is not playing: cueing in headphones
        t.observe(&a, &v);
        assert!(take(&log).is_empty());
        play(&mut t, 2, 0.5); // quieter than deck 1: deck 1 keeps driving
        let (a, v) = seg(2, "Verse");
        t.observe(&a, &v);
        assert!(take(&log).is_empty());
        t.observe("/djay/mixer/turntable1/lineFader", &[Arg::F(0.0)]);
        assert_eq!(
            take(&log)[0],
            [0xB0, 102, 127],
            "deck 2 takes over and its current section (Verse) is sent at once"
        );
        let (a, v) = seg(1, "Chorus");
        t.observe(&a, &v);
        assert!(take(&log).is_empty(), "deck 1 no longer drives");
        let (a, v) = seg(2, "Chorus");
        t.observe(&a, &v);
        assert_eq!(take(&log)[1], [0xB0, 103, 127]);
    }

    #[test]
    fn lighting_bank_note_and_ordering() {
        let (mut t, log) = lit_tap();
        play(&mut t, 1, 1.0);
        let (a, v) = seg(1, "Bridge"); // bank only
        t.observe(&a, &v);
        assert!(crate::midi::mock::is_bank_press(&take(&log), 2));
        t.observe(&a, &v);
        assert!(take(&log).is_empty(), "change-only");
        let (a, v) = seg(1, "Break"); // groups first, then the bank
        t.observe(&a, &v);
        let sent = take(&log);
        assert_eq!(sent[0], [0xB0, 102, 127]);
        assert!(crate::midi::mock::is_bank_press(&sent[1..], 3));
        let (a, v) = seg(1, "Verse"); // groups only: no note
        t.observe(&a, &v);
        assert!(take(&log).iter().all(|m| m[0] == 0xB0));
    }

    #[test]
    fn a_single_loop_subset_presses_the_same_note_every_time() {
        let (mut t, log) = lit_tap();
        play(&mut t, 1, 1.0);
        for s in ["Trim", "Verse", "Trim", "Verse", "Trim"] {
            let (a, v) = seg(1, s);
            t.observe(&a, &v);
            let sent = take(&log);
            if s == "Trim" {
                assert_eq!(sent[0], [0x90, 68, 127], "bank 3 base 64 + loop 5");
            }
        }
    }

    #[test]
    fn only_lighting_relevant_messages_reach_the_hub() {
        use std::sync::atomic::Ordering::SeqCst;
        let (mut t, _) = lit_tap();
        fn calls(t: &Tap) -> usize {
            t.hub.calls.load(SeqCst)
        }
        for key in [
            "playback/time",
            "playback/bpm",
            "song/duration",
            "song/artist",
        ] {
            t.observe(&format!("/djay/turntable1/{key}"), &[Arg::F(1.0)]);
        }
        assert_eq!(calls(&t), 0, "high-rate messages never touch the hub");
        t.observe("/djay/turntable1/playback/playing", &[Arg::F(1.0)]);
        assert_eq!(calls(&t), 1);
        let (a, args) = seg(1, "Verse");
        t.observe(&a, &args);
        t.observe("/djay/turntable1/lineFader", &[Arg::F(0.9)]);
        t.observe("/djay/mixer/crossfader", &[Arg::F(0.4)]);
        t.observe("/djay/turntable1/song/title", &[Arg::S("x".into())]);
        t.observe("/djay/turntable1/song/loaded", &[Arg::F(0.0)]);
        assert_eq!(calls(&t), 6);
    }

    #[test]
    fn lighting_off_does_not_panic() {
        let mut t = Tap::default();
        play(&mut t, 1, 1.0);
        let (a, v) = seg(1, "Verse");
        t.observe(&a, &v);
    }

    #[test]
    fn table_edit_while_running_applies_to_the_next_section_change() {
        let (mut t, log) = lit_tap();
        play(&mut t, 1, 1.0);
        let (a, v) = seg(1, "Verse");
        t.observe(&a, &v);
        take(&log);
        let mut s = Settings {
            midi_enabled: true,
            ..Default::default()
        };
        s.section_levels
            .retain(|k, _| k == "Verse" || k == "Chorus");
        s.section_levels.get_mut("Chorus").unwrap().bank = Some(4); // Verse keeps the default 100s
        t.hub.apply(&s); // what saving from the UI does while the engine runs
        assert_eq!(
            take(&log),
            [
                [0xB0, 102, 127],
                [0xB0, 103, 127],
                [0xB0, 104, 127],
                [0xB0, 105, 127]
            ],
            "the current section changed, so it is re-sent once"
        );
        let (a, v) = seg(1, "Chorus");
        t.observe(&a, &v);
        assert!(crate::midi::mock::is_bank_press(&take(&log)[4..], 4));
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
    fn refused_dial_is_calm_only_in_auto_mode() {
        for (auto, want) in [(true, ""), (false, os2l::REFUSED)] {
            let mut t = Tap {
                auto,
                ..Default::default()
            };
            t.tick(false, "connection reset", false);
            t.tick(false, os2l::REFUSED, false);
            let want = if auto { "" } else { want };
            assert_eq!(
                t.last_error, want,
                "auto = {auto}: refused clears (auto) or replaces"
            );
        }
        let mut t = Tap {
            auto: true,
            ..Default::default()
        };
        t.tick(false, "connection reset", false);
        assert_eq!(
            t.last_error, "connection reset",
            "real errors still surface in auto"
        );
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
        assert!(Engine::start(&s, Default::default())
            .err()
            .unwrap()
            .contains("already in use"));
    }

    #[test]
    fn the_title_length_setting_reaches_the_library() {
        // a one-track synthetic library: the title matches, the artist does not
        let db = std::env::temp_dir().join(format!("engine-tl-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute(
            "create table database2 (collection text, key text, data blob)",
            [],
        )
        .unwrap();
        let blob = |fields: &[(&str, &str)], dur: Option<f32>, url: Option<&str>| {
            let mut b = b"TSAF\x01\x02\x03".to_vec();
            for (k, v) in fields {
                b.extend(format!("\x08{v}\0\x08{k}\0").as_bytes());
            }
            if let Some(d) = dur {
                b.push(0x13);
                b.extend(d.to_le_bytes());
                b.extend(b"\x08duration\0");
            }
            if let Some(u) = url {
                b.extend(format!("\x08{u}\0\x08sourceURIs\0").as_bytes());
            }
            b
        };
        for (coll, data) in [
            (
                "mediaItemTitleIDs",
                blob(
                    &[("title", "Starlight"), ("artist", "Other")],
                    Some(200.0),
                    None,
                ),
            ),
            (
                "localMediaItemLocations",
                blob(&[], None, Some("file:///m/near.mp3")),
            ),
        ] {
            c.execute(
                "insert into database2 values (?1, 'u1', ?2)",
                rusqlite::params![coll, data],
            )
            .unwrap();
        }
        drop(c);
        for (on, want) in [
            (true, Lookup::Approximate("/m/near.mp3".into())),
            (false, Lookup::NoMatch),
        ] {
            let lib = library(db.clone(), on);
            while lib.index_info().is_some_and(|i| i.building) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(lib.resolve_detail("Starlight", "Main", 200.0), want);
            lib.stop_index();
        }
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn tracked_records_why_a_lookup_missed() {
        struct Stub(Lookup);
        impl PathResolver for Stub {
            fn resolve(&self, _: &str, _: &str, _: f64) -> Option<String> {
                None
            }
            fn resolve_detail(&self, _: &str, _: &str, _: f64) -> Lookup {
                self.0.clone()
            }
            fn exists(&self, p: &str) -> bool {
                p != "/gone.mp3"
            }
        }
        let status = |l: Lookup| {
            let t = Tracked {
                inner: Box::new(Stub(l)),
                results: Default::default(),
                status: Default::default(),
                tags: Default::default(),
            };
            t.resolve_detail("T", "A", 1.0);
            let s = *guard(&t.status).get(&("T".into(), "A".into())).unwrap();
            s
        };
        assert_eq!(status(Lookup::NoMatch), PathStatus::NoMatch);
        assert_eq!(status(Lookup::Ambiguous(3)), PathStatus::Ambiguous { n: 3 });
        assert_eq!(status(Lookup::StreamingOnly), PathStatus::StreamingOnly);
        assert_eq!(
            status(Lookup::Approximate("/near.mp3".into())),
            PathStatus::Approximate
        );
        assert_eq!(
            status(Lookup::Approximate("/gone.mp3".into())),
            PathStatus::MissingOnDisk
        );
        assert_eq!(
            serde_json::to_string(&PathStatus::Approximate).unwrap(),
            r#"{"kind":"approximate"}"#
        );
        assert_eq!(
            status(Lookup::Matched("/gone.mp3".into())),
            PathStatus::MissingOnDisk
        );
        assert_eq!(
            serde_json::to_string(&PathStatus::Ambiguous { n: 2 }).unwrap(),
            r#"{"kind":"ambiguous","n":2}"#
        );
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
        let e = Engine::start(&s, Default::default()).unwrap();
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
            (snap.decks[0].title.as_str(), snap.decks[0].playing),
            ("Some Title", true)
        );
        // the lookup against the missing database is still retrying, then settles on a miss
        assert!(matches!(
            snap.decks[0].path_status,
            PathStatus::Matching | PathStatus::NoMatch
        ));
        // no faders received: all decks full, crossfader centred
        assert_eq!(
            snap.decks.iter().map(|d| d.level).collect::<Vec<_>>(),
            [Some(1.0), Some(1.0)]
        );
        assert_eq!(snap.crossfader, Some(0.5));
        assert_eq!(
            snap.decks.iter().map(|d| d.driving).collect::<Vec<_>>(),
            [true, false]
        );
        assert!(snap.warning.contains("database not found"));
        assert!(snap.last_osc_age_secs.is_some());
        assert!(!e.failed());
        assert_eq!(e.stop(), None);
    }

    /// Drives the real engine (OSC socket, bridge, OS2L to a mock SoundSwitch, MIDI clock to a mock port) with a
    /// simulated djay deck: 124 BPM, position samples at 50 Hz with 0-4 ms send jitter. For the timing trace:
    /// `OSC_OS2L_TRACE=/tmp/t.csv TRACE_SECONDS=20 TRACE_OFFSET_MS=0 cargo test trace_demo -- --ignored`, then
    /// `tools/trace-report`. Ignored: the env var is process-wide and would trace every other test too.
    #[test]
    #[ignore]
    fn trace_demo() {
        let env = |k: &str, d: f64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let (secs, offset, bpm) = (env("TRACE_SECONDS", 15.0), env("TRACE_OFFSET_MS", 0.0), 124.0);
        let mock = MockSoundSwitch::start();
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let (open, _log, _) = mock::opener();
        let hub = Arc::new(Hub::new(open));
        let s = Settings {
            osc_port: port,
            decks: 2,
            target: Target::Manual,
            manual_addr: mock.addr().to_string(),
            db_path: "/nonexistent/db".into(), // no index to wait for
            midi_enabled: true,
            midi_clock: true,
            light_offset_ms: offset as i16,
            ..Default::default()
        };
        hub.apply(&s);
        let e = Engine::start(&s, hub.clone()).unwrap();
        osc_send(port, "/djay/turntable1/song/bpm", OscType::Float(bpm as f32));
        osc_send(port, "/djay/turntable1/playback/bpm", OscType::Float(bpm as f32));
        osc_send(port, "/djay/turntable1/playback/playing", OscType::Float(1.0));
        let (t0, mut rng) = (Instant::now(), 0x2545_f491_u64);
        for i in 0.. {
            let due = t0 + Duration::from_millis(20 * i);
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let jitter = Duration::from_micros((rng >> 33) % 4000);
            std::thread::sleep((due + jitter).saturating_duration_since(Instant::now()));
            let el = t0.elapsed().as_secs_f64();
            if el > secs {
                break;
            }
            let g = 0.5 + el * bpm / 60.0;
            osc_send(port, "/djay/turntable1/playback/time", OscType::Float(el as f32));
            osc_send(port, "/djay/turntable1/playback/bar", OscType::Float((g / 4.0).floor() as f32 + 1.0));
            osc_send(port, "/djay/turntable1/playback/barPhase", OscType::Float((g % 4.0) as f32));
        }
        std::thread::sleep(Duration::from_millis(300)); // the trace writer flushes every 50 ms
        assert!(!e.failed());
        e.stop();
    }

    #[test]
    fn tempo_picks_a_range_table_only_at_a_section_message() {
        let (open, log, _) = mock::opener();
        let hub = Arc::new(Hub::new(open));
        let verse = |pct| {
            BTreeMap::from([(
                "Verse".to_string(),
                SectionCfg {
                    groups: [Some(pct), None, None, None],
                    ..Default::default()
                },
            )])
        };
        hub.apply(&Settings {
            midi_enabled: true,
            section_levels: verse(100),
            bpm_ranges: vec![crate::settings::BpmRange {
                min: Some(120.0),
                max: None,
                sections: verse(50),
            }],
            ..Default::default()
        });
        let mut t = Tap {
            followed: 4,
            hub,
            ..Default::default()
        };
        play(&mut t, 1, 1.0);
        t.observe("/djay/turntable1/song/bpm", &[Arg::F(128.0)]); // fallback while playback/bpm is unseen
        let (a, v) = seg(1, "Verse");
        t.observe(&a, &v);
        assert_eq!(take(&log), [[0xB0, 102, 64]]);
        t.observe("/djay/turntable1/playback/bpm", &[Arg::F(100.0)]); // playback/bpm wins, but only later
        t.observe("/djay/turntable1/playback/bpm", &[Arg::F(125.0)]);
        t.observe("/djay/mixer/crossfader", &[Arg::F(0.5)]);
        assert!(take(&log).is_empty(), "a tempo ride alone sends nothing");
        t.observe("/djay/turntable1/playback/bpm", &[Arg::F(100.0)]);
        t.observe(&a, &[Arg::S("Chorus".into())]);
        t.observe(&a, &v);
        assert_eq!(
            take(&log),
            [[0xB0, 102, 127]],
            "playback/bpm 100 beats song/bpm 128"
        );
    }

    #[test]
    fn a_held_tap_tracks_state_but_sends_no_midi_until_released() {
        let (mut t, log) = lit_tap();
        t.held = true;
        play(&mut t, 1, 1.0);
        let (a, v) = seg(1, "Verse");
        t.observe(&a, &v);
        t.observe("/djay/mixer/crossfader", &[Arg::F(0.2)]);
        assert!(take(&log).is_empty(), "nothing while the index is built");
        assert_eq!((t.driver, t.decks[0].section.as_str()), (Some(0), "Verse"));
        assert_eq!(t.crossfader, Some(0.2f32 as f64));
        t.release();
        let m = take(&log);
        assert!(
            m.contains(&[0xB0, 102, 127]),
            "the section is lit once: {m:?}"
        );
        assert!(!t.held);
    }

    /// Resolver stand-in whose index build the test controls.
    struct Building(Arc<AtomicBool>);
    impl PathResolver for Building {
        fn resolve(&self, _: &str, _: &str, _: f64) -> Option<String> {
            None
        }
        fn index_info(&self) -> Option<bridge::IndexInfo> {
            Some(bridge::IndexInfo {
                building: self.0.load(Ordering::SeqCst),
                entries: 7,
                millis: 3,
                failed: false,
            })
        }
    }

    fn gated_engine(
        building: &Arc<AtomicBool>,
        mock: &MockSoundSwitch,
    ) -> (Engine, u16, Arc<Hub>, mock::Log) {
        gated_engine_with(building, mock, false)
    }

    fn gated_engine_with(
        building: &Arc<AtomicBool>,
        mock: &MockSoundSwitch,
        midi_only: bool,
    ) -> (Engine, u16, Arc<Hub>, mock::Log) {
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let (open, log, _) = mock::opener();
        let hub = Arc::new(Hub::new(open));
        let s = Settings {
            osc_port: port,
            decks: 2,
            target: if midi_only { Target::Auto } else { Target::Manual }, // Auto: proves no discovery starts
            manual_addr: mock.addr().to_string(),
            // any existing file: the gate applies when the database exists
            db_path: std::env::current_exe().unwrap().display().to_string(),
            midi_enabled: true,
            midi_only,
            midi_clock: midi_only,
            ..Default::default()
        };
        hub.apply(&s);
        let b = building.clone();
        let e = Engine::start_with(&s, hub.clone(), move |_| Box::new(Building(b))).unwrap();
        (e, port, hub, log)
    }

    fn osc_send(port: u16, addr: &str, arg: OscType) {
        let p = encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.into(),
            args: vec![arg],
        }))
        .unwrap();
        UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .send_to(&p, ("127.0.0.1", port))
            .unwrap();
    }

    #[test]
    fn preparing_holds_output_tracks_state_then_connects() {
        let (mock, building) = (MockSoundSwitch::start(), Arc::new(AtomicBool::new(true)));
        let (e, port, _hub, log) = gated_engine(&building, &mock);
        assert!(e.gated());
        // a build that is done in a blink never flashes "preparing"
        assert_ne!(e.snapshot().state, "preparing");
        osc_send(
            port,
            "/djay/turntable1/song/title",
            OscType::String("T".into()),
        );
        osc_send(
            port,
            "/djay/turntable1/playback/playing",
            OscType::Float(1.0),
        );
        osc_send(
            port,
            "/djay/turntable1/playback/segment/type",
            OscType::String("Verse".into()),
        );
        std::thread::sleep(PREPARING_AFTER + Duration::from_millis(300));
        let snap = e.snapshot();
        assert_eq!(snap.state, "preparing");
        assert!(
            snap.decks[0].playing && snap.decks[0].title == "T" && snap.decks[0].section == "Verse"
        );
        assert!(snap.index.building && snap.index.entries == 7);
        assert_eq!(
            mock.connection_count(),
            0,
            "no OS2L connection while preparing"
        );
        assert!(take(&log).is_empty(), "no MIDI while preparing");
        building.store(false, Ordering::SeqCst);
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end && e.snapshot().state != "connected" {
            std::thread::sleep(Duration::from_millis(20));
        }
        let snap = e.snapshot();
        assert_eq!(snap.state, "connected");
        assert_eq!(snap.decks[0].title, "T", "state tracked meanwhile");
        let m = take(&log);
        // the nudge interleaves 126/127 per group; the section itself is a run of final values
        let lit = m
            .windows(2)
            .filter(|w| w[0] == [0xB0, 102, 127] && w[1] == [0xB0, 103, 127])
            .count();
        assert_eq!(
            lit, 1,
            "the current section is lit exactly once when ready: {m:?}"
        );
        assert_eq!(e.stop(), None);
    }

    #[test]
    fn stop_while_preparing_is_prompt() {
        let (mock, building) = (MockSoundSwitch::start(), Arc::new(AtomicBool::new(true)));
        let (e, ..) = gated_engine(&building, &mock);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(e.snapshot().state, "preparing");
        let t0 = Instant::now();
        assert_eq!(e.stop(), None);
        assert!(t0.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_missing_database_skips_the_gate() {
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
        let e = Engine::start_with(&s, Default::default(), |_| {
            Box::new(Building(Arc::new(AtomicBool::new(true))))
        })
        .unwrap();
        assert!(!e.gated());
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end && mock.connection_count() == 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            mock.connection_count(),
            1,
            "connected without waiting for an index"
        );
        assert_ne!(e.snapshot().state, "preparing");
        assert_eq!(e.stop(), None);
    }

    /// Counts stop requests and lets a manual rebuild "run" until it is stopped.
    struct Probe {
        building: Arc<AtomicBool>,
        stops: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl PathResolver for Probe {
        fn resolve(&self, _: &str, _: &str, _: f64) -> Option<String> {
            None
        }
        fn index_info(&self) -> Option<bridge::IndexInfo> {
            Some(bridge::IndexInfo {
                building: self.building.load(Ordering::SeqCst),
                ..Default::default()
            })
        }
        fn rebuild_index(&self) {
            self.building.store(true, Ordering::SeqCst);
        }
        fn stop_index(&self) {
            self.building.store(false, Ordering::SeqCst);
            self.stops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn ungated_settings() -> (Settings, MockSoundSwitch) {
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
        (s, mock)
    }

    #[test]
    fn midi_only_never_dials_but_still_sends_section_midi() {
        let building = Arc::new(AtomicBool::new(false));
        let mock = MockSoundSwitch::start();
        let (e, port, _hub, log) = gated_engine_with(&building, &mock, true);
        assert!(e.gated());
        osc_send(port, "/djay/turntable1/song/title", OscType::String("T".into()));
        osc_send(port, "/djay/turntable1/playback/playing", OscType::Float(1.0));
        osc_send(
            port,
            "/djay/turntable1/playback/segment/type",
            OscType::String("Verse".into()),
        );
        let end = Instant::now() + Duration::from_secs(10);
        let mut m = take(&log);
        while Instant::now() < end && !m.contains(&[0xB0, 102, 127]) {
            std::thread::sleep(Duration::from_millis(20));
            m.extend(take(&log));
        }
        assert!(m.contains(&[0xB0, 102, 127]), "section MIDI still sent: {m:?}");
        // live-paced 120 BPM bar/phase: beats reach the hub's MIDI clock with no OS2L client
        let t0 = Instant::now();
        for i in 0..100 {
            let t = i as f64 * 0.02;
            std::thread::sleep(
                (t0 + Duration::from_secs_f64(t)).saturating_duration_since(Instant::now()),
            );
            let g = 4.0 + 2.0 * t;
            for (k, v) in [
                ("time", 10.0 + t),
                ("bar", (g / 4.0).floor() + 1.0),
                ("barPhase", g % 4.0),
            ] {
                osc_send(
                    port,
                    &format!("/djay/turntable1/playback/{k}"),
                    OscType::Float(v as f32),
                );
            }
        }
        std::thread::sleep(Duration::from_millis(300));
        let ticks = take(&log).iter().filter(|m| m[0] == 0xF8).count();
        assert!(ticks > 0, "MIDI clock ticks without OS2L");
        let snap = e.snapshot();
        assert_eq!((snap.state, snap.discovering), ("midionly", false));
        assert_eq!(mock.connection_count(), 0, "never dialed");
        assert!(mock.received().is_empty());
        assert_eq!(e.stop(), None);
    }

    #[test]
    fn stop_stops_the_index_and_a_quick_restart_starts_clean() {
        let (s, _mock) = ungated_settings();
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for round in 1..=2 {
            let (b, st) = (Arc::new(AtomicBool::new(false)), stops.clone());
            let e = Engine::start_with(&s, Default::default(), move |_| {
                Box::new(Probe {
                    building: b,
                    stops: st,
                })
            })
            .unwrap();
            e.rebuild_index(); // a manual rebuild is running when Stop is pressed
            assert!(e.snapshot().index.building);
            let t0 = Instant::now();
            assert_eq!(e.stop(), None);
            assert!(t0.elapsed() < Duration::from_secs(3));
            assert_eq!(
                stops.load(Ordering::SeqCst),
                round,
                "the index was stopped and joined"
            );
        }
    }

    #[test]
    fn an_unreadable_database_releases_the_gate_and_is_reported() {
        let mock = MockSoundSwitch::start();
        let junk = std::env::temp_dir().join(format!("bridge-junk-{}.db", std::process::id()));
        std::fs::write(&junk, b"this is not a sqlite database").unwrap();
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let s = Settings {
            osc_port: port,
            decks: 2,
            target: Target::Manual,
            manual_addr: mock.addr().to_string(),
            db_path: junk.display().to_string(),
            ..Default::default()
        };
        let e = Engine::start(&s, Default::default()).unwrap();
        assert!(
            e.gated(),
            "the file exists, so the gate applies until the build has failed"
        );
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end && e.snapshot().state != "connected" {
            std::thread::sleep(Duration::from_millis(20));
        }
        let snap = e.snapshot();
        assert_eq!(snap.state, "connected", "the gate opened");
        assert!(
            snap.warning.contains("could not be read"),
            "{}",
            snap.warning
        );
        assert!(!snap.index.building);
        assert_eq!(e.stop(), None);
        let _ = std::fs::remove_file(&junk);
    }
}
