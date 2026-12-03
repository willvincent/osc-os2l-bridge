//! UDP datagram -> `translator::Arg` messages, and the socket reader thread.

use crate::Event;
use rosc::{OscPacket, OscType};
use std::net::UdpSocket;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use translator::Arg;

/// Decodes one datagram (message or bundle, nested bundles flattened) into (address, args).
/// Only float32 and string args are kept; other types are dropped. A malformed packet gives an empty list.
pub fn decode(buf: &[u8]) -> Vec<(String, Vec<Arg>)> {
    fn walk(p: OscPacket, out: &mut Vec<(String, Vec<Arg>)>) {
        match p {
            OscPacket::Message(m) => {
                let args = m
                    .args
                    .into_iter()
                    .filter_map(|a| match a {
                        OscType::Float(f) => Some(Arg::F(f)),
                        OscType::String(s) => Some(Arg::S(s)),
                        _ => None,
                    })
                    .collect();
                out.push((m.addr, args));
            }
            OscPacket::Bundle(b) => b.content.into_iter().for_each(|p| walk(p, out)),
        }
    }
    let mut out = vec![];
    if let Ok((_, p)) = rosc::decoder::decode_udp(buf) {
        walk(p, &mut out);
    }
    out
}

/// Reads datagrams until `stop`, dropping (and counting) messages when `tx` is full; `t` is seconds since `start` (monotonic clock), taken on arrival.
pub fn spawn_reader(
    sock: UdpSocket,
    tx: SyncSender<Event>,
    drops: Arc<AtomicU64>,
    start: Instant,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
    thread::spawn(move || {
        let mut buf = vec![0u8; 65536];
        while !stop.load(Ordering::SeqCst) {
            if let Ok(n) = sock.recv(&mut buf) {
                let t = start.elapsed().as_secs_f64();
                for (address, args) in decode(&buf[..n]) {
                    match tx.try_send(Event { t, address, args }) {
                        Err(TrySendError::Disconnected(_)) => return,
                        Err(TrySendError::Full(_)) => {
                            drops.fetch_add(1, Ordering::Relaxed); // newest dropped; the stream is perishable
                        }
                        Ok(()) => {}
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rosc::{encoder, OscBundle, OscMessage};

    fn msg(addr: &str, args: Vec<OscType>) -> OscPacket {
        OscPacket::Message(OscMessage {
            addr: addr.into(),
            args,
        })
    }

    #[test]
    fn message_bundle_and_odd_types() {
        let m = encoder::encode(&msg(
            "/a",
            vec![
                OscType::Float(1.5),
                OscType::String("x".into()),
                OscType::Int(3),
            ],
        ))
        .unwrap();
        assert_eq!(
            decode(&m),
            vec![("/a".into(), vec![Arg::F(1.5), Arg::S("x".into())])]
        );
        let b = OscPacket::Bundle(OscBundle {
            timetag: (0, 1).into(),
            content: vec![
                msg("/b", vec![OscType::Float(2.0)]),
                OscPacket::Bundle(OscBundle {
                    timetag: (0, 1).into(),
                    content: vec![msg("/c", vec![])],
                }),
            ],
        });
        let got = decode(&encoder::encode(&b).unwrap());
        assert_eq!(
            got,
            vec![("/b".into(), vec![Arg::F(2.0)]), ("/c".into(), vec![])]
        );
    }

    #[test]
    fn full_queue_drops_and_counts() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dest = sock.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(2); // nobody reads: the bound is 2
        let drops = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let h = spawn_reader(sock, tx, drops.clone(), Instant::now(), stop.clone());
        let pkt = encoder::encode(&msg("/a", vec![OscType::Float(1.0)])).unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let mut sent = 0;
        while drops.load(Ordering::Relaxed) < 5 && Instant::now() < end {
            sender.send_to(&pkt, dest).unwrap();
            sent += 1;
            thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::SeqCst);
        h.join().unwrap();
        let queued = rx.try_iter().count();
        assert_eq!(queued, 2, "queue stays bounded");
        assert!(drops.load(Ordering::Relaxed) >= 5);
        assert!(queued as u64 + drops.load(Ordering::Relaxed) <= sent);
    }

    #[test]
    fn garbage_does_not_panic() {
        for g in [
            &b""[..],
            b"\xff\xff",
            b"/a\0\0,f\0\0\x00",
            b"#bundle\0\0\0\0\0\0\0\0\0\0\0\0\x7f",
        ] {
            let _ = decode(g);
        }
    }
}
