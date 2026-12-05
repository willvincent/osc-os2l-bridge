//! End to end through the real OS2L client, with `MockSoundSwitch` as SoundSwitch. Loopback only, hard timeouts.

use bridge::{osc, replay, Bridge, Event, Lookup, PathResolver};
use os2l::mock::{real_subscribe, MockSoundSwitch};
use os2l::{Client, Config, Message, Value};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/data");
const WAIT: Duration = Duration::from_secs(10);

/// Hard time limit for a test body.
fn limited<F: FnOnce() + Send + 'static>(f: F) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(60))
        .expect("test timed out or panicked");
}

struct Fake(Option<(&'static str, &'static str, &'static str)>); // (title, artist, path)

impl PathResolver for Fake {
    fn resolve(&self, title: &str, artist: &str, duration: f64) -> Option<String> {
        let (t, a, p) = self.0?;
        (title == t && artist == a && (duration - 245.56).abs() < 0.1).then(|| p.to_string())
    }
}

fn setup(resolver: Fake) -> (MockSoundSwitch, Bridge) {
    setup_with(resolver, 4)
}

fn setup_with(resolver: impl PathResolver + 'static, decks: usize) -> (MockSoundSwitch, Bridge) {
    let mock = MockSoundSwitch::start();
    let cfg = Config {
        backoff_min: Duration::from_millis(20),
        backoff_max: Duration::from_millis(100),
        connect_timeout: Duration::from_secs(1),
    };
    let mut b = Bridge::new(
        Client::connect(&mock.addr().to_string(), cfg),
        decks,
        Arc::new(resolver),
    );
    b.retries = 2;
    b.retry_delay = Duration::from_millis(1);
    b.placeholder_paths = false; // most tests cover the plain path; Bridge itself defaults to true
    (mock, b)
}

/// Waits for the subscribe, then replays `file` instantly (inline path lookups) and returns when it is consumed.
fn replay_file(b: &mut Bridge, file: &str) {
    assert!(
        b.wait_subscribe(WAIT, &AtomicBool::new(false)),
        "no subscribe from the mock"
    );
    b.inline_resolve = true;
    let (tx, rx) = mpsc::channel();
    replay::feed(
        replay::load(&format!("{DATA}/osc/{file}")).unwrap(),
        &tx,
        false,
    );
    drop(tx);
    b.run(&rx, &AtomicBool::new(false));
}

fn subscribed(m: &[Message], trigger: &str) -> Vec<Value> {
    m.iter()
        .filter_map(|m| match m {
            Message::Subscribed { trigger: t, value } if t == trigger => Some(value.clone()),
            _ => None,
        })
        .collect()
}

fn on(s: &str) -> Value {
    Value::Str(s.into())
}

fn playing_replay(file: &'static str, deck: usize) {
    limited(move || {
        let (mock, mut b) = setup(Fake(None));
        replay_file(&mut b, file);
        let Message::Subscribe { trigger, .. } = real_subscribe() else {
            unreachable!()
        };
        assert_eq!(trigger.len(), 45);
        assert!(mock.wait_for(WAIT, |m| m
            .iter()
            .any(|m| matches!(m, Message::Beat { .. }))));
        std::thread::sleep(Duration::from_millis(300)); // let the queue drain
        let got = mock.received();
        for t in &trigger {
            assert!(!subscribed(&got, t).is_empty(), "no answer for {t}");
        }
        assert_eq!(
            subscribed(&got, &format!("deck {deck} play")).last(),
            Some(&on("on"))
        );
        let beats: Vec<_> = got
            .iter()
            .filter_map(|m| {
                if let Message::Beat {
                    change, pos, bpm, ..
                } = m
                {
                    Some((*change, *pos, *bpm))
                } else {
                    None
                }
            })
            .collect();
        assert!(beats.len() > 20, "only {} beats", beats.len());
        assert!(
            beats.iter().all(|b| (60.0..200.0).contains(&b.2)),
            "bpm out of range"
        );
        assert!(
            beats.windows(2).all(|w| w[1].1 == w[0].1 + 1 || w[1].0),
            "pos must count up unless change"
        );
        assert!(beats[0].0, "first beat is a change");
        let st = b.status();
        assert!(st.lock().unwrap().beats_sent as usize >= beats.len());
    });
}

#[test]
fn replay_deck2_playing() {
    playing_replay("03-deck2playing.jsonl", 2);
}

#[test]
fn replay_deck1_playing() {
    playing_replay("02-deck1playing.jsonl", 1);
}

#[test]
fn load_eject_sends_path_then_empty() {
    limited(|| {
        let (mock, mut b) = setup(Fake(Some(("Test Track", "Test Artist", "/tmp/x.mp3"))));
        replay_file(&mut b, "11-loadeject.jsonl");
        assert!(
            mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath").last()
                == Some(&on(""))
                && subscribed(m, "deck 1 get_filepath").contains(&on("/tmp/x.mp3")))
        );
        let v = subscribed(&mock.received(), "deck 1 get_filepath");
        assert_eq!(
            v,
            vec![on(""), on("/tmp/x.mp3"), on("")],
            "snapshot, load, eject"
        );
    });
}

/// A minimal MP3 whose ID3v2.3 tag holds one `SOUNDSWITCH_ID` TXXX frame.
fn tagged_mp3(path: &std::path::Path, id: &str) {
    let mut body = vec![0u8];
    body.extend(b"SOUNDSWITCH_ID\0");
    body.extend(id.as_bytes());
    let mut frame = b"TXXX".to_vec();
    frame.extend((body.len() as u32).to_be_bytes());
    frame.extend([0, 0]);
    frame.extend(&body);
    let n = frame.len();
    let mut f = b"ID3\x03\x00\x00".to_vec();
    f.extend([
        (n >> 21) as u8 & 0x7f,
        (n >> 14) as u8 & 0x7f,
        (n >> 7) as u8 & 0x7f,
        n as u8 & 0x7f,
    ]);
    f.extend(frame);
    f.extend([0xFF, 0xFB, 0x90, 0x00]);
    f.extend(vec![0u8; 413]);
    std::fs::write(path, f).unwrap();
}

/// Resolves every track as an approximate (title and length only) match.
struct Approx(&'static str);

impl PathResolver for Approx {
    fn resolve(&self, _: &str, _: &str, _: f64) -> Option<String> {
        None
    }
    fn resolve_detail(&self, _: &str, _: &str, _: f64) -> Lookup {
        Lookup::Approximate(self.0.to_string())
    }
}

#[test]
fn an_approximate_match_is_sent_and_its_tag_is_read_like_a_match() {
    limited(|| {
        const NIL: &str = "{00000000-0000-0000-0000-000000000000}";
        const ID: &str = "{AAAAAAAA-0000-0000-0000-00000000000C}";
        let dir = std::env::temp_dir().join(format!("e2e-approx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("near.mp3");
        tagged_mp3(&file, ID);
        let path: &'static str = Box::leak(file.to_str().unwrap().to_string().into_boxed_str());
        let (mock, mut b) = setup_with(Approx(path), 4);
        replay_file(&mut b, "11-loadeject.jsonl");
        assert!(
            mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_text '%SOUNDSWITCH_ID'")
                .last()
                == Some(&on(""))
                && subscribed(m, "deck 1 get_filepath").last() == Some(&on("")))
        );
        let got = mock.received();
        assert!(subscribed(&got, "deck 1 get_filepath").contains(&on(path)));
        assert_eq!(
            subscribed(&got, "deck 1 get_text '%SOUNDSWITCH_ID'"),
            vec![on(""), on(NIL), on(ID), on("")]
        );
    });
}

#[test]
fn soundswitch_id_is_sent_once_per_load_with_the_tag_value() {
    limited(|| {
        const NIL: &str = "{00000000-0000-0000-0000-000000000000}";
        const ID: &str = "{AAAAAAAA-0000-0000-0000-00000000000B}";
        let dir = std::env::temp_dir().join(format!("e2e-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("it's a track.mp3"); // spaces and apostrophes are fine
        tagged_mp3(&file, ID);
        let path: &'static str = Box::leak(file.to_str().unwrap().to_string().into_boxed_str());
        let (mock, mut b) = setup(Fake(Some(("Test Track", "Test Artist", path))));
        replay_file(&mut b, "11-loadeject.jsonl");
        assert!(
            mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_text '%SOUNDSWITCH_ID'")
                .last()
                == Some(&on(""))
                && subscribed(m, "deck 1 get_filepath").last() == Some(&on("")))
        );
        assert_eq!(
            subscribed(&mock.received(), "deck 1 get_text '%SOUNDSWITCH_ID'"),
            vec![on(""), on(NIL), on(ID), on("")],
            "snapshot, load (no tag yet), tag read, eject: each once"
        );
    });
}

#[test]
fn unresolvable_title_warns_and_sends_no_path() {
    limited(|| {
        let (mock, mut b) = setup(Fake(None));
        replay_file(&mut b, "11-loadeject.jsonl");
        std::thread::sleep(Duration::from_millis(300));
        let w = b.status().lock().unwrap().warning.clone();
        assert!(
            w.contains("deck 1") && w.contains("Test Track"),
            "warning: {w:?}"
        );
        assert!(subscribed(&mock.received(), "deck 1 get_filepath")
            .iter()
            .all(|v| *v == on("")));
    });
}

#[test]
fn reconnect_gets_a_fresh_snapshot() {
    limited(|| {
        let (mock, mut b) = setup(Fake(None));
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        let events = replay::load(&format!("{DATA}/osc/03-deck2playing.jsonl")).unwrap();
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let worker = std::thread::spawn(move || b.run(&rx, &stop2));
        let n = |m: &[Message]| subscribed(m, "deck 1 get_text '%SOUNDSWITCH_ID'").len(); // only ever sent in snapshots
        let (a, c) = events.split_at(events.len() / 2);
        a.iter().for_each(|e| tx.send(e.clone()).unwrap());
        assert!(mock.wait_for(WAIT, |m| n(m) >= 1));
        mock.drop_connection();
        let end = Instant::now() + WAIT;
        while mock.connection_count() < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(mock.connection_count(), 2);
        assert!(
            mock.wait_for(WAIT, |m| n(m) == 2),
            "no snapshot on the new connection"
        );
        // the new snapshot is complete and the stream continues
        let Message::Subscribe { trigger, .. } = real_subscribe() else {
            unreachable!()
        };
        assert!(mock.wait_for(WAIT, |m| trigger
            .iter()
            .all(|t| subscribed(m, t).len() >= 2)));
        c.iter().for_each(|e| tx.send(e.clone()).unwrap());
        // the events sent after the drop (the file's end is at 20.8 s) reach the mock on the new connection
        let late = |m: &[Message]| {
            subscribed(m, "deck 2 get_time elapsed absolute")
                .iter()
                .any(|v| matches!(v, Value::Num(n) if *n >= 20000.0))
        };
        assert!(
            mock.wait_for(WAIT, late),
            "events after the reconnect never arrived"
        );
        drop(tx);
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

#[test]
fn real_udp_packets_reach_the_mock() {
    use rosc::{encoder, OscBundle, OscMessage, OscPacket, OscType};
    limited(|| {
        let (mock, mut b) = setup(Fake(None));
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dest = sock.local_addr().unwrap();
        let (tx, rx) = mpsc::sync_channel::<Event>(64);
        let stop = Arc::new(AtomicBool::new(false));
        let reader = osc::spawn_reader(
            sock,
            tx,
            Arc::new(AtomicU64::new(0)),
            Instant::now(),
            stop.clone(),
        );
        let (stop2, status) = (stop.clone(), b.status());
        let worker = std::thread::spawn(move || b.run(&rx, &stop2));
        let m = |addr: &str, args| {
            OscPacket::Message(OscMessage {
                addr: addr.into(),
                args,
            })
        };
        let bundle = OscPacket::Bundle(OscBundle {
            timetag: (0, 1).into(),
            content: vec![
                m("/djay/turntable1/playback/bpm", vec![OscType::Int(5)]),
                m(
                    "/djay/turntable1/playback/playing",
                    vec![OscType::Float(1.0)],
                ),
            ],
        });
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx_sock
            .send_to(&encoder::encode(&bundle).unwrap(), dest)
            .unwrap();
        assert!(
            mock.wait_for(WAIT, |m| subscribed(m, "deck 1 play").contains(&on("on"))),
            "play never arrived"
        );
        assert!(status.lock().unwrap().last_osc.is_some());
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
        reader.join().unwrap();
    });
}

fn ev(t: f64, address: &str, a: translator::Arg) -> Event {
    Event {
        t,
        address: address.into(),
        args: vec![a],
    }
}

/// djay's load sequence for `deck`: title, artist, duration, loaded = 1.0.
fn load(deck: usize, title: &str, t: f64) -> Vec<Event> {
    use translator::Arg::{F, S};
    let a = |k: &str| format!("/djay/turntable{deck}/song/{k}");
    vec![
        ev(t, &a("title"), S(title.into())),
        ev(t, &a("artist"), S("Test Artist".into())),
        ev(t, &a("duration"), F(245.56)),
        ev(t, &a("loaded"), F(1.0)),
    ]
}

fn eject(deck: usize, t: f64) -> Event {
    ev(
        t,
        &format!("/djay/turntable{deck}/song/loaded"),
        translator::Arg::F(0.0),
    )
}

/// Takes 300 ms per lookup and answers "/p/<title>".
struct Slow(Arc<AtomicUsize>);

impl PathResolver for Slow {
    fn resolve(&self, title: &str, _: &str, _: f64) -> Option<String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        Some(format!("/p/{title}"))
    }
}

/// Runs the bridge on a thread fed through the returned sender; set the flag and join to finish.
fn spawn_run(
    mut b: Bridge,
) -> (
    mpsc::Sender<Event>,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    (tx, stop, std::thread::spawn(move || b.run(&rx, &stop2)))
}

#[test]
fn superseded_lookup_is_dropped() {
    limited(|| {
        let (mock, mut b) = setup_with(Slow(Default::default()), 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.retries = 1;
        let status = b.status();
        let (tx, stop, worker) = spawn_run(b);
        let paths = || subscribed(&mock.received(), "deck 1 get_filepath");
        // reload: A's lookup finishes after B was announced, so only B may be sent
        load(1, "A", 0.0)
            .into_iter()
            .chain(load(1, "B", 0.1))
            .for_each(|e| tx.send(e).unwrap());
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            .contains(&on("/p/B"))));
        // eject during a lookup: C must never be sent
        load(1, "C", 1.0)
            .into_iter()
            .chain([eject(1, 1.05)])
            .for_each(|e| tx.send(e).unwrap());
        std::thread::sleep(Duration::from_millis(900));
        assert_eq!(
            paths(),
            vec![on(""), on("/p/B"), on("")],
            "A and C are superseded"
        );
        assert_eq!(
            status.lock().unwrap().warning,
            "",
            "a superseded lookup is silent"
        );
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

/// "A" takes 300 ms and finds nothing; every other title resolves at once.
struct SlowNone;

impl PathResolver for SlowNone {
    fn resolve(&self, title: &str, _: &str, _: f64) -> Option<String> {
        if title == "A" {
            std::thread::sleep(Duration::from_millis(300));
            return None;
        }
        Some(format!("/p/{title}"))
    }
}

#[test]
fn superseded_failed_lookup_is_silent_and_newer_state_stands() {
    limited(|| {
        let (mock, mut b) = setup_with(SlowNone, 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.retries = 1;
        let status = b.status();
        let (tx, stop, worker) = spawn_run(b);
        // A (slow, None) is superseded by B: no warning for A, B's path stands
        load(1, "A", 0.0)
            .into_iter()
            .chain(load(1, "B", 0.1))
            .for_each(|e| tx.send(e).unwrap());
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            .contains(&on("/p/B"))));
        std::thread::sleep(Duration::from_millis(500)); // A's lookup ends now
        assert_eq!(
            status.lock().unwrap().warning,
            "",
            "superseded failure must not warn"
        );
        assert_eq!(
            subscribed(&mock.received(), "deck 1 get_filepath").last(),
            Some(&on("/p/B"))
        );
        // A again, ejected mid-lookup: still silent, and the deck stays empty
        load(1, "A", 1.0)
            .into_iter()
            .chain([eject(1, 1.05)])
            .for_each(|e| tx.send(e).unwrap());
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(status.lock().unwrap().warning, "");
        assert_eq!(
            subscribed(&mock.received(), "deck 1 get_filepath").last(),
            Some(&on(""))
        );
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

#[test]
fn new_load_without_eject_clears_the_old_path() {
    limited(|| {
        let (mock, mut b) = setup(Fake(Some(("Test Track", "Test Artist", "/tmp/x.mp3"))));
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.inline_resolve = true;
        let (tx, rx) = mpsc::channel();
        // the second track is not in the library: the first one's path must not linger
        load(1, "Test Track", 0.0)
            .into_iter()
            .chain(load(1, "Unknown", 1.0))
            .for_each(|e| tx.send(e).unwrap());
        drop(tx);
        b.run(&rx, &AtomicBool::new(false));
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            == vec![on(""), on("/tmp/x.mp3"), on("")]));
        assert!(b.status().lock().unwrap().warning.contains("Unknown"));
    });
}

/// Fails the first `fail` calls, then answers.
struct Flaky(AtomicUsize, usize);

impl PathResolver for Flaky {
    fn resolve(&self, _: &str, _: &str, _: f64) -> Option<String> {
        (self.0.fetch_add(1, Ordering::SeqCst) >= self.1).then(|| "/p/T".into())
    }
}

#[test]
fn failed_lookup_is_retried_on_reannounce_but_not_while_in_flight() {
    limited(|| {
        let (mock, mut b) = setup_with(Flaky(AtomicUsize::new(0), 2), 4); // retries = 2: the first load fails
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        let status = b.status();
        let (tx, stop, worker) = spawn_run(b);
        load(1, "T", 0.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(
            wait_until(|| !status.lock().unwrap().warning.is_empty()),
            "first lookup should fail"
        );
        std::thread::sleep(Duration::from_millis(100)); // the bridge thread takes the failure
        load(1, "T", 1.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap()); // djay re-announces, no eject
        assert!(
            mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
                .contains(&on("/p/T"))),
            "no retry"
        );
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

fn wait_until(f: impl Fn() -> bool) -> bool {
    let end = Instant::now() + WAIT;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn decks_above_the_limit_are_ignored() {
    limited(|| {
        let (mock, mut b) = setup_with(Fake(Some(("Test Track", "Test Artist", "/tmp/x.mp3"))), 2);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.inline_resolve = true;
        let (tx, rx) = mpsc::channel();
        let play = |d: usize| {
            ev(
                0.0,
                &format!("/djay/turntable{d}/playback/playing"),
                translator::Arg::F(1.0),
            )
        };
        for e in std::iter::once(play(3))
            .chain(load(3, "Test Track", 0.1))
            .chain([play(1)])
        {
            tx.send(e).unwrap();
        }
        drop(tx);
        b.run(&rx, &AtomicBool::new(false));
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 play").contains(&on("on"))));
        let got = mock.received();
        assert_eq!(
            subscribed(&got, "deck 3 play"),
            vec![on("off")],
            "only the snapshot"
        );
        assert_eq!(subscribed(&got, "deck 3 get_filepath"), vec![on("")]);
    });
}

struct Count(Arc<AtomicUsize>);

impl PathResolver for Count {
    fn resolve(&self, _: &str, _: &str, _: f64) -> Option<String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Some("/p".into())
    }
}

#[test]
fn repeated_loaded_for_the_same_track_looks_up_once() {
    limited(|| {
        let calls = Arc::new(AtomicUsize::new(0));
        let (_mock, mut b) = setup_with(Count(calls.clone()), 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.inline_resolve = true;
        let (tx, rx) = mpsc::channel();
        load(1, "T", 0.0)
            .into_iter()
            .chain(load(1, "T", 0.1))
            .for_each(|e| tx.send(e).unwrap());
        drop(tx);
        b.run(&rx, &AtomicBool::new(false));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    });
}

/// First call: slow and fails; later calls succeed.
struct SlowThenOk(AtomicUsize);

impl PathResolver for SlowThenOk {
    fn resolve(&self, title: &str, _: &str, _: f64) -> Option<String> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(400));
            return None;
        }
        Some(format!("/p/{title}"))
    }
}

#[test]
fn reannounce_during_a_failing_lookup_is_retried_when_it_ends() {
    limited(|| {
        let (mock, mut b) = setup_with(SlowThenOk(AtomicUsize::new(0)), 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.retries = 1;
        let (tx, stop, worker) = spawn_run(b);
        // A's lookup is in flight (and will fail) when djay announces A again: that must not be swallowed
        load(1, "A", 0.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        std::thread::sleep(Duration::from_millis(100));
        load(1, "A", 0.1)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(
            mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
                .contains(&on("/p/A"))),
            "re-announce lost"
        );
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

/// "A" blocks until released.
struct BlockA(Arc<AtomicBool>);

impl PathResolver for BlockA {
    fn resolve(&self, title: &str, _: &str, _: f64) -> Option<String> {
        if title == "A" {
            while !self.0.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Some(format!("/p/{title}"))
    }
}

#[test]
fn newer_load_wins_over_a_blocked_older_lookup() {
    limited(|| {
        let release = Arc::new(AtomicBool::new(false));
        let (mock, mut b) = setup_with(BlockA(release.clone()), 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        let (tx, stop, worker) = spawn_run(b);
        load(1, "A", 0.0)
            .into_iter()
            .chain(load(1, "B", 0.1))
            .for_each(|e| tx.send(e).unwrap());
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            .contains(&on("/p/B"))));
        release.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            subscribed(&mock.received(), "deck 1 get_filepath"),
            vec![on(""), on("/p/B")]
        );
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

/// Panics on "Boom"; answers anything else.
struct PanicOnBoom;

impl PathResolver for PanicOnBoom {
    fn resolve(&self, title: &str, _: &str, _: f64) -> Option<String> {
        assert_ne!(title, "Boom", "resolver exploded");
        Some(format!("/p/{title}"))
    }
}

#[test]
fn panicking_resolver_is_reported_and_the_deck_recovers() {
    limited(|| {
        let (mock, mut b) = setup_with(PanicOnBoom, 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        let status = b.status();
        let (tx, stop, worker) = spawn_run(b);
        load(1, "Boom", 0.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(
            wait_until(|| status.lock().unwrap().warning.contains("panicked")),
            "panic not surfaced"
        );
        assert_eq!(
            subscribed(&mock.received(), "deck 1 get_filepath"),
            vec![on("")],
            "path stays cleared"
        );
        // the loops still run: another track on the deck resolves
        load(1, "Fine", 1.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            .contains(&on("/p/Fine"))));
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

#[test]
fn panicking_resolver_on_the_inline_path_does_not_kill_the_bridge() {
    limited(|| {
        let (mock, mut b) = setup_with(PanicOnBoom, 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.inline_resolve = true;
        let status = b.status();
        let (tx, rx) = mpsc::channel();
        load(1, "Boom", 0.0)
            .into_iter()
            .chain(load(1, "Fine", 1.0))
            .for_each(|e| tx.send(e).unwrap());
        drop(tx);
        b.run(&rx, &AtomicBool::new(false)); // would unwind here without the catch
        assert!(status.lock().unwrap().warning.contains("panicked"));
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            == vec![on(""), on("/p/Fine")]));
    });
}

/// Counts calls; the first one is slow and fails, later ones succeed at once.
struct CountSlowFirst(Arc<AtomicUsize>);

impl PathResolver for CountSlowFirst {
    fn resolve(&self, title: &str, _: &str, _: f64) -> Option<String> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(400));
            return None;
        }
        Some(format!("/p/{title}"))
    }
}

#[test]
fn eject_during_a_lookup_discards_the_pending_reannounce() {
    limited(|| {
        let calls = Arc::new(AtomicUsize::new(0));
        let (mock, mut b) = setup_with(CountSlowFirst(calls.clone()), 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.retries = 1;
        let (tx, stop, worker) = spawn_run(b);
        load(1, "A", 0.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        std::thread::sleep(Duration::from_millis(100));
        load(1, "A", 0.1)
            .into_iter()
            .chain([eject(1, 0.2)])
            .for_each(|e| tx.send(e).unwrap());
        std::thread::sleep(Duration::from_millis(700)); // A's failure arrives stale
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no retry for an ejected load"
        );
        assert_eq!(
            subscribed(&mock.received(), "deck 1 get_filepath").last(),
            Some(&on(""))
        );
        // the same track loaded again afterwards starts a clean lookup
        load(1, "A", 2.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            .contains(&on("/p/A"))));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

#[test]
fn reannounce_during_a_successful_lookup_does_not_look_up_again() {
    limited(|| {
        let calls = Arc::new(AtomicUsize::new(0));
        let (mock, mut b) = setup_with(Slow(calls.clone()), 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.retries = 1;
        let (tx, stop, worker) = spawn_run(b);
        load(1, "A", 0.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        std::thread::sleep(Duration::from_millis(100));
        load(1, "A", 0.1)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            .contains(&on("/p/A"))));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            subscribed(&mock.received(), "deck 1 get_filepath"),
            vec![on(""), on("/p/A")]
        );
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

struct PanicOnce(AtomicUsize);

impl PathResolver for PanicOnce {
    fn resolve(&self, title: &str, _: &str, _: f64) -> Option<String> {
        assert!(
            self.0.fetch_add(1, Ordering::SeqCst) > 0,
            "first call explodes"
        );
        Some(format!("/p/{title}"))
    }
}

#[test]
fn reannounce_after_a_panic_retries_the_same_track() {
    limited(|| {
        let (mock, mut b) = setup_with(PanicOnce(AtomicUsize::new(0)), 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        let status = b.status();
        let (tx, stop, worker) = spawn_run(b);
        load(1, "T", 0.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(wait_until(|| status
            .lock()
            .unwrap()
            .warning
            .contains("panicked")));
        std::thread::sleep(Duration::from_millis(100));
        load(1, "T", 1.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(
            mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
                .contains(&on("/p/T"))),
            "in-flight marker stuck"
        );
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

#[test]
fn faders_are_wiggled_once_after_subscribe() {
    limited(|| {
        let (mock, mut b) = setup(Fake(None));
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        std::thread::sleep(Duration::from_millis(300));
        let got = mock.received();
        let num = |v: Value| match v {
            Value::Num(n) => (n * 100.0).round() as i64,
            _ => unreachable!(),
        };
        let seq = |t: &str| subscribed(&got, t).into_iter().map(num).collect::<Vec<_>>();
        // snapshot value, then the nudge, then the neutral value; nothing more
        assert_eq!(seq("crossfader"), [50, 48, 50]);
        for d in 1..=4 {
            assert_eq!(seq(&format!("deck {d} level")), [100, 98, 100]);
        }
    });
}

/// A streaming track (the lookup finds no file) played on each deck through the same recording: everything
/// SoundSwitch receives must be identical apart from the deck number.
#[test]
fn streaming_track_gets_the_same_answers_on_every_deck() {
    limited(|| {
        let run = |n: usize| {
            let (mock, mut b) = setup(Fake(None));
            assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
            b.inline_resolve = true;
            let (tx, rx) = mpsc::channel();
            let mut evs = load(n, "Stream", 0.0);
            let mut rec = replay::load(&format!("{DATA}/osc/02-deck1playing.jsonl")).unwrap();
            for e in &mut rec {
                e.address = e.address.replace("turntable1", &format!("turntable{n}"));
            }
            evs.extend(rec);
            replay::feed(evs, &tx, false);
            drop(tx);
            b.run(&rx, &AtomicBool::new(false));
            assert!(mock.wait_for(WAIT, |m| m
                .iter()
                .any(|m| matches!(m, Message::Beat { .. }))));
            std::thread::sleep(Duration::from_millis(300));
            // (message text with the deck number masked)
            mock.received()
                .iter()
                .map(|m| format!("{m:?}"))
                .map(|s| s.replace(&format!("deck {n} "), "deck N "))
                .filter(|s| s.contains("deck N ") || s.contains("Beat")) // the other decks' idle snapshots differ per run
                .collect::<Vec<_>>()
        };
        let first = run(1);
        assert!(first.iter().any(|s| s.contains("Beat")));
        assert!(first.iter().any(|s| s.contains("deck N play")));
        for n in 2..=4 {
            assert_eq!(
                first,
                run(n),
                "deck {n} is answered differently from deck 1"
            );
        }
    });
}

/// Resolves titles from a fixed table; any other title is "streaming" (no file).
struct Table(Vec<(&'static str, String)>);

impl PathResolver for Table {
    fn resolve(&self, title: &str, _: &str, _: f64) -> Option<String> {
        self.0
            .iter()
            .find(|(t, _)| *t == title)
            .map(|(_, p)| p.clone())
    }
}

/// Deck 2 plays a scripted file, is ejected, then gets an unscripted file, a streaming track loaded directly over
/// it, and the scripted file again: path and id answers always belong to the current track, and the deck's
/// level answers are only ever djay's.
#[test]
fn deck_2_answers_follow_the_track_after_a_scripted_one() {
    limited(|| {
        const NIL: &str = "{00000000-0000-0000-0000-000000000000}";
        const ID: &str = "{AAAAAAAA-0000-0000-0000-00000000000B}";
        let dir = std::env::temp_dir().join(format!("e2e-deck2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (scripted, plain) = (dir.join("s.mp3"), dir.join("p.mp3"));
        tagged_mp3(&scripted, ID);
        std::fs::write(&plain, b"not tagged").unwrap();
        let (sp, pp) = (
            scripted.to_str().unwrap().to_string(),
            plain.to_str().unwrap().to_string(),
        );
        let table = Table(vec![("S", sp.clone()), ("P", pp.clone())]);
        let (mock, mut b) = setup_with(table, 4);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.inline_resolve = true;
        let (tx, rx) = mpsc::channel();
        let mut evs = vec![ev(
            0.0,
            "/djay/mixer/turntable2/lineFader",
            translator::Arg::F(0.5),
        )];
        evs.extend(load(2, "S", 0.1));
        evs.push(eject(2, 0.2));
        evs.extend(load(2, "P", 0.3));
        evs.extend(load(2, "Stream", 0.4)); // no eject in between
        evs.extend(load(2, "S", 0.5));
        evs.extend(load(2, "P", 0.6));
        evs.push(eject(2, 0.7));
        evs.extend(load(2, "Stream", 0.8));
        evs.into_iter().for_each(|e| tx.send(e).unwrap());
        drop(tx);
        b.run(&rx, &AtomicBool::new(false));
        std::thread::sleep(Duration::from_millis(300));
        let got = mock.received();
        assert_eq!(
            subscribed(&got, "deck 2 get_filepath"),
            [on(""), on(&sp), on(""), on(&pp), on(""), on(&sp), on(""), on(&pp), on("")],
            "snapshot, S, eject, P, (Stream clears), S, (P clears), P, eject; the final Stream adds nothing"
        );
        assert_eq!(
            subscribed(&got, "deck 2 get_text '%SOUNDSWITCH_ID'"),
            [
                on(""),
                on(NIL),
                on(ID),
                on(""),
                on(NIL),
                on(ID),
                on(NIL),
                on(""),
                on(NIL)
            ],
            "snapshot, S (nil, tag), eject, P (nil), S (tag), P (back to nil), eject, Stream (nil)"
        );
        let levels = subscribed(&got, "deck 2 level");
        let half = Value::Num(0.5);
        assert_eq!(levels.last(), Some(&half));
        assert_eq!(
            levels.iter().filter(|v| **v == half).count(),
            1,
            "{levels:?}"
        );
        assert_eq!(
            subscribed(&got, "crossfader").len(),
            3,
            "snapshot and wiggle only"
        );
    });
}

/// Runs `evs` inline against a `Table` resolver and returns (path answers, warning) for `deck`.
fn paths_for(deck: usize, on_: bool, evs: Vec<Event>, table: Table) -> (Vec<Value>, String) {
    let (mock, mut b) = setup_with(table, 4);
    b.placeholder_paths = on_;
    assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
    b.inline_resolve = true;
    let status = b.status();
    let (tx, rx) = mpsc::channel();
    evs.into_iter().for_each(|e| tx.send(e).unwrap());
    drop(tx);
    b.run(&rx, &AtomicBool::new(false));
    std::thread::sleep(Duration::from_millis(300));
    let w = status.lock().unwrap().warning.clone();
    (
        subscribed(&mock.received(), &format!("deck {deck} get_filepath")),
        w,
    )
}

#[test]
fn placeholder_paths_off_sends_the_empty_path() {
    limited(|| {
        let evs = load(1, "Stream", 0.0);
        let (got, _) = paths_for(1, false, evs, Table(vec![]));
        assert_eq!(got, [on("")], "snapshot only");
    });
}

#[test]
fn placeholder_path_follows_the_unresolved_track_on_every_deck() {
    limited(|| {
        let dir = std::env::temp_dir().join(format!("e2e-ph-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("r.mp3");
        std::fs::write(&real, b"not tagged").unwrap();
        let rp = real.to_str().unwrap().to_string();
        for n in 1..=4 {
            let mut evs = load(n, "A/B", 0.0);
            evs.extend(load(n, "R", 0.1)); // resolves: the real path wins, no placeholder in between
            evs.extend(load(n, "  ", 0.2)); // blank title: artist only
            evs.push(eject(n, 0.3));
            evs.extend(load(n, "A/B", 0.4)); // same track again after an eject: delivered again
            let (got, warn) = paths_for(n, true, evs, Table(vec![("R", rp.clone())]));
            let ph = |s: &str| on(&format!("/djay-streaming/{s}.mp3"));
            assert_eq!(
                got,
                [
                    on(""),
                    ph("Test Artist - A-B"),
                    on(""),
                    on(&rp),
                    on(""),
                    ph("Test Artist"),
                    on(""),
                    ph("Test Artist - A-B"),
                ],
                "deck {n}"
            );
            assert!(!warn.contains("not found on disk"), "{warn}");
        }
    });
}

#[test]
fn placeholder_is_replaced_by_the_real_path_when_a_retry_resolves() {
    limited(|| {
        let (mock, mut b) = setup_with(Flaky(AtomicUsize::new(0), 2), 4);
        b.placeholder_paths = true;
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        let status = b.status();
        let (tx, stop, worker) = spawn_run(b);
        load(1, "T", 0.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(wait_until(|| !status.lock().unwrap().warning.is_empty()));
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            .contains(&on("/djay-streaming/Test Artist - T.mp3"))));
        load(1, "T", 1.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            .contains(&on("/p/T"))));
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
        assert_eq!(
            subscribed(&mock.received(), "deck 1 get_filepath"),
            [
                on(""),
                on("/djay-streaming/Test Artist - T.mp3"),
                on(""),
                on("/p/T")
            ]
        );
    });
}

/// Live-paced synthetic deck 1 at 120 BPM (beat 5 is true at 0.5 s after the start, 50 Hz samples) with the given
/// light offset; returns the seconds from the start until the first beat reaches the mock.
fn first_beat_after(offset_ms: i32) -> f64 {
    let (mock, mut b) = setup(Fake(None));
    assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
    b.offset_ms.store(offset_ms, Ordering::SeqCst);
    let (tx, stop, worker) = spawn_run(b);
    let t0 = Instant::now();
    let feeder = std::thread::spawn(move || {
        for i in 0..60 {
            let t = i as f64 * 0.02;
            std::thread::sleep(
                (t0 + Duration::from_secs_f64(t)).saturating_duration_since(Instant::now()),
            );
            let a = |k: &str| format!("/djay/turntable1/playback/{k}");
            let g = 4.0 + 2.0 * t;
            for (k, v) in [
                ("time", 10.0 + t),
                ("bar", (g / 4.0).floor() + 1.0),
                ("barPhase", g % 4.0),
            ] {
                let _ = tx.send(ev(t, &a(k), translator::Arg::F(v as f32)));
            }
        }
    });
    let got = mock.wait_for(WAIT, |m| {
        m.iter().any(|m| matches!(m, Message::Beat { .. }))
    });
    let dt = t0.elapsed().as_secs_f64();
    assert!(got);
    feeder.join().unwrap();
    stop.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    dt
}

#[test]
fn positive_light_offset_delays_beats() {
    limited(|| {
        let dt = first_beat_after(200);
        assert!((0.68..1.0).contains(&dt), "first beat after {dt} s"); // true 0.5 s + 0.2 s
    });
}

#[test]
fn negative_light_offset_sends_beats_before_their_true_time() {
    limited(|| {
        // true 0.5 s - 0.3 s; the upper bound keeps 0.25 s of slack for a loaded CI runner (0.1 s was flaky)
        let dt = first_beat_after(-300);
        assert!((0.1..0.45).contains(&dt), "first beat after {dt} s");
    });
}

/// Deck 1 plays for 0.6 s with +500 ms (its first beat, true at 0.5 s, is queued until 1.0 s); then `deck` is loaded.
/// Returns whether any beat reached the mock by 1.5 s.
fn beat_survives_load_of(deck: usize) -> bool {
    let (mock, mut b) = setup(Fake(None));
    assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
    b.offset_ms.store(500, Ordering::SeqCst);
    let (tx, stop, worker) = spawn_run(b);
    let t0 = Instant::now();
    for i in 0..30 {
        let t = i as f64 * 0.02;
        std::thread::sleep(
            (t0 + Duration::from_secs_f64(t)).saturating_duration_since(Instant::now()),
        );
        let a = |k: &str| format!("/djay/turntable1/playback/{k}");
        let g = 4.0 + 2.0 * t;
        for (k, v) in [
            ("time", 10.0 + t),
            ("bar", (g / 4.0).floor() + 1.0),
            ("barPhase", g % 4.0),
        ] {
            tx.send(ev(t, &a(k), translator::Arg::F(v as f32))).unwrap();
        }
    }
    load(deck, "T", 0.6)
        .into_iter()
        .for_each(|e| tx.send(e).unwrap());
    std::thread::sleep(
        (t0 + Duration::from_millis(1500)).saturating_duration_since(Instant::now()),
    );
    let got = mock
        .received()
        .iter()
        .any(|m| matches!(m, Message::Beat { .. }));
    stop.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    got
}

#[test]
fn loading_a_deck_drops_only_that_decks_pending_beats() {
    limited(|| {
        assert!(!beat_survives_load_of(1));
        assert!(beat_survives_load_of(2));
    });
}

#[test]
fn the_gate_holds_all_output_and_lookups_until_ready() {
    limited(|| {
        let mock = MockSoundSwitch::start();
        let cfg = Config {
            backoff_min: Duration::from_millis(20),
            backoff_max: Duration::from_millis(100),
            connect_timeout: Duration::from_secs(1),
        };
        let ready = Arc::new(AtomicBool::new(false));
        let addr = mock.addr().to_string();
        let client = Client::connect_gated(move || Some(addr.clone()), cfg, ready.clone());
        let mut b = Bridge::new(
            client,
            4,
            Arc::new(Fake(Some(("Gated", "Test Artist", "/p/gated.mp3")))),
        );
        b.ready = ready.clone();
        b.placeholder_paths = false;
        let status = b.status();
        let (tx, stop, worker) = spawn_run(b);
        load(1, "Gated", 0.0)
            .into_iter()
            .for_each(|e| tx.send(e).unwrap());
        // state changes while held are not lost: SoundSwitch's subscribe snapshot carries the latest values
        use translator::Arg::F;
        for (t, addr, v) in [
            (0.1, "/djay/mixer/turntable2/lineFader", 0.25),
            (0.2, "/djay/mixer/turntable2/lineFader", 0.5),
            (0.2, "/djay/mixer/crossfader", 0.75),
            (0.2, "/djay/turntable1/loop/active", 1.0),
        ] {
            tx.send(ev(t, addr, F(v))).unwrap();
        }
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(mock.connection_count(), 0, "no OS2L connection while held");
        assert!(mock.received().is_empty());
        {
            let st = status.lock().unwrap();
            assert_eq!((st.beats_sent, st.changes_sent), (0, 0));
            assert!(st.last_osc.is_some(), "OSC is still being tracked");
        }
        ready.store(true, Ordering::SeqCst);
        // connected as normal; the deck that was loaded meanwhile is looked up now
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath")
            .contains(&on("/p/gated.mp3"))));
        assert!(mock.wait_for(WAIT, |m| {
            subscribed(m, "deck 2 level").last() == Some(&Value::Num(0.5))
                && subscribed(m, "crossfader").last() == Some(&Value::Num(0.75))
                && subscribed(m, "deck 1 loop").last() == Some(&on("on"))
        }));
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}
