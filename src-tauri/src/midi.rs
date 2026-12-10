//! MIDI output for section lighting: one virtual CoreMIDI port, CC and note messages (channel 1, plus the override note on channel 2).
//!
//! The port belongs to the app-wide `Hub`, not to the bridge: it exists whenever the feature is on, so the section table
//! applies live whether or not the bridge runs.

use crate::settings::{OutputChoice, SectionCfg, Settings};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const PORT_NAME: &str = "OSC to OS2L Bridge";
/// Group 1-4 intensity. CC 102-105 are undefined in the MIDI spec, so they collide with nothing.
pub const GROUP_CC: [u8; 4] = [102, 103, 104, 105];
/// SoundSwitch's "Override Scripted Tracks" button learns notes only. Channel 1 notes are all autoloops, so it is
/// note 0 on MIDI channel 2 (0-based 1), pressed momentarily like a bank.
pub const OVERRIDE_NOTE: u8 = 0;
pub const OVERRIDE_CH: u8 = 1;

/// Autoloops per bank. Note N on channel 1 is SoundSwitch autoloop N (0-127): bank k (1-4) owns notes
/// 32*(k-1) ..= 32*(k-1)+31.
const BANK_SIZE: u8 = 32;

/// xorshift64*: enough randomness for picking an autoloop, no crate needed.
pub struct Rng(u64);

impl Rng {
    pub fn seeded(seed: u64) -> Rng {
        Rng(seed | 1) // xorshift must not start at 0
    }

    fn from_clock() -> Rng {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        Rng::seeded(nanos ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    /// A value in `0..n` (`n` > 0); the modulo bias is negligible for n <= 32.
    pub fn next(&mut self, n: u8) -> u8 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        ((self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % u64::from(n)) as u8
    }
}

pub trait MidiSink {
    /// Control change on channel 1.
    fn cc(&mut self, cc: u8, value: u8);
    /// Note on (velocity 127) or note off on 0-based channel `ch`.
    fn note(&mut self, ch: u8, note: u8, on: bool);
    /// A momentary button press: note on, then note off.
    fn press(&mut self, ch: u8, note: u8) {
        self.note(ch, note, true);
        self.note(ch, note, false);
    }
    /// One raw MIDI message, written as one contiguous send (a real-time byte, or a 3-byte Song Position Pointer).
    fn bytes(&mut self, b: &[u8]);
    /// One MIDI Clock tick (the single byte 0xF8).
    fn clock(&mut self) {
        self.bytes(&[0xF8]);
    }
}

/// MIDI Clock ticks per beat (quarter note).
const CLOCK_PPQN: u32 = 24;

/// One message of the clock/transport stream. Active Sensing (0xFE), System Reset (0xFF) and Song Select (0xF3)
/// are deliberately not sent: they are not part of clock/transport.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Out {
    /// 0xF8, 24 per quarter note.
    Tick,
    /// 0xFA: play from the beginning of the song.
    Start,
    /// 0xFB: resume from the current position.
    Continue,
    /// 0xFC.
    Stop,
    /// 0xF2 lsb msb: the position to resume from, in MIDI beats (sixteenths, 0..=16383).
    Spp(u16),
}

impl Out {
    fn write(self, sink: &mut Sink) {
        match self {
            Out::Tick => sink.clock(),
            Out::Start => sink.bytes(&[0xFA]),
            Out::Continue => sink.bytes(&[0xFB]),
            Out::Stop => sink.bytes(&[0xFC]),
            Out::Spp(v) => sink.bytes(&[0xF2, (v & 0x7F) as u8, (v >> 7) as u8]),
        }
    }
}

/// Song Position Pointer for a beat `pos` (quarter notes): sixteenths, wrapping at 14 bits.
fn spp_of(pos: i64) -> u16 {
    pos.wrapping_mul(4).rem_euclid(16384) as u16
}

/// The clock settings the clock thread reads (mirrored in atomics so the thread never takes the state lock for them).
#[derive(Clone, Copy, Default)]
struct Opts {
    transport: bool,
    free_run: bool,
}

/// A run of ticks on an absolute grid: tick `k` (0-23 within its beat) is due at `at`, the following ones every
/// `iv` seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Grid {
    at: Instant,
    k: u32,
    iv: f64,
    /// Ticks still to send (None = endless, free-run).
    left: Option<u32>,
    /// The spacing from the next beat boundary (tick 0) on, if a beat set one; else `rep + trim`: the reported tempo's,
    /// smoothed, plus what the loop learnt the beats really run at.
    next: Option<f64>,
    rep: f64,
    trim: f64,
}

impl Grid {
    fn new(at: Instant, bpm: f64, left: Option<u32>) -> Grid {
        Grid {
            at,
            k: 0,
            iv: 60.0 / bpm / f64::from(CLOCK_PPQN),
            left,
            rep: 60.0 / bpm / f64::from(CLOCK_PPQN),
            trim: 0.0,
            next: None,
        }
    }

    fn secs(&self, n: u64) -> Duration {
        let s = self.iv * n as f64;
        // A bad spacing must never panic the clock thread: out-of-range clamps to 0..=1e6 s.
        Duration::from_secs_f64(if s.is_finite() { s.clamp(0.0, 1e6) } else { 0.0 })
    }

    fn done(&self) -> bool {
        self.left == Some(0)
    }

    /// Skips ticks already overdue at `now` down to the latest one (no burst after a stall).
    fn skip(&mut self, now: Instant) {
        let m = (now.saturating_duration_since(self.at).as_secs_f64() / self.iv) as u64;
        // A finished run stays put: its `at` is when the next beat was due.
        let m = self.left.map_or(m, |l| m.min(u64::from(l)));
        if m > 0 {
            self.at += self.secs(m);
            let k = self.k;
            self.k = ((u64::from(self.k) + m) % u64::from(CLOCK_PPQN)) as u32;
            self.left = self.left.map(|l| l.saturating_sub(m.min(u64::from(u32::MAX)) as u32));
            if self.k <= k || m >= u64::from(CLOCK_PPQN) {
                self.boundary();
            }
        }
    }

    /// A beat boundary was crossed: the spacing a beat set for this one, else the tempo's.
    fn boundary(&mut self) {
        self.iv = self.next.take().unwrap_or(self.rep + self.trim);
    }

    /// The tick due at `at` has been sent.
    fn advance(&mut self) {
        self.at += self.secs(1);
        self.k = (self.k + 1) % CLOCK_PPQN;
        self.left = self.left.map(|l| l.saturating_sub(1));
        if self.k == 0 {
            self.boundary();
        }
    }

    /// Follows a beat that arrived at `now` and wants its tick 0 at `target` (phase-locked loop): keeps the phase
    /// and corrects `PLL_GAIN` of the error over the next beat's ticks, so arrival jitter never steps the ticks.
    /// `period` is the beat length in s; `bounded` = the run ends a beat after this one; `jump` = not the beat after
    /// the last one (a seek): correct all of the error at once. False if the beat is more than a quarter beat off:
    /// re-anchor instead.
    fn follow(&mut self, now: Instant, target: Instant, period: f64, bounded: bool, jump: bool) -> bool {
        let mut gain = if jump { 1.0 } else { PLL_GAIN };
        if self.done() && self.at < now {
            // The run ended before this beat came (later than the lag): resume from now rather than skip the
            // overdue ticks, and take the whole error out over this beat.
            self.at = now;
            gain = 1.0;
        }
        let secs = |a: Instant, b: Instant| {
            a.checked_duration_since(b)
                .map_or_else(|| -b.duration_since(a).as_secs_f64(), |d| d.as_secs_f64())
        };
        let ppqn = i64::from(CLOCK_PPQN);
        // Boundaries (tick 0) lie j0 + 24m ticks from `at`; pick the one nearest the target.
        let j0 = (ppqn - i64::from(self.k)) % ppqn;
        let off = secs(target, self.at) / self.iv;
        let j = j0 + ppqn * ((off - j0 as f64) / ppqn as f64).round() as i64;
        let e = (off - j as f64) * self.iv;
        if e.abs() > period / 4.0 {
            return false;
        }
        // The tempo: the reported one smoothed (it may be a noisy estimate), afresh on a jump.
        let rep = period / ppqn as f64;
        if (rep - self.rep).abs() > 0.02 * self.rep {
            (self.rep, self.trim) = (rep, 0.0);
        } else {
            self.rep += TEMPO_SMOOTH * (rep - self.rep);
        }
        if gain < 1.0 {
            // A steady error means the beats run at another tempo than reported: learn it (integral term).
            self.trim += PLL_TRIM * e / ppqn as f64;
        }
        // The boundary after this one lands a beat later plus the correction, spread over that beat's ticks (from
        // the boundary on, or from now if it already passed).
        let beat = (self.rep + self.trim) * ppqn as f64 + gain * e;
        let n = (j + ppqn).max(1);
        if j > 0 {
            self.next = Some(beat / ppqn as f64);
        } else {
            // A beat much shorter than the |j| ticks already past would make the spacing negative: re-anchor.
            let iv = (j as f64 * self.iv + beat) / n as f64;
            if !(iv > 0.0 && iv.is_finite()) {
                return false;
            }
            self.iv = iv;
            self.next = None;
        }
        self.left = bounded.then_some(n as u32);
        true
    }
}

/// How late the bounded clock (no free-run) runs behind the beats it is given, so a beat that arrives a little late
/// (OSC sampling: up to ~20 ms) is in before the ticks reach it; otherwise they would pause for it.
const CLOCK_LAG: Duration = Duration::from_millis(25);
/// Share of a beat's phase error the tick grid corrects over the following beat.
const PLL_GAIN: f64 = 0.08;
/// Share of a beat's phase error taken as a tempo error (integral term; ζ ≈ 0.6 with PLL_GAIN).
const PLL_TRIM: f64 = 0.005;
/// Share of a change in reported tempo (under 2%) taken per beat.
const TEMPO_SMOOTH: f64 = 0.5;

/// What the clock thread does at a deadline.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Due {
    Tick,
    Stop,
}

/// How long after the expected next beat the stream counts as ended: a quarter beat, at least 50 ms.
fn silence_margin(iv: f64) -> Duration {
    Duration::from_secs_f64((iv * 6.0).max(0.05))
}

/// The tick grid, and (with transport) what the receiver has been told. Pure: the clock thread feeds it `Instant`s.
#[derive(Default)]
struct Sched {
    grid: Option<Grid>,
    /// `pos` of the last beat.
    pos: Option<i64>,
    /// Start/Continue sent and no Stop since.
    running: bool,
    /// Free-run: the driving deck isn't playing.
    stopped: bool,
    /// Transport messages to send before the next tick (which is tick 0 of the beat that caused them).
    pre: Vec<Out>,
}

impl Sched {
    /// The driving deck's beat `pos` happened at `at` at `bpm`.
    fn on_beat(&mut self, at: Instant, bpm: f64, pos: i64, o: Opts) {
        if !(bpm.is_finite() && bpm > 0.0) {
            self.grid = None;
            return;
        }
        // Keeps the grid arithmetic (tick counts, spacings) in a sane range.
        let bpm = bpm.clamp(1.0, 1000.0);
        if !self.pre.is_empty() {
            // The previous beat's transport never went out. The receiver is still running only if that began
            // with a Stop; and forgetting `pos` makes this beat a fresh start or seek (Stop first if running).
            self.running = self.pre.first() == Some(&Out::Stop);
            self.pre.clear();
            self.pos = None;
        }
        let jump = self.pos != Some(pos.wrapping_sub(1));
        let mut reanchor = false;
        if o.transport {
            let may_run = !o.free_run || !self.stopped;
            let go = if self.running {
                self.pos != Some(pos.wrapping_sub(1)) // not the next beat: a seek or jump
            } else {
                may_run
            };
            if go {
                if self.running {
                    self.pre.push(Out::Stop);
                }
                if pos < 1 {
                    self.pre.push(Out::Start);
                } else {
                    self.pre.extend([Out::Spp(spp_of(pos)), Out::Continue]);
                }
                self.running = true;
                reanchor = true; // they must land right before tick 0 of this beat
            }
        }
        self.pos = Some(pos);
        // Free-run never pauses for a beat, so it needs no lag.
        let target = if o.free_run { at } else { at + CLOCK_LAG };
        let followed = !reanchor
            && self.grid.as_mut().is_some_and(|g| g.follow(at, target, 60.0 / bpm, !o.free_run, jump));
        if !followed {
            let left = if o.free_run { None } else { Some(CLOCK_PPQN) };
            self.grid = Some(Grid::new(target, bpm, left));
        }
    }

    /// The next deadline and what to do then, given the time `now`.
    fn poll(&mut self, now: Instant, o: Opts) -> Option<(Instant, Due)> {
        if let Some(g) = &mut self.grid {
            g.skip(now);
        }
        if o.transport && self.running {
            if o.free_run {
                if self.stopped {
                    return Some((now, Due::Stop));
                }
            } else {
                // No beat within the window after the last tick: the stream ended.
                match &self.grid {
                    Some(g) if g.done() => return Some((g.at + silence_margin(g.iv), Due::Stop)),
                    None => return Some((now, Due::Stop)),
                    _ => {}
                }
            }
        }
        self.grid.filter(|g| !g.done()).map(|g| (g.at, Due::Tick))
    }

    /// Performs `d`, returning the messages to write now.
    fn fire(&mut self, d: Due) -> Vec<Out> {
        match d {
            Due::Tick => {
                let mut v = std::mem::take(&mut self.pre);
                v.push(Out::Tick);
                if let Some(g) = &mut self.grid {
                    g.advance();
                }
                v
            }
            Due::Stop => {
                self.running = false;
                vec![Out::Stop]
            }
        }
    }

    /// Forgets the beat stream (keeps whether the deck is playing).
    fn reset(&mut self) {
        *self = Sched {
            stopped: self.stopped,
            ..Default::default()
        };
    }
}

/// Sleeps to about `slack` before `t`, then spins to it.
fn wait_until(t: Instant, slack: Duration) {
    let now = Instant::now();
    if t > now + slack {
        std::thread::sleep(t - now - slack);
    }
    while Instant::now() < t {
        std::hint::spin_loop();
    }
}

/// Windows timers tick at ~15.6 ms unless raised; this holds a 1 ms resolution (winmm) while alive, so the clock
/// thread's timed waits wake near their deadline instead of dropping ticks. Windows only.
#[cfg(windows)]
mod timer_res {
    #[link(name = "winmm")]
    extern "system" {
        fn timeBeginPeriod(ms: u32) -> u32;
        fn timeEndPeriod(ms: u32) -> u32;
    }
    pub struct Res;
    impl Res {
        pub fn new() -> Self {
            // SAFETY: plain winmm calls, balanced by Drop.
            unsafe { timeBeginPeriod(1) };
            Res
        }
    }
    impl Drop for Res {
        fn drop(&mut self) {
            unsafe { timeEndPeriod(1) };
        }
    }
}

/// What the clock thread holds while a beat window is active: the raised timer resolution (Windows), the App Nap
/// opt-out (macOS).
#[cfg(target_os = "macos")]
use rt::Awake;
#[cfg(windows)]
use timer_res::Res as Awake;

/// How long before a tick's deadline the clock thread stops sleeping and spins: wider on Windows, where a wake-up
/// can still be late by a millisecond or so even at 1 ms timer resolution.
#[cfg(windows)]
const CLOCK_SLACK: Duration = Duration::from_millis(2);
#[cfg(not(windows))]
const CLOCK_SLACK: Duration = Duration::from_millis(1);

/// Beats in a clock test at `bpm`: about 16 s, at least 8 (as `testBeats` in the UI's validate.js).
fn test_beats(bpm: f64) -> u32 {
    ((bpm * 16.0 / 60.0).round() as u32).max(8)
}

/// Makes the calling thread real-time where that is available (macOS) and returns how long before a deadline it
/// must stop sleeping and spin.
fn promote_clock_thread() -> Duration {
    #[cfg(target_os = "macos")]
    if rt::promote() {
        return rt::RT_SLACK;
    }
    CLOCK_SLACK
}

/// macOS: puts the clock thread under the real-time (time-constraint) policy that audio threads use. An ordinary
/// thread's timed waits wake up to ~9 ms late (timer coalescing, ordinary priority); a real-time one wakes within
/// ~0.1 ms, so it needs only `RT_SLACK` of spin. Measured receiver-side through the virtual port (see the commit).
#[cfg(target_os = "macos")]
mod rt {
    use std::ffi::c_void;
    use std::time::Duration;

    /// Spin before a deadline once promoted.
    pub const RT_SLACK: Duration = Duration::from_micros(300);

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    /// `thread_time_constraint_policy_data_t`, in mach absolute-time units.
    #[repr(C)]
    struct Constraint {
        period: u32,
        computation: u32,
        constraint: u32,
        preemptible: i32,
    }
    const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
    extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
        fn pthread_self() -> *mut c_void;
        fn pthread_mach_thread_np(t: *mut c_void) -> u32;
        fn thread_policy_set(thread: u32, flavor: u32, info: *mut Constraint, count: u32) -> i32;
    }

    /// `d` in mach absolute-time units for a timebase where ticks * numer / denom = nanoseconds.
    pub(super) fn to_abs(d: Duration, numer: u32, denom: u32) -> u32 {
        let t = d.as_nanos() * u128::from(denom) / u128::from(numer.max(1));
        t.min(u128::from(u32::MAX)) as u32
    }

    /// Promotes the calling thread; false if the timebase or the policy is refused (the thread stays ordinary).
    pub fn promote() -> bool {
        let ok = promote_inner();
        if !ok {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("MIDI clock: real-time thread policy refused; using an ordinary thread"));
        }
        ok
    }

    fn promote_inner() -> bool {
        let mut tb = Timebase { numer: 0, denom: 0 };
        // SAFETY: plain mach calls on valid pointers; the policy applies to the calling thread only.
        unsafe {
            if mach_timebase_info(&mut tb) != 0 || tb.numer == 0 || tb.denom == 0 {
                return false;
            }
            let abs = |ms: u64| to_abs(Duration::from_millis(ms), tb.numer, tb.denom);
            // Aperiodic; each wake-up runs well under 3 ms (a spin of `RT_SLACK` plus a send).
            let mut c = Constraint {
                period: 0,
                computation: abs(3),
                constraint: abs(5),
                preemptible: 1,
            };
            let count = (std::mem::size_of::<Constraint>() / std::mem::size_of::<u32>()) as u32;
            thread_policy_set(
                pthread_mach_thread_np(pthread_self()),
                THREAD_TIME_CONSTRAINT_POLICY,
                &mut c,
                count,
            ) == 0
        }
    }

    /// Keeps App Nap (which coalesces timers and lowers priority once the window is hidden) off while alive.
    pub struct Awake(
        objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>,
    );
    impl Awake {
        pub fn new() -> Self {
            use objc2_foundation::{ns_string, NSActivityOptions as O, NSProcessInfo};
            let o = O::UserInitiatedAllowingIdleSystemSleep | O::LatencyCritical;
            // A pool: the clock thread is long-lived and has none of its own.
            objc2::rc::autoreleasepool(|_| {
                Awake(
                    NSProcessInfo::processInfo()
                        .beginActivityWithOptions_reason(o, ns_string!("MIDI clock")),
                )
            })
        }
    }
    impl Drop for Awake {
        fn drop(&mut self) {
            // SAFETY: the token `beginActivity` returned, ended once.
            objc2::rc::autoreleasepool(|_| unsafe {
                objc2_foundation::NSProcessInfo::processInfo().endActivity(&self.0)
            });
        }
    }
}

/// The open port; dropping it removes the port.
pub type Sink = Box<dyn MidiSink + Send>;
/// Opens the chosen output port (None = the default: our virtual port, or loopMIDI on Windows).
pub type Opener = Box<dyn Fn(&Option<OutputChoice>) -> Result<Sink, String> + Send + Sync>;

/// 0-100 percent -> 0-127, rounded.
pub fn percent_to_cc(pct: u8) -> u8 {
    ((u16::from(pct.min(100)) * 127 + 50) / 100) as u8
}

struct Port(midir::MidiOutputConnection);

impl MidiSink for Port {
    fn bytes(&mut self, b: &[u8]) {
        let _ = self.0.send(b);
    }
    fn cc(&mut self, cc: u8, value: u8) {
        let _ = self.0.send(&[0xB0, cc, value]);
    }
    fn note(&mut self, ch: u8, note: u8, on: bool) {
        let _ = self.0.send(&[
            (if on { 0x90 } else { 0x80 }) | ch,
            note,
            if on { 127 } else { 0 },
        ]);
    }
}

/// Opens the chosen port, or the default when `choice` is None (exactly what older versions did).
pub fn open(choice: &Option<OutputChoice>) -> Result<Sink, String> {
    // A real port would show up in the user's SoundSwitch: tests inject a mock opener instead.
    if cfg!(test) {
        panic!("tests must not open a real MIDI port");
    }
    match choice {
        Some(c) => open_choice(c),
        None => open_default(),
    }
}

/// An output port as the picker shows it.
#[derive(serde::Serialize)]
pub struct OutputInfo {
    pub name: String,
    pub id: String,
}

/// Every output port midir sees except our own (the default entry stands for that one).
pub fn outputs() -> Result<Vec<OutputInfo>, String> {
    let out = midir::MidiOutput::new("OSC to OS2L Bridge list").map_err(|e| e.to_string())?;
    Ok(out
        .ports()
        .iter()
        .filter_map(|p| {
            Some(OutputInfo {
                name: out.port_name(p).ok()?,
                id: p.id(),
            })
        })
        .filter(|o| !o.name.starts_with(PORT_NAME))
        .collect())
}

/// Index of the port the choice names: its id if it has one and a port still carries it, else the exact name.
/// `ports` is (id, name) per port. A missing port is None: another port is never substituted.
fn pick_port(ports: &[(String, String)], c: &OutputChoice) -> Option<usize> {
    c.id.as_ref()
        .and_then(|id| ports.iter().position(|p| &p.0 == id))
        .or_else(|| ports.iter().position(|p| p.1 == c.name))
}

fn open_choice(c: &OutputChoice) -> Result<Sink, String> {
    let out = midir::MidiOutput::new(PORT_NAME).map_err(|e| e.to_string())?;
    let ports = out.ports();
    let named: Vec<_> = ports
        .iter()
        .map(|p| (p.id(), out.port_name(p).unwrap_or_default()))
        .collect();
    let port = pick_port(&named, c).map(|i| &ports[i]).ok_or_else(|| {
        format!(
            "MIDI output \"{}\" not found; plug it in and save the MIDI settings again",
            c.name
        )
    })?;
    let conn = out
        .connect(port, PORT_NAME)
        .map_err(|e| format!("Couldn't open MIDI output \"{}\": {e}", c.name))?;
    Ok(Box::new(Port(conn)))
}

/// Creates the virtual port; it disappears when the returned sink is dropped (or the process exits).
#[cfg(not(windows))]
fn open_default() -> Result<Sink, String> {
    use midir::os::unix::VirtualOutput;
    let out = midir::MidiOutput::new(PORT_NAME).map_err(|e| e.to_string())?;
    let conn = out.create_virtual(PORT_NAME).map_err(|e| e.to_string())?;
    Ok(Box::new(Port(conn)))
}

/// Windows: an app cannot create a MIDI port without a driver, so connect to a port named `PORT_NAME` that the
/// user made in loopMIDI. With the off-by-default `tevirtualmidi` feature it first tries to create the port itself
/// through the teVirtualMIDI driver (see `TePort`).
#[cfg(windows)]
fn open_default() -> Result<Sink, String> {
    #[cfg(feature = "tevirtualmidi")]
    if let Ok(p) = TePort::create() {
        return Ok(Box::new(p));
    }
    open_existing()
}

#[cfg(windows)]
fn open_existing() -> Result<Sink, String> {
    let out = midir::MidiOutput::new(PORT_NAME).map_err(|e| e.to_string())?;
    let port = out
        .ports()
        .into_iter()
        .find(|p| out.port_name(p).is_ok_and(|n| n.starts_with(PORT_NAME)))
        .ok_or_else(|| {
            format!(
                "No MIDI port named \"{PORT_NAME}\". Windows cannot create one: install loopMIDI, add a port with that exact name, keep loopMIDI running, then save the MIDI settings again"
            )
        })?;
    let conn = out.connect(&port, PORT_NAME).map_err(|e| e.to_string())?;
    Ok(Box::new(Port(conn)))
}

/// shortcut: off by default (feature `tevirtualmidi`). The export names, signatures and flags are from memory,
/// not the SDK header, and the SDK terms forbid distributing software linked to it without the author's
/// clearance. Verify on real Windows and get that clearance before enabling it in a release.
/// A port created through teVirtualMIDI64.dll (`virtualMIDICreatePortEx2` / `SendData` / `ClosePort`).
#[cfg(all(windows, feature = "tevirtualmidi"))]
struct TePort {
    port: *mut std::ffi::c_void,
    send: unsafe extern "system" fn(*mut std::ffi::c_void, *const u8, u32) -> i32,
    close: unsafe extern "system" fn(*mut std::ffi::c_void),
    _lib: libloading::Library, // keeps the function pointers valid
}

// SAFETY: the driver handle is only used from the one thread that owns the sink at a time.
#[cfg(all(windows, feature = "tevirtualmidi"))]
unsafe impl Send for TePort {}

#[cfg(all(windows, feature = "tevirtualmidi"))]
impl TePort {
    fn create() -> Result<Self, String> {
        type Create = unsafe extern "system" fn(
            *const u16,
            *const std::ffi::c_void,
            usize,
            u32,
            u32,
        ) -> *mut std::ffi::c_void;
        // SAFETY: loads the vendor DLL and resolves its documented exports with their documented signatures.
        unsafe {
            let lib = libloading::Library::new("teVirtualMIDI64.dll")
                .map_err(|_| "teVirtualMIDI driver not installed".to_string())?;
            let create: Create = *lib
                .get::<Create>(b"virtualMIDICreatePortEx2")
                .map_err(|e| e.to_string())?;
            let send = *lib
                .get::<unsafe extern "system" fn(*mut std::ffi::c_void, *const u8, u32) -> i32>(
                    b"virtualMIDISendData",
                )
                .map_err(|e| e.to_string())?;
            let close = *lib
                .get::<unsafe extern "system" fn(*mut std::ffi::c_void)>(b"virtualMIDIClosePort")
                .map_err(|e| e.to_string())?;
            let name: Vec<u16> = PORT_NAME.encode_utf16().chain([0]).collect();
            // No callback: we only send. Flags 0 = raw bytes, no parsing. 65535 = max sysex size.
            let port = create(name.as_ptr(), std::ptr::null(), 0, 65535, 0);
            if port.is_null() {
                return Err("the driver refused to create the port".into());
            }
            Ok(TePort { port, send, close, _lib: lib })
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        // SAFETY: `port` is live until Drop; the slice outlives the call.
        unsafe { (self.send)(self.port, bytes.as_ptr(), bytes.len() as u32) };
    }
}

#[cfg(all(windows, feature = "tevirtualmidi"))]
impl Drop for TePort {
    fn drop(&mut self) {
        // SAFETY: closes the port exactly once, before `_lib` unloads.
        unsafe { (self.close)(self.port) };
    }
}

#[cfg(all(windows, feature = "tevirtualmidi"))]
impl MidiSink for TePort {
    fn bytes(&mut self, b: &[u8]) {
        self.write(b);
    }
    fn cc(&mut self, cc: u8, value: u8) {
        self.write(&[0xB0, cc, value]);
    }
    fn note(&mut self, ch: u8, note: u8, on: bool) {
        self.write(&[
            (if on { 0x90 } else { 0x80 }) | ch,
            note,
            if on { 127 } else { 0 },
        ]);
    }
}

/// (autoloop bank 1-4, CC value per group, allowed autoloops as a bit mask with 0 = all 32)
type Levels = (Option<u8>, [Option<u8>; 4], u32);
type Table = HashMap<String, Levels>;

fn table_of(sections: &BTreeMap<String, SectionCfg>) -> Table {
    sections
        .iter()
        .map(|(k, v)| {
            (
                k.to_lowercase(),
                (
                    v.bank,
                    v.groups.map(|p| p.map(percent_to_cc)),
                    v.loop_mask(),
                ),
            )
        })
        .collect()
}

struct State {
    sink: Option<Sink>,
    /// lowercase section name -> what it sends
    table: Table,
    /// BPM ranges (min <= bpm < max, a blank end is open) with their tables; they never overlap.
    ranges: Vec<(Option<f64>, Option<f64>, Table)>,
    /// The tempo whose table the last section message used (see `levels`).
    last_bpm: f64,
    /// The driving deck's tempo right now (kept fresh without sending), for resuming from a manual pause.
    tempo: f64,
    /// (driving deck, its section) last seen, so only changes are sent.
    last: Option<(usize, String)>,
    /// Lowercase section whose levels we last sent, so a driver handover on the same section never re-presses its bank.
    sent: Option<String>,
    warning: String,
    /// The output choice the open port was opened with, to reopen when settings change it.
    out: Option<OutputChoice>,
    /// Setting: section lighting is on. Off with the port open (clock only) holds all automatic section output.
    lighting: bool,
    /// Setting: send MIDI Clock.
    clock: bool,
    /// No automatic output while set; `send` and `nudge` do nothing and `sent` stays cleared, so resuming re-presses.
    paused: bool,
    /// Setting: hold back automatic output while the driving deck's track is scripted.
    skip_scripted: bool,
    /// The driving deck's track is SoundSwitch-scripted.
    scripted: bool,
    /// The last `LOG_LEN` messages written to the port, oldest first.
    log: VecDeque<String>,
    seq: u64,
    rng: Rng,
    /// Last note pressed per bank, so a bank never repeats its previous autoloop back to back.
    last_note: [Option<u8>; 4],
    /// We believe SoundSwitch's override is on (a bank press turns it on); going quiet presses it off once.
    override_engaged: bool,
    /// Light timing: section changes are delayed by this much (negative offsets leave them immediate).
    delay: Duration,
    /// The one delayed section send waiting to fire: (when queued, section, tempo at the section change); due at
    /// queued + `delay`, so a delay change reschedules it. The table is picked from that tempo when it fires
    /// (so a table edit meanwhile applies); a newer section replaces it.
    pending: Option<(Instant, String, f64)>,
    /// Setting: group fader easing time (zero = snap).
    ease: Duration,
    /// Last value actually sent per group CC; a new target ramps from here (unknown = snap).
    sent_cc: [Option<u8>; 4],
    /// Group ramps in progress, driven by `fire_due`.
    ramps: [Option<Ramp>; 4],
}

/// A group fader easing from `from` to `to` over `dur`, starting at `start`.
#[derive(Clone, Copy)]
struct Ramp {
    from: u8,
    to: u8,
    start: Instant,
    dur: Duration,
    /// When this ramp's next frame is due.
    next: Instant,
}

/// One ramp frame per ~60 fps tick.
const FRAME: Duration = Duration::from_millis(16);

/// The linearly interpolated CC value `elapsed` into a ramp of `dur` (the target once it is over).
fn ramp_value(from: u8, to: u8, elapsed: Duration, dur: Duration) -> u8 {
    if elapsed >= dur {
        return to;
    }
    let d = i128::from(to) - i128::from(from);
    let step = (d * elapsed.as_micros() as i128 * 2 + d.signum() * dur.as_micros() as i128)
        / (2 * dur.as_micros() as i128);
    (i128::from(from) + step) as u8
}

impl Default for State {
    fn default() -> State {
        State {
            sink: None,
            table: HashMap::new(),
            ranges: Vec::new(),
            last_bpm: 0.0,
            tempo: 0.0,
            last: None,
            sent: None,
            warning: String::new(),
            out: None,
            lighting: true,
            clock: false,
            paused: false,
            skip_scripted: true,
            scripted: false,
            log: VecDeque::new(),
            seq: 0,
            rng: Rng::from_clock(),
            last_note: [None; 4],
            override_engaged: false,
            delay: Duration::ZERO,
            pending: None,
            ease: Duration::ZERO,
            sent_cc: [None; 4],
            ramps: [None; 4],
        }
    }
}

const LOG_LEN: usize = 12;
const BUSY: &str = "The MIDI clock is already running (a test, or the live clock): try again in a moment";
const NO_PORT: &str =
    "The MIDI port isn't open: turn on section lighting or MIDI Clock in the MIDI tab first";

impl State {
    /// No automatic output: paused by hand, or skipping the driver's scripted track.
    fn held(&self) -> bool {
        self.paused || !self.lighting || (self.skip_scripted && self.scripted)
    }

    /// Call after changing what `held` depends on, with its value from before; true if output just resumed.
    /// Starting to hold clears `sent`, so resuming re-presses the bank, and releases SoundSwitch's override if we
    /// engaged it. Every hold transition must go through here.
    fn hold_changed(&mut self, was: bool) -> bool {
        let now = self.held();
        if now && !was {
            self.sent = None;
            self.pending = None;
            self.stop_ramps(); // resuming snaps
            if self.override_engaged && self.sink.is_some() {
                self.override_engaged = false;
                self.override_press("release scripted-track override");
            }
        }
        was && !now
    }

    /// Cancels every ramp and forgets the sent values, so the next group send snaps.
    fn stop_ramps(&mut self) {
        self.ramps = [None; 4];
        self.sent_cc = [None; 4];
    }

    /// Jumps every ramp in progress to its target, so a glide never freezes part-way.
    fn finish_ramps(&mut self) {
        for i in 0..4 {
            if let (Some(r), Some(sink)) = (self.ramps[i].take(), self.sink.as_mut()) {
                if self.sent_cc[i] != Some(r.to) {
                    sink.cc(GROUP_CC[i], r.to);
                    self.sent_cc[i] = Some(r.to);
                }
            }
        }
        self.ramps = [None; 4];
    }

    /// Sends this frame's value for every ramp whose value changed (not logged: the target was, at the start).
    fn tick(&mut self, now: Instant) {
        let Some(sink) = self.sink.as_mut() else {
            return self.stop_ramps();
        };
        for i in 0..4 {
            let Some(r) = self.ramps[i].filter(|r| r.next <= now) else {
                continue;
            };
            let v = ramp_value(r.from, r.to, now.saturating_duration_since(r.start), r.dur);
            if self.sent_cc[i] != Some(v) {
                sink.cc(GROUP_CC[i], v);
                self.sent_cc[i] = Some(v);
            }
            self.ramps[i] = (v != r.to).then_some(Ramp {
                next: now + FRAME,
                ..r
            });
        }
    }

    /// The levels for a lowercase section under the table that `bpm` selects (the default table when no range
    /// matches or the tempo is unknown, 0).
    fn levels(&self, key: &str, bpm: f64) -> Option<Levels> {
        let ranged = self.ranges.iter().find(|(lo, hi, _)| {
            bpm > 0.0 && lo.is_none_or(|l| bpm >= l) && hi.is_none_or(|h| bpm < h)
        });
        ranged.map_or(&self.table, |r| &r.2).get(key).copied()
    }

    /// Writes one CC and records it in the log.
    fn cc(&mut self, src: &str, cc: u8, value: u8) {
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        sink.cc(cc, value);
        let group = GROUP_CC.iter().position(|c| *c == cc);
        if let Some(i) = group {
            self.sent_cc[i] = Some(value);
            self.ramps[i] = None;
        }
        let what = group.map_or(String::new(), |i| format!(" (Group {})", i + 1));
        self.record(src, [0xB0, cc, value], format!("CC {cc} = {value}{what}"));
    }

    /// One press of the override control (note on, note off), logged as one line with the note-on bytes.
    fn override_press(&mut self, src: &str) {
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        sink.press(OVERRIDE_CH, OVERRIDE_NOTE);
        let raw = [0x90 | OVERRIDE_CH, OVERRIDE_NOTE, 127];
        let what = format!(
            "Note {OVERRIDE_NOTE} on / off ch{} (Override Scripted Tracks)",
            OVERRIDE_CH + 1
        );
        self.record(src, raw, what);
    }

    /// Writes a note on then off and records both.
    fn press(&mut self, src: &str, note: u8) {
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        sink.press(0, note);
        let (bank, loop_no) = (note / BANK_SIZE + 1, note % BANK_SIZE + 1);
        let what = format!("(Bank {bank}, autoloop {loop_no})");
        self.record(src, [0x90, note, 127], format!("Note {note} on {what}"));
        self.record(src, [0x80, note, 0], format!("Note {note} off {what}"));
    }

    /// A random autoloop note of `bank` (1-4) from the loops in `mask` (0 = all 32), never the one this bank
    /// pressed last unless it is the only one allowed.
    fn pick(&mut self, bank: u8, mask: u32) -> u8 {
        let i = usize::from(bank - 1);
        let base = (bank - 1) * BANK_SIZE;
        let mask = if mask == 0 { u32::MAX } else { mask };
        let mut ks: Vec<u8> = (0..BANK_SIZE).filter(|k| mask >> k & 1 == 1).collect();
        if ks.len() > 1 {
            ks.retain(|k| self.last_note[i] != Some(base + k));
        }
        let k = ks[usize::from(self.rng.next(ks.len() as u8))];
        self.last_note[i] = Some(base + k);
        base + k
    }

    fn record(&mut self, src: &str, raw: [u8; 3], what: String) {
        use std::time::{SystemTime, UNIX_EPOCH};
        // UTC time of day: std has no local time zone.
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis())
            % 86_400_000;
        let (h, m, sec, ms) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
        self.seq += 1;
        if self.log.len() == LOG_LEN {
            self.log.pop_front();
        }
        self.log.push_back(format!(
            "#{} {h:02}:{m:02}:{sec:02}.{ms:03}Z {:02X} {:02X} {:02X}  {what}  [{src}]",
            self.seq, raw[0], raw[1], raw[2]
        ));
    }

    /// Wiggles each group CC (one step off, then the target: the active section's level, else full) because
    /// SoundSwitch ignores a mapped fader until it has seen it move. `last` and `sent` stay as they are: the
    /// targets are what that section's relight would send, so nothing is stale and no bank is pressed.
    fn nudge(&mut self) {
        if self.held() {
            return;
        }
        let levels = self
            .last
            .as_ref()
            .and_then(|(_, s)| self.levels(&s.to_lowercase(), self.last_bpm))
            .map(|l| l.1);
        self.ramps = [None; 4];
        for (i, cc) in GROUP_CC.iter().enumerate() {
            let target = levels.and_then(|l| l[i]).unwrap_or(127);
            let off = if target == 127 { 126 } else { target + 1 };
            self.cc("connect nudge", *cc, off);
            self.cc("connect nudge", *cc, target);
        }
    }

    /// Sends the section's group levels and, if `press` is set, its bank, from the table `bpm` selects. The table
    /// is chosen only here, so a tempo drift inside a section never re-sends anything.
    fn send(&mut self, section: &str, press: bool, bpm: f64, at: Instant) {
        let key = section.to_lowercase();
        self.last_bpm = bpm;
        let (true, Some((bank, levels, mask))) =
            (self.sink.is_some() && !self.held(), self.levels(&key, bpm))
        else {
            self.sent = None;
            return;
        };
        for (i, (cc, v)) in GROUP_CC.iter().zip(levels).enumerate() {
            let Some(v) = v else { continue };
            match self.sent_cc[i] {
                Some(_) if self.ramps[i].is_some_and(|r| r.to == v) => {} // already gliding there
                Some(from) if from != v && !self.ease.is_zero() => {
                    // Log the target once; `tick` sends the frames.
                    let what = format!("CC {cc} = {v} (Group {}, easing)", i + 1);
                    self.record(section, [0xB0, *cc, v], what);
                    let dur = self.ease;
                    self.ramps[i] = Some(Ramp {
                        from,
                        to: v,
                        start: at,
                        dur,
                        next: at + FRAME,
                    });
                }
                _ => self.cc(section, *cc, v),
            }
        }
        if let Some(b) = bank.filter(|b| press && (1..=4).contains(b)) {
            let note = self.pick(b, mask);
            self.press(section, note);
            self.override_engaged = true;
        }
        self.sent = Some(key);
    }
}

/// Section lighting for the whole app: the port, the table and change detection.
/// Its mutex is a leaf lock: nothing else is locked while it is held.
pub struct Hub {
    state: Mutex<State>,
    /// MIDI Clock schedule: locked before `state` when both are needed, and `state` is never held while locking it.
    sched: Mutex<Sched>,
    wake: Condvar,
    /// Mirrors `State::clock` so the clock thread can park without taking the state lock.
    clock_on: AtomicBool,
    /// Mirrors of the clock options (see `Opts`).
    transport_on: AtomicBool,
    free_run_on: AtomicBool,
    /// A "Test MIDI Clock" run is in progress: real beats are ignored meanwhile.
    testing: AtomicBool,
    open: Opener,
    #[cfg(test)]
    pub calls: std::sync::atomic::AtomicUsize,
}

impl Default for Hub {
    /// A hub that cannot open a port (for engines and taps built without the app).
    fn default() -> Hub {
        Hub::new(Box::new(|_| Err("no MIDI".into())))
    }
}

impl Hub {
    pub fn new(open: Opener) -> Hub {
        Hub {
            state: Mutex::default(),
            sched: Mutex::default(),
            wake: Condvar::new(),
            clock_on: AtomicBool::new(false),
            transport_on: AtomicBool::new(false),
            free_run_on: AtomicBool::new(false),
            testing: AtomicBool::new(false),
            open,
            #[cfg(test)]
            calls: Default::default(),
        }
    }

    /// A hub whose autoloop picks are reproducible.
    #[cfg(test)]
    pub fn seeded(open: Opener, seed: u64) -> Hub {
        let hub = Hub::new(open);
        hub.lock().rng = Rng::seeded(seed);
        hub
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens or closes the port to match `s.midi_enabled` and takes its table. A failed open is kept as a
    /// warning and retried on the next call. If the port just opened or the current section's entry changed,
    /// that section is re-sent once (other edits do not re-press a bank). Returns true if the port just opened.
    pub fn apply(&self, s: &Settings) -> bool {
        let mut sc = self.sched.lock().unwrap_or_else(|e| e.into_inner()); // before `state`, as in `run_clock`
        let mut st = self.lock();
        let mut opened = false;
        // A running transport is stopped (best effort) before its port closes or its option goes off.
        let closing = !(s.midi_enabled || s.midi_clock)
            || (st.sink.is_some() && st.out != s.midi_output);
        if sc.running && (closing || !(s.midi_clock && s.midi_transport)) {
            if let Some(sink) = st.sink.as_mut() {
                Out::Stop.write(sink);
            }
            sc.running = false;
        }
        st.delay = Duration::from_millis(s.light_offset_ms.max(0) as u64);
        st.ease = Duration::from_millis(u64::from(s.group_ease_ms));
        st.clock = s.midi_clock;
        self.transport_on.store(s.midi_transport, Ordering::SeqCst);
        if self.free_run_on.swap(s.midi_clock_free_run, Ordering::SeqCst) && !s.midi_clock_free_run
        {
            // Free-run off: an endless grid would tick forever with no beats. Let it finish its beat.
            if let Some(g) = sc.grid.as_mut().filter(|g| g.left.is_none()) {
                g.left = Some(CLOCK_PPQN - g.k);
            }
        }
        if self.clock_on.swap(s.midi_clock, Ordering::SeqCst) != s.midi_clock {
            self.wake.notify_all(); // the thread clears the schedule when it sees the clock off
        }
        drop(sc);
        if !(s.midi_enabled || s.midi_clock) {
            st.sink = None;
            st.pending = None;
            st.stop_ramps();
            st.override_engaged = false;
            st.warning.clear();
            st.log.clear();
        } else {
            if st.sink.is_some() && st.out != s.midi_output {
                // Another port was chosen: close the old one first (Windows allows one open per port).
                st.sink = None;
                st.pending = None;
                st.stop_ramps();
                st.override_engaged = false;
            }
            if st.sink.is_none() {
                match (self.open)(&s.midi_output) {
                    Ok(sink) => {
                        st.sink = Some(sink);
                        st.out = s.midi_output.clone();
                        st.warning.clear();
                        opened = true;
                    }
                    Err(e) => {
                        st.warning = format!("MIDI output: cannot open the port ({e})")
                    }
                }
            }
        }
        let was = st.held();
        st.lighting = s.midi_enabled;
        st.paused = s.lighting_paused;
        st.skip_scripted = s.skip_scripted_tracks && !s.midi_only; // MIDI only: no SoundSwitch scripts to defer to
        let resumed = st.hold_changed(was);
        let current = st.last.as_ref().map(|(_, sec)| sec.to_lowercase());
        // Compare at the tempo of the last send: the table in force then, old against new.
        let bpm = st.last_bpm;
        let old = current.as_ref().and_then(|c| st.levels(c, bpm));
        st.table = table_of(&s.section_levels);
        st.ranges = s
            .bpm_ranges
            .iter()
            .map(|r| (r.min, r.max, table_of(&r.sections)))
            .collect();
        let new = current.as_ref().and_then(|c| st.levels(c, bpm));
        // Inputs save on every keystroke: only a changed bank or loop set (or a fresh port) presses the bank again.
        let press = opened || resumed || old.map(|o| (o.0, o.2)) != new.map(|n| (n.0, n.2));
        if let Some(c) = current.filter(|_| opened || resumed || old != new) {
            if st.pending.is_some() {
                // That section has not lit yet: the delayed send picks up the new table (and presses a changed bank).
                if press {
                    st.sent = None;
                }
            } else {
                // A fresh port or a resume lights for the tempo now; a plain edit re-sends in the table in force.
                let at = if opened || resumed { st.tempo } else { bpm };
                st.send(&c, press, at, Instant::now());
            }
        }
        opened
    }

    /// The driving deck and its section; sends that section's messages when this differs from last time.
    #[cfg(test)]
    pub fn section(&self, now: Option<(usize, &str)>) {
        self.section_scripted(now, false, 0.0, Instant::now());
    }

    #[cfg(test)]
    pub fn section_at(&self, now: Option<(usize, &str)>, bpm: f64) {
        self.section_scripted(now, false, bpm, Instant::now());
    }

    /// `section`, also saying whether the driving deck's track is scripted. While that is held back (setting on),
    /// nothing is sent; when it ends, the current section is relit like a section change. `bpm` is the driving
    /// deck's tempo (0 = unknown); it picks the table only when a section message is sent.
    /// `at` is the clock reading for the light-timing delay.
    pub fn section_scripted(
        &self,
        now: Option<(usize, &str)>,
        scripted: bool,
        bpm: f64,
        at: Instant,
    ) {
        #[cfg(test)]
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut st = self.lock();
        st.tempo = bpm;
        let was = st.held();
        st.scripted = scripted;
        let resumed = st.hold_changed(was);
        if now != st.last.as_ref().map(|(i, s)| (*i, s.as_str())) {
            match now {
                Some((_, section)) if !st.delay.is_zero() => {
                    st.pending = Some((at, section.to_string(), bpm));
                }
                Some((_, section)) => {
                    let press = st.sent.as_deref() != Some(&section.to_lowercase());
                    st.send(section, press, bpm, at);
                }
                None => {
                    st.sent = None;
                    st.pending = None;
                    st.finish_ramps();
                }
            }
            st.last = now.map(|(i, s)| (i, s.to_string()));
        } else if let Some((_, sec)) = now.filter(|_| resumed) {
            st.send(sec, true, bpm, at);
        }
    }

    /// Pauses or resumes automatic output. Resuming re-sends the current section as if it had just changed.
    pub fn set_paused(&self, paused: bool) {
        let mut st = self.lock();
        let was = st.held();
        st.paused = paused;
        let resumed = st.hold_changed(was);
        if let Some(sec) = st.last.as_ref().map(|l| l.1.clone()).filter(|_| resumed) {
            let bpm = st.tempo;
            st.send(&sec, true, bpm, Instant::now());
        }
    }

    /// Records the driving deck's current tempo without sending anything.
    pub fn set_tempo(&self, bpm: f64) {
        self.lock().tempo = bpm;
    }

    pub fn paused(&self) -> bool {
        self.lock().paused
    }

    /// Automatic lighting is held back only because the driving deck's track is scripted (not paused by hand).
    pub fn skipped(&self) -> bool {
        let st = self.lock();
        !st.paused && st.lighting && st.held()
    }

    /// The driving deck's beat `pos` (running beat count) just went out (`at`) at `bpm`: feeds the clock's tick grid
    /// and transport. Ignored while the clock is off or a clock test runs.
    pub fn beat(&self, bpm: f64, pos: i64, at: Instant) {
        if self.clock_on.load(Ordering::SeqCst) && !self.testing.load(Ordering::SeqCst) {
            let o = self.opts();
            self.sched
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .on_beat(at, bpm, pos, o);
            self.wake.notify_all();
        }
    }

    /// Free-run clock: whether the driving deck is playing (not playing sends Stop; playing again resumes on the
    /// next beat). Ignored without free-run and transport.
    pub fn deck_playing(&self, playing: bool) {
        let mut sc = self.sched.lock().unwrap_or_else(|e| e.into_inner());
        if sc.stopped != !playing {
            sc.stopped = !playing;
            self.wake.notify_all();
        }
    }

    fn opts(&self) -> Opts {
        Opts {
            transport: self.transport_on.load(Ordering::SeqCst),
            free_run: self.free_run_on.load(Ordering::SeqCst),
        }
    }

    /// Test send from Settings: one press (note on, then off) of `note` (0-127) on MIDI channel 1, for learning it
    /// in another device. Ignores the lighting pause; needs only the open port.
    pub fn test_note(&self, note: u8) -> Result<(), String> {
        if note > 127 {
            return Err("Note must be 0 to 127".into());
        }
        let mut st = self.lock();
        if st.sink.is_none() {
            return Err(NO_PORT.into());
        }
        st.press("test", note);
        Ok(())
    }

    /// Test send from Settings: Group `group` (0-3) at `percent`. Ignores the lighting pause.
    pub fn test_group(&self, group: u8, percent: u8) -> Result<(), String> {
        let cc = *GROUP_CC
            .get(usize::from(group))
            .ok_or("Group must be 0 to 3")?;
        let mut st = self.lock();
        if st.sink.is_none() {
            return Err(NO_PORT.into());
        }
        st.cc("test", cc, percent_to_cc(percent));
        Ok(())
    }

    /// Test send from Settings: SoundSwitch's "Override Scripted Tracks" press (note 0 on channel 2). Ignores the
    /// lighting pause and does not mark the override engaged.
    pub fn test_override(&self) -> Result<(), String> {
        let mut st = self.lock();
        if st.sink.is_none() {
            return Err(NO_PORT.into());
        }
        st.override_press("test");
        Ok(())
    }

    /// Test send from Settings: `test_beats(bpm)` beats of clock at `bpm` (about 16 s, long enough for a receiver's
    /// tempo lock to settle), between Start and Stop when transport is on. Blocks until done. Needs the open port but not the clock option; refused while another test or the real
    /// clock is running. Real beats are ignored meanwhile, so the live schedule is untouched.
    pub fn test_clock(&self, bpm: f64) -> Result<(), String> {
        self.clock_test(bpm, test_beats(bpm))
    }

    /// `test_clock` with a set number of beats (unit tests keep it short).
    fn clock_test(&self, bpm: f64, beats: u32) -> Result<(), String> {
        if !(bpm.is_finite() && (20.0..=300.0).contains(&bpm)) {
            return Err("Tempo must be 20 to 300 BPM".into());
        }
        if self.lock().sink.is_none() {
            return Err(NO_PORT.into());
        }
        if self.testing.swap(true, Ordering::SeqCst) {
            return Err(BUSY.into());
        }
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _done = Done(&self.testing);
        {
            let sc = self.sched.lock().unwrap_or_else(|e| e.into_inner());
            if self.clock_on.load(Ordering::SeqCst)
                && (sc.running || sc.grid.is_some_and(|g| !g.done()))
            {
                return Err(BUSY.into());
            }
        }
        // Not through `emit`: the test runs with the clock option off too.
        let write = |outs: &[Out]| {
            self.lock().sink.as_mut().map(|s| outs.iter().for_each(|o| o.write(s))).is_some()
        };
        #[cfg(windows)]
        let _res = timer_res::Res::new(); // as in `run_clock`: sleeps must wake near their deadline
        let transport = self.transport_on.load(Ordering::SeqCst);
        // On a thread of its own, promoted as in `run_clock`: never promote the caller (a pooled thread).
        std::thread::scope(|s| {
            s.spawn(|| {
                let slack = promote_clock_thread();
                let mut g = Grid::new(Instant::now(), bpm, Some(beats * CLOCK_PPQN));
                let mut open = !transport || write(&[Out::Start]);
                while open && !g.done() {
                    wait_until(g.at, slack);
                    open = write(&[Out::Tick]);
                    g.advance();
                }
                if transport {
                    wait_until(g.at, slack); // the Stop lands where tick 192 would be
                    write(&[Out::Stop]);
                }
            });
        });
        Ok(())
    }

    /// Writes clock/transport messages as one go if the clock is on and the port open.
    fn emit(&self, outs: &[Out]) {
        let mut st = self.lock();
        if st.clock {
            if let Some(sink) = st.sink.as_mut() {
                outs.iter().for_each(|o| o.write(sink));
            }
        }
    }

    #[cfg(test)]
    fn clock(&self) {
        self.emit(&[Out::Tick]);
    }

    /// The clock thread's body, until `stop`: sleeps to about 1 ms (2 ms on Windows, 0.3 ms on macOS once the thread
    /// is real-time) before each deadline, then spins to it. Ticks are not logged (24 a beat would flood the log).
    /// shortcut: Windows and Linux threads keep ordinary priority, so a wake-up can still be late under load there;
    /// upgrade with a raised thread priority (Windows: MMCSS "Pro Audio") if a clock-following device complains.
    pub fn run_clock(&self, stop: &AtomicBool) {
        let slack = promote_clock_thread();
        const POLL: Duration = Duration::from_millis(25);
        let mut sched = self.sched.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(any(windows, target_os = "macos"))]
        let mut res: Option<Awake> = None; // held only while a beat window is active
        while !stop.load(Ordering::SeqCst) {
            if !self.clock_on.load(Ordering::SeqCst) {
                #[cfg(any(windows, target_os = "macos"))]
                {
                    res = None;
                }
                // Off: forget the beat and sleep until a beat (only accepted while on) or a stop wakes us.
                sched.reset();
                sched = self.wake.wait(sched).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let now = Instant::now();
            let due = sched.poll(now, self.opts());
            #[cfg(any(windows, target_os = "macos"))]
            {
                res = due.map(|_| res.take().unwrap_or_else(Awake::new));
            }
            let wait = match due {
                Some((t, d)) if t <= now + slack => {
                    while Instant::now() < t {
                        std::hint::spin_loop();
                    }
                    // checked before `fire`, which advances the grid; the bpm is this tick's spacing
                    let tick0 = match (bridge::trace::get(), d, sched.grid) {
                        (Some(_), Due::Tick, Some(g)) if g.k == 0 => Some(60.0 / (g.iv * f64::from(CLOCK_PPQN))),
                        _ => None,
                    };
                    let outs = sched.fire(d);
                    self.emit(&outs);
                    if let (Some(tr), Some(bpm)) = (bridge::trace::get(), tick0) {
                        tr.record(bridge::trace::Rec {
                            t_us: tr.now_us(),
                            source: "midi",
                            event: "midi_tick0",
                            deck: 0,
                            bpm,
                            pos: sched.pos.unwrap_or(bridge::trace::NONE),
                            ref_us: tr.us(t),
                            note: if self.free_run_on.load(Ordering::Relaxed) { "free_run" } else { "" },
                        });
                    }
                    continue;
                }
                Some((t, _)) => (t - now - slack).min(POLL),
                None => POLL,
            };
            sched = self
                .wake
                .wait_timeout(sched, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if sched.running {
            self.emit(&[Out::Stop]); // the bridge stopped under a running transport
        }
        sched.reset();
    }

    /// Forgets the last section, so a stopped bridge's section is never re-sent and a new run starts fresh.
    pub fn clear_last(&self) {
        self.forget_section();
        self.clear_clock();
    }

    /// `clear_last` without touching the clock.
    pub fn forget_section(&self) {
        let mut st = self.lock();
        st.last = None;
        st.sent = None;
        st.pending = None;
        st.finish_ramps();
    }

    /// Stops a running transport (best effort), forgets the clock's beat and wakes its thread (so it notices a stop
    /// at once).
    pub fn clear_clock(&self) {
        let mut sc = self.sched.lock().unwrap_or_else(|e| e.into_inner());
        if sc.running {
            self.emit(&[Out::Stop]);
        }
        sc.reset();
        drop(sc);
        self.wake.notify_all();
    }

    /// Sends due ramp frames, then performs the delayed section send once it is due (`send` re-checks pause and
    /// scripted holds).
    pub fn fire_due(&self, now: Instant) {
        let mut st = self.lock();
        st.tick(now);
        if st.pending.as_ref().is_some_and(|p| p.0 + st.delay <= now) {
            let (_, section, bpm) = st.pending.take().unwrap();
            let press = st.sent.as_deref() != Some(&section.to_lowercase());
            st.send(&section, press, bpm, now);
        }
    }

    /// When the delayed section send or the next ramp frame is due, if either is waiting.
    pub fn next_due(&self) -> Option<Instant> {
        let st = self.lock();
        let ramp = st.ramps.iter().flatten().map(|r| r.next).min();
        let pending = st.pending.as_ref().map(|p| p.0 + st.delay);
        pending.into_iter().chain(ramp).min()
    }

    /// Nudges the group faders if the port is open (no-op otherwise); for when the bridge starts.
    pub fn nudge(&self) {
        self.lock().nudge();
    }

    pub fn warning(&self) -> String {
        self.lock().warning.clone()
    }

    /// Recent messages written to the port, newest last; empty once the port is closed.
    pub fn log(&self) -> Vec<String> {
        self.lock().log.iter().cloned().collect()
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.lock().sink.is_some()
    }
}

#[cfg(test)]
pub mod mock {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    pub type Log = Arc<Mutex<Vec<[u8; 3]>>>;

    /// Records raw messages instead of touching CoreMIDI, and counts closed ports.
    struct Rec(Log, Arc<AtomicUsize>);
    impl MidiSink for Rec {
        fn bytes(&mut self, b: &[u8]) {
            let mut m = [0; 3];
            m[..b.len()].copy_from_slice(b); // real-time bytes are padded with zeros
            self.0.lock().unwrap().push(m);
        }
        fn cc(&mut self, cc: u8, value: u8) {
            self.0.lock().unwrap().push([0xB0, cc, value]);
        }
        fn note(&mut self, ch: u8, note: u8, on: bool) {
            let m = if on {
                [0x90 | ch, note, 127]
            } else {
                [0x80 | ch, note, 0]
            };
            self.0.lock().unwrap().push(m);
        }
    }
    impl Drop for Rec {
        fn drop(&mut self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// An opener whose ports all write to one log; the counter is the number of ports closed.
    pub fn opener() -> (Opener, Log, Arc<AtomicUsize>) {
        let (log, closed) = (Log::default(), Arc::new(AtomicUsize::new(0)));
        let (l, c) = (log.clone(), closed.clone());
        let open: Opener = Box::new(move |_| Ok(Box::new(Rec(l.clone(), c.clone())) as Sink));
        (open, log, closed)
    }

    pub fn failing() -> Opener {
        Box::new(|_| Err("no CoreMIDI".into()))
    }

    /// True if `m` is one momentary press (note on then off) of a single autoloop note in bank `bank` (1-4).
    pub fn is_bank_press(m: &[[u8; 3]], bank: u8) -> bool {
        let lo = 32 * (bank - 1);
        matches!(m, [[0x90, n, 127], [0x80, n2, 0]] if n == n2 && (lo..lo + 32).contains(n))
    }

    pub fn take(log: &Log) -> Vec<[u8; 3]> {
        std::mem::take(&mut *log.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::mock::take;
    use super::*;
    use crate::settings::BpmRange;
    use std::sync::atomic::Ordering;

    /// One press of the override control.
    const RELEASE: [[u8; 3]; 2] = [[0x91, 0, 127], [0x81, 0, 0]];

    #[test]
    fn percent_conversion() {
        let got = [0, 1, 50, 99, 100].map(percent_to_cc);
        assert_eq!(got, [0, 1, 64, 126, 127]); // 0.635 -> 1, 63.5 -> 64, 125.73 -> 126
    }

    fn on() -> Settings {
        Settings {
            midi_enabled: true,
            ..Default::default()
        }
    }

    /// A hub with Verse (G1 100%) and Bridge (bank 2) and the given light timing.
    fn delayed(offset: i16) -> (Hub, mock::Log) {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        hub.apply(&Settings {
            light_offset_ms: offset,
            section_levels: BTreeMap::from([
                (
                    "Verse".into(),
                    SectionCfg {
                        groups: [Some(100), None, None, None],
                        ..Default::default()
                    },
                ),
                (
                    "Bridge".into(),
                    SectionCfg {
                        bank: Some(2),
                        ..Default::default()
                    },
                ),
            ]),
            ..on()
        });
        (hub, log)
    }

    fn change(hub: &Hub, name: &str, at: Instant) {
        hub.section_scripted(Some((0, name)), false, 0.0, at);
    }

    #[test]
    fn no_delay_sends_at_once_and_negative_offsets_never_wait() {
        for off in [0, -150] {
            let (hub, log) = delayed(off);
            change(&hub, "Verse", Instant::now());
            assert_eq!(take(&log).len(), 1, "{off}");
            assert_eq!(hub.next_due(), None);
        }
    }

    #[test]
    fn delayed_section_waits_for_fire_due_and_sends_once() {
        let (hub, log) = delayed(200);
        let t0 = Instant::now();
        change(&hub, "Verse", t0);
        assert!(take(&log).is_empty());
        assert_eq!(hub.next_due(), Some(t0 + Duration::from_millis(200)));
        hub.fire_due(t0 + Duration::from_millis(199));
        assert!(take(&log).is_empty());
        hub.fire_due(t0 + Duration::from_millis(200));
        assert_eq!(take(&log).len(), 1);
        hub.fire_due(t0 + Duration::from_secs(5));
        assert!(take(&log).is_empty() && hub.next_due().is_none());
    }

    #[test]
    fn a_newer_section_replaces_the_pending_one() {
        let (hub, log) = delayed(200);
        let t0 = Instant::now();
        change(&hub, "Verse", t0);
        change(&hub, "Bridge", t0 + Duration::from_millis(50));
        hub.fire_due(t0 + Duration::from_millis(250));
        let m = take(&log);
        assert!(mock::is_bank_press(&m, 2) && m.len() == 2, "{m:?}");
    }

    #[test]
    fn table_edit_during_the_delay_waits_and_uses_the_new_table() {
        let (hub, log) = delayed(200);
        let t0 = Instant::now();
        change(&hub, "Bridge", t0);
        hub.apply(&Settings {
            light_offset_ms: 200,
            section_levels: BTreeMap::from([(
                "Bridge".into(),
                SectionCfg {
                    bank: Some(3),
                    ..Default::default()
                },
            )]),
            ..on()
        });
        assert!(take(&log).is_empty(), "no early send");
        assert_eq!(hub.next_due(), Some(t0 + Duration::from_millis(200)));
        hub.fire_due(t0 + Duration::from_millis(200));
        assert!(mock::is_bank_press(&take(&log), 3));
    }

    #[test]
    fn delay_change_reschedules_the_pending_send() {
        let (hub, log) = delayed(200);
        let t0 = Instant::now();
        change(&hub, "Verse", t0);
        let mut s = Settings {
            light_offset_ms: 400,
            ..on()
        };
        hub.apply(&s);
        assert_eq!(hub.next_due(), Some(t0 + Duration::from_millis(400)));
        s.light_offset_ms = 50;
        hub.apply(&s);
        assert_eq!(hub.next_due(), Some(t0 + Duration::from_millis(50)));
        s.light_offset_ms = 0;
        hub.apply(&s);
        assert!(take(&log).is_empty());
        hub.fire_due(t0);
        assert!(!take(&log).is_empty(), "never lost");
    }

    #[test]
    fn pending_send_during_a_scripted_skip_sends_nothing() {
        let (hub, log) = delayed(200);
        let t0 = Instant::now();
        change(&hub, "Verse", t0);
        hub.section_scripted(Some((0, "Verse")), true, 0.0, t0);
        hub.fire_due(t0 + Duration::from_secs(1));
        assert!(take(&log).is_empty() && hub.next_due().is_none());
    }

    #[test]
    fn pause_or_closing_the_port_during_the_delay_sends_nothing() {
        let (hub, log) = delayed(200);
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(1);
        change(&hub, "Verse", t0);
        hub.set_paused(true);
        hub.set_paused(false); // resume relights at once, not the dropped pending send
        assert_eq!(take(&log).len(), 1);
        hub.fire_due(later);
        assert!(take(&log).is_empty());
        change(&hub, "Bridge", t0);
        hub.apply(&Settings {
            light_offset_ms: 200,
            ..Default::default()
        });
        hub.fire_due(later);
        assert!(take(&log).is_empty() && hub.next_due().is_none());
        change(&hub, "Verse", t0);
        hub.clear_last();
        assert!(hub.next_due().is_none());
    }

    #[test]
    fn apply_opens_and_closes_the_port() {
        let (open, _, closed) = mock::opener();
        let hub = Hub::new(open);
        hub.apply(&on());
        hub.apply(&on());
        assert!(hub.is_open());
        assert_eq!(
            closed.load(Ordering::SeqCst),
            0,
            "a second save keeps the port"
        );
        hub.apply(&Settings::default());
        assert!(!hub.is_open());
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn verse_sends_four_ccs_including_zeros_then_the_bank() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let mut s = on();
        s.section_levels.insert(
            "Verse".into(),
            SectionCfg {
                bank: Some(1),
                groups: [Some(100), Some(0), Some(0), Some(0)],
                ..Default::default()
            },
        );
        hub.apply(&s);
        hub.section(Some((0, "Verse")));
        let sent = take(&log);
        assert_eq!(
            sent[..4],
            [
                [0xB0, 102, 127],
                [0xB0, 103, 0],
                [0xB0, 104, 0],
                [0xB0, 105, 0]
            ]
        );
        assert!(mock::is_bank_press(&sent[4..], 1), "{sent:?}");
        let l = hub.log();
        assert_eq!(l.len(), 6);
        assert!(
            l[1].contains("B0 67 00  CC 103 = 0 (Group 2)  [Verse]"),
            "{}",
            l[1]
        );
        let note = sent[4][1];
        assert!(
            l[4].contains(&format!(
                "90 {note:02X} 7F  Note {note} on (Bank 1, autoloop {})",
                note + 1
            )),
            "{}",
            l[4]
        );
        for i in 1..=3 {
            hub.section(Some((i, "Verse")));
        }
        assert_eq!(hub.log().len(), LOG_LEN, "bounded");
        assert!(
            !hub.log()[0].starts_with("#1 "),
            "oldest dropped, sequence keeps counting"
        );
    }

    #[test]
    fn failed_open_is_a_warning_and_retried() {
        let hub = Hub::new(mock::failing());
        hub.apply(&on());
        assert!(hub.warning().contains("no CoreMIDI"));
        hub.apply(&Settings::default());
        assert!(
            hub.warning().is_empty(),
            "turning it off clears the warning"
        );
    }

    #[test]
    fn config_change_resends_the_current_section_once() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let mut s = on();
        hub.apply(&s);
        hub.section(Some((0, "Verse")));
        assert_eq!(
            take(&log),
            [
                [0xB0, 102, 127],
                [0xB0, 103, 127],
                [0xB0, 104, 127],
                [0xB0, 105, 127]
            ],
            "default: 100% on every group, no bank"
        );
        s.section_levels.insert(
            "Chorus".into(),
            SectionCfg {
                bank: Some(1),
                groups: [None; 4],
                ..Default::default()
            },
        );
        hub.apply(&s);
        assert!(
            take(&log).is_empty(),
            "another section's edit sends nothing"
        );
        s.section_levels.insert(
            "Verse".into(),
            SectionCfg {
                bank: None,
                groups: [Some(0), None, None, None],
                ..Default::default()
            },
        );
        hub.apply(&s);
        assert_eq!(take(&log), [[0xB0, 102, 0]]);
        hub.apply(&s);
        assert!(take(&log).is_empty(), "once");
        let verse = s.section_levels.get_mut("Verse").unwrap();
        verse.bank = Some(2);
        hub.apply(&s);
        let sent = take(&log);
        assert_eq!(sent[0], [0xB0, 102, 0]);
        assert!(mock::is_bank_press(&sent[1..], 2), "a new bank is pressed");
        s.section_levels.get_mut("Verse").unwrap().groups[0] = Some(7);
        hub.apply(&s);
        assert_eq!(
            take(&log),
            [[0xB0, 102, 9]],
            "a level edit does not press the bank again"
        );
        s.section_levels.get_mut("Verse").unwrap().bank = None;
        s.section_levels.get_mut("Verse").unwrap().groups[0] = Some(0);
        hub.apply(&s);
        take(&log);
        hub.apply(&Settings::default());
        hub.apply(&s);
        assert_eq!(
            take(&log),
            [[0xB0, 102, 0]],
            "re-opening re-sends the current section"
        );
        hub.clear_last();
        hub.apply(&Settings::default());
        hub.apply(&s);
        assert!(take(&log).is_empty(), "nothing stale after clear_last");
    }

    #[test]
    fn driver_handover_on_the_same_section_does_not_repress_the_bank() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let mut s = on();
        s.section_levels.insert(
            "Chorus".into(),
            SectionCfg {
                bank: Some(1),
                groups: [Some(0), None, None, None],
                ..Default::default()
            },
        );
        hub.apply(&s);
        let ccs = [[0xB0, 102, 0]];
        hub.section(Some((0, "Chorus")));
        assert_eq!(take(&log).len(), 3);
        hub.section(Some((1, "chorus")));
        assert_eq!(take(&log), ccs, "handover: levels re-sent, no bank press");
        hub.section(Some((1, "Verse")));
        take(&log); // verse
        hub.section(Some((0, "Chorus")));
        let sent = take(&log);
        assert_eq!(sent[..1], ccs, "different section: CCs and bank");
        assert!(mock::is_bank_press(&sent[1..], 1));
        hub.section(Some((0, "")));
        hub.section(Some((0, "Chorus")));
        assert_eq!(
            take(&log).len(),
            3,
            "after an empty section the bank is pressed again"
        );
        hub.section(None);
        hub.section(Some((1, "Chorus")));
        assert_eq!(
            take(&log).len(),
            3,
            "after driver loss the bank is pressed again"
        );
    }

    #[test]
    fn paused_sends_nothing_and_resume_relights_once_with_a_bank_press() {
        let (open, log, closed) = mock::opener();
        let hub = Hub::new(open);
        let mut s = on();
        s.section_levels.insert(
            "Verse".into(),
            SectionCfg {
                bank: Some(2),
                groups: [Some(50), None, None, None],
                ..Default::default()
            },
        );
        hub.apply(&s);
        take(&log);
        hub.set_paused(true);
        assert!(hub.paused());
        hub.section(Some((0, "Verse")));
        hub.section(Some((1, "Verse"))); // handover
        hub.nudge();
        s.section_levels.get_mut("Verse").unwrap().groups[0] = Some(60);
        s.lighting_paused = true;
        hub.apply(&s); // config change, port stays open
        assert!(hub.is_open() && take(&log).is_empty(), "nothing automatic");
        s.lighting_paused = false;
        hub.apply(&s);
        let sent = take(&log);
        assert_eq!(sent[0], [0xB0, 102, 76]);
        assert!(mock::is_bank_press(&sent[1..], 2), "{sent:?}");
        hub.set_paused(false);
        assert!(take(&log).is_empty(), "no second relight");
        hub.set_paused(true);
        assert_eq!(
            take(&log),
            RELEASE,
            "the bank press engaged override: pausing releases it"
        );
        hub.set_paused(false);
        let sent = take(&log);
        assert_eq!(sent[0], [0xB0, 102, 76]);
        assert!(mock::is_bank_press(&sent[1..], 2), "{sent:?}");
        assert_eq!(closed.load(Ordering::SeqCst), 0, "port never closed");
    }

    #[test]
    fn scripted_driver_holds_lighting_back_and_relights_once_when_it_ends() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let mut s = on();
        s.section_levels.insert(
            "Verse".into(),
            SectionCfg {
                bank: Some(2),
                groups: [Some(50), None, None, None],
                ..Default::default()
            },
        );
        hub.apply(&s);
        take(&log);
        hub.section_scripted(Some((0, "Verse")), true, 0.0, Instant::now());
        hub.section_scripted(Some((1, "Verse")), true, 0.0, Instant::now()); // handover between scripted tracks
        hub.nudge();
        assert!(take(&log).is_empty() && hub.skipped() && !hub.paused());
        let relit = |sent: Vec<[u8; 3]>| {
            assert_eq!(sent[0], [0xB0, 102, 64]);
            assert!(mock::is_bank_press(&sent[1..], 2), "{sent:?}");
        };
        hub.section_scripted(Some((1, "Verse")), false, 0.0, Instant::now()); // the tag result says unscripted / track replaced
        relit(take(&log));
        assert!(!hub.skipped());
        hub.section_scripted(Some((1, "Verse")), false, 0.0, Instant::now());
        assert!(take(&log).is_empty(), "no second relight");
        // the driver changes from a scripted to an unscripted deck on the same section: one relight with a press
        hub.section_scripted(Some((1, "Verse")), true, 0.0, Instant::now());
        assert_eq!(take(&log), RELEASE);
        hub.section_scripted(Some((0, "Verse")), false, 0.0, Instant::now());
        relit(take(&log));
        // the scripted track appears after the section already started: stop, then relight on release
        hub.section_scripted(Some((0, "Verse")), true, 0.0, Instant::now());
        assert_eq!(take(&log), RELEASE);
        // setting off: lighting runs over scripted tracks, and turning it on again holds back
        s.skip_scripted_tracks = false;
        hub.apply(&s);
        relit(take(&log));
        hub.section_scripted(Some((0, "Verse")), true, 0.0, Instant::now());
        hub.section_scripted(Some((0, "Verse")), true, 0.0, Instant::now());
        assert!(take(&log).is_empty() && !hub.skipped());
        s.skip_scripted_tracks = true;
        hub.apply(&s);
        assert!(hub.skipped());
        assert_eq!(take(&log), RELEASE, "holding again releases the override");
        // manual pause wins and is not reported as a skip; ending the script alone does not resume
        hub.set_paused(true);
        assert!(!hub.skipped());
        hub.section_scripted(Some((0, "Verse")), false, 0.0, Instant::now());
        assert!(take(&log).is_empty() && hub.paused());
        hub.set_paused(false);
        relit(take(&log));
    }

    fn hub_with_bank_section(bank: u8, seed: u64) -> (Hub, mock::Log) {
        let (open, log, _) = mock::opener();
        let hub = Hub::seeded(open, seed);
        let mut s = on();
        for (name, b) in [("Verse", bank), ("Chorus", bank)] {
            s.section_levels.insert(
                name.into(),
                SectionCfg {
                    bank: Some(b),
                    groups: [None; 4],
                    ..Default::default()
                },
            );
        }
        hub.apply(&s);
        (hub, log)
    }

    /// Alternates two sections so every call presses the bank; returns the notes pressed.
    fn presses(hub: &Hub, log: &mock::Log, n: usize) -> Vec<u8> {
        (0..n)
            .map(|i| {
                hub.section(Some((0, if i % 2 == 0 { "Verse" } else { "Chorus" })));
                take(log)[0][1]
            })
            .collect()
    }

    #[test]
    fn bank_notes_stay_in_range_never_repeat_and_reach_all_32() {
        for bank in 1..=4u8 {
            let (hub, log) = hub_with_bank_section(bank, 7 * u64::from(bank));
            let notes = presses(&hub, &log, 2000);
            let lo = 32 * (bank - 1);
            assert!(
                notes.iter().all(|n| (lo..lo + 32).contains(n)),
                "bank {bank}"
            );
            assert!(
                notes.windows(2).all(|w| w[0] != w[1]),
                "bank {bank} repeated"
            );
            let seen: std::collections::HashSet<_> = notes.iter().collect();
            assert_eq!(seen.len(), 32, "bank {bank} reaches every autoloop");
        }
    }

    fn loops_hub(loops: Vec<u8>) -> (Hub, mock::Log) {
        let (open, log, _) = mock::opener();
        let hub = Hub::seeded(open, 5);
        let mut s = on();
        for name in ["Verse", "Chorus"] {
            s.section_levels.insert(
                name.into(),
                SectionCfg {
                    bank: Some(2),
                    loops: loops.clone(),
                    ..Default::default()
                },
            );
        }
        hub.apply(&s);
        (hub, log)
    }

    #[test]
    fn loop_subset_stays_inside_its_set_and_never_repeats() {
        let (hub, log) = loops_hub(vec![3, 4, 30]);
        let notes = presses(&hub, &log, 600);
        assert!(notes.iter().all(|n| [34, 35, 61].contains(n)), "{notes:?}");
        assert!(notes.windows(2).all(|w| w[0] != w[1]));
        assert_eq!(
            notes.iter().collect::<std::collections::HashSet<_>>().len(),
            3
        );
        let (hub, log) = loops_hub(vec![1, 32]);
        let notes = presses(&hub, &log, 50);
        assert!(
            notes.windows(2).all(|w| w[0] != w[1]),
            "two loops alternate"
        );
    }

    #[test]
    fn single_loop_subset_repeats_and_a_stale_last_note_is_ignored() {
        let (hub, log) = loops_hub(vec![7]);
        assert!(presses(&hub, &log, 20).iter().all(|&n| n == 38));
        // last note (an unrestricted pick) lies outside the new set: no panic, still inside the set
        let (open, log, _) = mock::opener();
        let hub = Hub::seeded(open, 3);
        let mut s = on();
        let cfg = |loops| SectionCfg {
            bank: Some(1),
            loops,
            ..Default::default()
        };
        s.section_levels.insert("Verse".into(), cfg(vec![]));
        hub.apply(&s);
        hub.section(Some((0, "Verse")));
        take(&log);
        s.section_levels.insert("Verse".into(), cfg(vec![31, 32]));
        hub.apply(&s);
        assert!([30, 31].contains(&take(&log)[0][1]));
    }

    #[test]
    fn changing_only_the_loop_set_presses_again() {
        let (hub, log) = loops_hub(vec![]);
        hub.section(Some((0, "Verse")));
        take(&log);
        let mut s = on();
        let mut cfg = |loops| {
            s.section_levels.insert(
                "Verse".into(),
                SectionCfg {
                    bank: Some(2),
                    loops,
                    ..Default::default()
                },
            );
        };
        cfg(vec![9, 10]);
        hub.apply(&s);
        let m = take(&log);
        assert!(m.len() == 2 && [40, 41].contains(&m[0][1]), "{m:?}");
        hub.apply(&s);
        assert!(take(&log).is_empty(), "unchanged settings do not press");
    }

    #[test]
    fn a_full_loop_list_from_a_file_means_all_and_does_not_re_press() {
        let (hub, log) = loops_hub(vec![]);
        hub.section(Some((0, "Verse")));
        take(&log);
        let json = format!(
            r#"{{"midiEnabled":true,"sectionLevels":{{"Verse":{{"bank":2,"loops":{:?}}}}}}}"#,
            (1..=32).collect::<Vec<u8>>()
        );
        let s: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(s.section_levels["Verse"].loop_mask(), 0);
        hub.apply(&s);
        assert!(take(&log).is_empty());
    }

    #[test]
    fn each_bank_remembers_its_own_last_note() {
        let (open, log, _) = mock::opener();
        let hub = Hub::seeded(open, 99);
        let mut s = on();
        for (name, b) in [("Verse", 1), ("Chorus", 2), ("Drop", 1)] {
            s.section_levels.insert(
                name.into(),
                SectionCfg {
                    bank: Some(b),
                    groups: [None; 4],
                    ..Default::default()
                },
            );
        }
        hub.apply(&s);
        let mut last = [None::<u8>; 3];
        for i in 0..600 {
            // Verse and Drop share bank 1; Chorus (bank 2) sits between them.
            let k = i % 3;
            hub.section(Some((0, ["Verse", "Chorus", "Drop"][k])));
            let note = take(&log)[0][1];
            let bank_idx = usize::from(note >= 32);
            let prev = [last[0], last[1], last[0]][k];
            assert_ne!(Some(note), prev, "step {i}");
            last[if bank_idx == 0 { 0 } else { 1 }] = Some(note);
        }
    }

    #[test]
    fn bank_press_log_text() {
        let (hub, log) = hub_with_bank_section(2, 1);
        hub.section(Some((0, "Verse")));
        let note = take(&log)[0][1];
        let l = hub.log();
        let n = note - 31;
        assert!(
            l[0].contains(&format!(
                "90 {note:02X} 7F  Note {note} on (Bank 2, autoloop {n})  [Verse]"
            )),
            "{}",
            l[0]
        );
        assert!(
            l[1].contains(&format!(
                "80 {note:02X} 00  Note {note} off (Bank 2, autoloop {n})  [Verse]"
            )),
            "{}",
            l[1]
        );
    }

    #[test]
    fn nudge_wiggles_each_group_then_lands_on_the_target() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        hub.nudge();
        assert!(take(&log).is_empty(), "closed port: no-op");
        let mut s = on();
        s.section_levels.insert(
            "Verse".into(),
            SectionCfg {
                bank: Some(1),
                groups: [Some(100), Some(0), Some(50), None],
                ..Default::default()
            },
        );
        assert!(hub.apply(&s), "port just opened");
        hub.nudge();
        let full = |cc| [[0xB0, cc, 126], [0xB0, cc, 127]];
        let want: Vec<[u8; 3]> = GROUP_CC.iter().flat_map(|c| full(*c)).collect();
        assert_eq!(take(&log), want, "no section: full, no notes");
        hub.nudge();
        assert_eq!(take(&log), want, "again is fine");
        assert!(hub.log().last().unwrap().contains("[connect nudge]"));
        hub.section(Some((0, "Verse")));
        take(&log);
        hub.nudge();
        let c = |cc, v| [0xB0, cc, v];
        assert_eq!(
            take(&log),
            [
                c(102, 126),
                c(102, 127),
                c(103, 1),
                c(103, 0),
                c(104, 65),
                c(104, 64),
                c(105, 126),
                c(105, 127)
            ],
            "targets follow the active section; an unset group is full"
        );
        hub.section(Some((0, "Verse")));
        assert!(take(&log).is_empty(), "same section: nothing re-sent");
        hub.section(Some((1, "Verse")));
        assert_eq!(take(&log).len(), 3, "handover relights levels, no bank");
        hub.apply(&Settings::default());
        hub.nudge();
        assert!(take(&log).is_empty(), "disabled: no-op");
    }

    #[test]
    fn override_is_released_once_per_hold_and_only_after_a_bank_press() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let mut s = on();
        for (name, bank) in [("Verse", Some(1)), ("Plain", None)] {
            s.section_levels.insert(
                name.into(),
                SectionCfg {
                    bank,
                    groups: [None; 4],
                    ..Default::default()
                },
            );
        }
        s.lighting_paused = true;
        hub.apply(&s); // held when the port opens
        assert!(take(&log).is_empty());
        hub.set_paused(false);
        // a section without a bank never engages override
        hub.section(Some((0, "Plain")));
        take(&log);
        hub.set_paused(true);
        assert!(take(&log).is_empty(), "no bank press, no release");
        hub.set_paused(false);
        // bank press, then a pause releases exactly once
        hub.section(Some((0, "Verse")));
        assert!(mock::is_bank_press(&take(&log)[..], 1));
        hub.set_paused(true);
        assert_eq!(take(&log), RELEASE);
        assert!(hub
            .log()
            .last()
            .unwrap()
            .contains("91 00 7F  Note 0 on / off ch2 (Override Scripted Tracks)  [release scripted-track override]"));
        hub.set_paused(true);
        s.lighting_paused = true;
        hub.apply(&s);
        assert!(take(&log).is_empty(), "once per hold");
        // resume sends no release; the relight's bank press re-arms
        hub.set_paused(false);
        assert!(
            take(&log).iter().all(|m| m[0] & 0x0F == 0),
            "no channel 2 message"
        );
        hub.set_paused(true);
        assert_eq!(take(&log), RELEASE);
        // a scripted skip releases too; a closed port sends nothing
        hub.set_paused(false);
        take(&log);
        hub.section_scripted(Some((0, "Verse")), true, 0.0, Instant::now());
        assert_eq!(take(&log), RELEASE);
        hub.section_scripted(Some((0, "Verse")), false, 0.0, Instant::now());
        take(&log);
        hub.apply(&Settings::default());
        hub.apply(&s); // reopens already paused
        assert!(
            take(&log).is_empty(),
            "closing the port forgets the override"
        );
    }

    /// Verse sends only Group 1 = `pct`%, so the first CC tells which table was used.
    fn verse(pct: u8, bank: Option<u8>) -> BTreeMap<String, SectionCfg> {
        BTreeMap::from([(
            "Verse".to_string(),
            SectionCfg {
                bank,
                groups: [Some(pct), None, None, None],
                ..Default::default()
            },
        )])
    }

    fn ranged() -> Settings {
        let range = |min, max, pct, bank| BpmRange {
            min,
            max,
            sections: verse(pct, bank),
        };
        Settings {
            midi_enabled: true,
            section_levels: verse(10, None),
            bpm_ranges: vec![
                range(Some(125.0), None, 40, Some(3)),
                range(None, Some(100.0), 20, None),
                range(Some(100.0), Some(125.0), 30, Some(2)),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn bpm_picks_the_table_at_the_section_message() {
        let level = |bpm| {
            let (open, log, _) = mock::opener();
            let hub = Hub::new(open);
            hub.apply(&ranged());
            hub.section_at(Some((0, "Verse")), bpm);
            take(&log)[0][2]
        };
        let pct = percent_to_cc;
        assert_eq!(level(95.0), pct(20));
        assert_eq!(level(110.0), pct(30));
        assert_eq!(level(130.0), pct(40));
        assert_eq!(level(100.0), pct(30), "half-open: 100 belongs to 100-125");
        assert_eq!(level(125.0), pct(40));
        assert_eq!(level(0.0), pct(10), "unknown tempo uses the default table");
        let mut gap = ranged();
        gap.bpm_ranges.remove(1); // nothing below 100 now
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        hub.apply(&gap);
        hub.section_at(Some((0, "Verse")), 80.0);
        assert_eq!(take(&log)[0][2], pct(10), "no matching range");
    }

    #[test]
    fn tempo_drift_inside_a_section_sends_nothing() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        hub.apply(&ranged());
        hub.section_at(Some((0, "Verse")), 95.0);
        take(&log);
        hub.section_at(Some((0, "Verse")), 130.0);
        hub.section_at(Some((0, "Verse")), 110.0);
        assert!(take(&log).is_empty());
        hub.section_at(Some((0, "Verse")), 130.0);
        hub.section_at(None, 130.0);
        hub.section_at(Some((0, "Verse")), 130.0); // a new section message picks anew
        assert_eq!(take(&log)[0][2], percent_to_cc(40));
    }

    #[test]
    fn apply_compares_against_the_table_of_the_last_send() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        hub.apply(&ranged());
        hub.section_at(Some((0, "Verse")), 130.0); // table 125+, bank 3
        assert!(mock::is_bank_press(&take(&log)[1..], 3));
        let mut s = ranged();
        s.bpm_ranges[2].sections = verse(99, Some(1)); // 100-125: not in force
        s.section_levels = verse(98, Some(4));
        hub.apply(&s);
        assert!(take(&log).is_empty(), "other tables never re-send");
        s.bpm_ranges[0].sections = verse(50, Some(3)); // levels only: re-send CCs, no press
        hub.apply(&s);
        assert_eq!(take(&log), [[0xB0, GROUP_CC[0], percent_to_cc(50)]]);
        s.bpm_ranges[0].sections = verse(50, Some(1)); // bank changed: press again
        hub.apply(&s);
        assert!(mock::is_bank_press(&take(&log)[1..], 1));
        s.bpm_ranges.remove(0); // the range in force is gone: the default table takes over
        hub.apply(&s);
        assert_eq!(take(&log)[0][2], percent_to_cc(98));
    }

    #[test]
    fn resume_from_pause_uses_the_current_tempo() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        hub.apply(&ranged());
        hub.section_at(Some((0, "Verse")), 95.0);
        hub.set_paused(true);
        hub.set_tempo(130.0); // tempo moved while paused
        take(&log);
        hub.set_paused(false);
        assert_eq!(take(&log)[0][2], percent_to_cc(40));
    }

    #[test]
    fn apply_resume_lights_for_the_current_tempo() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let mut s = ranged();
        hub.apply(&s);
        hub.section_at(Some((0, "Verse")), 95.0);
        s.skip_scripted_tracks = true;
        hub.section_scripted(Some((0, "Verse")), true, 95.0, Instant::now()); // held: scripted track
        hub.set_tempo(130.0);
        take(&log);
        s.skip_scripted_tracks = false; // un-skip in Settings
        hub.apply(&s);
        assert_eq!(take(&log)[0][2], percent_to_cc(40));
    }

    #[test]
    fn midi_only_never_holds_for_scripted_tracks() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let mut s = ranged();
        s.skip_scripted_tracks = true;
        s.midi_only = true;
        hub.apply(&s);
        take(&log);
        hub.section_scripted(Some((0, "Verse")), true, 95.0, Instant::now());
        assert!(!take(&log).is_empty(), "lights run over a scripted track");
    }

    #[test]
    fn output_choice_picks_by_id_then_name_and_never_substitutes() {
        let ports = [("1".into(), "A".to_string()), ("2".into(), "B".to_string())];
        let c = |name: &str, id: Option<&str>| OutputChoice {
            name: name.into(),
            id: id.map(Into::into),
        };
        assert_eq!(
            pick_port(&ports, &c("B", Some("1"))),
            Some(0),
            "id wins over a stale name"
        );
        assert_eq!(
            pick_port(&ports, &c("B", Some("9"))),
            Some(1),
            "unknown id falls back to the name"
        );
        assert_eq!(pick_port(&ports, &c("B", None)), Some(1));
        assert_eq!(
            pick_port(&ports, &c("C", Some("9"))),
            None,
            "missing: no other port"
        );
    }

    #[test]
    fn changing_the_output_reopens_the_port_and_default_stays_default() {
        let seen: std::sync::Arc<Mutex<Vec<Option<OutputChoice>>>> = Default::default();
        let (s2, (open, _, closed)) = (seen.clone(), mock::opener());
        let hub = Hub::new(Box::new(move |c| {
            s2.lock().unwrap().push(c.clone());
            open(c)
        }));
        hub.apply(&on());
        hub.apply(&on());
        assert_eq!(seen.lock().unwrap().len(), 1, "same choice: no reopen");
        let iac = Some(OutputChoice {
            name: "IAC".into(),
            id: Some("7".into()),
        });
        hub.apply(&Settings {
            midi_output: iac.clone(),
            ..on()
        });
        assert_eq!(*seen.lock().unwrap(), [None, iac]);
        assert_eq!(closed.load(Ordering::SeqCst), 1, "old port closed");
        hub.apply(&on());
        assert_eq!(
            seen.lock().unwrap().last(),
            Some(&None),
            "back to the default"
        );
    }

    #[test]
    fn tick_grid_math() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        // 120 BPM: a beat is 500 ms, a tick 500/24 ms.
        let mut g = Grid::new(t0, 120.0, Some(24));
        assert_eq!((g.at, g.k), (t0, 0), "tick 0 lands on the beat");
        g.advance();
        assert_eq!(g.k, 1);
        assert!(((g.at - t0).as_secs_f64() - 0.5 / 24.0).abs() < 1e-9);
        for _ in 1..23 {
            g.advance();
        }
        assert_eq!(g.k, 23);
        assert!(((g.at - t0).as_secs_f64() - 0.5 * 23.0 / 24.0).abs() < 1e-6);
        g.advance();
        assert!(g.done(), "24 sent: wait for the next beat");
        // A stall skips to the latest overdue tick instead of bursting.
        let mut g = Grid::new(t0, 120.0, Some(24));
        g.advance();
        g.skip(ms(250));
        assert_eq!(g.k, 12);
        let mut g = Grid::new(t0, 120.0, Some(24));
        g.skip(ms(600));
        assert!(g.done(), "no beat came: the clock stopped");
        // Free-run never runs out and wraps k.
        let mut g = Grid::new(t0, 120.0, None);
        g.skip(ms(1100));
        assert!(!g.done() && g.k == 4, "{g:?}");
    }

    #[test]
    fn spp_encoding() {
        assert_eq!(spp_of(0), 0);
        assert_eq!(spp_of(1), 4);
        assert_eq!(spp_of(4095), 16380);
        assert_eq!(spp_of(4096), 0, "16384 sixteenths wrap to 0");
        assert_eq!(spp_of(4097), 4);
        assert_eq!(spp_of(-1), 16380);
        let (open, log, _) = mock::opener();
        let mut sink = open(&None).unwrap();
        Out::Spp(200).write(&mut sink); // 200 = 1 * 128 + 72
        Out::Spp(16383).write(&mut sink);
        assert_eq!(take(&log), [[0xF2, 72, 1], [0xF2, 127, 127]], "LSB first");
    }

    const BASE: Opts = Opts {
        transport: false,
        free_run: false,
    };
    const TRANSPORT: Opts = Opts {
        transport: true,
        free_run: false,
    };
    const FREE: Opts = Opts {
        transport: false,
        free_run: true,
    };
    const BOTH: Opts = Opts {
        transport: true,
        free_run: true,
    };

    /// Drives a `Sched` on synthetic time: `beats` are (ms, bpm, pos), `playing` (ms, deck playing). Returns each
    /// message sent with its time in ms.
    fn sim(
        o: Opts,
        beats: &[(u64, f64, i64)],
        playing: &[(u64, bool)],
        end: u64,
    ) -> Vec<(f64, Out)> {
        let t0 = Instant::now();
        let mut s = Sched::default();
        let (mut out, mut now, mut bi, mut pi) = (vec![], 0.0f64, 0, 0);
        let at = |ms: f64| t0 + Duration::from_secs_f64(ms / 1000.0);
        loop {
            while bi < beats.len() && beats[bi].0 as f64 <= now {
                let (ms, bpm, pos) = beats[bi];
                s.on_beat(at(ms as f64), bpm, pos, o);
                bi += 1;
            }
            while pi < playing.len() && playing[pi].0 as f64 <= now {
                s.stopped = !playing[pi].1;
                pi += 1;
            }
            let ext = beats
                .get(bi)
                .map(|b| b.0 as f64)
                .into_iter()
                .chain(playing.get(pi).map(|p| p.0 as f64))
                .fold(f64::MAX, f64::min);
            match s.poll(at(now), o) {
                Some((t, d)) if t <= at(now) + Duration::from_micros(1) => {
                    for m in s.fire(d) {
                        out.push((now, m));
                    }
                }
                due => {
                    let next = due
                        .map_or(f64::MAX, |(t, _)| {
                            t.duration_since(t0).as_secs_f64() * 1000.0
                        })
                        .min(ext);
                    if next > end as f64 {
                        return out;
                    }
                    now = next.max(now);
                }
            }
        }
    }

    fn msgs(v: &[(f64, Out)]) -> Vec<Out> {
        v.iter().map(|x| x.1).collect()
    }

    fn ticks_between(v: &[(f64, Out)], a: f64, b: f64) -> usize {
        v.iter()
            .filter(|x| x.1 == Out::Tick && x.0 >= a && x.0 < b)
            .count()
    }

    fn ticks_per_beat_after(v: &[(f64, Out)], from: f64) {
        // Exactly 24 ticks in each whole beat once the grid has settled on the last tempo.
        let t: Vec<f64> = v.iter().filter(|x| x.1 == Out::Tick && x.0 >= from).map(|x| x.0).collect();
        assert!(t.len() >= 48, "{} ticks", t.len());
    }

    #[test]
    fn shorter_beat_after_late_beat_does_not_panic() {
        // A beat j ticks past tick 0 whose new tempo is shorter than j old ticks used to give a negative spacing.
        for beats in [
            vec![(0, 120.0, 0), (500, 5000.0, 1)],
            vec![(0, 120.0, 0), (120, 120.0, 1), (5000 - 4000, 5000.0, 2)],
        ] {
            let v = sim(FREE, &beats, &[(0, true)], 3000);
            ticks_per_beat_after(&v, 600.0);
        }
        // Absurd tempos are clamped (1..=1000 BPM), never a panic or a zero-length tick.
        let beats = [(0, 120.0, 0), (500, 1e9, 1), (520, 1e300, 2), (540, 1e-300, 3), (560, 1e308, 4)];
        sim(FREE, &beats, &[(0, true)], 3000);
    }

    #[test]
    fn tempo_jump_sweep_keeps_24_ticks_per_beat() {
        for from in [60.0, 120.0, 140.0] {
            for mult in [0.04, 0.25, 0.5, 2.0, 4.0, 8.0, 24.0] {
                let to = from * mult;
                if !(20.0..=1000.0).contains(&to) {
                    continue;
                }
                let mut beats = vec![];
                let (mut t, mut p) = (0.0, 0);
                for _ in 0..4 {
                    beats.push((t as u64, from, p));
                    t += 60000.0 / from;
                    p += 1;
                }
                for _ in 0..12 {
                    beats.push((t as u64, to, p));
                    t += 60000.0 / to;
                    p += 1;
                }
                let end = t as u64 + 100;
                let v = sim(FREE, &beats, &[(0, true)], end);
                // Last 4 beats at the new tempo: 24 ticks each.
                let (a, b) = (beats[beats.len() - 5].0 as f64, beats[beats.len() - 1].0 as f64);
                let n = ticks_between(&v, a + 30.0, b + 30.0);
                assert!((95..=97).contains(&n), "{from} -> {to}: {n} ticks in 4 beats");
            }
        }
    }

    #[test]
    fn options_off_is_one_beat_of_ticks_then_silence() {
        // Seeks, a stopped deck and big positions change nothing without the options.
        let v = sim(BASE, &[(0, 120.0, 5), (500, 120.0, 99)], &[(100, false)], 3000);
        let want: Vec<Out> = vec![Out::Tick; 48];
        assert_eq!(msgs(&v), want, "24 per beat, nothing else");
        assert!((v[0].0 - 25.0).abs() < 0.01, "tick 0 runs CLOCK_LAG behind the beat");
        assert_eq!(ticks_between(&v, 24.5, 524.5), 24);
    }

    #[test]
    fn transport_first_beat_start_or_spp_continue() {
        let v = sim(TRANSPORT, &[(0, 120.0, 0)], &[], 900);
        assert_eq!(&msgs(&v)[..2], [Out::Start, Out::Tick]);
        let v = sim(TRANSPORT, &[(0, 120.0, -3)], &[], 900);
        assert_eq!(&msgs(&v)[..2], [Out::Start, Out::Tick], "before the downbeat");
        let v = sim(TRANSPORT, &[(0, 120.0, 17)], &[], 900);
        assert_eq!(&msgs(&v)[..3], [Out::Spp(68), Out::Continue, Out::Tick]);
        assert_eq!(v[0].0, v[2].0, "all before tick 0, at the beat");
    }

    #[test]
    fn transport_consecutive_beats_are_quiet_then_silence_stops_once() {
        let beats = [(0, 120.0, 8), (500, 120.0, 9), (1000, 120.0, 10)];
        let v = sim(TRANSPORT, &beats, &[], 4000);
        let m = msgs(&v);
        assert_eq!(m.iter().filter(|o| **o == Out::Tick).count(), 72);
        assert_eq!(&m[..2], [Out::Spp(32), Out::Continue]);
        let others = m.iter().filter(|o| !matches!(o, Out::Tick)).count();
        assert_eq!(others, 3, "SPP, Continue, one Stop");
        assert_eq!(*m.last().unwrap(), Out::Stop);
        // Stop lands after the next beat was due (1500 ms) plus the margin, not before.
        let t = v.last().unwrap().0;
        assert!((1500.0..1500.0 + 400.0).contains(&t), "{t}");
        // A beat after the silence starts again.
        let v = sim(TRANSPORT, &[(0, 120.0, 8), (3000, 120.0, 40)], &[], 4000);
        let m = msgs(&v);
        let want = [Out::Spp(160), Out::Continue, Out::Tick];
        assert!(m.windows(3).any(|w| w == want), "{m:?}");
        assert!(m.contains(&Out::Stop));
    }

    #[test]
    fn transport_seek_sends_stop_spp_continue_before_tick_zero() {
        let beats = [
            (0, 120.0, 8),
            (500, 120.0, 9),
            (1000, 120.0, 40),
            (1500, 120.0, 41),
        ];
        let m = msgs(&sim(TRANSPORT, &beats, &[], 1900));
        let i = m.iter().position(|o| *o == Out::Stop).unwrap();
        assert_eq!(
            m[i..i + 4],
            [Out::Stop, Out::Spp(160), Out::Continue, Out::Tick]
        );
        let others = m.iter().filter(|o| !matches!(o, Out::Tick)).count();
        assert_eq!(others, 5, "no chatter on beat 41: {m:?}");
        // A jump back to the start restarts with Start.
        let m = msgs(&sim(TRANSPORT, &[(0, 120.0, 8), (500, 120.0, 0)], &[], 900));
        let i = m.iter().position(|o| *o == Out::Stop).unwrap();
        assert_eq!(m[i..i + 3], [Out::Stop, Out::Start, Out::Tick]);
    }

    #[test]
    fn free_run_keeps_ticking_and_keeps_the_grid_phase() {
        // Beats 3 ms off the grid barely move the ticks: a share of the error, spread over the next beat.
        let beats = [(0, 120.0, 0), (503, 120.0, 1), (998, 120.0, 2)];
        let v = sim(FREE, &beats, &[], 2000);
        assert!(msgs(&v).iter().all(|o| *o == Out::Tick));
        for (k, x) in v.iter().enumerate() {
            let want = k as f64 * 500.0 / 24.0;
            assert!((x.0 - want).abs() < 0.5, "tick {k} at {}", x.0);
        }
        assert!(v.len() >= 95, "ticks past 24 and between beats: {}", v.len());
        // A beat over a quarter beat off re-anchors: its tick 0 lands on it.
        let v = sim(FREE, &[(0, 120.0, 0), (630, 120.0, 1)], &[], 1000);
        assert!(v.iter().any(|x| (x.0 - 630.0).abs() < 0.01), "re-anchored");
        // Tempo follows at a beat: the next beat's tick 0 lands one 60 BPM beat later, then ticks are 41.67 ms apart.
        let v = sim(FREE, &[(0, 120.0, 0), (500, 60.0, 1)], &[], 2000);
        let after: Vec<f64> = v.iter().map(|x| x.0).filter(|t| *t >= 1499.0).collect();
        assert!((after[0] - 1500.0).abs() < 0.01, "{after:?}");
        assert!((after[1] - after[0] - 1000.0 / 24.0).abs() < 0.01, "{after:?}");
    }

    #[test]
    fn jittery_beats_give_a_steady_clock() {
        // Beats arriving up to 15 ms either side of their time (late by 15 on average) or on a 20 ms sampling grid,
        // as live OSC does; also with a reported tempo a little off the real one, or noisy.
        let mut seed = 7u64;
        let mut rand = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        // (case, real BPM, reported BPM noise ±, 20 ms sampling instead of ±15 ms)
        let cases = [
            ("±15 ms", 122.0, 0.0, false),
            ("20 ms sampling", 122.0, 0.0, true),
            ("beats at 121.6", 121.6, 0.0, false),
            ("beats at 122.4", 122.4, 0.0, false),
            ("reported tempo ±0.2", 122.0, 0.2, false),
        ];
        for (name, real, noise, sampled) in cases {
            let period = 60_000.0 / real;
            let beats: Vec<(u64, f64, i64)> = (0..64)
                .map(|i| {
                    let t = period * i as f64;
                    let t = if sampled { (t / 20.0).ceil() * 20.0 } else { t + 30.0 * rand() };
                    (t as u64, 122.0 + noise * (2.0 * rand() - 1.0), i + 1)
                })
                .collect();
            let last = beats.last().unwrap().0 as f64;
            for o in [BASE, FREE] {
                let v = sim(o, &beats, &[], last as u64 + 1500);
                let t: Vec<f64> = v.iter().filter(|x| x.1 == Out::Tick).map(|x| x.0).collect();
                if !o.free_run {
                    assert_eq!(t.len(), 64 * 24, "{name}: 24 per beat, none dropped or doubled");
                    let after = t.iter().filter(|x| **x > last).count();
                    assert!((24..=26).contains(&after), "{name}: a beat of ticks after the last one: {after}");
                }
                // Past the first few beats (the loop settling), every tick interval and every 24-tick window holds.
                let t: Vec<f64> = t.into_iter().filter(|x| *x > 4.0 * period && *x < last).collect();
                let dev = t.windows(2).map(|w| (w[1] - w[0] - period / 24.0).abs()).fold(0.0, f64::max);
                // (A reported tempo off the real one may pause a tick for under a millisecond while it is learnt.)
                assert!(dev < 1.0, "{name} free-run={}: tick interval off by {dev} ms", o.free_run);
                // A tempo reported off the real one is learnt over a few dozen beats (without ever pausing the ticks).
                let settled = if real == 122.0 { 0.0 } else { 32.0 * period };
                for w in t.windows(25).filter(|w| w[0] > settled) {
                    let bpm = 60_000.0 / (w[24] - w[0]);
                    // A noisy reported tempo passes through, halved, on top of the arrival jitter.
                    let tol = 0.5 + noise / 2.0;
                    assert!((bpm - real).abs() < tol, "{name} free-run={}: window at {bpm}", o.free_run);
                }
            }
        }
        // A tempo ride (122 -> 126 -> 118 over a few beats each): the ticks follow without pausing or bunching up.
        for o in [BASE, FREE] {
            let (mut t, mut beats) = (0.0, vec![]);
            for i in 0..48 {
                let bpm = match i {
                    0..8 => 122.0,
                    8..16 => 122.0 + 0.5 * (i - 7) as f64,
                    16..24 => 126.0,
                    24..40 => 126.0 - 0.5 * (i - 23) as f64,
                    _ => 118.0,
                };
                beats.push((t as u64, bpm, i + 1));
                t += 60_000.0 / bpm;
            }
            let v = sim(o, &beats, &[], t as u64);
            let t: Vec<f64> = v.iter().map(|x| x.0).filter(|x| *x > 1000.0 && *x < beats[47].0 as f64).collect();
            for w in t.windows(2) {
                assert!((15.0..22.0).contains(&(w[1] - w[0])), "free-run={}: {w:?}", o.free_run);
            }
        }
        // A seek (no transport) landing 80 ms early: tick 0 is on the new phase one beat later, none dropped.
        for o in [BASE, FREE] {
            let lag = if o.free_run { 0.0 } else { CLOCK_LAG.as_secs_f64() * 1000.0 };
            let v = sim(o, &[(0, 120.0, 1), (500, 120.0, 2), (920, 120.0, 40), (1420, 120.0, 41)], &[], 2500);
            let t: Vec<f64> = v.iter().map(|x| x.0).collect();
            assert!(t.iter().any(|x| (x - 1420.0 - lag).abs() < 0.01), "free-run={}: {t:?}", o.free_run);
            if !o.free_run {
                assert_eq!(t.len(), 96);
            }
        }
        // A beat later than the lag: the ticks pause for it, then resume where they stopped (nothing skipped).
        let v = sim(BASE, &[(0, 120.0, 1), (500, 120.0, 2), (1040, 120.0, 3)], &[], 3000);
        assert_eq!(v.len(), 72);
        let t: Vec<f64> = v.iter().map(|x| x.0).collect();
        assert!(t.windows(2).all(|w| w[1] - w[0] > 15.0), "{t:?}");
    }

    #[test]
    fn free_run_with_transport_stops_on_deck_stop_and_resumes() {
        let beats = [
            (0, 120.0, 8),
            (500, 120.0, 9),
            (1000, 120.0, 10),
            (2500, 120.0, 10),
        ];
        let v = sim(BOTH, &beats, &[(1200, false), (2400, true)], 3000);
        let m = msgs(&v);
        assert_eq!(&m[..2], [Out::Spp(32), Out::Continue]);
        let stop = v.iter().find(|x| x.1 == Out::Stop).unwrap().0;
        assert!((1200.0..1210.0).contains(&stop), "{stop}");
        assert_eq!(m.iter().filter(|o| **o == Out::Stop).count(), 1, "once");
        assert!(ticks_between(&v, 1300.0, 2400.0) > 40, "ticks continue");
        let i = m.iter().rposition(|o| *o == Out::Spp(40)).unwrap();
        assert_eq!(m[i + 1..i + 3], [Out::Continue, Out::Tick]);
        // Without transport a stopped deck changes nothing.
        let v = sim(FREE, &beats, &[(1200, false)], 3000);
        assert!(msgs(&v).iter().all(|o| *o == Out::Tick));
    }

    /// Runs the due message of a hub's schedule through its port, as the clock thread would.
    fn fire_one(hub: &Hub) {
        let o = hub.opts();
        let mut sc = hub.sched.lock().unwrap();
        let (_, d) = sc.poll(Instant::now(), o).unwrap();
        let outs = sc.fire(d);
        drop(sc);
        hub.emit(&outs);
    }

    #[test]
    fn hub_transport_bytes_and_stop_on_clock_off() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let s = Settings {
            midi_clock: true,
            midi_transport: true,
            ..Default::default()
        };
        hub.apply(&s);
        take(&log);
        hub.beat(120.0, 0, Instant::now());
        fire_one(&hub);
        assert_eq!(take(&log), [[0xFA, 0, 0], [0xF8, 0, 0]]);
        let no_transport = Settings {
            midi_transport: false,
            ..s.clone()
        };
        hub.apply(&no_transport);
        assert_eq!(take(&log), [[0xFC, 0, 0]], "transport off stops it");
        hub.apply(&s);
        hub.beat(120.0, 9, Instant::now());
        fire_one(&hub);
        assert_eq!(take(&log), [[0xF2, 36, 0], [0xFB, 0, 0], [0xF8, 0, 0]]);
        hub.apply(&Settings::default());
        assert_eq!(take(&log), [[0xFC, 0, 0]], "clock off: Stop, then the port closes");
        assert!(!hub.is_open());
        hub.apply(&s);
        take(&log);
        hub.clear_clock();
        assert!(take(&log).is_empty(), "no Stop when nothing was started");
        hub.beat(120.0, 9, Instant::now());
        fire_one(&hub);
        take(&log);
        hub.clear_clock();
        assert_eq!(take(&log), [[0xFC, 0, 0]], "bridge stop");
    }

    #[test]
    fn unticking_free_run_winds_the_grid_down_and_stops_the_transport() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let s = Settings {
            midi_clock: true,
            midi_transport: true,
            midi_clock_free_run: true,
            ..Default::default()
        };
        hub.apply(&s);
        take(&log);
        hub.beat(120.0, 8, Instant::now());
        fire_one(&hub);
        assert!(hub.sched.lock().unwrap().grid.unwrap().left.is_none());
        hub.apply(&Settings {
            midi_clock_free_run: false,
            ..s
        });
        assert!(hub.sched.lock().unwrap().grid.unwrap().left.is_some(), "bounded");
        // No beats ever come: the ticks end and the silence rule sends the Stop.
        let far = Instant::now() + Duration::from_secs(30);
        let mut sc = hub.sched.lock().unwrap();
        let (_, d) = sc.poll(far, hub.opts()).unwrap();
        assert_eq!(d, Due::Stop);
        assert_eq!(sc.fire(d), [Out::Stop]);
    }

    #[test]
    fn index_release_leaves_the_clock_alone() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        hub.apply(&Settings {
            midi_clock: true,
            midi_transport: true,
            ..Default::default()
        });
        take(&log);
        hub.beat(120.0, 8, Instant::now());
        fire_one(&hub);
        take(&log);
        hub.forget_section(); // what the engine's release() does
        assert!(take(&log).is_empty(), "no Stop");
        assert!(hub.sched.lock().unwrap().running && hub.sched.lock().unwrap().grid.is_some());
        hub.clear_last(); // bridge start / stop still reset it
        assert_eq!(take(&log), [[0xFC, 0, 0]]);
    }

    #[test]
    fn a_beat_arriving_before_queued_transport_went_out_stays_consistent() {
        let t0 = Instant::now();
        // Start never sent (receiver stopped): the next beat starts afresh, with no Stop.
        let mut s = Sched::default();
        s.on_beat(t0, 120.0, 8, TRANSPORT);
        s.on_beat(t0, 120.0, 9, TRANSPORT);
        assert_eq!(s.pre, [Out::Spp(36), Out::Continue]);
        // A queued seek (Stop first): the receiver is still running, so the new beat is a seek again.
        let mut s = Sched::default();
        s.on_beat(t0, 120.0, 8, TRANSPORT);
        s.fire(Due::Tick);
        s.on_beat(t0, 120.0, 40, TRANSPORT);
        s.on_beat(t0, 120.0, 41, TRANSPORT);
        assert_eq!(s.pre, [Out::Stop, Out::Spp(164), Out::Continue]);
    }

    #[test]
    fn test_clock_sends_192_ticks_between_start_and_stop() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        assert!(hub.test_clock(120.0).is_err(), "no port");
        // Port open for lighting, clock option off.
        hub.apply(&on());
        take(&log);
        for bad in [0.0, 19.9, 300.1, f64::NAN, f64::INFINITY] {
            let e = hub.test_clock(bad).unwrap_err();
            assert!(e.contains("20 to 300"), "{bad}: {e}");
        }
        assert!(take(&log).is_empty());
        // The real test runs about 16 s; 8 beats at 300 BPM (1.6 s) here.
        hub.clock_test(300.0, 8).unwrap();
        let m = take(&log);
        assert_eq!(m.len(), 192);
        assert!(m.iter().all(|x| *x == [0xF8, 0, 0]), "no transport: ticks only");
        hub.apply(&Settings {
            midi_transport: true,
            ..on()
        });
        hub.clock_test(300.0, 8).unwrap();
        let m = take(&log);
        assert_eq!((m[0], m[193], m.len()), ([0xFA, 0, 0], [0xFC, 0, 0], 194));
        assert!(m[1..193].iter().all(|x| *x == [0xF8, 0, 0]));
        assert!(!hub.testing.load(Ordering::SeqCst), "flag released");
    }

    #[test]
    fn test_clock_schedule_is_about_16_s_at_the_chosen_tempo() {
        assert_eq!(test_beats(128.0), 34, "128 * 16 / 60 = 34.1");
        assert_eq!(test_beats(300.0), 80);
        assert_eq!(test_beats(20.0), 8, "at least 8 beats (5.3 rounds to 5)");
        assert_eq!(test_beats(126.0), 34, "33.6 rounds up");
        let t0 = Instant::now();
        let mut g = Grid::new(t0, 128.0, Some(test_beats(128.0) * CLOCK_PPQN));
        let iv = 60.0 / (24.0 * 128.0);
        let mut n = 0;
        while !g.done() {
            let want = f64::from(n) * iv;
            assert!(((g.at - t0).as_secs_f64() - want).abs() < 1e-6, "tick {n}");
            g.advance();
            n += 1;
        }
        assert_eq!(n, 816);
        let end = (g.at - t0).as_secs_f64();
        assert!((end - 34.0 * 60.0 / 128.0).abs() < 1e-6, "34 beats long (15.9 s)");
    }

    #[test]
    fn test_clock_is_busy_during_a_test_or_a_live_clock() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let s = Settings {
            midi_clock: true,
            midi_clock_free_run: true,
            ..Default::default()
        };
        hub.apply(&s);
        take(&log);
        hub.testing.store(true, Ordering::SeqCst);
        assert_eq!(hub.test_clock(120.0).unwrap_err(), BUSY, "a test runs");
        assert!(hub.testing.load(Ordering::SeqCst), "its flag is untouched");
        hub.beat(120.0, 0, Instant::now());
        assert!(hub.sched.lock().unwrap().grid.is_none(), "beats ignored meanwhile");
        hub.testing.store(false, Ordering::SeqCst);
        hub.beat(120.0, 0, Instant::now());
        assert_eq!(hub.test_clock(120.0).unwrap_err(), BUSY, "free-run emitting");
        assert!(!hub.testing.load(Ordering::SeqCst));
        assert!(take(&log).is_empty());
    }

    #[test]
    fn test_override_sends_the_override_press() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        assert!(hub.test_override().is_err(), "no port");
        hub.apply(&Settings {
            lighting_paused: true,
            ..on()
        });
        take(&log);
        hub.test_override().unwrap();
        assert_eq!(take(&log), RELEASE, "works while paused");
        assert!(hub.log().iter().any(|l| l.ends_with("[test]")));
        assert!(!hub.lock().override_engaged);
    }

    fn clocks(log: &mock::Log) -> usize {
        take(log).iter().filter(|m| m[0] == 0xF8).count()
    }

    #[test]
    fn clock_bytes_go_out_only_when_enabled() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        hub.apply(&on());
        hub.clock();
        hub.beat(120.0, 0, Instant::now());
        assert!(
            hub.sched.lock().unwrap().grid.is_none(),
            "beats ignored while off"
        );
        assert_eq!(clocks(&log), 0);
        hub.apply(&Settings {
            midi_clock: true,
            ..on()
        });
        take(&log);
        hub.clock();
        assert_eq!(take(&log), [[0xF8, 0, 0]]);
        hub.apply(&on());
        hub.clock();
        assert_eq!(clocks(&log), 0, "off again");
    }

    #[test]
    fn clock_thread_sends_one_beat_of_ticks_then_stops() {
        let (open, log, _) = mock::opener();
        let hub = std::sync::Arc::new(Hub::new(open));
        hub.apply(&Settings {
            midi_clock: true,
            ..on()
        });
        take(&log);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (h, s) = (hub.clone(), stop.clone());
        let th = std::thread::spawn(move || h.run_clock(&s));
        // A 1 s beat (ticks 42 ms apart) and a long margin: a loaded CI runner running the suite in parallel can
        // delay wake-ups by tens of ms, and a late wake-up skips ticks. Slow ticks make that rare.
        hub.beat(60.0, 0, Instant::now());
        std::thread::sleep(Duration::from_millis(1400));
        stop.store(true, Ordering::SeqCst);
        th.join().unwrap();
        let n = clocks(&log);
        assert!(
            (12..=24).contains(&n),
            "one beat's worth, then silence: {n}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mach_timebase_conversion() {
        use super::rt::to_abs;
        let ms = Duration::from_millis(1);
        assert_eq!(to_abs(ms, 1, 1), 1_000_000, "Intel: ticks are nanoseconds");
        assert_eq!(to_abs(ms, 125, 3), 24_000, "Apple silicon: 24 MHz");
        assert_eq!(to_abs(Duration::from_secs(10), 1, 1), u32::MAX, "saturates");
        assert_eq!(
            to_abs(ms, 0, 1),
            1_000_000,
            "a zero numer never divides by zero"
        );
    }

    #[test]
    fn clock_alone_opens_the_port_but_sends_no_section_midi() {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let s = Settings {
            midi_clock: true,
            section_levels: BTreeMap::from([(
                "Verse".into(),
                SectionCfg {
                    groups: [Some(100), None, None, None],
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        assert!(hub.apply(&s) && hub.is_open());
        hub.section(Some((0, "Verse")));
        assert!(take(&log).is_empty(), "lighting is off");
        assert!(!hub.skipped());
        hub.apply(&Settings {
            midi_enabled: true,
            ..s.clone()
        });
        assert_eq!(
            take(&log).len(),
            1,
            "turning lighting on lights the section"
        );
        hub.apply(&Settings {
            midi_enabled: false,
            midi_clock: false,
            ..s
        });
        assert!(!hub.is_open());
    }

    #[test]
    fn test_sends_work_paused_and_fail_without_a_port() {
        let (open, log, _) = mock::opener();
        let hub = Hub::seeded(open, 4);
        assert!(
            hub.test_note(0).is_err() && hub.test_group(0, 50).is_err(),
            "no port"
        );
        hub.apply(&Settings {
            lighting_paused: true,
            ..on()
        });
        take(&log);
        hub.test_group(1, 100).unwrap();
        assert_eq!(take(&log), [[0xB0, GROUP_CC[1], 127]]);
        hub.test_note(36).unwrap();
        assert_eq!(
            take(&log),
            [[0x90, 36, 127], [0x80, 36, 0]],
            "channel 1, paused or not"
        );
        assert!(hub.log().iter().any(|l| l.ends_with("[test]")), "logged");
        hub.test_note(127).unwrap();
        take(&log);
        assert!(hub.test_note(128).is_err() && hub.test_group(4, 0).is_err());
        assert!(take(&log).is_empty(), "nothing sent for a bad note");
        hub.apply(&Settings {
            lighting_paused: true,
            midi_enabled: false,
            midi_clock: true,
            ..Default::default()
        });
        assert!(hub.test_group(0, 10).is_ok(), "clock-only port is open too");
    }
}

#[cfg(test)]
mod ease_tests {
    use super::mock::take;
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Verse is G1 100%, Drop is G1 0%, both with a bank 1 press; the port is open and easing is `ease_ms`.
    fn hub(ease_ms: u32) -> (Hub, mock::Log) {
        let (open, log, _) = mock::opener();
        let hub = Hub::new(open);
        let mut s = Settings {
            midi_enabled: true,
            group_ease_ms: ease_ms,
            ..Default::default()
        };
        for (n, v) in [("Verse", 100), ("Drop", 0)] {
            s.section_levels.insert(
                n.into(),
                SectionCfg {
                    bank: Some(1),
                    groups: [Some(v), None, None, None],
                    ..Default::default()
                },
            );
        }
        hub.apply(&s);
        (hub, log)
    }

    fn go(hub: &Hub, name: &str, at: Instant) {
        hub.section_scripted(Some((0, name)), false, 0.0, at);
    }

    /// Drives the clock in 16 ms frames over `from..=to` ms and returns the CC values sent.
    fn run(hub: &Hub, log: &mock::Log, t0: Instant, from: u64, to: u64) -> Vec<u8> {
        let mut out = vec![];
        for t in (from..=to).step_by(16) {
            hub.fire_due(t0 + ms(t));
            out.extend(take(log).iter().map(|m| m[2]));
        }
        out
    }

    #[test]
    fn ramp_math() {
        let d = ms(1000);
        assert_eq!(ramp_value(0, 127, ms(0), d), 0);
        assert_eq!(ramp_value(0, 127, ms(500), d), 64);
        assert_eq!(ramp_value(0, 127, d, d), 127);
        assert_eq!(ramp_value(127, 0, ms(500), d), 63);
        assert_eq!(ramp_value(127, 0, ms(5000), d), 0);
        assert_eq!(ramp_value(10, 10, ms(1), d), 10);
    }

    #[test]
    fn ramps_monotone_without_duplicates_and_land_on_the_target() {
        let (hub, log) = hub(500);
        let t0 = Instant::now();
        go(&hub, "Verse", t0);
        assert_eq!(take(&log)[0], [0xB0, 102, 127], "first send snaps");
        go(&hub, "Drop", t0);
        assert!(hub.next_due().is_some_and(|d| d <= t0 + ms(16)));
        let sent = take(&log);
        assert!(
            mock::is_bank_press(&sent, 1),
            "bank press is not delayed: {sent:?}"
        );
        let logged = |h: &Hub| h.log().iter().filter(|l| l.contains("CC 102 = 0")).count();
        assert_eq!(logged(&hub), 1);
        let v = run(&hub, &log, t0, 16, 600);
        assert!(v.windows(2).all(|w| w[0] > w[1]), "strictly falling: {v:?}");
        assert!(v.len() > 20 && v.last() == Some(&0));
        assert_eq!(hub.next_due(), None);
        assert_eq!(logged(&hub), 1, "frames are not logged");
    }

    #[test]
    fn retarget_restarts_from_the_current_value() {
        let (hub, log) = hub(1000);
        let t0 = Instant::now();
        go(&hub, "Verse", t0);
        go(&hub, "Drop", t0);
        take(&log);
        let now = *run(&hub, &log, t0, 16, 496).last().unwrap();
        assert!((60..=67).contains(&now), "{now}");
        go(&hub, "Verse", t0 + ms(500));
        take(&log);
        let up = run(&hub, &log, t0, 516, 1600);
        assert!(up.windows(2).all(|w| w[0] < w[1]) && up[0] > now, "{up:?}");
        assert_eq!(up.last(), Some(&127));
    }

    #[test]
    fn ease_zero_snaps_exactly_as_before() {
        let (hub, log) = hub(0);
        let t0 = Instant::now();
        go(&hub, "Verse", t0);
        take(&log);
        go(&hub, "Drop", t0);
        let m = take(&log);
        assert_eq!(m[0], [0xB0, 102, 0]);
        assert!(hub.next_due().is_none() && m.len() == 3);
    }

    #[test]
    fn nudge_and_pause_snap() {
        let (hub, log) = hub(1000);
        let t0 = Instant::now();
        go(&hub, "Verse", t0);
        go(&hub, "Drop", t0);
        take(&log);
        hub.nudge();
        assert!(hub.next_due().is_none(), "nudge cancels the ramp");
        assert_eq!(take(&log)[..2], [[0xB0, 102, 1], [0xB0, 102, 0]]);
        go(&hub, "Verse", t0 + ms(2000));
        hub.set_paused(true);
        assert!(hub.next_due().is_none());
        take(&log);
        hub.fire_due(t0 + ms(2500));
        assert!(take(&log).is_empty());
        hub.set_paused(false);
        assert_eq!(take(&log)[0], [0xB0, 102, 127], "resume snaps");
    }

    #[test]
    fn test_group_snaps_and_cancels_that_groups_ramp() {
        let (hub, log) = hub(1000);
        let t0 = Instant::now();
        go(&hub, "Verse", t0);
        go(&hub, "Drop", t0);
        take(&log);
        hub.test_group(0, 50).unwrap();
        assert_eq!(take(&log), [[0xB0, 102, 64]]);
        assert!(hub.next_due().is_none());
        hub.fire_due(t0 + ms(400));
        assert!(take(&log).is_empty(), "ramp is gone");
    }

    #[test]
    fn disabling_lighting_cancels_ramps_even_with_a_clock_port_open() {
        let (hub, log) = hub(1000);
        let t0 = Instant::now();
        go(&hub, "Verse", t0);
        go(&hub, "Drop", t0);
        take(&log);
        hub.apply(&Settings {
            midi_enabled: false,
            midi_clock: true,
            ..Default::default()
        });
        assert!(hub.next_due().is_none());
        hub.fire_due(t0 + ms(400));
        assert!(
            take(&log).iter().all(|m| m[0] != 0xB0),
            "only the override release"
        );
    }

    /// Verse then Drop, glide under way.
    fn gliding() -> (Hub, mock::Log, Instant) {
        let (hub, log) = hub(1000);
        let t0 = Instant::now();
        go(&hub, "Verse", t0);
        go(&hub, "Drop", t0);
        take(&log);
        assert!(hub.next_due().is_some());
        (hub, log, t0)
    }

    fn quiet(hub: &Hub, log: &mock::Log, t0: Instant) {
        assert!(hub.next_due().is_none());
        take(log); // whatever the change itself sent (a reopened port relights)
        hub.fire_due(t0 + ms(400));
        assert!(take(log).is_empty(), "no more frames");
    }

    #[test]
    fn port_close_and_port_change_cancel_ramps() {
        let (hub, log, t0) = gliding();
        hub.apply(&Settings::default());
        quiet(&hub, &log, t0);

        let (hub, log, t0) = gliding();
        hub.apply(&Settings {
            midi_output: Some(crate::settings::OutputChoice {
                name: "other".into(),
                id: None,
            }),
            midi_enabled: true,
            ..Default::default()
        });
        quiet(&hub, &log, t0);
    }

    #[test]
    fn clear_last_and_section_end_finish_the_glide_at_its_target() {
        let (hub, log, _t0) = gliding();
        hub.clear_last();
        assert!(take(&log).iter().any(|m| m[..] == [0xB0, 102, 0]));
        assert!(hub.next_due().is_none());

        let (hub, log, t0) = gliding();
        hub.section_scripted(None, false, 0.0, t0 + ms(100));
        assert!(take(&log).iter().any(|m| m[..] == [0xB0, 102, 0]));
        assert!(hub.next_due().is_none());
    }

    #[test]
    fn repeating_the_same_target_keeps_the_glide() {
        let (hub, _log, t0) = gliding();
        hub.fire_due(t0 + ms(32));
        let before = hub.lock().ramps[0].unwrap();
        hub.lock().send("Drop", false, 0.0, t0 + ms(100)); // the same target again
        let after = hub.lock().ramps[0].unwrap();
        assert_eq!(
            (after.start, after.next),
            (before.start, before.next),
            "glide untouched"
        );
    }
}
