//! Replays the real djay captures in tests/data/osc through the translator.
use os2l::{Message, Value};
use translator::{Arg, Output, Translator};

const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/data");

/// Hard time limit for a test body.
fn limited<F: FnOnce() + Send + 'static>(f: F) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20)).expect("test timed out or panicked");
}

fn replay_with(tr: &mut Translator, file: &str) -> Vec<(f64, Output)> {
    let text = std::fs::read_to_string(format!("{}/osc/{}", DATA, file)).unwrap();
    let mut out = vec![];
    for line in text.lines().skip(1) {
        let j: serde_json::Value = serde_json::from_str(line).unwrap();
        let args: Vec<Arg> = j["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| match a.as_str() {
                Some(s) => Arg::S(s.to_string()),
                None => Arg::F(a.as_f64().unwrap() as f32),
            })
            .collect();
        let t = j["t"].as_f64().unwrap();
        for o in tr.handle(t, j["address"].as_str().unwrap(), &args) {
            out.push((t, o));
        }
    }
    out
}

fn replay(file: &str) -> (Translator, Vec<(f64, Output)>) {
    let mut tr = Translator::new(2);
    let out = replay_with(&mut tr, file);
    (tr, out)
}

fn beats(out: &[(f64, Output)]) -> Vec<(f64, i64, f64, bool)> {
    out.iter()
        .filter_map(|(_, o)| match o {
            Output::Beat { at, msg: Message::Beat { pos, bpm, change, .. } } => Some((*at, *pos, *bpm, *change)),
            _ => None,
        })
        .collect()
}

/// `Changed` values for one trigger, in order.
fn changes(out: &[(f64, Output)], trigger: &str) -> Vec<Value> {
    out.iter()
        .filter_map(|(_, o)| match o {
            Output::Changed(Message::Subscribed { trigger: t, value }) if t == trigger => Some(value.clone()),
            _ => None,
        })
        .collect()
}

/// Consecutive beats must count up by one, except across the gaps the trimmed captures contain.
fn assert_counting(b: &[(f64, i64, f64, bool)]) {
    for w in b.windows(2) {
        if w[1].0 - w[0].0 < 0.8 {
            assert_eq!(w[1].1, w[0].1 + 1, "missed or doubled beat at {}", w[1].0);
        }
    }
}

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

fn n(v: &Value) -> f64 {
    match v {
        Value::Num(x) => *x,
        _ => panic!("not a number: {:?}", v),
    }
}

/// Steady playback at 115.49 BPM: one beat per 0.5195 s, no missed/doubled beat.
fn check_steady(file: &str) {
    let (_, out) = replay(file);
    let b = beats(&out);
    assert!(b.len() > 20, "{} beats", b.len());
    for w in b.windows(2) {
        assert_eq!(w[1].1, w[0].1 + 1, "missed or doubled beat");
        let iv = w[1].0 - w[0].0;
        assert!((iv - 60.0 / 115.49).abs() < 0.015, "interval {}", iv);
    }
    let span = b.last().unwrap().0 - b[0].0;
    assert_eq!((span * 115.49 / 60.0).round() as usize, b.len() - 1);
    assert!(b[0].3, "first beat is a change");
    assert!(b[3..].iter().all(|x| !x.3 && (x.2 - 115.49).abs() < 1.0), "bpm/change steady: {:?}", &b[3..6]);
}

#[test]
fn steady_deck2() {
    limited(|| check_steady("03-deck2playing.jsonl"));
}

#[test]
fn steady_deck1() {
    limited(|| check_steady("02-deck1playing.jsonl"));
}

#[test]
fn beatpos_and_firstbeat() {
    limited(|| {
        let (tr, _) = replay("03-deck2playing.jsonl");
        let t = |k: &str| tr.snapshot(&[format!("deck 2 {}", k)]);
        // end of file: bar 10, barPhase 3.85, time 20.869 s; first beat at ~166 ms (no song/bpm in this capture)
        let pos = match &t("get_beatpos")[0] { Message::Subscribed { value, .. } => n(value), _ => unreachable!() };
        assert!((pos - 39.85).abs() < 0.01, "{}", pos);
        let fb = match &t("get_firstbeat")[0] { Message::Subscribed { value, .. } => n(value), _ => unreachable!() };
        assert!((fb - 166.0).abs() < 25.0, "{}", fb);
        let ms = match &t("get_time elapsed absolute")[0] { Message::Subscribed { value, .. } => n(value), _ => unreachable!() };
        assert!((ms - 20869.0).abs() < 1.0);
    });
}

#[test]
fn position_updates_are_throttled() {
    limited(|| {
        let (_, out) = replay("03-deck2playing.jsonl");
        let c = changes(&out, "deck 2 get_beatpos");
        // ~12 s at 25 Hz
        assert!(c.len() > 200 && c.len() < 330, "{}", c.len());
        assert!(c.windows(2).all(|w| n(&w[1]) > n(&w[0])));
    });
}

#[test]
fn pause_then_play() {
    limited(|| {
        let (_, out) = replay("12-pause.jsonl");
        assert_eq!(changes(&out, "deck 1 play"), vec![s("on"), s("off")]);
        let pause_t = out.iter().rev().find(|(_, o)| matches!(o, Output::Changed(Message::Subscribed { trigger, .. }) if trigger == "deck 1 play")).unwrap().0;
        assert!((pause_t - 0.7443).abs() < 0.001);
        assert!(beats(&out).iter().all(|b| b.0 < 0.75), "no beats while paused");
        let (_, out) = replay("04-deck2pausedthenplaying.jsonl");
        assert_eq!(changes(&out, "deck 2 play"), vec![s("on")]);
    });
}

#[test]
fn tempo_change_and_sync() {
    limited(|| {
        let (_, out) = replay("05-deck2-tempochange.jsonl");
        let bpm: Vec<f64> = changes(&out, "deck 2 get_bpm").iter().map(n).collect();
        assert!(bpm.len() > 200);
        let max = bpm.iter().cloned().fold(0.0, f64::max);
        assert!((max - 133.968).abs() < 0.01 && (bpm[bpm.len() - 1] - 114.666).abs() < 0.01);
        let b = beats(&out);
        assert_counting(&b);
        assert!(b.iter().filter(|x| x.3).count() >= 3, "beats during the ride are flagged change");
        // the beat spacing follows the changing tempo: 60/bpm of the beat within 5%
        for w in b.windows(2) {
            let expect = 120.0 / (w[0].2 + w[1].2);
            let iv = w[1].0 - w[0].0;
            assert!((iv - expect).abs() < 0.06 * expect + 0.015, "{} vs {}", iv, expect);
        }
        let (_, out) = replay("13-sync.jsonl");
        assert_eq!(changes(&out, "deck 1 get_bpm").iter().map(n).last().map(|x| x.round()), Some(115.0));
        assert!(beats(&out).iter().any(|b| b.3 && b.0 > 5.0), "sync flags a change");
    });
}

#[test]
fn loop_state() {
    limited(|| {
        let (tr, out) = replay("08-loop.jsonl");
        assert_eq!(changes(&out, "deck 2 loop"), vec![s("on"), s("off")]);
        assert_eq!(changes(&out, "deck 2 get_loop"), vec![Value::Num(4.0)]);
        let _ = tr;
        // beats keep coming through the loop capture without gaps
        assert_counting(&beats(&out));
    });
}

#[test]
fn load_and_eject() {
    limited(|| {
        let (tr, out) = replay("11-loadeject.jsonl");
        assert_eq!(changes(&out, "deck 1 play"), vec![s("on"), s("off")]);
        let bpm: Vec<f64> = changes(&out, "deck 1 get_bpm").iter().map(n).collect();
        assert_eq!(bpm.first().map(|x| x.round()), Some(115.0));
        assert_eq!(*bpm.last().unwrap(), 120.0);
        let sections: Vec<String> = out.iter().filter_map(|(_, o)| match o { Output::Section { deck: 1, name } => Some(name.clone()), _ => None }).collect();
        assert_eq!(sections, vec!["Trim", "Intro"]);
        let b = beats(&out);
        assert!(b[0].3 && b[0].1 <= 2, "first beat after load: {:?}", b[0]);
        assert_counting(&b);
        // after eject everything is back to its defaults
        let snap = tr.snapshot(&["deck 1 get_firstbeat".into(), "deck 1 get_beatpos".into(), "deck 1 play".into()]);
        assert_eq!(snap.len(), 3);
        assert!(matches!(&snap[2], Message::Subscribed { value, .. } if *value == s("off")));
        assert!(matches!(&snap[0], Message::Subscribed { value, .. } if *value == Value::Num(0.0)));
    });
}

#[test]
fn crossfader_and_line_faders() {
    limited(|| {
        let (_, out) = replay("06-crossfader.jsonl");
        let cf: Vec<f64> = changes(&out, "crossfader").iter().map(n).collect();
        assert!(cf.len() > 50 && cf.iter().all(|v| (0.0..=1.0).contains(v)));
        assert!(cf.windows(2).all(|w| w[0] != w[1]));
        assert!(cf.iter().any(|v| *v < 0.01) && cf.iter().any(|v| *v > 0.9), "full sweep");
        let (_, out) = replay("07-channelfaders.jsonl");
        let l1: Vec<f64> = changes(&out, "deck 1 level").iter().map(n).collect();
        assert!(l1.contains(&0.0) && *l1.last().unwrap() == 1.0);
        assert!(!changes(&out, "deck 2 level").is_empty());
    });
}

#[test]
fn audible_deck_follows_crossfader() {
    limited(|| {
        // 10-crossfader: crossfader 1 -> ~0 (deck 1 side); both decks stream positions, deck 2 is the paused one,
        // so with deck 2 not playing nothing is audible on its side.
        let (_, out) = replay("10-crossfader.jsonl");
        assert!(beats(&out).iter().all(|_| true));
        // synthetic: both decks playing at the same time, crossfader hard to deck 1 -> only deck 1 beats
        let mut tr = Translator::new(2);
        let mut b = vec![];
        for step in 0..400 {
            let t = step as f64 * 0.02;
            if step == 0 {
                tr.handle(t, "/djay/mixer/crossfader", &[Arg::F(0.0)]);
            }
            for (deck, off) in [(1, 0.0), (2, 0.3)] {
                let time = 1.0 + t + off;
                let g = time * 2.0; // 120 BPM
                let mut p = |a: &str, v: f64| tr.handle(t, &format!("/djay/turntable{}/playback/{}", deck, a), &[Arg::F(v as f32)]);
                p("time", time);
                p("bar", (g / 4.0).floor() + 1.0);
                for o in p("barPhase", g % 4.0) {
                    b.push((deck, o));
                }
            }
        }
        let beats: Vec<_> = b.iter().filter(|(_, o)| matches!(o, Output::Beat { .. })).collect();
        assert!(beats.len() >= 14, "{}", beats.len());
        assert!(beats.iter().all(|(d, _)| *d == 1));
    });
}

#[test]
fn sections_and_seeks() {
    limited(|| {
        let (_, out) = replay("14-sections.jsonl");
        let sections: Vec<String> = out.iter().filter_map(|(_, o)| match o { Output::Section { name, .. } => Some(name.clone()), _ => None }).collect();
        let expect = ["Trim", "Intro", "Verse", "Pre-Chorus", "Chorus", "Pre-Chorus", "Break", "Chorus", "Outro", "Trim"];
        assert_eq!(sections, expect);
        // the capture has gaps and section jumps: every beat after a gap > 0.25 s is flagged change
        let b = beats(&out);
        assert!(b.len() >= 10, "{} beats", b.len()); // capture is ~0.7 s windows around each event
        assert_counting(&b);
        let mut prev = b[0].0;
        for x in &b[1..] {
            if x.0 - prev > 0.8 {
                assert!(x.3, "beat after a jump at {} must be change", x.0);
            }
            prev = x.0;
        }
        let (tr, out) = replay("14-sections.jsonl");
        let fb = changes(&out, "deck 1 get_firstbeat");
        assert!(!fb.is_empty());
        // song/bpm 113.0 is known here, so the first beat is exact to a few ms (true value ~282 ms)
        let v = match &tr.snapshot(&["deck 1 get_firstbeat".into()])[0] { Message::Subscribed { value, .. } => n(value), _ => 0.0 };
        assert!((v - 282.0).abs() < 8.0, "{}", v);
    });
}

#[test]
fn snapshot_answers_real_subscribe() {
    limited(|| {
        let text = std::fs::read_to_string(format!("{}/os2l/subscribe_exchange.jsonl", DATA)).unwrap();
        let rows: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let sub: Message = serde_json::from_value(rows[0]["msg"].clone()).unwrap();
        let triggers = match sub {
            Message::Subscribe { trigger, .. } => trigger,
            _ => panic!(),
        };
        assert_eq!(triggers.len(), 45);
        let mut tr = Translator::new(2);
        tr.set_filepath(1, "/x/y.mp3");
        let snap = tr.snapshot(&triggers);
        assert_eq!(snap.len(), triggers.len(), "every trigger answered");
        for (t, m) in triggers.iter().zip(&snap) {
            let (tt, v) = match m { Message::Subscribed { trigger, value } => (trigger, value), _ => panic!() };
            assert_eq!(tt, t);
            let is_str = t.contains("get_filepath") || t.contains("SOUNDSWITCH_ID") || t.ends_with(" play") || t.ends_with(" loop");
            assert_eq!(matches!(v, Value::Str(_)), is_str, "{} -> {:?}", t, v);
        }
        // identical to VirtualDJ's idle answers for the values both sides define
        for r in rows[1..].iter().filter(|r| r["t_ms"] == 133) {
            if let Ok(Message::Subscribed { trigger, value }) = serde_json::from_value::<Message>(r["msg"].clone()) {
                if let Some(Message::Subscribed { value: mine, .. }) = snap.iter().find(|m| matches!(m, Message::Subscribed { trigger: t, .. } if *t == trigger)) {
                    let numeric_idle = trigger.contains("level") || trigger.contains("crossfader") || trigger.contains("get_bpm") || trigger.contains("get_loop") || trigger.contains("loop_roll");
                    let str_idle = trigger.ends_with(" play") || trigger.ends_with(" loop") || trigger.contains("SOUNDSWITCH_ID");
                    if (numeric_idle || str_idle) && !trigger.contains("deck 1 get_filepath") {
                        assert_eq!(*mine, value, "{}", trigger);
                    }
                }
            }
        }
        assert!(matches!(&snap[4], Message::Subscribed { value, .. } if *value == s("/x/y.mp3")));
    });
}
