//! Timing trace for comparing djay's OSC beats, the OS2L beats sent and the MIDI clock (tools/trace-report reads it).
//! Off unless `OSC_OS2L_TRACE=/path/file.csv` is set when the app (or the CLI, live) starts; `init` reads it once.
//! Recording never blocks: a `Copy` record goes into a bounded channel with `try_send` (dropped and counted when
//! full) and a writer thread formats it. The writer polls instead of blocking on `recv`, so a sender never has to
//! wake it (no lock, no syscall on the clock thread).
//!
//! CSV: `t_us,source,event,deck,bpm,pos,ref_us,note`; times are microseconds since the trace started (monotonic).
//! `# light_offset_ms=N t_us=T` and `# dropped=N` are comment lines.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// One row; `NONE` marks an empty integer column, a non-finite or non-positive `bpm` an empty bpm.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rec {
    pub t_us: i64,
    pub source: &'static str,
    pub event: &'static str,
    /// 0 = none.
    pub deck: u8,
    pub bpm: f64,
    pub pos: i64,
    pub ref_us: i64,
    pub note: &'static str,
}

pub const NONE: i64 = i64::MIN;

pub struct Trace {
    start: Instant,
    tx: SyncSender<Rec>,
    drops: AtomicU64,
    /// The OSC reader's start (what `Event::t` counts from), in us since `start`.
    osc_base: AtomicI64,
}

static TRACE: OnceLock<Option<Trace>> = OnceLock::new();

/// Reads `OSC_OS2L_TRACE` once and starts the writer if it is set; later calls change nothing.
pub fn init() -> Option<&'static Trace> {
    TRACE
        .get_or_init(|| {
            let path = std::env::var_os("OSC_OS2L_TRACE").filter(|p| !p.is_empty())?;
            match File::create(&path) {
                Ok(f) => {
                    eprintln!("trace: writing {}", path.to_string_lossy());
                    Some(Trace::start(Box::new(f), 8192))
                }
                Err(e) => {
                    eprintln!("trace: cannot create {}: {e}", path.to_string_lossy());
                    None
                }
            }
        })
        .as_ref()
}

/// The trace, if `init` started one (one atomic load when off).
pub fn get() -> Option<&'static Trace> {
    TRACE.get().and_then(Option::as_ref)
}

impl Trace {
    fn start(out: Box<dyn Write + Send>, cap: usize) -> Trace {
        let (tx, rx) = mpsc::sync_channel(cap);
        let t = Trace {
            start: Instant::now(),
            tx,
            drops: AtomicU64::new(0),
            osc_base: AtomicI64::new(0),
        };
        std::thread::spawn(move || writer(rx, out, || get().map_or(0, |t| t.drops())));
        t
    }

    pub fn us(&self, at: Instant) -> i64 {
        match at.checked_duration_since(self.start) {
            Some(d) => d.as_micros() as i64,
            None => -(self.start.duration_since(at).as_micros() as i64),
        }
    }

    pub fn now_us(&self) -> i64 {
        self.us(Instant::now())
    }

    /// `Event::t` (seconds since the OSC reader started) in trace microseconds.
    pub fn osc_us(&self, t: f64) -> i64 {
        self.osc_base.load(Ordering::Relaxed) + (t * 1e6) as i64
    }

    /// The `Instant` the OSC reader counts `Event::t` from.
    pub fn set_osc_epoch(&self, at: Instant) {
        self.osc_base.store(self.us(at), Ordering::Relaxed);
    }

    pub fn record(&self, r: Rec) {
        if self.tx.try_send(r).is_err() {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A `light_offset_ms` comment line (`pos` = ms).
    pub fn offset(&self, ms: i32) {
        self.record(Rec {
            t_us: self.now_us(),
            source: "bridge",
            event: "light_offset_ms",
            deck: 0,
            bpm: f64::NAN,
            pos: ms.into(),
            ref_us: NONE,
            note: "",
        });
    }

    pub fn drops(&self) -> u64 {
        self.drops.load(Ordering::Relaxed)
    }
}

fn line(r: &Rec) -> String {
    if r.event == "light_offset_ms" {
        return format!("# light_offset_ms={} t_us={}\n", r.pos, r.t_us);
    }
    let int = |v: i64| {
        if v == NONE {
            String::new()
        } else {
            v.to_string()
        }
    };
    let deck = if r.deck == 0 {
        String::new()
    } else {
        r.deck.to_string()
    };
    let bpm = if r.bpm.is_finite() && r.bpm > 0.0 {
        format!("{:.3}", r.bpm)
    } else {
        String::new()
    };
    format!(
        "{},{},{},{deck},{bpm},{},{},{}\n",
        r.t_us,
        r.source,
        r.event,
        int(r.pos),
        int(r.ref_us),
        r.note
    )
}

fn writer(rx: Receiver<Rec>, out: Box<dyn Write + Send>, drops: impl Fn() -> u64) {
    let mut w = BufWriter::new(out);
    let _ = w.write_all(
        b"# osc-os2l-bridge trace v1: times in us since the trace started (monotonic)\n",
    );
    let _ = w.write_all(b"t_us,source,event,deck,bpm,pos,ref_us,note\n");
    let mut seen = 0;
    loop {
        loop {
            match rx.try_recv() {
                Ok(r) => {
                    let _ = w.write_all(line(&r).as_bytes());
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let _ = w.flush();
                    return;
                }
            }
        }
        let d = drops();
        if d != seen {
            seen = d;
            let _ = writeln!(w, "# dropped={d}");
        }
        let _ = w.flush(); // the process may end at any time: keep the file current
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn rec(t_us: i64) -> Rec {
        Rec {
            t_us,
            source: "os2l",
            event: "os2l_beat",
            deck: 0,
            bpm: 124.0,
            pos: 7,
            ref_us: NONE,
            note: "",
        }
    }

    #[test]
    fn a_full_channel_drops_and_counts_without_blocking() {
        let (tx, _rx) = mpsc::sync_channel(2); // nobody reads
        let t = Trace {
            start: Instant::now(),
            tx,
            drops: AtomicU64::new(0),
            osc_base: AtomicI64::new(0),
        };
        let t0 = Instant::now();
        for i in 0..1000 {
            t.record(rec(i));
        }
        assert!(t0.elapsed() < Duration::from_millis(100));
        assert_eq!(t.drops(), 998);
    }

    #[test]
    fn rows_and_comments_are_written() {
        let buf = Buf::default();
        let (tx, rx) = mpsc::sync_channel(8);
        tx.send(rec(1500)).unwrap();
        tx.send(Rec {
            event: "light_offset_ms",
            pos: -40,
            ..rec(2)
        })
        .unwrap();
        tx.send(Rec {
            source: "midi",
            event: "midi_tick0",
            deck: 1,
            bpm: 0.0,
            ref_us: 1490,
            note: "lag",
            ..rec(3)
        })
        .unwrap();
        drop(tx);
        writer(rx, Box::new(buf.clone()), || 0);
        let s = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let rows: Vec<&str> = s.lines().skip(2).collect();
        assert_eq!(
            rows,
            [
                "1500,os2l,os2l_beat,,124.000,7,,",
                "# light_offset_ms=-40 t_us=2",
                "3,midi,midi_tick0,1,,7,1490,lag"
            ]
        );
    }
}
