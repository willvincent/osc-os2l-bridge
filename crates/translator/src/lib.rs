//! djay Pro 6 OSC -> OS2L translator (pure logic, no I/O, no clock: callers pass the arrival time `t` in seconds).
//!
//! What the fixtures show (all of it checked against `tests/data/osc`):
//! * Position arrives at ~50 Hz as `time`, `bar`, `beat`, `phase`, `barPhase`, always in that order, so a
//!   sample is complete when `barPhase` arrives. `beat`/`phase` are redundant and ignored.
//! * `barPhase` is the beat position inside the bar (0..4) and `bar` counts bars from 1 at the first downbeat, so
//!   the song beat position is `g = (bar-1)*4 + barPhase`. Before the first downbeat (and on an empty deck)
//!   djay sends `bar = 0, barPhase = 0`, i.e. no usable position.
//! * `time` is TRACK time: `g` vs `time` stays at the track's own BPM (`song/bpm`) even while the tempo slider
//!   moves. `playback/bpm` is the current effective BPM (sent continuously during a tempo ride, and on sync).
//! * `time` is quantised (~5 ms) so single samples are noisy by a few ms.
//!
//! Derivations:
//! * `get_beatpos` = `g` (VirtualDJ: fractional beats; its `(elapsed - firstbeat) * bpm / 60` holds in the real
//!   exchange). Before the first downbeat it is `(time - firstbeat) * trackbpm / 60` (negative) once a first beat
//!   has been seen for the loaded track; otherwise 0.
//! * `get_firstbeat` (ms) = `time - g * 60 / trackbpm`, averaged over the first 100 samples. `trackbpm` is
//!   `song/bpm` when seen, else the slope of `g` vs `time` from the first sample (only after 1 s of baseline,
//!   so it is less exact: shortcut, see `track_bpm`). Confidence: high with `song/bpm` (stable to ~2 ms over a
//!   whole 230 s track in 14-sections), medium without it, and it assumes a constant beat grid.
//! * Beat clock: a beat is emitted when `g + offset` crosses an integer; its time `at` is linearly interpolated
//!   between the two samples' arrival times (error = arrival jitter, ~+-4 ms). `pos` is that integer (running count
//!   from the first downbeat). BPM in the message is `playback/bpm`, else the slope of the last 8 beat intervals,
//!   else the slope since the first sample, else the track BPM, else 120.
//! * Light offset: with `lead > 0` (seconds) beats are detected `lead` early, on `g + offset + lead * bpm / 60`, so the
//!   bridge can send a beat BEFORE the sample that shows it; `at` is still the predicted true beat time. Emitted
//!   beats are tracked in `last_pos` so a shrinking lead (BPM change) never repeats one. `time_shift` moves the
//!   reported `get_time`/`get_beatpos` by the same amount the lights are delayed.
//! * Seeks (time jumping faster than wall time, backwards, or a >250 ms gap in the stream) emit no beats for the
//!   jump, restart `pos` from the new song position and mark the next beat `change`. A loop wrap (jump back by the
//!   loop length while a loop is active) keeps `pos` counting instead (offset); VirtualDJ's choice is unknown.
//!
//! Section changes are internal `Output::Section` events: SoundSwitch's observed subscription has no section trigger.

use os2l::{Message, Value};
use std::collections::VecDeque;

/// One OSC argument. djay sends a single float or string.
#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    F(f32),
    S(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// `at` is the interpolated wall time (same clock as `t`) at which the beat happened.
    Beat { at: f64, msg: Message },
    /// A `subscribed` update because a value changed.
    Changed(Message),
    /// TrackSense section started on `deck` (1-based). Not an OS2L message.
    Section { deck: usize, name: String },
}

const STRENGTH: f64 = 0.5;
/// Triggers (after `deck N `) that are diffed after every message.
const DISCRETE: [&str; 8] = [
    "get_filepath",
    "get_text '%SOUNDSWITCH_ID'",
    "level",
    "get_firstbeat",
    "get_bpm",
    "play",
    "loop",
    "get_loop",
];
/// Sanity bounds for position values (seconds, bars); anything outside is dropped as malformed.
const MAX_TIME: f64 = 1.0e5;
const MAX_BAR: f64 = 1.0e5;
/// Largest song-position step (beats) between two samples that still counts as continuous playback.
const MAX_STEP: f64 = 2.0;
/// Gap in the position stream (s) that counts as a discontinuity.
const MAX_GAP: f64 = 0.25;

struct Prev {
    t: f64,
    time: f64,
    q: f64,
}

struct Deck {
    line: f64,
    playing: bool,
    bpm: f64,
    song_bpm: f64,
    path: String,
    /// SoundSwitch's `SOUNDSWITCH_ID` answer for the loaded track (empty: nothing loaded).
    ss_id: String,
    loop_on: bool,
    loop_in: f64,
    loop_out: f64,
    loop_beats: f64,
    section: String,
    time: f64,
    bar: f64,
    beatpos: f64,
    last_time: Option<f64>,
    prev: Option<Prev>,
    offset: f64,
    /// Highest beat number already emitted (lookahead can move the shifted position backwards).
    last_pos: Option<i64>,
    anchor: Option<(f64, f64, f64)>, // (t, time, g) of the first moving sample
    est_bpm: f64,                    // wall-clock slope from the anchor
    track_est: f64,                  // track-time slope from the anchor
    fb: Option<f64>,                 // ms
    fb_n: u32,
    last_move: f64,
    ignore_until: f64,
    ring: VecDeque<f64>, // recent beat times
    change: bool,
    last_bpm: f64,
    emitted: (f64, f64), // last (time ms, beatpos) sent as Changed
    last_emit: f64,
}

impl Deck {
    fn new(line: f64) -> Deck {
        Deck {
            line,
            playing: false,
            bpm: 0.0,
            song_bpm: 0.0,
            path: String::new(),
            ss_id: String::new(),
            loop_on: false,
            loop_in: 0.0,
            loop_out: -1.0,
            loop_beats: 32.0,
            section: String::new(),
            time: 0.0,
            bar: 0.0,
            beatpos: 0.0,
            last_time: None,
            prev: None,
            offset: 0.0,
            last_pos: None,
            anchor: None,
            est_bpm: 0.0,
            track_est: 0.0,
            fb: None,
            fb_n: 0,
            last_move: 0.0,
            ignore_until: 0.0,
            ring: VecDeque::new(),
            change: true,
            last_bpm: 0.0,
            emitted: (0.0, 0.0),
            last_emit: f64::NEG_INFINITY,
        }
    }

    /// shortcut: without `song/bpm` this is a slope over the time since the first sample (error shrinks with time);
    /// fine for starting the bridge mid-track since djay re-sends `song/bpm` on every load.
    fn track_bpm(&self) -> f64 {
        if self.song_bpm > 0.0 {
            self.song_bpm
        } else {
            self.track_est
        }
    }

    fn bpm_value(&self) -> f64 {
        if self.bpm > 0.0 {
            return self.bpm;
        }
        if self.ring.len() >= 3 {
            let span = self.ring[self.ring.len() - 1] - self.ring[0];
            return (6000.0 * (self.ring.len() - 1) as f64 / span).round() / 100.0;
        }
        if self.est_bpm > 0.0 {
            self.est_bpm
        } else if self.track_bpm() > 0.0 {
            self.track_bpm()
        } else {
            120.0
        }
    }

    /// `get_time` (ms) and `get_beatpos` as reported: `shift` seconds earlier than the playhead.
    fn position(&self, shift: f64) -> (f64, f64) {
        (
            ((self.time - shift).max(0.0) * 1000.0).round(),
            // a positive shift never reports before the start (a negative beatpos without it is real: pre-first-beat)
            match shift > 0.0 {
                true => (self.beatpos - shift * self.bpm_value() / 60.0).max(0.0),
                false => self.beatpos - shift * self.bpm_value() / 60.0,
            },
        )
    }

    fn value(&self, key: &str, shift: f64) -> Option<Value> {
        let on = |b: bool| Value::Str(if b { "on" } else { "off" }.into());
        Some(match key {
            "get_filepath" => Value::Str(self.path.clone()),
            "get_text '%SOUNDSWITCH_ID'" => Value::Str(self.ss_id.clone()),
            "level" => Value::Num(self.line),
            "get_time elapsed absolute" => Value::Num(self.position(shift).0),
            "get_beatpos" => Value::Num(self.position(shift).1),
            "get_firstbeat" => Value::Num(self.fb.map_or(0.0, f64::round)),
            "get_bpm" => Value::Num(self.bpm_value()),
            "play" => on(self.playing),
            "loop" => on(self.loop_on),
            "get_loop" => Value::Num(self.loop_beats),
            k if k.starts_with("loop_roll") => Value::Num(0.0),
            _ => return None,
        })
    }

    fn discrete(&self) -> Vec<Value> {
        DISCRETE
            .iter()
            .map(|k| self.value(k, 0.0).unwrap())
            .collect()
    }

    fn drop_clock(&mut self) {
        self.anchor = None;
        self.est_bpm = 0.0;
        self.ring.clear();
    }

    /// Process the position sample completed at wall time `t`; returns beats as (pos, at, bpm, change).
    fn sample(&mut self, t: f64, bar_phase: f64, lead: f64) -> Vec<(i64, f64, f64, bool)> {
        // Malformed UDP: ignore the sample entirely (state untouched).
        if !(t.is_finite()
            && (0.0..=MAX_TIME).contains(&self.time)
            && (0.0..=MAX_BAR).contains(&self.bar))
            || !(0.0..=4.0).contains(&bar_phase)
        {
            return vec![];
        }
        let time = self.time;
        let moved = self.last_time.is_some_and(|lt| (time - lt).abs() > 1e-4);
        if self.last_time.is_none() {
            self.last_move = t;
        }
        self.last_time = Some(time);
        if moved {
            self.last_move = t;
            if !self.playing && t >= self.ignore_until {
                self.playing = true;
            }
        } else if t - self.last_move > 0.2 {
            self.playing = false;
            self.change = true;
            self.drop_clock();
        }

        let tb = self.track_bpm();
        let g = if self.bar >= 1.0 {
            (self.bar - 1.0) * 4.0 + bar_phase
        } else if let (Some(fb), true) = (self.fb, tb > 0.0) {
            (time - fb / 1000.0) * tb / 60.0
        } else {
            self.prev = None;
            self.last_pos = None;
            self.beatpos = 0.0;
            return vec![];
        };
        self.beatpos = g;

        if self.bar >= 1.0 && tb > 0.0 {
            let x = (time - g * 60.0 / tb) * 1000.0;
            if self.song_bpm > 0.0 {
                if self.fb_n < 100 {
                    self.fb_n += 1;
                    self.fb = Some(self.fb.map_or(x, |f| f + (x - f) / self.fb_n as f64));
                }
            } else if match self.fb {
                Some(f) => (x - f).abs() > 5.0,
                None => true,
            } {
                self.fb = Some(x);
            }
        }
        if moved && self.anchor.is_none() {
            self.anchor = Some((t, time, g));
        }
        if let Some((at, atime, ag)) = self.anchor {
            if t - at >= 0.4 && g > ag {
                self.est_bpm = (g - ag) / (t - at) * 60.0;
            }
            if time - atime >= 1.0 && g > ag {
                self.track_est = (g - ag) / (time - atime) * 60.0;
            }
        }

        let mut q = g + self.offset;
        let lead_beats = lead * self.bpm_value() / 60.0;
        let mut out = vec![];
        if let Some(p) = &self.prev {
            let (dt, dtime) = (t - p.t, time - p.time);
            let wrap = dtime < -0.02
                && self.loop_on
                && self.loop_out > self.loop_in
                && tb > 0.0
                && (p.time - self.loop_out).abs() < 0.5
                && (time - self.loop_in).abs() < 0.5;
            if wrap {
                self.offset += (self.loop_out - self.loop_in) * tb / 60.0;
                q = g + self.offset;
                self.anchor = None;
            } else if dt <= 0.0
                || dt > MAX_GAP
                || dtime < -0.02
                || dtime > 2.0 * dt + 0.05
                || (q - p.q).abs() > MAX_STEP
            {
                self.offset = 0.0;
                self.last_pos = None;
                q = g;
                self.change = true;
                self.drop_clock();
            } else if q > p.q {
                // No `moved` test: g can advance while `time` is quantised flat; a real crossing must not be lost.
                let (pt, pq) = (p.t, p.q + lead_beats);
                // With lead, continue from the last emitted beat (not from this sample's shifted start) so a rising BPM
                // cannot skip beats and a falling one cannot repeat them. Lead 0 keeps the plain crossing test.
                let first = match self.last_pos {
                    Some(l) if lead > 0.0 => l + 1,
                    _ => pq.floor() as i64 + 1,
                };
                for k in (first..=(q + lead_beats).floor() as i64).take(4) {
                    // predicted true beat time: the shifted position crosses k `lead` before the beat
                    let at = pt + (k as f64 - pq) / (q + lead_beats - pq) * dt + lead;
                    self.ring.push_back(at);
                    if self.ring.len() > 9 {
                        self.ring.pop_front();
                    }
                    let bpm = self.bpm_value();
                    let change =
                        self.change || (self.last_bpm > 0.0 && (bpm - self.last_bpm).abs() > 2.0);
                    self.change = false;
                    self.last_bpm = bpm;
                    out.push((k, at, bpm, change));
                }
            }
        }
        let top = (q + lead_beats).floor() as i64;
        self.last_pos = Some(self.last_pos.map_or(top, |l| l.max(top)));
        self.prev = Some(Prev { t, time, q });
        out
    }
}

/// Loudness of deck `i` (0-based): line fader x its crossfader side (decks 1 and 3 on the 0.0 side), 0 unless playing.
pub fn deck_gain(i: usize, playing: bool, line: f64, crossfader: f64) -> f64 {
    let side = if i & 1 == 0 {
        2.0 * (1.0 - crossfader)
    } else {
        2.0 * crossfader
    };
    if playing {
        line * side.min(1.0)
    } else {
        0.0
    }
}

/// The deck that drives the beat clock (and the app's section lighting): the loudest one above 0.05, sticky to the
/// current driver within a 0.1 margin.
pub fn pick_driver(gains: &[f64], cur: Option<usize>) -> Option<usize> {
    let (mut best, mut best_gain) = (None, 0.05);
    for (i, &g) in gains.iter().enumerate() {
        if g > best_gain {
            best = Some(i);
            best_gain = g;
        }
    }
    match cur.and_then(|c| gains.get(c).map(|&g| (c, g))) {
        Some((c, g)) if g > 0.05 && best_gain <= g + 0.1 => Some(c),
        _ => best,
    }
}

pub struct Translator {
    num_decks: usize,
    decks: Vec<Deck>,
    crossfader: f64,
    driver: Option<usize>,
    /// Minimum seconds between `get_time`/`get_beatpos` updates per deck (SoundSwitch asks for 25 Hz).
    pub position_interval: f64,
    /// Seconds (>= 0) to detect beats ahead of the position stream (see the module docs); `at` stays the true time.
    pub lead: f64,
    /// Seconds subtracted from the reported `get_time`/`get_beatpos` (positive = lights delayed).
    pub time_shift: f64,
}

fn num(args: &[Arg]) -> Option<f64> {
    match args.first() {
        Some(Arg::F(v)) if v.is_finite() => Some(*v as f64),
        _ => None,
    }
}

fn text(args: &[Arg]) -> String {
    match args.first() {
        Some(Arg::S(s)) => s.clone(),
        _ => String::new(),
    }
}

fn changed(trigger: String, value: Value) -> Output {
    Output::Changed(Message::Subscribed { trigger, value })
}

impl Translator {
    /// `num_decks` (1..=4) limits which decks are followed; the crossfader is assumed to put decks 1 and 3 on
    /// the 0.0 side and 2 and 4 on the 1.0 side, and faders to start at their defaults (djay sends no state dump).
    pub fn new(num_decks: usize) -> Translator {
        Translator {
            num_decks: num_decks.clamp(1, 4),
            decks: (0..4).map(|_| Deck::new(1.0)).collect(),
            crossfader: 0.5,
            driver: None,
            position_interval: 0.04,
            lead: 0.0,
            time_shift: 0.0,
        }
    }

    /// The bridge supplies the path found in djay's library database. Returns the resulting `Changed`.
    pub fn set_filepath(&mut self, deck: usize, path: &str) -> Vec<Output> {
        match self.decks.get_mut(deck.wrapping_sub(1)) {
            Some(d) if d.path != path => {
                d.path = path.to_string();
                vec![changed(
                    format!("deck {} get_filepath", deck),
                    Value::Str(path.to_string()),
                )]
            }
            _ => vec![],
        }
    }

    /// The bridge supplies the `SOUNDSWITCH_ID` answer for the deck's track (verbatim tag value, or the nil id
    /// for a loaded track without one). Returns the resulting `Changed`.
    pub fn set_soundswitch_id(&mut self, deck: usize, id: &str) -> Vec<Output> {
        match self.decks.get_mut(deck.wrapping_sub(1)) {
            Some(d) if d.ss_id != id => {
                d.ss_id = id.to_string();
                vec![changed(
                    format!("deck {} get_text '%SOUNDSWITCH_ID'", deck),
                    Value::Str(id.to_string()),
                )]
            }
            _ => vec![],
        }
    }

    /// Current value of a requested trigger, or None for one we do not know.
    fn value(&self, trigger: &str) -> Option<Value> {
        if trigger == "crossfader" {
            return Some(Value::Num(self.crossfader));
        }
        let (n, key) = trigger.strip_prefix("deck ")?.split_once(' ')?;
        let n: usize = n.parse().ok()?;
        self.decks
            .get(n.checked_sub(1)?)?
            .value(key, self.time_shift)
    }

    /// Initial `Subscribed` for every requested trigger we know (unknown ones are skipped).
    pub fn snapshot(&self, triggers: &[String]) -> Vec<Message> {
        triggers
            .iter()
            .filter_map(|t| {
                self.value(t).map(|value| Message::Subscribed {
                    trigger: t.clone(),
                    value,
                })
            })
            .collect()
    }

    /// For each requested deck level (followed decks only) and the crossfader: a value 0.02 off, then the current
    /// one. SoundSwitch ignores a fader until it has seen it change, and djay only sends faders when they move.
    pub fn wiggle(&self, triggers: &[String]) -> Vec<Message> {
        let mut out = vec![];
        for t in triggers {
            let followed = t == "crossfader"
                || t.strip_prefix("deck ")
                    .and_then(|r| r.strip_suffix(" level"))
                    .and_then(|n| n.parse::<usize>().ok())
                    .is_some_and(|n| (1..=self.num_decks).contains(&n));
            if let (true, Some(Value::Num(v))) = (followed, self.value(t)) {
                let off = if v >= 0.02 { v - 0.02 } else { v + 0.02 };
                for v in [off, v] {
                    out.push(Message::Subscribed {
                        trigger: t.clone(),
                        value: Value::Num(v),
                    });
                }
            }
        }
        out
    }

    /// Deck that drives `Beat` (see `pick_driver`).
    fn audible(&mut self) -> Option<usize> {
        let gains: Vec<f64> = self.decks[..self.num_decks]
            .iter()
            .enumerate()
            .map(|(i, d)| deck_gain(i, d.playing, d.line, self.crossfader))
            .collect();
        self.driver = pick_driver(&gains, self.driver);
        self.driver
    }

    pub fn handle(&mut self, t: f64, address: &str, args: &[Arg]) -> Vec<Output> {
        let mut out = vec![];
        let parts: Vec<&str> = address.split('/').collect();
        let deck_no = |s: &str| {
            s.strip_prefix("turntable")
                .and_then(|n| n.parse::<usize>().ok())
        };
        let (n, key) = match (parts.get(1), parts.get(2), parts.get(3)) {
            (Some(&"djay"), Some(&"mixer"), Some(&"crossfader")) => {
                if let Some(v) = num(args) {
                    if v != self.crossfader {
                        self.crossfader = v;
                        out.push(changed("crossfader".into(), Value::Num(v)));
                    }
                }
                return out;
            }
            (Some(&"djay"), Some(&"mixer"), Some(d)) if parts.get(4) == Some(&"lineFader") => {
                match deck_no(d) {
                    Some(n) => (n, "lineFader".to_string()),
                    None => return out,
                }
            }
            (Some(&"djay"), Some(d), Some(_)) => match deck_no(d) {
                Some(n) => (n, parts[3..].join("/")),
                None => return out,
            },
            _ => return out,
        };
        if n < 1 || n > self.num_decks {
            return out;
        }
        let i = n - 1;
        let before = self.decks[i].discrete();
        let mut beats = vec![];
        let mut pos = false;
        {
            let d = &mut self.decks[i];
            let v = num(args);
            match (key.as_str(), v) {
                ("lineFader", Some(v)) => d.line = v,
                ("playback/time", Some(v)) => d.time = v,
                ("playback/bar", Some(v)) => d.bar = v,
                ("playback/barPhase", Some(v)) => {
                    beats = d.sample(t, v, self.lead.max(0.0));
                    pos = true;
                }
                ("playback/playing", Some(v)) => {
                    d.playing = v > 0.5;
                    if d.playing {
                        d.last_move = t;
                    } else {
                        d.ignore_until = t + 0.3;
                    }
                }
                ("playback/bpm", Some(v)) => d.bpm = v.max(0.0),
                ("song/bpm", Some(v)) => d.song_bpm = v.max(0.0),
                ("song/loaded", Some(v)) => {
                    // Path lifetime: kept across a load (1.0) so a `set_filepath` that lands before this message
                    // is not lost; cleared on eject (0.0). (The bridge itself clears it on each new load.)
                    let (line, playing, path, id) = (
                        d.line,
                        d.playing,
                        std::mem::take(&mut d.path),
                        std::mem::take(&mut d.ss_id),
                    );
                    *d = Deck::new(line);
                    if v > 0.5 {
                        d.playing = playing;
                        d.path = path;
                        d.ss_id = id;
                    }
                }
                ("loop/active", Some(v)) => d.loop_on = v > 0.5,
                ("loop/inTime", Some(v)) => d.loop_in = v,
                ("loop/outTime", Some(v)) => d.loop_out = v,
                ("loop/beats", None) => {
                    if let Ok(b) = text(args).trim().parse::<f64>() {
                        d.loop_beats = b;
                    }
                }
                ("playback/segment/type", None) => {
                    let s = text(args);
                    if s != d.section {
                        d.section = s.clone();
                        if !s.is_empty() {
                            out.push(Output::Section { deck: n, name: s });
                        }
                    }
                }
                _ => {}
            }
        }
        if !beats.is_empty() && self.audible() == Some(i) {
            for (p, at, bpm, change) in beats {
                let msg = Message::Beat {
                    change,
                    pos: p,
                    bpm,
                    strength: STRENGTH,
                };
                out.push(Output::Beat { at, msg });
            }
        }
        let d = &mut self.decks[i];
        for ((k, b), a) in DISCRETE.iter().zip(before).zip(d.discrete()) {
            if b != a {
                out.push(changed(format!("deck {} {}", n, k), a));
            }
        }
        let cur = d.position(self.time_shift);
        if pos && cur != d.emitted && t - d.last_emit >= self.position_interval - 1e-9 {
            d.emitted = cur;
            d.last_emit = t;
            out.push(changed(
                format!("deck {} get_time elapsed absolute", n),
                Value::Num(cur.0),
            ));
            out.push(changed(
                format!("deck {} get_beatpos", n),
                Value::Num(cur.1),
            ));
        }
        out
    }
}
