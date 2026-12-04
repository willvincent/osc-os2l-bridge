//! OS2L wire types and (M2) the TCP transport. See osc-os2l-bridge-outline.md, "OS2L protocol (observed)".

use serde::{Deserialize, Serialize};

/// A `subscribed` value: VirtualDJ sends strings ("on", file paths) and numbers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Num(f64),
    Str(String),
}

/// One OS2L JSON message, tagged by `evt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "evt", rename_all = "lowercase")]
pub enum Message {
    /// SoundSwitch -> DJ side. `frequency` is a string on the wire (e.g. "25").
    Subscribe {
        trigger: Vec<String>,
        frequency: String,
    },
    /// DJ side -> SoundSwitch: a trigger's current value, resent on change.
    Subscribed { trigger: String, value: Value },
    /// DJ side -> SoundSwitch. `pos` is a running beat count from the first downbeat (negative before it).
    Beat {
        change: bool,
        pos: i64,
        bpm: f64,
        strength: f64,
    },
}

pub mod client;
pub mod codec;
pub mod mock;

pub use client::{Client, Config, Status, NO_SERVICE, REFUSED};
pub use codec::{encode, DecodeError, Decoder};
