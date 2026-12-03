//! Discovery end to end: a fake `_os2l._tcp` service (registered with mdns-sd's own daemon) pointing at
//! `MockSoundSwitch`; the bridge must find it and follow it to a new port after a "restart".
//! The instance name is unique and the bridge filters on it, so a real SoundSwitch on the network is never touched.
//! If mDNS multicast does not work here the test fails loudly; OS2L_SKIP_MDNS_TESTS=1 opts out (prints the reason).

use bridge::{Bridge, Discovery, DjayLibrary};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use os2l::mock::MockSoundSwitch;
use os2l::{Client, Config, Message};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

fn limited<F: FnOnce() + Send + 'static>(f: F) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(60))
        .expect("test timed out or panicked");
}

fn register(d: &ServiceDaemon, name: &str, port: u16) {
    let info = ServiceInfo::new(
        "_os2l._tcp.local.",
        name,
        "e2e-host.local.",
        "127.0.0.1",
        port,
        None,
    )
    .unwrap();
    d.register(info).unwrap();
}

fn answers(m: &[Message]) -> usize {
    m.iter()
        .filter(|m| matches!(m, Message::Subscribed { .. }))
        .count()
}

#[test]
fn bridge_discovers_and_follows_restart() {
    limited(|| {
        let name = format!("SoundSwitch e2e-{}", std::process::id());
        let publisher = ServiceDaemon::new().unwrap();
        let mock1 = MockSoundSwitch::start();
        register(&publisher, &name, mock1.addr().port());
        let disc = Arc::new(Discovery::start(Some(name.clone())).unwrap());

        let end = Instant::now() + Duration::from_secs(8);
        while disc.current().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        if disc.current().is_none() {
            let why = "mDNS multicast on this host did not deliver our own registration within 8 s";
            if std::env::var("OS2L_SKIP_MDNS_TESTS").is_ok_and(|v| v == "1") {
                eprintln!(
                    "SKIPPED bridge_discovers_and_follows_restart (OS2L_SKIP_MDNS_TESTS=1): {why}"
                );
                return;
            }
            panic!(
                "{why}; set OS2L_SKIP_MDNS_TESTS=1 to skip this test on hosts without multicast"
            );
        }
        assert_eq!(disc.current().unwrap(), mock1.addr().to_string());

        let d = disc.clone();
        let cfg = Config {
            backoff_min: Duration::from_millis(20),
            backoff_max: Duration::from_millis(200),
            connect_timeout: Duration::from_secs(1),
        };
        let client = Client::connect_with(move || d.current(), cfg);
        let mut b = Bridge::new(client, 4, Arc::new(DjayLibrary::new("/nonexistent")));
        let stop = AtomicBool::new(false);
        assert!(
            b.wait_subscribe(Duration::from_secs(10), &stop),
            "no subscribe via discovered address"
        );
        assert!(
            mock1.wait_for(Duration::from_secs(5), |m| answers(m) > 0),
            "no subscribed answers"
        );

        // SoundSwitch "restarts": old service gone, new one on a different port under the same name
        let mock2 = MockSoundSwitch::start();
        assert_ne!(mock1.addr().port(), mock2.addr().port());
        let _ = publisher.unregister(&format!("{}._os2l._tcp.local.", name.replace(' ', "\\ ")));
        register(&publisher, &name, mock2.addr().port());
        drop(mock1);
        assert!(
            b.wait_subscribe(Duration::from_secs(20), &stop),
            "bridge did not follow to the new port"
        );
        assert!(
            mock2.wait_for(Duration::from_secs(5), |m| answers(m) > 0),
            "no subscribed answers after restart"
        );
        assert_eq!(b.client().status().addr, Some(mock2.addr().to_string()));
    });
}
