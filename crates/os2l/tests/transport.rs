use os2l::mock::MockSoundSwitch;
use os2l::{Client, Config, Message, Value};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(5);

fn cfg() -> Config {
    Config { backoff_min: Duration::from_millis(20), backoff_max: Duration::from_millis(100), connect_timeout: Duration::from_millis(500) }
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
fn sub(i: u32) -> Message {
    Message::Subscribed { trigger: "crossfader".into(), value: Value::Num(i as f64) }
}
fn beat() -> Message {
    Message::Beat { change: false, pos: 3, bpm: 128.0, strength: 0.5 }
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
}

#[test]
fn dialing_nothing_then_shutdown() {
    let mut c = Client::connect("127.0.0.1:1", cfg());
    assert!(until(|| c.status().last_error.is_some()));
    c.shutdown();
}
