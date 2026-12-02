//! End to end through the real OS2L client, with `MockSoundSwitch` as SoundSwitch. Loopback only, hard timeouts.

use bridge::{osc, replay, Bridge, Event, PathResolver};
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
    rx.recv_timeout(Duration::from_secs(60)).expect("test timed out or panicked");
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
    let cfg = Config { backoff_min: Duration::from_millis(20), backoff_max: Duration::from_millis(100), connect_timeout: Duration::from_secs(1) };
    let mut b = Bridge::new(Client::connect(&mock.addr().to_string(), cfg), decks, Arc::new(resolver));
    b.retries = 2;
    b.retry_delay = Duration::from_millis(1);
    (mock, b)
}

/// Waits for the subscribe, then replays `file` instantly (inline path lookups) and returns when it is consumed.
fn replay_file(b: &mut Bridge, file: &str) {
    assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)), "no subscribe from the mock");
    b.inline_resolve = true;
    let (tx, rx) = mpsc::channel();
    replay::feed(replay::load(&format!("{DATA}/osc/{file}")).unwrap(), &tx, false);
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
        let Message::Subscribe { trigger, .. } = real_subscribe() else { unreachable!() };
        assert_eq!(trigger.len(), 45);
        assert!(mock.wait_for(WAIT, |m| m.iter().any(|m| matches!(m, Message::Beat { .. }))));
        std::thread::sleep(Duration::from_millis(300)); // let the queue drain
        let got = mock.received();
        for t in &trigger {
            assert!(!subscribed(&got, t).is_empty(), "no answer for {t}");
        }
        assert_eq!(subscribed(&got, &format!("deck {deck} play")).last(), Some(&on("on")));
        let beats: Vec<_> = got.iter().filter_map(|m| if let Message::Beat { change, pos, bpm, .. } = m { Some((*change, *pos, *bpm)) } else { None }).collect();
        assert!(beats.len() > 20, "only {} beats", beats.len());
        assert!(beats.iter().all(|b| (60.0..200.0).contains(&b.2)), "bpm out of range");
        assert!(beats.windows(2).all(|w| w[1].1 == w[0].1 + 1 || w[1].0), "pos must count up unless change");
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
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath").last() == Some(&on(""))
            && subscribed(m, "deck 1 get_filepath").contains(&on("/tmp/x.mp3"))));
        let v = subscribed(&mock.received(), "deck 1 get_filepath");
        assert_eq!(v, vec![on(""), on("/tmp/x.mp3"), on("")], "snapshot, load, eject");
    });
}

#[test]
fn unresolvable_title_warns_and_sends_no_path() {
    limited(|| {
        let (mock, mut b) = setup(Fake(None));
        replay_file(&mut b, "11-loadeject.jsonl");
        std::thread::sleep(Duration::from_millis(300));
        let w = b.status().lock().unwrap().warning.clone();
        assert!(w.contains("deck 1") && w.contains("Test Track"), "warning: {w:?}");
        assert!(subscribed(&mock.received(), "deck 1 get_filepath").iter().all(|v| *v == on("")));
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
        assert!(mock.wait_for(WAIT, |m| n(m) == 2), "no snapshot on the new connection");
        // the new snapshot is complete and the stream continues
        let Message::Subscribe { trigger, .. } = real_subscribe() else { unreachable!() };
        assert!(mock.wait_for(WAIT, |m| trigger.iter().all(|t| subscribed(m, t).len() >= 2)));
        c.iter().for_each(|e| tx.send(e.clone()).unwrap());
        // the events sent after the drop (the file's end is at 20.8 s) reach the mock on the new connection
        let late = |m: &[Message]| subscribed(m, "deck 2 get_time elapsed absolute").iter().any(|v| matches!(v, Value::Num(n) if *n >= 20000.0));
        assert!(mock.wait_for(WAIT, late), "events after the reconnect never arrived");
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
        let reader = osc::spawn_reader(sock, tx, Arc::new(AtomicU64::new(0)), Instant::now(), stop.clone());
        let (stop2, status) = (stop.clone(), b.status());
        let worker = std::thread::spawn(move || b.run(&rx, &stop2));
        let m = |addr: &str, args| OscPacket::Message(OscMessage { addr: addr.into(), args });
        let bundle = OscPacket::Bundle(OscBundle {
            timetag: (0, 1).into(),
            content: vec![m("/djay/turntable1/playback/bpm", vec![OscType::Int(5)]), m("/djay/turntable1/playback/playing", vec![OscType::Float(1.0)])],
        });
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx_sock.send_to(&encoder::encode(&bundle).unwrap(), dest).unwrap();
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 play").contains(&on("on"))), "play never arrived");
        assert!(status.lock().unwrap().last_osc.is_some());
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
        reader.join().unwrap();
    });
}

fn ev(t: f64, address: &str, a: translator::Arg) -> Event {
    Event { t, address: address.into(), args: vec![a] }
}

/// djay's load sequence for `deck`: title, artist, duration, loaded = 1.0.
fn load(deck: usize, title: &str, t: f64) -> Vec<Event> {
    use translator::Arg::{F, S};
    let a = |k: &str| format!("/djay/turntable{deck}/song/{k}");
    vec![ev(t, &a("title"), S(title.into())), ev(t, &a("artist"), S("Test Artist".into())), ev(t, &a("duration"), F(245.56)), ev(t, &a("loaded"), F(1.0))]
}

fn eject(deck: usize, t: f64) -> Event {
    ev(t, &format!("/djay/turntable{deck}/song/loaded"), translator::Arg::F(0.0))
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
fn spawn_run(mut b: Bridge) -> (mpsc::Sender<Event>, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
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
        load(1, "A", 0.0).into_iter().chain(load(1, "B", 0.1)).for_each(|e| tx.send(e).unwrap());
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 get_filepath").contains(&on("/p/B"))));
        // eject during a lookup: C must never be sent
        load(1, "C", 1.0).into_iter().chain([eject(1, 1.05)]).for_each(|e| tx.send(e).unwrap());
        std::thread::sleep(Duration::from_millis(900));
        assert_eq!(paths(), vec![on(""), on("/p/B"), on("")], "A and C are superseded");
        assert_eq!(status.lock().unwrap().warning, "", "a superseded lookup is silent");
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
    });
}

#[test]
fn decks_above_the_limit_are_ignored() {
    limited(|| {
        let (mock, mut b) = setup_with(Fake(Some(("Test Track", "Test Artist", "/tmp/x.mp3"))), 2);
        assert!(b.wait_subscribe(WAIT, &AtomicBool::new(false)));
        b.inline_resolve = true;
        let (tx, rx) = mpsc::channel();
        let play = |d: usize| ev(0.0, &format!("/djay/turntable{d}/playback/playing"), translator::Arg::F(1.0));
        for e in std::iter::once(play(3)).chain(load(3, "Test Track", 0.1)).chain([play(1)]) {
            tx.send(e).unwrap();
        }
        drop(tx);
        b.run(&rx, &AtomicBool::new(false));
        assert!(mock.wait_for(WAIT, |m| subscribed(m, "deck 1 play").contains(&on("on"))));
        let got = mock.received();
        assert_eq!(subscribed(&got, "deck 3 play"), vec![on("off")], "only the snapshot");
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
        load(1, "T", 0.0).into_iter().chain(load(1, "T", 0.1)).for_each(|e| tx.send(e).unwrap());
        drop(tx);
        b.run(&rx, &AtomicBool::new(false));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    });
}
