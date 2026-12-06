//! MIDI input: a controller note toggles the lighting pause, and Learn captures the next note from the same port.
//!
//! The note is matched on ANY channel (controllers differ in their default channel, and the user maps one pad).

use crate::midi::PORT_NAME;
use midir::{Ignore, MidiInput, MidiInputConnection};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const LEARN_TIMEOUT: Duration = Duration::from_secs(15);

/// The note of a note-on with velocity > 0 (any channel); note-off, velocity-0 note-on and other messages give None.
pub fn note_on(msg: &[u8]) -> Option<u8> {
    match msg {
        [s, n, v, ..] if s & 0xF0 == 0x90 && *v > 0 => Some(*n),
        _ => None,
    }
}

#[derive(Default)]
pub struct Input {
    conn: Mutex<Option<MidiInputConnection<()>>>,
    /// Set while a Learn waits; the listener hands it the next note instead of toggling.
    learn: Arc<Mutex<Option<Sender<u8>>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Names of the input ports, minus our own output port (listening to it would loop).
pub fn ports() -> Result<Vec<String>, String> {
    let i = MidiInput::new("OSC to OS2L Bridge list").map_err(|e| e.to_string())?;
    Ok(i.ports()
        .iter()
        .filter_map(|p| i.port_name(p).ok())
        .filter(|n| !n.starts_with(PORT_NAME))
        .collect())
}

impl Input {
    /// Replaces the connection with one to `port` (empty = none); `on_note` runs for each note-on.
    /// A port that is missing or busy is an error. A port unplugged later just goes quiet until the next save.
    pub fn apply(&self, port: &str, on_note: impl Fn(u8) + Send + 'static) -> Result<(), String> {
        let mut conn = lock(&self.conn);
        *conn = None; // close first: Windows allows one open per input port
        if port.is_empty() {
            return Ok(());
        }
        if port.starts_with(PORT_NAME) {
            return Err("The pause MIDI input can't be the bridge's own output port.".into());
        }
        let mut i = MidiInput::new("OSC to OS2L Bridge").map_err(|e| e.to_string())?;
        i.ignore(Ignore::All);
        let p = i
            .ports()
            .into_iter()
            .find(|p| i.port_name(p).is_ok_and(|n| n == port))
            .ok_or_else(|| format!("MIDI input \"{port}\" not found; plug it in and save again"))?;
        let learn = self.learn.clone();
        *conn = Some(
            i.connect(
                &p,
                "pause",
                move |_, msg, _| {
                    let Some(n) = note_on(msg) else { return };
                    if let Some(tx) = lock(&learn).take() {
                        let _ = tx.send(n);
                    } else {
                        on_note(n);
                    }
                },
                (),
            )
            .map_err(|e| format!("Couldn't open MIDI input \"{port}\": {e}"))?,
        );
        Ok(())
    }

    /// Waits for the next note-on on the connected port: its note, or an error on timeout, cancel or no port.
    pub fn learn(&self) -> Result<u8, String> {
        if lock(&self.conn).is_none() {
            return Err("Pick a MIDI input port first".into());
        }
        let (tx, rx) = channel();
        *lock(&self.learn) = Some(tx);
        let r = rx.recv_timeout(LEARN_TIMEOUT);
        *lock(&self.learn) = None;
        r.map_err(|e| match e {
            RecvTimeoutError::Timeout => "No note received".into(),
            RecvTimeoutError::Disconnected => "Cancelled".into(),
        })
    }

    pub fn cancel_learn(&self) {
        *lock(&self.learn) = None; // drops the sender, which wakes the waiting learn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_note_on_with_velocity_counts() {
        assert_eq!(note_on(&[0x90, 36, 100]), Some(36));
        assert_eq!(note_on(&[0x9F, 36, 1]), Some(36), "any channel");
        assert_eq!(note_on(&[0x90, 36, 0]), None, "velocity 0 is a note-off");
        assert_eq!(note_on(&[0x80, 36, 100]), None);
        assert_eq!(note_on(&[0xB0, 36, 100]), None);
        assert_eq!(note_on(&[0x90, 36]), None);
        assert_eq!(note_on(&[]), None);
    }
}
