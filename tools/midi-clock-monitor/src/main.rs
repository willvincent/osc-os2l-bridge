//! MIDI clock monitor: a live status block (or one line with --oneline) for what a clock receiver would see.
//!
//! Ctrl-C: std has no signal handling and we take no extra crates, so the process just dies and the
//! status line stays on screen (the shell prompt then starts on the next line after you press Enter).

use midir::{Ignore, MidiInput};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TICKS_PER_BEAT: usize = 24;
/// The lock BPM averages this many ticks (16 beats).
const LOCK_TICKS: usize = 16 * TICKS_PER_BEAT;
/// Below this many intervals (4 beats) the lock column shows `-`; up to LOCK_TICKS it shows `~value`.
const LOCK_MIN_TICKS: usize = 4 * TICKS_PER_BEAT;
/// Acquire: the 384-tick mean must stay within +-0.25 BPM (a 0.5 BPM-wide band) for 2 s of tick time.
const LOCK_ACQ_BAND: f64 = 0.25;
const LOCK_ACQ_US: u64 = 2_000_000;
/// Fallback: a source whose mean never sits that still (a wobbly deck) locks anyway, on the last 2 s's
/// mean, after 8 s of trying. Longer than the 384-tick mean takes (about 7.6 s at 126 BPM) to settle
/// after a tempo change, so the fallback never averages a mean that is still sliding.
const LOCK_ACQ_TIMEOUT_US: u64 = 8_000_000;
/// A new lock within this of a whole BPM snaps to it (DJ tempos are usually round: 125.93 -> 126.0).
const LOCK_SNAP: f64 = 0.15;
/// Hold: the lock stays put while the mean is within 0.4 BPM of it (hysteresis, tolerates the wobble).
const LOCK_HOLD: f64 = 0.4;
/// Re-lock: only after the mean has been further than LOCK_HOLD away for 2 s (a real tempo change).
const LOCK_RELOCK_US: u64 = 2_000_000;
const NO_CLOCK_US: u64 = 1_000_000;
const DEFAULT_WINDOW_S: u64 = 5;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Transport {
    Unknown,
    Running,
    Stopped,
}

/// The most recent note or CC message (channel 0-based), for the status line.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum LastMsg {
    NoteOn { ch: u8, note: u8, vel: u8 },
    NoteOff { ch: u8, note: u8 },
    Cc { ch: u8, cc: u8, val: u8 },
}

impl std::fmt::Display for LastMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match *self {
            LastMsg::NoteOn { ch, note, vel } => write!(f, "note on {note} vel{vel} ch{}", ch + 1),
            LastMsg::NoteOff { ch, note } => write!(f, "note off {note} ch{}", ch + 1),
            LastMsg::Cc { ch, cc, val } => write!(f, "CC {cc}={val} ch{}", ch + 1),
        }
    }
}

/// A held tempo: follows the raw 384-tick mean only when the tempo really changes (like a PLL lock).
#[derive(Default)]
struct LockTracker {
    locked: Option<f64>,
    /// While acquiring: when this attempt began, and the last ~2 s of (tick ts, mean).
    since: u64,
    win: VecDeque<(u64, f64)>,
    /// While locked: since when the mean has been outside the hold band.
    out_since: Option<u64>,
}

impl LockTracker {
    /// `e` is the full 384-tick mean BPM at tick time `ts`; call once per tick once 384 intervals exist.
    fn update(&mut self, ts: u64, e: f64) {
        if let Some(l) = self.locked {
            if (e - l).abs() <= LOCK_HOLD {
                self.out_since = None;
                return;
            }
            let s = *self.out_since.get_or_insert(ts);
            if ts.saturating_sub(s) < LOCK_RELOCK_US {
                return;
            }
            *self = LockTracker::default(); // a real tempo change: acquire again
        }
        if self.win.is_empty() {
            self.since = ts;
        }
        self.win.push_back((ts, e));
        // keep the shortest window that still spans LOCK_ACQ_US
        while self.win.get(1).is_some_and(|&(t, _)| ts.saturating_sub(t) >= LOCK_ACQ_US) {
            self.win.pop_front();
        }
        if ts.saturating_sub(self.win[0].0) < LOCK_ACQ_US {
            return;
        }
        let (lo, hi) = self.win.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &(_, b)| (lo.min(b), hi.max(b)));
        if hi - lo <= 2.0 * LOCK_ACQ_BAND || ts.saturating_sub(self.since) >= LOCK_ACQ_TIMEOUT_US {
            let mean = self.win.iter().map(|&(_, b)| b).sum::<f64>() / self.win.len() as f64;
            let near = mean.round();
            self.locked = Some(if (mean - near).abs() <= LOCK_SNAP { near } else { (mean * 10.0).round() / 10.0 });
            self.win.clear();
            self.out_since = None;
        }
    }
}

#[derive(Default)]
pub struct Monitor {
    pub ticks: u64,
    /// Tick intervals in microseconds (midir timestamps), newest last; at most LOCK_TICKS (16 beats).
    intervals: VecDeque<u64>,
    last_tick_ts: Option<u64>,
    last_tick_now: Option<u64>,
    pub transport: Option<Transport>,
    transport_now: Option<u64>,
    pub spp: Option<u16>,
    pub notes: u64,
    pub ccs: u64,
    last: Option<LastMsg>,
    pub other: u64,
    last_other: u8,
    /// Rolling-range window in us of tick time; 0 means the default (so `Monitor::default()` works).
    window_us: u64,
    /// (tick timestamp us, 24-tick BPM) for each tick inside the window.
    bpm_hist: VecDeque<(u64, f64)>,
    lock: LockTracker,
}

pub struct Stats {
    pub bpm: f64,
    pub sd_ms: f64,
    pub max_dev_ms: f64,
}

/// BPM, stdev and max |deviation| of the last `n` intervals (microseconds). None until `n` exist.
pub fn interval_stats(intervals: &[u64], n: usize) -> Option<Stats> {
    if intervals.len() < n || n == 0 {
        return None;
    }
    let w = &intervals[intervals.len() - n..];
    let m = w.iter().sum::<u64>() as f64 / n as f64;
    let var = w.iter().map(|&x| (x as f64 - m).powi(2)).sum::<f64>() / n as f64;
    let max_dev = w.iter().map(|&x| (x as f64 - m).abs()).fold(0.0, f64::max);
    Some(Stats {
        bpm: 60e6 / (TICKS_PER_BEAT as f64 * m),
        sd_ms: var.sqrt() / 1000.0,
        max_dev_ms: max_dev / 1000.0,
    })
}

/// Held lock tempo `126.0`; `~126.0` (the running mean) while acquiring; `-` before LOCK_MIN_TICKS.
fn fmt_lock(iv: &[u64], held: Option<f64>) -> String {
    match (held, interval_stats(iv, iv.len().min(LOCK_TICKS)).filter(|_| iv.len() >= LOCK_MIN_TICKS)) {
        (Some(l), _) => format!("{l:.1}"),
        (None, Some(s)) => format!("~{:.1}", s.bpm),
        (None, None) => "-".to_string(),
    }
}

/// Song Position Pointer: 0xF2 lsb msb, 7 bits each, in 16th notes.
pub fn decode_spp(lsb: u8, msb: u8) -> u16 {
    ((msb as u16 & 0x7F) << 7) | (lsb as u16 & 0x7F)
}

impl Monitor {
    pub fn with_window(secs: u64) -> Self {
        Monitor { window_us: secs * 1_000_000, ..Default::default() }
    }

    fn window_s(&self) -> u64 {
        if self.window_us == 0 { DEFAULT_WINDOW_S } else { self.window_us / 1_000_000 }
    }

    /// (min, max) BPM over the window; None until a full 24-tick figure exists.
    pub fn bpm_range(&self) -> Option<(f64, f64)> {
        let mut it = self.bpm_hist.iter().map(|&(_, b)| b);
        let first = it.next()?;
        Some(it.fold((first, first), |(lo, hi), b| (lo.min(b), hi.max(b))))
    }

    /// `ts` is the midir timestamp (us, arbitrary origin, used for intervals); `now` is our own
    /// monotonic clock in us (used for "x s ago").
    pub fn feed(&mut self, ts: u64, now: u64, msg: &[u8]) {
        match msg {
            [0xF8] => {
                self.ticks += 1;
                if let Some(prev) = self.last_tick_ts {
                    if ts.saturating_sub(prev) > NO_CLOCK_US {
                        // Clock gap: the old tempo history says nothing about what comes next, and the gap is not a tick interval.
                        self.reset_history();
                    } else {
                        if self.intervals.len() == LOCK_TICKS {
                            self.intervals.pop_front();
                        }
                        self.intervals.push_back(ts.saturating_sub(prev));
                        if let Some(s) = interval_stats(self.intervals.make_contiguous(), TICKS_PER_BEAT) {
                            self.bpm_hist.push_back((ts, s.bpm));
                        }
                        if self.intervals.len() == LOCK_TICKS {
                            if let Some(s) = interval_stats(self.intervals.make_contiguous(), LOCK_TICKS) {
                                self.lock.update(ts, s.bpm);
                            }
                        }
                        let window = self.window_s() * 1_000_000;
                        while self.bpm_hist.front().is_some_and(|&(t, _)| t + window < ts) {
                            self.bpm_hist.pop_front();
                        }
                    }
                }
                self.last_tick_ts = Some(ts);
                self.last_tick_now = Some(now);
            }
            [0xFA] => {
                // Start: a new run, so the tempo history starts afresh.
                self.reset_history();
                self.set_transport(Transport::Running, now);
            }
            [0xFB] => self.set_transport(Transport::Running, now),
            [0xFC] => self.set_transport(Transport::Stopped, now),
            [0xF2, lsb, msb] => self.spp = Some(decode_spp(*lsb, *msb)),
            // midir delivers whole messages, so no running status to handle. Note on with velocity 0 is note off.
            [st @ 0x80..=0x9F, note, vel] => {
                let ch = st & 0x0F;
                self.notes += 1;
                self.last = Some(if *st >= 0x90 && *vel > 0 {
                    LastMsg::NoteOn { ch, note: *note, vel: *vel }
                } else {
                    LastMsg::NoteOff { ch, note: *note }
                });
            }
            [st @ 0xB0..=0xBF, cc, val] => {
                self.ccs += 1;
                self.last = Some(LastMsg::Cc { ch: st & 0x0F, cc: *cc, val: *val });
            }
            _ => {
                self.other += 1;
                self.last_other = msg.first().copied().unwrap_or(0);
            }
        }
    }

    fn reset_history(&mut self) {
        self.intervals.clear();
        self.bpm_hist.clear();
        self.lock = LockTracker::default();
    }

    fn set_transport(&mut self, t: Transport, now: u64) {
        self.transport = Some(t);
        self.transport_now = Some(now);
    }

    pub fn state(&self) -> Transport {
        self.transport.unwrap_or(Transport::Unknown)
    }

    /// Microseconds since the last tick when that is over 1 s; None while clock flows or before any tick.
    pub fn no_clock_for(&self, now: u64) -> Option<u64> {
        self.last_tick_now.map(|t| now.saturating_sub(t)).filter(|&d| d > NO_CLOCK_US)
    }

    /// The 4-line block (BPM, jitter, transport, messages); always 4 lines so it can be redrawn in place.
    pub fn render_lines(&self, now: u64) -> Vec<String> {
        let iv: Vec<u64> = self.intervals.iter().copied().collect();
        let stats = interval_stats(&iv, TICKS_PER_BEAT);
        let mut l1 = match (&stats, self.last_tick_now) {
            (_, None) => "BPM  waiting for clock".to_string(),
            (None, _) => "BPM  measuring...".to_string(),
            (Some(s), _) => {
                let mut l = format!("BPM  {:.1}", s.bpm);
                if let Some((lo, hi)) = self.bpm_range() {
                    l += &format!("  range {:.1}-{:.1} /{}s", lo, hi, self.window_s());
                }
                if let Some(b) = interval_stats(&iv, 4 * TICKS_PER_BEAT) {
                    l += &format!("   4-beat {:.1}", b.bpm);
                }
                l += &format!("   lock {}", fmt_lock(&iv, self.lock.locked));
                l
            }
        };
        if let Some(d) = self.no_clock_for(now) {
            l1 += &format!("   NO CLOCK {:.1}s", d as f64 / 1e6); // short: the block must stay under 80 columns
        }
        let jit = stats.map_or("-".to_string(), |s| format!("sd {:.1} ms  max {:.1} ms", s.sd_ms, s.max_dev_ms));
        let l2 = format!("Jitter  {jit}   ticks {} (beat {})", self.ticks, self.ticks / TICKS_PER_BEAT as u64);
        let state = match self.state() {
            Transport::Running => "RUNNING",
            Transport::Stopped => "STOPPED",
            Transport::Unknown if self.ticks > 0 => "clock only",
            Transport::Unknown => "UNKNOWN",
        };
        let since = self.transport_now.map_or(String::new(), |t| format!(" {:.1}s", now.saturating_sub(t) as f64 / 1e6));
        let spp = self.spp.map_or("-".to_string(), |v| format!("{} (bar {})", v, v / 16 + 1));
        let l3 = format!("Transport  {state}{since}   SPP {spp}");
        let other = if self.other > 0 { format!("{} (0x{:02X})", self.other, self.last_other) } else { "0".into() };
        let last = self.last.map_or("-".to_string(), |l| l.to_string());
        let l4 = format!("Messages  notes {}  cc {}  other {other}   last: {last}", self.notes, self.ccs);
        vec![l1, l2, l3, l4]
    }

    /// One status line; if it is over 100 columns, drop sd/max first, then the 4-beat and lock BPM.
    pub fn render(&self, now: u64) -> String {
        let full = self.render_with(now, true, true);
        if full.len() <= 100 {
            return full;
        }
        let no_sd = self.render_with(now, false, true);
        if no_sd.len() <= 100 {
            return no_sd;
        }
        self.render_with(now, false, false)
    }

    fn render_with(&self, now: u64, with_sd: bool, with_4b: bool) -> String {
        let iv: Vec<u64> = self.intervals.iter().copied().collect();
        let mut parts = Vec::new();
        // On silence the last BPM and range stay on screen (frozen at the last tick) next to NO CLOCK.
        let nc = |p: &mut Vec<String>| {
            if let Some(d) = self.no_clock_for(now) {
                p.push(format!("NO CLOCK (last {:.1} s ago)", d as f64 / 1e6));
            }
        };
        if self.last_tick_now.is_none() {
            parts.push("waiting for clock".to_string());
        } else if let Some(s) = interval_stats(&iv, TICKS_PER_BEAT) {
            let slow = interval_stats(&iv, 4 * TICKS_PER_BEAT)
                .filter(|_| with_4b)
                .map(|l| format!(" (4b {:.1} lock {})", l.bpm, fmt_lock(&iv, self.lock.locked)))
                .unwrap_or_default();
            let range = self
                .bpm_range()
                .map(|(lo, hi)| format!(" [{:.1}-{:.1} /{}s]", lo, hi, self.window_s()))
                .unwrap_or_default();
            parts.push(format!("{:.1} BPM{}{}", s.bpm, range, slow));
            nc(&mut parts);
            if with_sd {
                parts.push(format!("sd {:.1} max {:.1} ms", s.sd_ms, s.max_dev_ms));
            }
        } else {
            parts.push("measuring...".to_string());
            nc(&mut parts);
        }
        parts.push(format!("ticks {}", self.ticks));
        let state = match self.state() {
            Transport::Running => "RUNNING",
            Transport::Stopped => "STOPPED",
            Transport::Unknown if self.ticks > 0 => "clock only",
            Transport::Unknown => "UNKNOWN",
        };
        match self.transport_now {
            Some(t) => parts.push(format!("{} {:.1}s", state, now.saturating_sub(t) as f64 / 1e6)),
            None => parts.push(state.to_string()),
        }
        if let Some(v) = self.spp {
            parts.push(format!("SPP {} (bar {})", v, v / 16 + 1));
        }
        if let Some(l) = self.last {
            parts.push(format!("notes {} cc {}", self.notes, self.ccs));
            parts.push(format!("last: {l}"));
        }
        if self.other > 0 {
            parts.push(format!("other {} (0x{:02X})", self.other, self.last_other));
        }
        parts.join(" | ")
    }
}

const HELP: &str = "midi-clock-monitor: show the MIDI clock arriving on a MIDI input, as a receiver sees it.

USAGE:
  midi-clock-monitor --list                 list MIDI input ports and exit
  midi-clock-monitor [--port SUBSTR|INDEX]  listen on that input (case-insensitive name part, or index)
  midi-clock-monitor --virtual [NAME]       create a virtual input port (default \"MIDI Clock Monitor\"); macOS/Linux only
  midi-clock-monitor --oneline              one status line instead of the 4-line block (for logs / narrow terminals)
  midi-clock-monitor --window SECONDS       rolling BPM range window, 1-60 (default 5): shows [min-max /5s]

BPM line: 24-tick BPM, its range, 4-beat average, and lock: a held tempo (like 126.0) that only changes when
the tempo really changes; `~126.0` while it settles (16-beat average), `-` before 4 beats.

With exactly one input present, --port is optional. Stop with Ctrl-C.

The default display is a 4-line block redrawn in place (BPM, Jitter, Transport, Messages); it needs a terminal at least 80 columns wide.
Notes and CCs are counted and the latest is shown (last: CC 102=64 ch1); other messages show as other N.";

fn list(midi_in: &MidiInput) {
    for (i, p) in midi_in.ports().iter().enumerate() {
        println!("{}: {}", i, midi_in.port_name(p).unwrap_or_default());
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut midi_in = MidiInput::new("midi-clock-monitor").map_err(|e| e.to_string())?;
    midi_in.ignore(Ignore::None); // deliver clock, transport, SPP, sysex, active sensing
    let (mut port, mut virt, mut do_list, mut window, mut oneline) = (None, None, false, DEFAULT_WINDOW_S, false);
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" => return Ok(println!("{HELP}")),
            "--list" => do_list = true,
            "--oneline" => oneline = true,
            "--port" => port = Some(it.next().ok_or("--port needs a value")?.clone()),
            "--window" => {
                let v = it.next().ok_or("--window needs a value")?;
                window = v.parse().ok().filter(|w| (1..=60).contains(w)).ok_or("--window must be a whole number of seconds, 1-60")?;
            }
            "--virtual" => {
                let name = it.next_if(|n| !n.starts_with("--")).cloned();
                virt = Some(name.unwrap_or_else(|| "MIDI Clock Monitor".into()));
            }
            other => return Err(format!("unknown argument {other:?} (see --help)")),
        }
    }
    if do_list {
        return Ok(list(&midi_in));
    }

    let state = Arc::new(Mutex::new(Monitor::with_window(window)));
    let start = Instant::now();
    let st = Arc::clone(&state);
    let cb = move |ts: u64, msg: &[u8], _: &mut ()| {
        let now = start.elapsed().as_micros() as u64;
        st.lock().unwrap().feed(ts, now, msg);
    };

    // The connection must stay alive for the whole run.
    let _conn = if let Some(name) = virt {
        #[cfg(not(windows))]
        {
            use midir::ext::VirtualInput;
            let c = midi_in.create_virtual(&name, cb, ()).map_err(|e| e.to_string())?;
            eprintln!("Virtual input \"{name}\" created. Pick it as the MIDI output in the sender.");
            c
        }
        #[cfg(windows)]
        {
            let _ = (name, cb);
            return Err("--virtual is not supported on Windows (use loopMIDI and --port)".into());
        }
    } else {
        let ports = midi_in.ports();
        let p = match &port {
            Some(s) => match s.parse::<usize>() {
                Ok(i) => ports.get(i),
                Err(_) => {
                    let q = s.to_lowercase();
                    ports.iter().find(|p| midi_in.port_name(p).is_ok_and(|n| n.to_lowercase().contains(&q)))
                }
            }
            .ok_or_else(|| format!("no MIDI input matches {s:?} (try --list)"))?,
            None if ports.len() == 1 => &ports[0],
            None => {
                list(&midi_in);
                return Err(if ports.is_empty() {
                    "no MIDI inputs found".into()
                } else {
                    "several MIDI inputs: choose one with --port".into()
                });
            }
        };
        let name = midi_in.port_name(p).unwrap_or_default();
        eprintln!("Listening on \"{name}\"");
        midi_in.connect(p, "midi-clock-monitor", cb, ()).map_err(|e| e.to_string())?
    };

    let mut out = std::io::stdout();
    let mut first = true;
    loop {
        let now = start.elapsed().as_micros() as u64;
        if oneline {
            let line = state.lock().unwrap().render(now);
            let _ = write!(out, "\r{line}\x1b[K");
        } else {
            let lines = state.lock().unwrap().render_lines(now);
            let mut frame = String::new();
            if !first {
                frame += &format!("\x1b[{}A", lines.len());
            }
            for l in &lines {
                frame += &format!("\r{l}\x1b[K\n");
            }
            first = false;
            let _ = out.write_all(frame.as_bytes());
        }
        let _ = out.flush();
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_ticks(m: &mut Monitor, ivs: &[u64]) {
        let mut t = 1_000_000;
        m.feed(t, t, &[0xF8]);
        for &i in ivs {
            t += i;
            m.feed(t, t, &[0xF8]);
        }
    }

    #[test]
    fn steady_120_bpm() {
        let mut m = Monitor::default();
        feed_ticks(&mut m, &[20_833; 100]); // 500000/24 us
        let iv: Vec<u64> = m.intervals.iter().copied().collect();
        let s = interval_stats(&iv, 24).unwrap();
        assert!((s.bpm - 120.0).abs() < 0.05, "{}", s.bpm);
        assert!(s.sd_ms < 1e-9 && s.max_dev_ms < 1e-9);
        assert!(m.render(1_000_000 + 100 * 20_833).contains("120.0 BPM [120.0-120.0 /5s] (4b 120.0 lock ~120.0)"));
    }

    #[test]
    fn known_stdev() {
        // alternating 19 ms / 21 ms: mean 20 ms, sd 1 ms, max dev 1 ms, 60/(24*0.02) = 125 BPM
        let iv: Vec<u64> = (0..24).map(|i| if i % 2 == 0 { 19_000 } else { 21_000 }).collect();
        let s = interval_stats(&iv, 24).unwrap();
        assert!((s.bpm - 125.0).abs() < 1e-9);
        assert!((s.sd_ms - 1.0).abs() < 1e-9 && (s.max_dev_ms - 1.0).abs() < 1e-9);
        assert!(interval_stats(&iv[..10], 24).is_none());
    }

    fn range_of(m: &Monitor) -> (f64, f64) {
        m.bpm_range().unwrap()
    }

    #[test]
    fn range_steady_and_step() {
        let mut m = Monitor::default();
        assert!(m.bpm_range().is_none());
        feed_ticks(&mut m, &[20_833; 100]);
        let (lo, hi) = range_of(&m);
        assert!((lo - 120.0).abs() < 0.05 && (hi - 120.0).abs() < 0.05, "{lo} {hi}");
        // 126 BPM = 19841 us/tick; continue the same stream with the faster tempo
        for i in 0..100 {
            m.feed(1_000_000 + 100 * 20_833 + (i + 1) * 19_841, 0, &[0xF8]);
        }
        let (lo, hi) = range_of(&m);
        assert!((lo - 120.0).abs() < 0.05 && (hi - 126.0).abs() < 0.05, "{lo} {hi}");
    }

    #[test]
    fn range_samples_expire() {
        let mut m = Monitor::with_window(2);
        feed_ticks(&mut m, &[20_833; 200]); // ~4.2 s at 120
        let mut t = 1_000_000 + 200 * 20_833;
        for _ in 0..200 {
            t += 19_841; // 126 BPM for ~4 s, longer than the 2 s window
            m.feed(t, t, &[0xF8]);
        }
        let (lo, hi) = range_of(&m);
        assert!((hi - 126.0).abs() < 0.05 && lo > 125.0, "{lo} {hi}");
        assert!(m.render(t).contains("/2s]"));
    }

    #[test]
    fn stop_and_silence_keep_last_values_then_new_run_resets() {
        let mut m = Monitor::default();
        feed_ticks(&mut m, &[20_833; 100]);
        let t = 1_000_000 + 100 * 20_833;
        m.feed(t, t, &[0xFC]);
        let frozen = m.render(t + 30_000_000); // far beyond any window: nothing expires without ticks
        assert!(frozen.contains("120.0 BPM [120.0-120.0 /5s]") && frozen.contains("NO CLOCK") && frozen.contains("STOPPED"), "{frozen}");
        // clock resumes at 126 BPM after the gap: fresh range, nothing from the old run
        let t2 = t + 3_000_000;
        m.feed(t2, t2, &[0xF8]);
        assert!(m.bpm_range().is_none());
        for i in 1..=30 {
            m.feed(t2 + i * 19_841, 0, &[0xF8]);
        }
        let (lo, hi) = range_of(&m);
        assert!((lo - 126.0).abs() < 0.05 && (hi - 126.0).abs() < 0.05, "{lo} {hi}");
        // Start also begins a fresh range
        m.feed(0, 0, &[0xFA]);
        assert!(m.bpm_range().is_none());
    }

    fn lock_of(m: &Monitor) -> String {
        let l = m.render_lines(m.last_tick_now.unwrap_or(0))[0].clone();
        l.split("lock ").nth(1).unwrap_or("").split_whitespace().next().unwrap_or("").to_string()
    }

    #[test]
    fn lock_dash_then_tilde_then_held_stop_and_reset() {
        let mut m = Monitor::default();
        feed_ticks(&mut m, &[20_161; 95]); // 124 BPM; 95 intervals: under 4 beats
        assert_eq!(lock_of(&m), "-");
        let mut t = 1_000_000 + 95 * 20_161;
        t += 20_161;
        m.feed(t, t, &[0xF8]);
        assert_eq!(lock_of(&m), "~124.0");
        for _ in 0..(384 + 90 - 96) {
            t += 20_161;
            m.feed(t, t, &[0xF8]); // 384 intervals reached, but the mean has not been still for 2 s yet
        }
        assert_eq!(lock_of(&m), "~124.0");
        for _ in 0..10 {
            t += 20_161;
            m.feed(t, t, &[0xF8]);
        }
        assert_eq!(lock_of(&m), "124.0");
        assert!(m.render(t).contains("(4b 124.0 lock 124.0)"));
        // frozen on stop and silence
        m.feed(t, t, &[0xFC]);
        let l = m.render_lines(t + 5_000_000);
        assert!(l[0].contains("lock 124.0") && l[0].ends_with("NO CLOCK 5.0s") && l.iter().all(|s| s.len() < 80), "{l:?}");
        // a gap resets
        t += 3_000_000;
        m.feed(t, t, &[0xF8]);
        for _ in 0..90 {
            t += 20_161;
            m.feed(t, t, &[0xF8]);
        }
        assert_eq!(lock_of(&m), "-");
        // Start resets a held lock too
        for _ in 0..500 {
            t += 20_161;
            m.feed(t, t, &[0xF8]);
        }
        assert_eq!(lock_of(&m), "124.0");
        m.feed(t, t, &[0xFA]);
        assert_eq!(lock_of(&m), ""); // back to "measuring...", no lock shown
    }

    /// Feed `ticks` means (e(k) for k in 0..ticks, one per 19841 us) and return the lock after each.
    fn run_lock(tr: &mut LockTracker, k0: u64, ticks: u64, e: impl Fn(u64) -> f64) -> Vec<Option<f64>> {
        (k0..k0 + ticks)
            .map(|k| {
                tr.update(k * 19_841, e(k));
                tr.locked
            })
            .collect()
    }

    #[test]
    fn lock_holds_through_wobble() {
        let mut tr = LockTracker::default();
        // +-1.5 BPM wobble on the mean (period 17 ticks): too wide to acquire quickly, so the fallback locks
        let h = run_lock(&mut tr, 0, 6000, |k| 126.0 + 1.5 * (k as f64 * std::f64::consts::TAU / 17.0).sin());
        let first = h.iter().position(|l| l.is_some()).expect("never locked");
        assert!(first > 400 && first < 600, "{first}"); // 8 s = about 403 ticks
        assert!(h[first..].iter().all(|&l| l == Some(126.0)), "lock moved");
    }

    #[test]
    fn lock_snaps_and_ignores_small_noise() {
        let mut tr = LockTracker::default();
        // centre 125.93: rounds to 125.9 but snaps to 126.0; noise must not flip it between the two
        let h = run_lock(&mut tr, 0, 4000, |k| 125.93 + 0.1 * (k as f64 * 0.37).sin() + 0.05 * (k as f64 * 1.3).cos());
        let mut seen: Vec<f64> = h.iter().flatten().copied().collect();
        seen.dedup();
        assert_eq!(seen, vec![126.0]);
    }

    #[test]
    fn lock_relocks_after_tempo_step_not_instantly() {
        let mut tr = LockTracker::default();
        let h = run_lock(&mut tr, 0, 600, |_| 126.0);
        assert_eq!(h[599], Some(126.0));
        // 126 -> 130 as the 384-tick mean slides over 384 ticks
        let h = run_lock(&mut tr, 600, 1200, |k| 126.0 + 4.0 * ((k - 600) as f64 / 384.0).min(1.0));
        assert_eq!(h[100], Some(126.0)); // out of the hold band, but not for 2 s yet
        let drop = h.iter().position(|l| l.is_none()).expect("never dropped the old lock");
        assert!(drop > 100 + 38 - 40 && drop < 300, "{drop}"); // about 38 + 101 ticks
        let relock = h.iter().position(|&l| l == Some(130.0)).expect("never re-locked at 130");
        assert!(relock > 384 && relock < 1000, "{relock}"); // not before the mean has finished moving
        assert!(h[relock..].iter().all(|&l| l == Some(130.0)));
    }

    #[test]
    fn spp_decode() {
        assert_eq!(decode_spp(0x20, 0x00), 32);
        assert_eq!(decode_spp(0x00, 0x01), 128);
        assert_eq!(decode_spp(0x7F, 0x7F), 16383);
        let mut m = Monitor::default();
        m.feed(0, 0, &[0xF2, 0x01, 0x02]);
        assert_eq!(m.spp, Some(257));
    }

    #[test]
    fn transport_states() {
        let mut m = Monitor::default();
        assert_eq!(m.state(), Transport::Unknown);
        m.feed(0, 0, &[0xF8]);
        assert!(m.render(0).contains("clock only"));
        m.feed(0, 0, &[0xFA]);
        assert_eq!(m.state(), Transport::Running);
        m.feed(0, 0, &[0xFC]);
        assert_eq!(m.state(), Transport::Stopped);
        m.feed(0, 0, &[0xFB]);
        assert_eq!(m.state(), Transport::Running);
        assert_eq!((m.notes, m.ccs, m.other), (0, 0, 0));
        assert!(!m.render(0).contains("notes"));
    }

    #[test]
    fn notes_cc_and_other() {
        let mut m = Monitor::default();
        m.feed(0, 0, &[0x90, 3, 127]);
        assert_eq!(m.last, Some(LastMsg::NoteOn { ch: 0, note: 3, vel: 127 }));
        assert!(m.render(0).contains("notes 1 cc 0 | last: note on 3 vel127 ch1"));
        m.feed(0, 0, &[0x92, 3, 0]); // velocity 0 is note off
        assert_eq!(m.last, Some(LastMsg::NoteOff { ch: 2, note: 3 }));
        m.feed(0, 0, &[0x80, 4, 64]);
        assert!(m.render(0).contains("last: note off 4 ch1"));
        m.feed(0, 0, &[0xB0, 102, 64]);
        assert!(m.render(0).contains("notes 3 cc 1 | last: CC 102=64 ch1"));
        assert_eq!(m.other, 0);
        m.feed(0, 0, &[0xE0, 0, 64]); // pitch bend
        m.feed(0, 0, &[0xFE]);
        m.feed(0, 0, &[0x90, 1]); // truncated
        assert_eq!(m.other, 3);
        let r = m.render(0);
        assert!(r.contains("other 3 (0x90)") && r.contains("notes 3 cc 1"), "{r}");
    }

    #[test]
    fn clock_unaffected_by_notes_and_long_line_drops_sd() {
        let mut m = Monitor::default();
        m.feed(0, 0, &[0xFA]);
        feed_ticks(&mut m, &[20_833; 100]);
        let t = 1_000_000 + 100 * 20_833;
        m.feed(t, t, &[0xB0, 102, 64]);
        m.feed(t, t, &[0xF2, 0x7F, 0x7F]);
        m.feed(t, t, &[0x90, 60, 100]);
        assert_eq!(m.ticks, 101);
        let r = m.render(t);
        assert!(!r.contains("sd ") && !r.contains("4b") && r.contains("RUNNING") && r.contains("last: note on 60"), "{r}");
    }

    #[test]
    fn no_clock() {
        let mut m = Monitor::default();
        assert!(m.no_clock_for(10_000_000).is_none()); // never saw a tick
        m.feed(0, 5_000_000, &[0xF8]);
        assert!(m.no_clock_for(5_900_000).is_none());
        assert_eq!(m.no_clock_for(8_200_000), Some(3_200_000));
        assert!(m.render(8_200_000).contains("NO CLOCK (last 3.2 s ago)"));
    }

    #[test]
    fn lines_steady_stopped_no_clock_and_messages() {
        let mut m = Monitor::default();
        let l = m.render_lines(0);
        assert_eq!(l.len(), 4);
        assert_eq!(l[0], "BPM  waiting for clock");
        assert_eq!(l[1], "Jitter  -   ticks 0 (beat 0)");
        assert_eq!(l[2], "Transport  UNKNOWN   SPP -");
        assert_eq!(l[3], "Messages  notes 0  cc 0  other 0   last: -");
        m.feed(0, 0, &[0xFA]);
        feed_ticks(&mut m, &[20_833; 100]);
        let t = 1_000_000 + 100 * 20_833;
        m.feed(t, t, &[0xF2, 0x04, 0x00]);
        let l = m.render_lines(t);
        assert_eq!(l[0], "BPM  120.0  range 120.0-120.0 /5s   4-beat 120.0   lock ~120.0");
        assert_eq!(l[1], "Jitter  sd 0.0 ms  max 0.0 ms   ticks 101 (beat 4)");
        assert!(l[2].starts_with("Transport  RUNNING ") && l[2].ends_with("   SPP 4 (bar 1)"), "{}", l[2]);
        m.feed(t, t, &[0x80, 69, 0]);
        m.feed(t, t, &[0xB0, 1, 2]);
        m.feed(t, t, &[0xFE]);
        assert_eq!(m.render_lines(t)[3], "Messages  notes 1  cc 1  other 1 (0xFE)   last: CC 1=2 ch1");
        m.feed(t, t, &[0xFC]);
        let l = m.render_lines(t + 3_200_000);
        assert!(l[0].starts_with("BPM  120.0  range 120.0-120.0 /5s") && l[0].ends_with("NO CLOCK 3.2s"), "{}", l[0]);
        assert!(l[2].starts_with("Transport  STOPPED 3.2s"), "{}", l[2]);
        assert!(l.iter().all(|s| s.len() < 80), "{l:?}");
    }
}
