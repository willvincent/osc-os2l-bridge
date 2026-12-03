//! MIDI output for section lighting: one virtual CoreMIDI port, CC and note messages on channel 1.

use std::sync::{Arc, Mutex};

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

pub type Sink = Arc<Mutex<dyn MidiSink + Send>>;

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

/// Creates the virtual port; it disappears when the returned sink is dropped.
pub fn open() -> Result<Sink, String> {
    use midir::os::unix::VirtualOutput;
    let out = midir::MidiOutput::new(PORT_NAME).map_err(|e| e.to_string())?;
    let conn = out.create_virtual(PORT_NAME).map_err(|e| e.to_string())?;
    Ok(Arc::new(Mutex::new(Port(conn))))
}

#[cfg(test)]
pub mod mock {
    use super::*;

    pub type Log = Arc<Mutex<Vec<[u8; 3]>>>;

    /// Records raw channel-1 messages instead of touching CoreMIDI.
    pub fn sink() -> (Sink, Log) {
        struct Rec(Log);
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
        let log = Log::default();
        (Arc::new(Mutex::new(Rec(log.clone()))), log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_conversion() {
        let got = [0, 1, 50, 99, 100].map(percent_to_cc);
        assert_eq!(got, [0, 1, 64, 126, 127]); // 0.635 -> 1, 63.5 -> 64, 125.73 -> 126
    }
}
