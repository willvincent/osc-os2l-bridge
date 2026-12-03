//! Incremental OS2L codec. Wire format: bare JSON objects, no delimiter, possibly concatenated or split across reads.

use crate::Message;

/// Longest object we buffer before giving up on it (resync at the next `{`).
const MAX_OBJECT: usize = 1 << 20;

/// An object that was framed but could not be turned into a `Message` (unknown `evt`, bad fields, too long).
#[derive(Debug, Clone, PartialEq)]
pub struct DecodeError {
    pub raw: String,
    pub reason: String,
}

/// Brace-depth scanner that respects strings and escapes. State persists across `push` calls.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    depth: usize,
    in_str: bool,
    esc: bool,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; returns every object completed by them, in order. Never panics; bytes outside objects are ignored.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Result<Message, DecodeError>> {
        let mut out = Vec::new();
        for &b in bytes {
            if self.depth == 0 {
                if b == b'{' {
                    self.buf.clear();
                    self.buf.push(b);
                    self.depth = 1;
                    self.in_str = false;
                    self.esc = false;
                }
                continue; // shortcut: stray bytes between objects are dropped silently
            }
            self.buf.push(b);
            if self.in_str {
                if self.esc {
                    self.esc = false;
                } else if b == b'\\' {
                    self.esc = true;
                } else if b == b'"' {
                    self.in_str = false;
                }
            } else if b == b'"' {
                self.in_str = true;
            } else if b == b'{' {
                self.depth += 1;
            } else if b == b'}' {
                self.depth -= 1;
                if self.depth == 0 {
                    out.push(
                        serde_json::from_slice(&self.buf).map_err(|e| self.err(e.to_string())),
                    );
                }
            }
            if self.depth > 0 && self.buf.len() > MAX_OBJECT {
                out.push(Err(self.err("object too long".into())));
                self.depth = 0;
            }
        }
        out
    }

    fn err(&self, reason: String) -> DecodeError {
        DecodeError {
            raw: String::from_utf8_lossy(&self.buf)
                .chars()
                .take(200)
                .collect(),
            reason,
        }
    }
}

/// One JSON object, no delimiter (matches the VirtualDJ/SoundSwitch capture).
pub fn encode(msg: &Message) -> Vec<u8> {
    serde_json::to_vec(msg).expect("Message always serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<Message> {
        include_str!("../../../tests/data/os2l/subscribe_exchange.jsonl")
            .lines()
            .map(|l| {
                serde_json::from_value(
                    serde_json::from_str::<serde_json::Value>(l).unwrap()["msg"].clone(),
                )
                .unwrap()
            })
            .collect()
    }

    fn ok(v: Vec<Result<Message, DecodeError>>) -> Vec<Message> {
        v.into_iter().map(|r| r.unwrap()).collect()
    }

    #[test]
    fn roundtrip_every_fixture_message() {
        let msgs = fixture();
        assert_eq!(msgs.len(), 166);
        for m in &msgs {
            assert_eq!(
                &ok(Decoder::new().push(&encode(m))),
                std::slice::from_ref(m)
            );
        }
    }

    #[test]
    fn concatenated_and_byte_by_byte() {
        let msgs = fixture();
        let wire: Vec<u8> = msgs.iter().flat_map(encode).collect();
        assert_eq!(ok(Decoder::new().push(&wire)), msgs);
        let mut d = Decoder::new();
        let got: Vec<_> = wire.iter().flat_map(|b| d.push(&[*b])).collect();
        assert_eq!(ok(got), msgs);
    }

    #[test]
    fn skips_bad_objects_and_resyncs() {
        let good = Message::Subscribed {
            trigger: "a}{\"b".into(),
            value: crate::Value::Num(1.0),
        };
        let mut wire = br#"{"evt":"nope","x":1} junk {"evt":"beat"} {"evt":"subscribe"}"#.to_vec();
        wire.extend(encode(&good));
        let got = Decoder::new().push(&wire);
        assert_eq!(got.len(), 4);
        assert!(got[..3].iter().all(|r| r.is_err()));
        assert_eq!(got[3], Ok(good)); // braces inside strings did not confuse framing
    }

    #[test]
    fn oversized_object_reported_then_resyncs() {
        let mut d = Decoder::new();
        let mut got = d.push(b"{\"x\":\"");
        got.extend(d.push(&vec![b'a'; MAX_OBJECT]));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].as_ref().unwrap_err().reason, "object too long");
        let m = Message::Beat {
            change: true,
            pos: 1,
            bpm: 120.0,
            strength: 0.0,
        };
        assert_eq!(ok(d.push(&encode(&m))), vec![m]);
    }

    #[test]
    fn subscribed_path_value_roundtrips() {
        let m = Message::Subscribed {
            trigger: "deck 1 file_path".into(),
            value: crate::Value::Str("/Volumes/It's/A & B\\C/caf\u{e9} e\u{301}.mp3".into()),
        };
        assert_eq!(ok(Decoder::new().push(&encode(&m))), vec![m]);
    }
}
