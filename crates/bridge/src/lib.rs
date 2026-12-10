//! Headless bridge: djay Pro 6 OSC (UDP) -> `translator` -> `os2l` TCP client -> SoundSwitch.
//! Modules: `discovery` (DNS-SD lookup of SoundSwitch's `_os2l._tcp` service, whose port changes on every launch),
//! `osc` (datagram decoding + UDP reader), `djaylib` (file path lookup in djay's database), `scripted` (SoundSwitch's `SOUNDSWITCH_ID` file tag),
//! `bridge` (the loop owning the `Translator`), `replay` (feed a captured .jsonl through the same loop),
//! `trace` (optional timing trace, `OSC_OS2L_TRACE`).

pub mod bridge;
pub mod discovery;
pub mod djaylib;
pub mod osc;
pub mod replay;
pub mod scripted;
pub mod trace;

pub use bridge::{Bridge, Status};
pub use discovery::Discovery;
pub use djaylib::{DjayLibrary, IndexInfo, Lookup, PathResolver};

use translator::Arg;

/// One OSC message with its arrival time `t` (seconds, monotonic; in replay, the file's time).
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub t: f64,
    pub address: String,
    pub args: Vec<Arg>,
}
