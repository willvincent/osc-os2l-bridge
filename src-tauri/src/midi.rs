//! MIDI output for section lighting: one virtual CoreMIDI port, CC and note messages on channel 1.
//!
//! The port belongs to the app-wide `Hub`, not to the bridge: it exists whenever the feature is on, so MIDI learn
//! works and the section table applies live whether or not the bridge runs.

use crate::settings::Settings;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

pub const PORT_NAME: &str = "OSC to OS2L Bridge";
/// Group 1-4 intensity. CC 102-105 are undefined in the MIDI spec, so they collide with nothing.
pub const GROUP_CC: [u8; 4] = [102, 103, 104, 105];

/// Autoloop Bank 1-4 buttons: notes C4..D#4.
pub const BANK_NOTE: [u8; 4] = [60, 61, 62, 63];

pub trait MidiSink {
    /// Control change on channel 1.
    fn cc(&mut self, cc: u8, value: u8);
    /// Note on (velocity 127) or note off on channel 1.
    fn note(&mut self, note: u8, on: bool);
    /// A momentary button press: note on, then note off.
    fn press(&mut self, note: u8) {
        self.note(note, true);
        self.note(note, false);
    }
}

/// The open port; dropping it removes the port.
pub type Sink = Box<dyn MidiSink + Send>;
pub type Opener = Box<dyn Fn() -> Result<Sink, String> + Send + Sync>;

/// 0-100 percent -> 0-127, rounded.
pub fn percent_to_cc(pct: u8) -> u8 {
    ((u16::from(pct.min(100)) * 127 + 50) / 100) as u8
}

struct Port(midir::MidiOutputConnection);

impl MidiSink for Port {
    fn cc(&mut self, cc: u8, value: u8) {
        let _ = self.0.send(&[0xB0, cc, value]);
    }
    fn note(&mut self, note: u8, on: bool) {
        let _ = self
            .0
            .send(&[if on { 0x90 } else { 0x80 }, note, if on { 127 } else { 0 }]);
    }
}

/// Creates the virtual port; it disappears when the returned sink is dropped (or the process exits).
pub fn open() -> Result<Sink, String> {
    // A real port would show up in the user's SoundSwitch: tests inject a mock opener instead.
    if cfg!(test) {
        panic!("tests must not create a real MIDI port");
    }
    use midir::os::unix::VirtualOutput;
    let out = midir::MidiOutput::new(PORT_NAME).map_err(|e| e.to_string())?;
    let conn = out.create_virtual(PORT_NAME).map_err(|e| e.to_string())?;
    Ok(Box::new(Port(conn)))
}

/// (autoloop bank 1-4, CC value per group)
type Levels = (Option<u8>, [Option<u8>; 4]);

#[derive(Default)]
struct State {
    sink: Option<Sink>,
    /// lowercase section name -> what it sends
    table: HashMap<String, Levels>,
    /// (driving deck, its section) last seen, so only changes are sent.
    last: Option<(usize, String)>,
    /// Lowercase section whose levels we last sent, so a driver handover on the same section never re-presses its bank.
    sent: Option<String>,
    warning: String,
    /// The last `LOG_LEN` messages written to the port, oldest first.
    log: VecDeque<String>,
    seq: u64,
}

const LOG_LEN: usize = 12;

impl State {
    /// Writes one CC and records it in the log.
    fn cc(&mut self, src: &str, cc: u8, value: u8) {
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        sink.cc(cc, value);
        let what = GROUP_CC
            .iter()
            .position(|c| *c == cc)
            .map_or(String::new(), |i| format!(" (Group {})", i + 1));
        self.record(src, [0xB0, cc, value], format!("CC {cc} = {value}{what}"));
    }

    /// Writes a note on then off and records both.
    fn press(&mut self, src: &str, note: u8) {
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        sink.press(note);
        let bank = BANK_NOTE
            .iter()
            .position(|n| *n == note)
            .map_or(0, |i| i + 1);
        self.record(
            src,
            [0x90, note, 127],
            format!("Note {note} on (Bank {bank})"),
        );
        self.record(
            src,
            [0x80, note, 0],
            format!("Note {note} off (Bank {bank})"),
        );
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

    /// Sends the section's group levels and, if `press` is set, its bank.
    fn send(&mut self, section: &str, press: bool) {
        let key = section.to_lowercase();
        let (true, Some(&(bank, levels))) = (self.sink.is_some(), self.table.get(&key)) else {
            self.sent = None;
            return;
        };
        for (cc, v) in GROUP_CC.iter().zip(levels) {
            if let Some(v) = v {
                self.cc(section, *cc, v);
            }
        }
        let note = bank.and_then(|b| BANK_NOTE.get(usize::from(b).wrapping_sub(1)));
        if let Some(n) = note.filter(|_| press) {
            self.press(section, *n);
        }
        self.sent = Some(key);
    }

    fn port(&mut self) -> Result<&mut Sink, String> {
        let warning = &self.warning;
        self.sink.as_mut().ok_or_else(|| {
            if warning.is_empty() {
                "The MIDI port isn't open. Turn on \"Send MIDI on section change\".".into()
            } else {
                warning.clone()
            }
        })
    }
}

/// Section lighting for the whole app: the port, the table and change detection.
/// Its mutex is a leaf lock: nothing else is locked while it is held.
pub struct Hub {
    state: Mutex<State>,
    open: Opener,
    #[cfg(test)]
    pub calls: std::sync::atomic::AtomicUsize,
}

impl Default for Hub {
    /// A hub that cannot open a port (for engines and taps built without the app).
    fn default() -> Hub {
        Hub::new(Box::new(|| Err("no MIDI".into())))
    }
}

impl Hub {
    pub fn new(open: Opener) -> Hub {
        Hub {
            state: Mutex::default(),
            open,
            #[cfg(test)]
            calls: Default::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens or closes the port to match `s.midi_enabled` and takes its table. A failed open is kept as a
    /// warning and retried on the next call. If the port just opened or the current section's entry changed,
    /// that section is re-sent once (other edits do not re-press a bank).
    pub fn apply(&self, s: &Settings) {
        let mut st = self.lock();
        let mut opened = false;
        if !s.midi_enabled {
            st.sink = None;
            st.warning.clear();
            st.log.clear();
        } else if st.sink.is_none() {
            match (self.open)() {
                Ok(sink) => {
                    st.sink = Some(sink);
                    st.warning.clear();
                    opened = true;
                }
                Err(e) => {
                    st.warning = format!("section lighting: cannot create the MIDI port ({e})")
                }
            }
        }
        let table: HashMap<String, Levels> = s
            .section_levels
            .iter()
            .map(|(k, v)| {
                (
                    k.to_lowercase(),
                    (v.bank, v.groups.map(|p| p.map(percent_to_cc))),
                )
            })
            .collect();
        let current = st.last.as_ref().map(|(_, sec)| sec.to_lowercase());
        let (old, new) = current.as_ref().map_or((None, None), |c| {
            (st.table.get(c).copied(), table.get(c).copied())
        });
        st.table = table;
        // Inputs save on every keystroke: only a changed bank (or a fresh port) presses the bank again.
        let press = opened || old.map(|o| o.0) != new.map(|n| n.0);
        if let Some(c) = current.filter(|_| opened || old != new) {
            st.send(&c, press);
        }
    }

    /// The driving deck and its section; sends that section's messages when this differs from last time.
    pub fn section(&self, now: Option<(usize, &str)>) {
        #[cfg(test)]
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut st = self.lock();
        if now != st.last.as_ref().map(|(i, s)| (*i, s.as_str())) {
            match now {
                Some((_, section)) => {
                    let press = st.sent.as_deref() != Some(&section.to_lowercase());
                    st.send(section, press);
                }
                None => st.sent = None,
            }
            st.last = now.map(|(i, s)| (i, s.to_string()));
        }
    }

    /// Forgets the last section, so a stopped bridge's section is never re-sent and a new run starts fresh.
    pub fn clear_last(&self) {
        let mut st = self.lock();
        st.last = None;
        st.sent = None;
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

    /// Sends one CC for `group` (1-4) at full value, so SoundSwitch's MIDI learn can capture it.
    pub fn test_group(&self, group: u8) -> Result<(), String> {
        let cc = *GROUP_CC
            .get(usize::from(group).wrapping_sub(1))
            .ok_or("Group must be 1 to 4")?;
        let mut st = self.lock();
        st.port()?;
        st.cc("learn", cc, 127);
        Ok(())
    }

    /// Presses autoloop bank `bank` (1-4) once (note on, note off), so SoundSwitch's MIDI mapping can capture it.
    pub fn test_bank(&self, bank: u8) -> Result<(), String> {
        let note = *BANK_NOTE
            .get(usize::from(bank).wrapping_sub(1))
            .ok_or("Bank must be 1 to 4")?;
        let mut st = self.lock();
        st.port()?;
        st.press("learn", note);
        Ok(())
    }
}

#[cfg(test)]
pub mod mock {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    pub type Log = Arc<Mutex<Vec<[u8; 3]>>>;

    /// Records raw channel-1 messages instead of touching CoreMIDI, and counts closed ports.
    struct Rec(Log, Arc<AtomicUsize>);
    impl MidiSink for Rec {
        fn cc(&mut self, cc: u8, value: u8) {
            self.0.lock().unwrap().push([0xB0, cc, value]);
        }
        fn note(&mut self, note: u8, on: bool) {
            let m = if on {
                [0x90, note, 127]
            } else {
                [0x80, note, 0]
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
        let open: Opener = Box::new(move || Ok(Box::new(Rec(l.clone(), c.clone())) as Sink));
        (open, log, closed)
    }

    pub fn failing() -> Opener {
        Box::new(|| Err("no CoreMIDI".into()))
    }

    pub fn take(log: &Log) -> Vec<[u8; 3]> {
        std::mem::take(&mut *log.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::mock::take;
    use super::*;
    use crate::settings::SectionCfg;
    use std::sync::atomic::Ordering;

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

    #[test]
    fn apply_opens_and_closes_the_port_and_learn_needs_it() {
        let (open, log, closed) = mock::opener();
        let hub = Hub::new(open);
        assert!(hub.test_group(1).unwrap_err().contains("Turn on"));
        hub.apply(&on());
        hub.apply(&on());
        assert!(hub.is_open());
        assert_eq!(
            closed.load(Ordering::SeqCst),
            0,
            "a second save keeps the port"
        );
        hub.test_group(2).unwrap();
        hub.test_group(4).unwrap();
        assert_eq!(take(&log), [[0xB0, 103, 127], [0xB0, 105, 127]]);
        assert!(hub.test_group(0).is_err() && hub.test_group(5).is_err());
        hub.test_bank(1).unwrap();
        hub.test_bank(4).unwrap();
        assert_eq!(
            take(&log),
            [
                [0x90, 60, 127],
                [0x80, 60, 0],
                [0x90, 63, 127],
                [0x80, 63, 0]
            ]
        );
        assert!(hub.test_bank(0).is_err() && hub.test_bank(5).is_err());
        hub.apply(&Settings::default());
        assert!(!hub.is_open());
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(hub.test_bank(1).is_err());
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
            },
        );
        hub.apply(&s);
        hub.section(Some((0, "Verse")));
        assert_eq!(
            take(&log),
            [
                [0xB0, 102, 127],
                [0xB0, 103, 0],
                [0xB0, 104, 0],
                [0xB0, 105, 0],
                [0x90, 60, 127],
                [0x80, 60, 0]
            ]
        );
        let l = hub.log();
        assert_eq!(l.len(), 6);
        assert!(
            l[1].contains("B0 67 00  CC 103 = 0 (Group 2)  [Verse]"),
            "{}",
            l[1]
        );
        assert!(l[4].contains("90 3C 7F  Note 60 on (Bank 1)"), "{}", l[4]);
        for _ in 0..3 {
            hub.test_bank(2).unwrap();
        }
        assert_eq!(hub.log().len(), LOG_LEN, "bounded");
        assert!(
            hub.log().last().unwrap().starts_with("#12 "),
            "newest last, sequence keeps counting"
        );
    }

    #[test]
    fn failed_open_is_a_warning_and_retried() {
        let hub = Hub::new(mock::failing());
        hub.apply(&on());
        assert!(hub.warning().contains("no CoreMIDI"));
        assert!(
            hub.test_group(1).unwrap_err().contains("no CoreMIDI"),
            "learn explains the real problem"
        );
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
            },
        );
        hub.apply(&s);
        assert_eq!(take(&log), [[0xB0, 102, 0]]);
        hub.apply(&s);
        assert!(take(&log).is_empty(), "once");
        let verse = s.section_levels.get_mut("Verse").unwrap();
        verse.bank = Some(2);
        hub.apply(&s);
        assert_eq!(
            take(&log),
            [[0xB0, 102, 0], [0x90, 61, 127], [0x80, 61, 0]],
            "a new bank is pressed"
        );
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
            },
        );
        hub.apply(&s);
        let ccs = [[0xB0, 102, 0]];
        let press = [[0x90, 60, 127], [0x80, 60, 0]];
        hub.section(Some((0, "Chorus")));
        assert_eq!(take(&log).len(), 3);
        hub.section(Some((1, "chorus")));
        assert_eq!(take(&log), ccs, "handover: levels re-sent, no bank press");
        hub.section(Some((1, "Verse")));
        take(&log); // verse
        hub.section(Some((0, "Chorus")));
        assert_eq!(
            take(&log),
            [ccs.as_slice(), press.as_slice()].concat(),
            "different section: CCs and bank"
        );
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
}
