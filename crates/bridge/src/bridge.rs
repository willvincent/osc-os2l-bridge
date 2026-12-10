//! The bridge loop. One thread (`Bridge::run`) owns the `Translator`; OSC events arrive on a channel
//! (from the UDP reader or a replay), path lookups run on short-lived helper threads and report back on an
//! internal channel, so a slow database never delays beats.
//!
//! Beats are sent to SoundSwitch as soon as the translator emits them. `Output::Beat::at` is the interpolated
//! moment of the beat, a few ms before now; OS2L `beat` has no timestamp, so SoundSwitch stamps it by arrival
//! (~now plus loop and network latency). The one lever is WHEN we send: with `offset_ms != 0` a beat is sent at
//! `at + offset` (positive = later, held in `Delayed`; negative = earlier, the translator looks ahead by `lead`),
//! and the reported `get_time`/`get_beatpos` shift with it. At 0 nothing is queued and nothing changes.

use crate::{
    djaylib::{Lookup, PathResolver},
    scripted::{self, NIL_ID},
    trace, Event,
};
use os2l::{Client, Message};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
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

/// Beats (with their deck) waiting for their send time, in push order (a later push never overtakes an earlier one).
/// So lowering the offset mid-run makes new beats wait behind the older, later-due ones. Beats from before a seek or
/// pause may still go out for up to `offset_ms`.
#[derive(Default)]
struct Delayed(VecDeque<(Instant, usize, Message)>);

impl Delayed {
    fn push(&mut self, due: Instant, deck: usize, m: Message) {
        self.0.push_back((due, deck, m));
    }

    fn clear_deck(&mut self, deck: usize) {
        self.0.retain(|x| x.1 != deck);
    }

    fn pop_due(&mut self, now: Instant) -> Option<Message> {
        if self.0.front()?.0 <= now {
            return self.0.pop_front().map(|x| x.2);
        }
        None
    }

    fn next_due(&self) -> Option<Instant> {
        self.0.front().map(|x| x.0)
    }
}

pub struct Bridge {
    /// Light timing offset in ms, read before every OSC message: positive delays the lights (beats sent later),
    /// negative sends them earlier. The app shares this; the bridge clamps it to -1000..=1000.
    pub offset_ms: Arc<AtomicI32>,
    delayed: Delayed,
    /// Called with the BPM and the beat's `pos` (running beat count) at the moment each beat is sent to the client
    /// (after any light-timing delay), connected or not.
    pub on_beat: Option<Box<dyn Fn(f64, i64) + Send>>,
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
    /// Answer `get_filepath` with a made-up path (`placeholder_path`) when a loaded track has no
    /// resolved file, so SoundSwitch sees the change instead of keeping the previous track's path.
    pub placeholder_paths: bool,
    /// False while the library index is first built: OSC is still tracked, but nothing is sent to SoundSwitch
    /// and lookups wait (decks loaded meanwhile are looked up when this turns true). Shared with the OS2L client.
    pub ready: Arc<AtomicBool>,
    /// Decks whose lookup was held back by `ready`.
    pending: [bool; 4],
    /// Trace only: the offset last traced, and djay's last `playback/bpm` per deck.
    traced_offset: i32,
    djay_bpm: [f64; 4],
}

impl Drop for Bridge {
    /// Ends lookups still running on helper threads (e.g. waiting for the library index) when the bridge stops.
    fn drop(&mut self) {
        for g in self.generation.iter() {
            g.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Bridge {
    pub fn new(client: Client, decks: usize, resolver: Arc<dyn PathResolver>) -> Bridge {
        let (paths_tx, paths_rx) = mpsc::channel();
        Bridge {
            offset_ms: Default::default(),
            delayed: Default::default(),
            on_beat: None,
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
            placeholder_paths: true,
            ready: Arc::new(AtomicBool::new(true)),
            pending: [false; 4],
            traced_offset: i32::MIN,
            djay_bpm: [f64::NAN; 4],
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
            if self.pending.contains(&true) && self.ready.load(Ordering::SeqCst) {
                self.start_pending_lookups();
            }
            self.flush_due();
            let wait = self
                .delayed
                .next_due()
                .map_or(Duration::from_millis(20), |d| {
                    d.saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(20))
                });
            match events.recv_timeout(wait) {
                Ok(e) => self.on_event(e),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    // end of a replay: let the beats still waiting go out on time
                    while let (false, Some(d)) =
                        (stop.load(Ordering::SeqCst), self.delayed.next_due())
                    {
                        std::thread::sleep(d.saturating_duration_since(Instant::now()));
                        self.flush_due();
                    }
                    break;
                }
            }
        }
    }

    fn flush_due(&mut self) {
        while let Some(m) = self.delayed.pop_due(Instant::now()) {
            self.send_beat(m);
        }
    }

    fn send_beat(&mut self, msg: Message) {
        let beat = match &msg {
            Message::Beat { bpm, pos, .. } => Some((*bpm, *pos)),
            _ => None,
        };
        if let Some((bpm, pos)) = beat {
            lock(&self.status).bpm = bpm;
            if let Some(f) = &self.on_beat {
                f(bpm, pos);
            }
        }
        let sent = self.client.send(msg);
        if sent {
            lock(&self.status).beats_sent += 1;
        }
        if let (Some(tr), Some((bpm, pos))) = (trace::get(), beat) {
            // handed to the OS2L writer thread (queued), not the socket write itself
            tr.record(trace::Rec {
                t_us: tr.now_us(),
                source: "os2l",
                event: "os2l_beat",
                deck: 0,
                bpm,
                pos,
                ref_us: trace::NONE,
                note: if sent { "" } else { "not_queued" },
            });
        }
    }

    /// Reads the light offset once and hands it to the translator (a negative one needs one extra 25 ms sample of
    /// lookahead so the send queue can hit the exact time); returns it in seconds.
    fn apply_offset(&mut self) -> f64 {
        let ms = self.offset_ms.load(Ordering::Relaxed).clamp(-1000, 1000);
        if let Some(tr) = trace::get().filter(|_| ms != self.traced_offset) {
            self.traced_offset = ms;
            tr.offset(ms);
        }
        self.translator.lead = if ms < 0 {
            -ms as f64 / 1000.0 + 0.025
        } else {
            0.0
        };
        self.translator.time_shift = ms as f64 / 1000.0;
        ms as f64 / 1000.0
    }

    /// SoundSwitch sends `subscribe` once per (re)connect: answer with the current value of every trigger,
    /// then wiggle the faders (see `Translator::wiggle`).
    fn on_incoming(&mut self, m: Message) {
        self.apply_offset();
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
        let offset = self.apply_offset();
        let deck = e
            .address
            .strip_prefix("/djay/turntable")
            .and_then(|r| r.split('/').next()?.parse().ok())
            .unwrap_or(0);
        if loaded.is_some() {
            self.delayed.clear_deck(deck); // no stale beats after an eject or a new load
        }
        if let Some(tr) = trace::get() {
            if let (1..=4, Some(Arg::F(v))) = (deck, e.args.first()) {
                if e.address.ends_with("/playback/bpm") {
                    self.djay_bpm[deck - 1] = *v as f64;
                    tr.record(trace::Rec {
                        t_us: tr.osc_us(e.t),
                        source: "osc",
                        event: "osc_bpm",
                        deck: deck as u8,
                        bpm: *v as f64,
                        pos: trace::NONE,
                        ref_us: trace::NONE,
                        note: "",
                    });
                }
            }
        }
        let outs = self.translator.handle(e.t, &e.address, &e.args);
        self.emit_at(outs, Some((e.t, deck, offset)));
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
        self.pending[deck - 1] = false;
        if !loaded {
            return; // the translator clears the path on eject
        }
        if !self.ready.load(Ordering::SeqCst) {
            self.pending[deck - 1] = true; // looked up once the library index is ready
            return;
        }
        self.begin_lookup(deck, gen, song);
    }

    fn start_pending_lookups(&mut self) {
        for deck in 1..=4 {
            if std::mem::take(&mut self.pending[deck - 1]) {
                if let Some(song) = self.loaded[deck - 1].clone() {
                    let gen = self.generation[deck - 1].load(Ordering::SeqCst);
                    self.begin_lookup(deck, gen, song);
                }
            }
        }
    }

    fn begin_lookup(&mut self, deck: usize, gen: u64, song: Song) {
        let gens = self.generation.clone();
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
        self.emit_at(outs, None);
    }

    /// `ev`: (arrival time, deck, offset in s) of the OSC event that produced `outs`; the offset is the one the
    /// translator used for this event, so lead and send delay agree.
    fn emit_at(&mut self, outs: Vec<Output>, ev: Option<(f64, usize, f64)>) {
        // Held back while preparing. Nothing is lost: every Changed is a `Subscribed` for a trigger that
        // `Translator::value` also answers, and SoundSwitch's `subscribe` on connect is answered from that state
        // (`snapshot` + `wiggle`), while `begin_lookup` re-sends the path and tag.
        let ready = self.ready.load(Ordering::SeqCst);
        for o in outs {
            if let (
                Some(tr),
                Output::Beat {
                    at,
                    msg: Message::Beat { pos, .. },
                },
                Some((t, deck, _)),
            ) = (trace::get(), &o, ev)
            {
                // t = arrival of the sample that showed the beat; ref = the interpolated beat time
                tr.record(trace::Rec {
                    t_us: tr.osc_us(t),
                    source: "osc",
                    event: "osc_beat",
                    deck: deck as u8,
                    bpm: self
                        .djay_bpm
                        .get(deck.wrapping_sub(1))
                        .copied()
                        .unwrap_or(f64::NAN),
                    pos: *pos,
                    ref_us: tr.osc_us(*at),
                    note: "",
                });
            }
            match o {
                Output::Beat { .. } | Output::Changed(_) if !ready => {}
                Output::Beat { at, msg } => match ev {
                    Some((t, deck, offset)) if offset != 0.0 || !self.delayed.0.is_empty() => {
                        let wait = (at + offset - t).max(0.0);
                        let due = Instant::now() + Duration::from_secs_f64(wait);
                        if wait == 0.0 && self.delayed.0.is_empty() {
                            self.send_beat(msg);
                        } else {
                            self.delayed.push(due, deck, msg);
                        }
                    }
                    _ => self.send_beat(msg),
                },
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

/// How long a lookup waits for the library index to finish building, polling this often (and noticing
/// a reload, eject or bridge stop, which bump the generation).
const INDEX_WAIT: Duration = Duration::from_secs(5);
const INDEX_POLL: Duration = Duration::from_millis(100);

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
    let mut last = Lookup::NoMatch;
    let (tries, started) = (tries.max(1), Instant::now());
    let mut i = 0;
    while i < tries {
        if !current() {
            return None;
        }
        last = r.resolve_detail(&s.title, &s.artist, s.duration);
        if let Lookup::Matched(p) | Lookup::Approximate(p) = &last {
            // still sent as djay stored it; the warning only explains a SoundSwitch that cannot load it
            if !r.exists(p) && current() {
                warn(status, format!("deck {deck}: track file not found on disk"));
            }
            return Some(p.clone());
        }
        // the library index is still being built: wait for it without using up a try
        if last == Lookup::Building && started.elapsed() < INDEX_WAIT {
            std::thread::sleep(INDEX_POLL);
            continue;
        }
        i += 1;
        if i < tries {
            std::thread::sleep(delay);
        }
    }
    if !current() {
        return None; // superseded by a reload or eject: its outcome is not news
    }
    let why = match last {
        Lookup::Ambiguous(n) => format!("ambiguous: {n} files share these tags"),
        Lookup::StreamingOnly => "streaming only (no local file)".into(),
        Lookup::Building => "library index still building".into(),
        _ => "no library match".into(),
    };
    warn(
        status,
        format!(
            "deck {deck}: {why} for \"{}\" by \"{}\" ({:.1} s)",
            s.title, s.artist, s.duration
        ),
    );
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

    struct Stub(Lookup);
    impl PathResolver for Stub {
        fn resolve(&self, _: &str, _: &str, _: f64) -> Option<String> {
            None
        }
        fn resolve_detail(&self, _: &str, _: &str, _: f64) -> Lookup {
            self.0.clone()
        }
    }

    #[test]
    fn the_index_wait_ends_promptly_when_superseded_or_stopped() {
        let gens: Arc<[AtomicU64; 4]> = Default::default();
        let (g, status) = (gens.clone(), Shared::default());
        let h = std::thread::spawn(move || {
            let r = Stub(Lookup::Building);
            lookup(&r, 1, &Song::default(), 5, Duration::ZERO, &status, &g, 0)
        });
        std::thread::sleep(Duration::from_millis(150));
        let t0 = Instant::now();
        gens[0].fetch_add(1, Ordering::SeqCst); // a new song, an eject or the bridge being dropped
        assert_eq!(h.join().unwrap(), None);
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    /// Building for the first calls, then a match: the wait does not use up tries.
    struct SoonReady(std::sync::atomic::AtomicUsize);
    impl PathResolver for SoonReady {
        fn resolve(&self, _: &str, _: &str, _: f64) -> Option<String> {
            None
        }
        fn resolve_detail(&self, _: &str, _: &str, _: f64) -> Lookup {
            if self.0.fetch_add(1, Ordering::SeqCst) < 3 {
                Lookup::Building
            } else {
                Lookup::Matched("/p/ready.mp3".into())
            }
        }
    }

    #[test]
    fn the_building_fallback_waits_without_using_tries() {
        let (gens, status) = (<[AtomicU64; 4]>::default(), Shared::default());
        let r = SoonReady(Default::default());
        let got = lookup(
            &r,
            1,
            &Song::default(),
            1,
            Duration::ZERO,
            &status,
            &gens,
            0,
        );
        assert_eq!(got.as_deref(), Some("/p/ready.mp3"));
        assert_eq!(r.0.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn a_missing_library_is_a_no_match_not_a_wait() {
        let (gens, status) = (<[AtomicU64; 4]>::default(), Shared::default());
        let r = crate::DjayLibrary::new("/nonexistent/library.db");
        let t0 = Instant::now();
        let got = lookup(
            &r,
            1,
            &Song::default(),
            3,
            Duration::from_millis(5),
            &status,
            &gens,
            0,
        );
        assert_eq!(got, None);
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert!(lock(&status).warning.contains("no library match"));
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
    fn delayed_releases_in_order_and_only_when_due() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let beat = |pos| Message::Beat {
            change: false,
            pos,
            bpm: 120.0,
            strength: 0.5,
        };
        let mut d = Delayed::default();
        assert!(d.pop_due(at(1000)).is_none() && d.next_due().is_none());
        d.push(at(200), 1, beat(1));
        d.push(at(150), 1, beat(2)); // due earlier but pushed later: must not overtake
        d.push(at(300), 2, beat(3));
        d.clear_deck(2);
        d.push(at(300), 1, beat(3));
        assert_eq!(d.next_due(), Some(at(200)));
        assert!(d.pop_due(at(199)).is_none());
        assert_eq!(d.pop_due(at(250)), Some(beat(1)));
        assert_eq!(d.pop_due(at(250)), Some(beat(2)));
        assert!(d.pop_due(at(250)).is_none());
        assert_eq!(d.pop_due(at(300)), Some(beat(3)));
        assert!(d.next_due().is_none());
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
