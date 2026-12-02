//! The bridge loop. One thread (`Bridge::run`) owns the `Translator`; OSC events arrive on a channel
//! (from the UDP reader or a replay), path lookups run on short-lived helper threads and report back on an
//! internal channel, so a slow database never delays beats.
//!
//! Beats are sent to SoundSwitch as soon as the translator emits them. `Output::Beat::at` is the interpolated
//! moment of the beat, a few ms before now; it is ignored because OS2L `beat` has no timestamp (shortcut: the
//! beat is stamped by arrival at SoundSwitch, i.e. ~now plus loop and network latency).

use crate::{djaylib::PathResolver, Event};
use os2l::{Client, Message};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use translator::{Arg, Output, Translator};

/// What the status line shows. Updated by the bridge thread.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub last_osc: Option<Instant>,
    pub os2l_connected: bool,
    pub bpm: f64,
    pub section: String,
    pub beats_sent: u64,
    pub changes_sent: u64,
    pub warning: String,
    /// `os2l::Status::last_error` (why the dial or connection failed).
    pub os2l_error: String,
    /// `os2l::Status::addr`: "host:port" of the current or last dial (empty until one is known).
    pub os2l_addr: String,
    /// OSC messages dropped because the bridge fell behind.
    pub osc_dropped: u64,
}

type Shared = Arc<Mutex<Status>>;

fn warn(status: &Shared, msg: String) {
    eprintln!("warning: {msg}");
    status.lock().unwrap().warning = msg;
}

#[derive(Default, Clone, PartialEq)]
struct Song {
    title: String,
    artist: String,
    duration: f64,
}

pub struct Bridge {
    translator: Translator,
    client: Client,
    resolver: Arc<dyn PathResolver>,
    status: Shared,
    songs: [Song; 4],
    /// Bumped on every `song/loaded` so a late lookup result for an earlier load is discarded.
    generation: Arc<[AtomicU64; 4]>,
    /// The song each deck's current lookup was started for; a repeated `loaded` = 1.0 for it is ignored.
    loaded: [Option<Song>; 4],
    decks: usize,
    /// Incremented by the OSC reader when its bounded queue is full.
    pub osc_drops: Arc<AtomicU64>,
    paths_tx: Sender<(usize, u64, Option<String>)>,
    paths_rx: Receiver<(usize, u64, Option<String>)>,
    /// Lookup attempts per load and the pause between them (djay's DB rows can appear ~60 ms after the load).
    pub retries: u32,
    pub retry_delay: Duration,
    /// Resolve on the bridge thread instead of a helper (replay: keeps load/eject ordering deterministic when
    /// events are fed faster than real time; a failing lookup then stalls the loop for `retries * retry_delay`).
    pub inline_resolve: bool,
}

impl Bridge {
    pub fn new(client: Client, decks: usize, resolver: Arc<dyn PathResolver>) -> Bridge {
        let (paths_tx, paths_rx) = mpsc::channel();
        Bridge {
            translator: Translator::new(decks),
            client,
            resolver,
            status: Shared::default(),
            songs: Default::default(),
            generation: Default::default(),
            loaded: Default::default(),
            decks: decks.clamp(1, 4),
            osc_drops: Default::default(),
            paths_tx,
            paths_rx,
            retries: 5,
            retry_delay: Duration::from_millis(200),
            inline_resolve: false,
        }
    }

    pub fn status(&self) -> Shared {
        self.status.clone()
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Blocks until SoundSwitch's `subscribe` arrives (and answers it), or `timeout`. Replays call this first so
    /// the snapshot precedes the data; the client discards anything queued before the connection is up.
    /// Polls `stop` so Ctrl-C is prompt.
    pub fn wait_subscribe(&mut self, timeout: Duration, stop: &AtomicBool) -> bool {
        let end = Instant::now() + timeout;
        while !stop.load(Ordering::SeqCst) && Instant::now() < end {
            if let Ok(m) = self.client.incoming().recv_timeout(Duration::from_millis(50)) {
                self.on_incoming(m);
                return true;
            }
        }
        false
    }

    /// Runs until `stop` is set or the sender side of `events` is gone (end of a replay).
    pub fn run(&mut self, events: &Receiver<Event>, stop: &AtomicBool) {
        while !stop.load(Ordering::SeqCst) {
            let cs = self.client.status();
            {
                let mut st = self.status.lock().unwrap();
                st.os2l_connected = cs.connected;
                st.os2l_error = cs.last_error.unwrap_or_default();
                st.os2l_addr = cs.addr.unwrap_or_default();
                st.osc_dropped = self.osc_drops.load(Ordering::Relaxed);
            }
            while let Ok(m) = self.client.incoming().try_recv() {
                self.on_incoming(m);
            }
            while let Ok((deck, gen, path)) = self.paths_rx.try_recv() {
                self.on_path(deck, gen, path);
            }
            match events.recv_timeout(Duration::from_millis(20)) {
                Ok(e) => self.on_event(e),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    /// SoundSwitch sends `subscribe` once per (re)connect: answer with the current value of every trigger.
    fn on_incoming(&mut self, m: Message) {
        if let Message::Subscribe { trigger, .. } = m {
            for s in self.translator.snapshot(&trigger) {
                self.client.send(s);
            }
        }
    }

    fn on_path(&mut self, deck: usize, gen: u64, path: Option<String>) {
        if let (Some(p), true) = (path, deck <= self.decks && self.generation[deck - 1].load(Ordering::SeqCst) == gen) {
            let outs = self.translator.set_filepath(deck, &p);
            self.emit(outs);
        }
    }

    fn on_event(&mut self, e: Event) {
        self.status.lock().unwrap().last_osc = Some(Instant::now());
        // track identity: djay sends title/artist/duration, then `loaded` = 1.0
        let mut loaded = None;
        if let Some((deck, key)) = e.address.strip_prefix("/djay/turntable").and_then(|r| r.split_once('/')) {
            if let Some(n) = deck.parse::<usize>().ok().filter(|n| (1..=4).contains(n)) {
                if n > self.decks {
                    return; // not followed (--decks)
                }
                let song = &mut self.songs[n - 1];
                match (key, e.args.first()) {
                    ("song/title", Some(Arg::S(s))) => song.title = s.clone(),
                    ("song/artist", Some(Arg::S(s))) => song.artist = s.clone(),
                    ("song/duration", Some(Arg::F(f))) => song.duration = *f as f64,
                    ("song/loaded", Some(Arg::F(f))) => loaded = Some((n, *f > 0.5)),
                    _ => {}
                }
            }
        }
        let outs = self.translator.handle(e.t, &e.address, &e.args);
        self.emit(outs);
        if let Some((deck, on)) = loaded {
            self.on_loaded(deck, on);
        }
    }

    fn on_loaded(&mut self, deck: usize, loaded: bool) {
        let song = self.songs[deck - 1].clone();
        if loaded && self.loaded[deck - 1].as_ref() == Some(&song) {
            return; // same track announced again: the lookup already ran
        }
        let gens = self.generation.clone();
        let gen = gens[deck - 1].fetch_add(1, Ordering::SeqCst) + 1;
        self.loaded[deck - 1] = loaded.then(|| song.clone());
        if !loaded {
            return; // the translator clears the path on eject
        }
        if self.inline_resolve {
            let path = lookup(&*self.resolver, deck, &song, self.retries, self.retry_delay, &self.status, &gens, gen);
            self.on_path(deck, gen, path);
        } else {
            let (resolver, status, tx) = (self.resolver.clone(), self.status.clone(), self.paths_tx.clone());
            let (tries, delay) = (self.retries, self.retry_delay);
            std::thread::spawn(move || {
                let path = lookup(&*resolver, deck, &song, tries, delay, &status, &gens, gen);
                let _ = tx.send((deck, gen, path));
            });
        }
    }

    fn emit(&mut self, outs: Vec<Output>) {
        for o in outs {
            match o {
                Output::Beat { msg, .. } => {
                    if let Message::Beat { bpm, .. } = &msg {
                        self.status.lock().unwrap().bpm = *bpm;
                    }
                    if self.client.send(msg) {
                        self.status.lock().unwrap().beats_sent += 1;
                    }
                }
                Output::Changed(msg) => {
                    if self.client.send(msg) {
                        self.status.lock().unwrap().changes_sent += 1;
                    }
                }
                Output::Section { deck, name } => {
                    eprintln!("section: deck {deck} {name}");
                    self.status.lock().unwrap().section = format!("deck {deck} {name}");
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn lookup(r: &dyn PathResolver, deck: usize, s: &Song, tries: u32, delay: Duration, status: &Shared, gens: &[AtomicU64; 4], gen: u64) -> Option<String> {
    let current = || gens[deck - 1].load(Ordering::SeqCst) == gen;
    for i in 0..tries.max(1) {
        if !current() {
            return None;
        }
        if i > 0 {
            std::thread::sleep(delay);
        }
        if let Some(p) = r.resolve(&s.title, &s.artist, s.duration) {
            return Some(p);
        }
    }
    if !current() {
        return None; // superseded by a reload or eject: its outcome is not news
    }
    warn(status, format!("deck {deck}: no unique file path for \"{}\" by \"{}\" ({:.1} s): ambiguous or not in the djay library", s.title, s.artist, s.duration));
    None
}
