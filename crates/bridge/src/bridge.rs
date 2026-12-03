//! The bridge loop. One thread (`Bridge::run`) owns the `Translator`; OSC events arrive on a channel
//! (from the UDP reader or a replay), path lookups run on short-lived helper threads and report back on an
//! internal channel, so a slow database never delays beats.
//!
//! Beats are sent to SoundSwitch as soon as the translator emits them. `Output::Beat::at` is the interpolated
//! moment of the beat, a few ms before now; it is ignored because OS2L `beat` has no timestamp (shortcut: the
//! beat is stamped by arrival at SoundSwitch, i.e. ~now plus loop and network latency).

use crate::{
    djaylib::PathResolver,
    scripted::{self, NIL_ID},
    Event,
};
use os2l::{Client, Message};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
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
/// A lookup result: (file path, `SOUNDSWITCH_ID` tag value; empty when untagged).
type Found = (String, String);

/// Locks the status, ignoring poison: a panicked holder must not take the status line (or the bridge) down too.
pub fn lock(m: &Mutex<Status>) -> MutexGuard<'_, Status> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Joins the worker and the OSC reader (both, so neither is left unreported); `Err` says which panicked.
pub fn join_threads(worker: JoinHandle<()>, reader: JoinHandle<()>) -> Result<(), String> {
    let (w, r) = (worker.join().is_err(), reader.join().is_err());
    match (w, r) {
        (false, false) => Ok(()),
        (true, false) => Err("the bridge thread panicked".into()),
        (false, true) => Err("the OSC reader thread panicked".into()),
        (true, true) => Err("the bridge and OSC reader threads panicked".into()),
    }
}

fn warn(status: &Shared, msg: String) {
    eprintln!("warning: {msg}");
    lock(status).warning = msg;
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
    /// SoundSwitch tag per resolved file (read on the lookup thread, after the path).
    tags: Arc<scripted::Cache>,
    status: Shared,
    songs: [Song; 4],
    /// Bumped on every `song/loaded` so a late lookup result for an earlier load is discarded.
    generation: Arc<[AtomicU64; 4]>,
    /// The song each deck's current lookup was started for; a repeated `loaded` = 1.0 for it is ignored.
    loaded: [Option<Song>; 4],
    /// A lookup for the deck's current load is running on a helper thread.
    in_flight: [bool; 4],
    /// The same track was announced again while its lookup ran: retry if that lookup fails.
    reannounced: [bool; 4],
    decks: usize,
    /// Incremented by the OSC reader when its bounded queue is full.
    pub osc_drops: Arc<AtomicU64>,
    paths_tx: Sender<(usize, u64, Option<Found>)>,
    paths_rx: Receiver<(usize, u64, Option<Found>)>,
    /// Lookup attempts per load and the pause between them (djay's DB rows can appear ~60 ms after the load).
    pub retries: u32,
    pub retry_delay: Duration,
    /// Resolve on the bridge thread instead of a helper (replay: keeps load/eject ordering deterministic when
    /// events are fed faster than real time; a failing lookup then stalls the loop for `retries * retry_delay`).
    pub inline_resolve: bool,
    /// Experimental: answer `get_filepath` with a made-up path (`placeholder_path`) when a loaded track has no
    /// resolved file, so SoundSwitch sees the change instead of keeping the previous track's path.
    pub placeholder_paths: bool,
}

impl Bridge {
    pub fn new(client: Client, decks: usize, resolver: Arc<dyn PathResolver>) -> Bridge {
        let (paths_tx, paths_rx) = mpsc::channel();
        Bridge {
            translator: Translator::new(decks),
            client,
            resolver,
            tags: Default::default(),
            status: Shared::default(),
            songs: Default::default(),
            generation: Default::default(),
            loaded: Default::default(),
            in_flight: Default::default(),
            reannounced: Default::default(),
            decks: decks.clamp(1, 4),
            osc_drops: Default::default(),
            paths_tx,
            paths_rx,
            retries: 5,
            retry_delay: Duration::from_millis(200),
            inline_resolve: false,
            placeholder_paths: false,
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
            if let Ok(m) = self
                .client
                .incoming()
                .recv_timeout(Duration::from_millis(50))
            {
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
                let mut st = lock(&self.status);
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

    /// SoundSwitch sends `subscribe` once per (re)connect: answer with the current value of every trigger,
    /// then wiggle the faders (see `Translator::wiggle`).
    fn on_incoming(&mut self, m: Message) {
        if let Message::Subscribe { trigger, .. } = m {
            for s in self.translator.snapshot(&trigger) {
                self.client.send(s);
            }
            for s in self.translator.wiggle(&trigger) {
                self.client.send(s);
            }
        }
    }

    fn on_path(&mut self, deck: usize, gen: u64, found: Option<Found>) {
        if deck > self.decks || self.generation[deck - 1].load(Ordering::SeqCst) != gen {
            return; // superseded
        }
        self.in_flight[deck - 1] = false;
        let retry = std::mem::take(&mut self.reannounced[deck - 1]) && found.is_none();
        match found {
            Some((p, id)) => {
                // path and tag go out together; a loaded track without the tag answers the nil id (as VirtualDJ does)
                let mut outs = self.translator.set_filepath(deck, &p);
                let id = if id.is_empty() { NIL_ID } else { &id };
                outs.extend(self.translator.set_soundswitch_id(deck, id));
                self.emit(outs);
            }
            None => {
                // failed: a re-announced `loaded` may retry
                if let (true, Some(song)) = (self.placeholder_paths, self.loaded[deck - 1].take()) {
                    let outs = self.translator.set_filepath(deck, &placeholder_path(&song));
                    self.emit(outs);
                }
                self.loaded[deck - 1] = None;
            }
        }
        if retry {
            self.on_loaded(deck, true); // looks up the current song, not necessarily the one that failed; re-announced during the failed lookup
        }
    }

    fn on_event(&mut self, e: Event) {
        lock(&self.status).last_osc = Some(Instant::now());
        // track identity: djay sends title/artist/duration, then `loaded` = 1.0
        let mut loaded = None;
        if let Some((deck, key)) = e
            .address
            .strip_prefix("/djay/turntable")
            .and_then(|r| r.split_once('/'))
        {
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
            self.reannounced[deck - 1] = self.in_flight[deck - 1]; // lookup still running: remember it
            return;
        }
        let gens = self.generation.clone();
        let gen = gens[deck - 1].fetch_add(1, Ordering::SeqCst) + 1;
        self.loaded[deck - 1] = loaded.then(|| song.clone());
        self.reannounced[deck - 1] = false;
        self.in_flight[deck - 1] = false;
        if !loaded {
            return; // the translator clears the path on eject
        }
        // a new load without an eject must not keep telling SoundSwitch the old track's path
        let mut outs = self.translator.set_filepath(deck, "");
        outs.extend(self.translator.set_soundswitch_id(deck, NIL_ID));
        self.emit(outs);
        if self.inline_resolve {
            let path = guarded_lookup(
                &*self.resolver,
                &self.tags,
                deck,
                &song,
                self.retries,
                self.retry_delay,
                &self.status,
                &gens,
                gen,
            );
            self.on_path(deck, gen, path);
        } else {
            self.in_flight[deck - 1] = true;
            let (resolver, tags, status, tx) = (
                self.resolver.clone(),
                self.tags.clone(),
                self.status.clone(),
                self.paths_tx.clone(),
            );
            let (tries, delay) = (self.retries, self.retry_delay);
            std::thread::spawn(move || {
                let path = guarded_lookup(
                    &*resolver, &tags, deck, &song, tries, delay, &status, &gens, gen,
                );
                let _ = tx.send((deck, gen, path));
            });
        }
    }

    fn emit(&mut self, outs: Vec<Output>) {
        for o in outs {
            match o {
                Output::Beat { msg, .. } => {
                    if let Message::Beat { bpm, .. } = &msg {
                        lock(&self.status).bpm = *bpm;
                    }
                    if self.client.send(msg) {
                        lock(&self.status).beats_sent += 1;
                    }
                }
                Output::Changed(msg) => {
                    if self.client.send(msg) {
                        lock(&self.status).changes_sent += 1;
                    }
                }
                Output::Section { deck, name } => {
                    eprintln!("section: deck {deck} {name}");
                    lock(&self.status).section = format!("deck {deck} {name}");
                }
            }
        }
    }
}

/// `/djay-streaming/<artist> - <title>.mp3` with `/` and control characters replaced by `-`; never a real file.
fn placeholder_path(s: &Song) -> String {
    let clean = |t: &str| {
        t.chars()
            .map(|c| if c == '/' || c.is_control() { '-' } else { c })
            .collect::<String>()
            .trim()
            .to_string()
    };
    let name = [clean(&s.artist), clean(&s.title)]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" - ");
    format!(
        "/djay-streaming/{}.mp3",
        if name.is_empty() { "unknown" } else { &name }
    )
}

/// A panicking resolver counts as a failed lookup, so the caller always reports back (the in-flight marker clears).
#[allow(clippy::too_many_arguments)]
fn guarded_lookup(
    r: &dyn PathResolver,
    tags: &scripted::Cache,
    deck: usize,
    s: &Song,
    tries: u32,
    delay: Duration,
    status: &Shared,
    gens: &[AtomicU64; 4],
    gen: u64,
) -> Option<Found> {
    // the tag read is inside the panic guard too: a failing read must still report back
    let run =
        || lookup(r, deck, s, tries, delay, status, gens, gen).map(|p| (p.clone(), tags.id(&p)));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_else(|_| {
        warn(status, format!("deck {deck}: the path lookup panicked"));
        None
    })
}

#[allow(clippy::too_many_arguments)]
fn lookup(
    r: &dyn PathResolver,
    deck: usize,
    s: &Song,
    tries: u32,
    delay: Duration,
    status: &Shared,
    gens: &[AtomicU64; 4],
    gen: u64,
) -> Option<String> {
    let current = || gens[deck - 1].load(Ordering::SeqCst) == gen;
    for i in 0..tries.max(1) {
        if !current() {
            return None;
        }
        if i > 0 {
            std::thread::sleep(delay);
        }
        if let Some(p) = r.resolve(&s.title, &s.artist, s.duration) {
            // still sent as djay stored it; the warning only explains a SoundSwitch that cannot load it
            if !r.exists(&p) && current() {
                warn(status, format!("deck {deck}: track file not found on disk"));
            }
            return Some(p);
        }
    }
    if !current() {
        return None; // superseded by a reload or eject: its outcome is not news
    }
    warn(status, format!("deck {deck}: no unique file path for \"{}\" by \"{}\" ({:.1} s): ambiguous or not in the djay library", s.title, s.artist, s.duration));
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet_panic() -> JoinHandle<()> {
        std::thread::spawn(|| {
            std::panic::resume_unwind(Box::new("test panic")); // no hook output, still a panic result
        })
    }

    fn ok() -> JoinHandle<()> {
        std::thread::spawn(|| {})
    }

    #[test]
    fn join_threads_reports_each_panic() {
        assert_eq!(join_threads(ok(), ok()), Ok(()));
        assert!(join_threads(quiet_panic(), ok())
            .unwrap_err()
            .contains("bridge thread"));
        assert!(join_threads(ok(), quiet_panic())
            .unwrap_err()
            .contains("OSC reader"));
        assert!(join_threads(quiet_panic(), quiet_panic())
            .unwrap_err()
            .contains("bridge and OSC reader"));
    }

    #[test]
    fn poisoned_status_still_locks() {
        let m = Arc::new(Mutex::new(Status::default()));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            std::panic::resume_unwind(Box::new("poison"));
        })
        .join();
        assert!(m.is_poisoned());
        lock(&m).beats_sent = 3;
        assert_eq!(lock(&m).beats_sent, 3);
    }
}
