//! MIDI clock monitor: one live status line for what a clock receiver would see.
//!
//! Ctrl-C: std has no signal handling and we take no extra crates, so the process just dies and the
//! status line stays on screen (the shell prompt then starts on the next line after you press Enter).

use midir::{Ignore, MidiInput};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TICKS_PER_BEAT: usize = 24;
const NO_CLOCK_US: u64 = 1_000_000;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Transport {
    Unknown,
    Running,
    Stopped,
}

#[derive(Default)]
pub struct Monitor {
    pub ticks: u64,
    /// Tick intervals in microseconds (midir timestamps), newest last; at most 4 beats.
    intervals: VecDeque<u64>,
    last_tick_ts: Option<u64>,
    last_tick_now: Option<u64>,
    pub transport: Option<Transport>,
    transport_now: Option<u64>,
    pub spp: Option<u16>,
    pub other: u64,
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

/// Song Position Pointer: 0xF2 lsb msb, 7 bits each, in 16th notes.
pub fn decode_spp(lsb: u8, msb: u8) -> u16 {
    ((msb as u16 & 0x7F) << 7) | (lsb as u16 & 0x7F)
}

impl Monitor {
    /// `ts` is the midir timestamp (us, arbitrary origin, used for intervals); `now` is our own
    /// monotonic clock in us (used for "x s ago").
    pub fn feed(&mut self, ts: u64, now: u64, msg: &[u8]) {
        match msg {
            [0xF8] => {
                self.ticks += 1;
                if let Some(prev) = self.last_tick_ts {
                    if self.intervals.len() == 4 * TICKS_PER_BEAT {
                        self.intervals.pop_front();
                    }
                    self.intervals.push_back(ts.saturating_sub(prev));
                }
                self.last_tick_ts = Some(ts);
                self.last_tick_now = Some(now);
            }
            [0xFA] | [0xFB] => self.set_transport(Transport::Running, now),
            [0xFC] => self.set_transport(Transport::Stopped, now),
            [0xF2, lsb, msb] => self.spp = Some(decode_spp(*lsb, *msb)),
            _ => self.other += 1,
        }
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

    pub fn render(&self, now: u64) -> String {
        let iv: Vec<u64> = self.intervals.iter().copied().collect();
        let mut parts = Vec::new();
        if self.last_tick_now.is_none() {
            parts.push("waiting for clock".to_string());
        } else if let Some(d) = self.no_clock_for(now) {
            parts.push(format!("NO CLOCK (last {:.1} s ago)", d as f64 / 1e6));
        } else if let Some(s) = interval_stats(&iv, TICKS_PER_BEAT) {
            let slow = interval_stats(&iv, 4 * TICKS_PER_BEAT)
                .map(|l| format!(" (4b {:.1})", l.bpm))
                .unwrap_or_default();
            parts.push(format!("{:.1} BPM{}", s.bpm, slow));
            parts.push(format!("sd {:.1} max {:.1} ms", s.sd_ms, s.max_dev_ms));
        } else {
            parts.push("measuring...".to_string());
        }
        parts.push(format!("ticks {} (beat {})", self.ticks, self.ticks / TICKS_PER_BEAT as u64));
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
            parts.push(format!("SPP {} (beat {}, bar {})", v, v / 4, v / 16 + 1));
        }
        if self.other > 0 {
            parts.push(format!("other {}", self.other));
        }
        parts.join(" | ")
    }
}

const HELP: &str = "midi-clock-monitor: show the MIDI clock arriving on a MIDI input, as a receiver sees it.

USAGE:
  midi-clock-monitor --list                 list MIDI input ports and exit
  midi-clock-monitor [--port SUBSTR|INDEX]  listen on that input (case-insensitive name part, or index)
  midi-clock-monitor --virtual [NAME]       create a virtual input port (default \"MIDI Clock Monitor\"); macOS/Linux only

With exactly one input present, --port is optional. Stop with Ctrl-C.";

fn list(midi_in: &MidiInput) {
    for (i, p) in midi_in.ports().iter().enumerate() {
        println!("{}: {}", i, midi_in.port_name(p).unwrap_or_default());
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut midi_in = MidiInput::new("midi-clock-monitor").map_err(|e| e.to_string())?;
    midi_in.ignore(Ignore::None); // deliver clock, transport, SPP, sysex, active sensing
    let (mut port, mut virt, mut do_list) = (None, None, false);
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" => return Ok(println!("{HELP}")),
            "--list" => do_list = true,
            "--port" => port = Some(it.next().ok_or("--port needs a value")?.clone()),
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

    let state = Arc::new(Mutex::new(Monitor::default()));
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
    loop {
        let line = state.lock().unwrap().render(start.elapsed().as_micros() as u64);
        let _ = write!(out, "\r{line}\x1b[K");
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
        assert!(m.render(1_000_000 + 100 * 20_833).contains("120.0 BPM (4b 120.0)"));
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
        m.feed(0, 0, &[0x90, 60, 100]);
        assert_eq!(m.other, 1);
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
}
