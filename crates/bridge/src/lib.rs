//! Headless bridge: djay Pro 6 OSC (UDP) -> `translator` -> `os2l` TCP client -> SoundSwitch.
//! Modules: `osc` (datagram decoding + UDP reader), `djaylib` (file path lookup in djay's database),
//! `bridge` (the loop owning the `Translator`), `replay` (feed a captured .jsonl through the same loop).

pub mod bridge;
pub mod djaylib;
pub mod osc;
pub mod replay;

pub use bridge::{Bridge, Status};
pub use djaylib::{DjayLibrary, PathResolver};

use translator::Arg;

/// One OSC message with its arrival time `t` (seconds, monotonic; in replay, the file's time).
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub t: f64,
    pub address: String,
    pub args: Vec<Arg>,
}
