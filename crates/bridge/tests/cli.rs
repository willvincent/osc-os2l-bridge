//! The real binary: argument errors and prompt Ctrl-C. Every child has a hard timeout; ports are never bound here.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_osc-os2l-bridge-cli");

fn spawn(args: &[&str]) -> Child {
    Command::new(BIN)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Waits up to `max` for exit; kills the child and panics otherwise. Returns (exit code, stderr).
fn finish(mut c: Child, max: Duration) -> (Option<i32>, String) {
    let end = Instant::now() + max;
    let status = loop {
        if let Some(s) = c.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > end {
            let _ = c.kill();
            let _ = c.wait();
            panic!("child did not exit within {max:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut err = String::new();
    c.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    (status.code(), err)
}

#[test]
fn bad_host_port_exits_2() {
    for bad in ["nonsense", "host:", ":80", "host:99999", "host:abc"] {
        let (code, err) = finish(spawn(&["--os2l", bad]), Duration::from_secs(5));
        assert_eq!(code, Some(2), "{bad}: {err}");
        assert!(err.contains("HOST:PORT"), "{bad}: {err}");
    }
}

#[test]
fn service_with_os2l_is_rejected_cleanly() {
    let (code, err) = finish(
        spawn(&["--os2l", "127.0.0.1:1", "--service", "x"]),
        Duration::from_secs(5),
    );
    assert_eq!(code, Some(2));
    assert!(
        err.contains("--service only applies without --os2l"),
        "{err}"
    );
}

#[test]
fn light_offset_is_parsed_and_range_checked() {
    for bad in ["abc", "", "-201", "501", "1.5"] {
        let (code, err) = finish(
            spawn(&["--os2l", "127.0.0.1:1", "--light-offset", bad]),
            Duration::from_secs(5),
        );
        assert_eq!(code, Some(2), "{bad}: {err}");
        assert!(
            err.contains("--light-offset must be -200..500"),
            "{bad}: {err}"
        );
    }
    for ok in ["-200", "0", "500"] {
        // --help is read after the value, so exit 0 means the value parsed
        let (code, err) = finish(
            spawn(&["--light-offset", ok, "--help"]),
            Duration::from_secs(5),
        );
        assert_eq!(code, Some(0), "{ok}: {err}");
    }
}

#[test]
fn no_title_length_match_flag_is_accepted() {
    // --help is read after the flag, so exit 0 means it parsed (an unknown flag exits 2)
    let (code, err) = finish(
        spawn(&["--no-title-length-match", "--help"]),
        Duration::from_secs(5),
    );
    assert_eq!(code, Some(0), "{err}");
    let (code, _) = finish(spawn(&["--no-such-flag"]), Duration::from_secs(5));
    assert_eq!(code, Some(2));
}

#[cfg(unix)] // sends SIGINT with kill(1)
#[test]
fn ctrl_c_during_replay_wait_is_prompt_and_quiet() {
    // a listener that accepts but never speaks: no `subscribe` ever arrives
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let file = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/data/osc/11-loadeject.jsonl"
    );
    let c = spawn(&["--os2l", &addr, "--replay", file, "--db", "/nonexistent"]);
    std::thread::sleep(Duration::from_millis(700)); // past startup, into wait_subscribe (10 s)
    let pid = c.id().to_string(); // only the child we spawned
    assert!(Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .unwrap()
        .success());
    let t = Instant::now();
    let (code, err) = finish(c, Duration::from_secs(2));
    assert!(t.elapsed() < Duration::from_secs(2));
    assert_eq!(code, Some(0), "{err}");
    assert!(
        !err.contains("no subscribe"),
        "interrupted: no timeout warning expected: {err}"
    );
    drop(l);
}
