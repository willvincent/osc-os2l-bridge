//! Replay of a tests/data/osc-style .jsonl file (`{t, address, types, args}` per line; lines without an
//! `address`, such as the leading `{note}`, are skipped).

use crate::Event;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use translator::Arg;

pub fn load(path: &str) -> Result<Vec<Event>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let mut out = vec![];
    for (n, line) in text.lines().enumerate() {
        let j: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("{path}:{}: {e}", n + 1))?;
        let (Some(address), Some(t), Some(args)) =
            (j["address"].as_str(), j["t"].as_f64(), j["args"].as_array())
        else {
            continue;
        };
        let args = args
            .iter()
            .filter_map(|a| match a.as_str() {
                Some(s) => Some(Arg::S(s.into())),
                None => a.as_f64().map(|f| Arg::F(f as f32)),
            })
            .collect();
        out.push(Event {
            t,
            address: address.into(),
            args,
        });
    }
    Ok(out)
}

/// Sends `events` into the bridge: at once, or paced by the file's own times. Returns early if the receiver is gone.
pub fn feed(events: Vec<Event>, tx: &Sender<Event>, realtime: bool) {
    let start = Instant::now();
    let t0 = events.first().map_or(0.0, |e| e.t);
    for e in events {
        if realtime {
            let due = start + Duration::from_secs_f64((e.t - t0).max(0.0));
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        if tx.send(e).is_err() {
            return;
        }
    }
}
