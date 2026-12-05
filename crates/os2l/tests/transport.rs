use os2l::mock::MockSoundSwitch;
use os2l::{Client, Config, Message, Value};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(5);

fn cfg() -> Config {
    Config {
        backoff_min: Duration::from_millis(20),
        backoff_max: Duration::from_millis(100),
        connect_timeout: Duration::from_millis(500),
    }
}
fn until(f: impl Fn() -> bool) -> bool {
    let end = Instant::now() + T;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}
/// `accept` that fails instead of hanging when nothing connects.
fn accept_within(l: &std::net::TcpListener, max: Duration) -> std::net::TcpStream {
    l.set_nonblocking(true).unwrap();
    let end = Instant::now() + max;
    loop {
        match l.accept() {
            Ok((s, _)) => return s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => panic!("no connection within {max:?}: {e}"),
        }
    }
}
fn sub(i: u32) -> Message {
    Message::Subscribed {
        trigger: "crossfader".into(),
        value: Value::Num(i as f64),
    }
}
fn beat() -> Message {
    Message::Beat {
        change: false,
        pos: 3,
        bpm: 128.0,
        strength: 0.5,
    }
}
fn got_subscribe(c: &Client) -> bool {
    matches!(c.incoming().recv_timeout(T), Ok(Message::Subscribe { .. }))
}

#[test]
fn connect_subscribe_reply() {
    let mock = MockSoundSwitch::start();
    let c = Client::connect(&mock.addr().to_string(), cfg());
    assert!(got_subscribe(&c));
    assert!(c.status().connected);
    assert!(c.send(sub(1)) && c.send(beat()));
    assert!(mock.wait_for(T, |m| m == [sub(1), beat()]));
    assert_eq!(mock.decode_errors(), 0);
}

#[test]
fn reconnect_after_drop_and_restart() {
    let mock = MockSoundSwitch::start();
    let c = Client::connect(&mock.addr().to_string(), cfg());
    assert!(got_subscribe(&c));

    mock.drop_connection();
    assert!(got_subscribe(&c), "fresh subscribe after drop");
    assert!(until(|| c.status().reconnects == 1));
    c.send(sub(2));
    assert!(mock.wait_for(T, |m| m.contains(&sub(2))));

    mock.stop_accepting();
    assert!(until(|| !c.status().connected));
    assert!(c.status().last_error.is_some());
    std::thread::sleep(Duration::from_millis(300)); // several failed dials
    mock.resume_accepting();
    assert!(got_subscribe(&c), "fresh subscribe after restart");
    assert!(until(|| c.status().reconnects == 2));
    assert_eq!(c.status().last_error, None, "cleared on connect");
    c.send(sub(3));
    assert!(mock.wait_for(T, |m| m.contains(&sub(3))));
}

#[test]
fn idle_stays_connected_and_shutdown_is_clean() {
    let mock = MockSoundSwitch::start();
    let mut c = Client::connect(&mock.addr().to_string(), cfg());
    assert!(got_subscribe(&c));
    std::thread::sleep(Duration::from_millis(400));
    assert!(c.status().connected && c.status().reconnects == 0);
    let t = Instant::now();
    c.shutdown();
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(!c.status().connected);
    assert_eq!(mock.connection_count(), 1);
    assert_eq!(mock.decode_errors(), 0);
}

/// Runs `f` on a thread and fails (instead of hanging) if it takes longer than `max`; returns elapsed.
fn timed(max: Duration, f: impl FnOnce() + Send + 'static) -> Duration {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = Instant::now();
        f();
        let _ = tx.send(t.elapsed());
    });
    rx.recv_timeout(max).expect("shutdown hung")
}

#[test]
fn dialing_nothing_then_shutdown() {
    let mut c = Client::connect("127.0.0.1:1", cfg());
    assert!(until(|| c.status().last_error.is_some()));
    let e = timed(Duration::from_secs(3), move || c.shutdown());
    assert!(e < Duration::from_secs(1), "{e:?}");
}

#[test]
fn send_returns_false_when_queue_full() {
    let c = Client::connect("127.0.0.1:1", cfg()); // never connects, so nothing drains
    let sent = (0..5000).take_while(|_| c.send(beat())).count();
    assert!((1..5000).contains(&sent));
    assert!(!c.send(beat()));
}

#[test]
fn queued_while_disconnected_is_dropped_on_reconnect() {
    let mock = MockSoundSwitch::start();
    let c = Client::connect(&mock.addr().to_string(), cfg());
    assert!(got_subscribe(&c));
    mock.stop_accepting();
    assert!(until(|| !c.status().connected));
    assert!(c.send(sub(7)));
    mock.resume_accepting();
    assert!(got_subscribe(&c));
    c.send(sub(8));
    assert!(mock.wait_for(T, |m| m.contains(&sub(8))));
    assert!(!mock.received().contains(&sub(7)));
}

#[test]
fn malformed_server_object_counts_decode_error() {
    let mock = MockSoundSwitch::start();
    let c = Client::connect(&mock.addr().to_string(), cfg());
    assert!(got_subscribe(&c));
    mock.send_raw(br#"{"evt":"bogus"}{"evt":"beat"}"#);
    assert!(until(|| c.status().decode_errors == 2));
    assert!(c.status().connected);
}

#[test]
fn shutdown_prompt_when_peer_never_reads() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = Client::connect(&l.local_addr().unwrap().to_string(), cfg());
    let _peer = accept_within(&l, T); // accepts, never reads
    let big = Message::Subscribed {
        trigger: "x".repeat(60_000),
        value: Value::Num(0.0),
    };
    for _ in 0..400 {
        c.send(big.clone()); // ~24 MB, far beyond loopback socket buffers
    }
    std::thread::sleep(Duration::from_millis(300)); // let the writer wedge
    let e = timed(Duration::from_secs(5), move || c.shutdown());
    assert!(e < Duration::from_secs(3), "{e:?}");
}

#[test]
fn provider_followed_across_port_change() {
    let a = MockSoundSwitch::start();
    let cur = std::sync::Arc::new(std::sync::Mutex::new(a.addr().to_string()));
    let c2 = cur.clone();
    let c = Client::connect_with(move || Some(c2.lock().unwrap().clone()), cfg());
    assert!(got_subscribe(&c));
    assert_eq!(c.status().addr, Some(a.addr().to_string()));
    let b = MockSoundSwitch::start(); // "restart" on a new port
    *cur.lock().unwrap() = b.addr().to_string();
    drop(a);
    assert!(until(
        || c.status().addr == Some(b.addr().to_string()) && c.status().connected
    ));
    assert!(until(|| b.connection_count() == 1));
    assert!(c.send(sub(2)));
    assert!(b.wait_for(T, |m| m == [sub(2)]));
}

#[test]
fn provider_none_then_found() {
    let mock = MockSoundSwitch::start();
    let (addr, calls) = (
        mock.addr().to_string(),
        std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );
    let c2 = calls.clone();
    let c = Client::connect_with(
        move || (c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3).then(|| addr.clone()),
        cfg(),
    );
    assert!(until(
        || c.status().last_error.as_deref() == Some(os2l::NO_SERVICE)
    ));
    assert!(got_subscribe(&c));
    assert!(until(
        || c.status().connected && c.status().last_error.is_none()
    ));
}

#[test]
fn refused_dial_reports_refused() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    drop(l); // nothing listens there now
    let c = Client::connect(&addr, cfg());
    // Windows retries a refused loopback connect for ~2 s and the dial's short slices restart that timer, so
    // it reports a timeout instead; any dial error is enough there.
    #[cfg(windows)]
    assert!(until(|| c.status().last_error.is_some()));
    #[cfg(not(windows))]
    assert!(until(
        || c.status().last_error.as_deref() == Some(os2l::REFUSED)
    ));
}

#[test]
fn malformed_client_bytes_count_mock_decode_errors() {
    use std::io::Write;
    let mock = MockSoundSwitch::start();
    let mut s = std::net::TcpStream::connect(mock.addr()).unwrap();
    s.write_all(br#"{"evt":"bogus"}"#).unwrap();
    assert!(until(|| mock.decode_errors() == 1));
    s.write_all(&os2l::encode(&beat())).unwrap(); // the stream recovers after a bad object
    assert!(mock.wait_for(T, |m| m == [beat()]));
    assert_eq!(mock.decode_errors(), 1);
}
