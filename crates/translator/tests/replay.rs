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
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .expect("test timed out or panicked");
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
            Output::Beat {
                at,
                msg: Message::Beat {
                    pos, bpm, change, ..
                },
            } => Some((*at, *pos, *bpm, *change)),
            _ => None,
        })
        .collect()
}

/// `Changed` values for one trigger, in order.
fn changes(out: &[(f64, Output)], trigger: &str) -> Vec<Value> {
    out.iter()
        .filter_map(|(_, o)| match o {
            Output::Changed(Message::Subscribed { trigger: t, value }) if t == trigger => {
                Some(value.clone())
            }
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
    assert!(
        b[3..].iter().all(|x| !x.3 && (x.2 - 115.49).abs() < 1.0),
        "bpm/change steady: {:?}",
        &b[3..6]
    );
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
        let pos = match &t("get_beatpos")[0] {
            Message::Subscribed { value, .. } => n(value),
            _ => unreachable!(),
        };
        assert!((pos - 39.85).abs() < 0.01, "{}", pos);
        let fb = match &t("get_firstbeat")[0] {
            Message::Subscribed { value, .. } => n(value),
            _ => unreachable!(),
        };
        assert!((fb - 166.0).abs() < 25.0, "{}", fb);
        let ms = match &t("get_time elapsed absolute")[0] {
            Message::Subscribed { value, .. } => n(value),
            _ => unreachable!(),
        };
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
        assert!(
            beats(&out).iter().all(|b| b.0 < 0.75),
            "no beats while paused"
        );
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
        assert!(
            b.iter().filter(|x| x.3).count() >= 3,
            "beats during the ride are flagged change"
        );
        // the beat spacing follows the changing tempo: 60/bpm of the beat within 5%
        for w in b.windows(2) {
            let expect = 120.0 / (w[0].2 + w[1].2);
            let iv = w[1].0 - w[0].0;
            assert!(
                (iv - expect).abs() < 0.06 * expect + 0.015,
                "{} vs {}",
                iv,
                expect
            );
        }
        let (_, out) = replay("13-sync.jsonl");
        assert_eq!(
            changes(&out, "deck 1 get_bpm")
                .iter()
                .map(n)
                .next_back()
                .map(|x| x.round()),
            Some(115.0)
        );
        assert!(
            beats(&out).iter().any(|b| b.3 && b.0 > 5.0),
            "sync flags a change"
        );
    });
}

#[test]
fn loop_state() {
    limited(|| {
        let (tr, out) = replay("08-loop.jsonl");
        assert_eq!(changes(&out, "deck 2 loop"), vec![s("on"), s("off")]);
        assert_eq!(changes(&out, "deck 2 get_loop"), vec![Value::Num(4.0)]);
        // final state: loop switched off, size 4 beats (the capture ends after the loop is released)
        let snap = tr.snapshot(&["deck 2 loop".into(), "deck 2 get_loop".into()]);
        assert!(matches!(&snap[0], Message::Subscribed { value, .. } if *value == s("off")));
        assert!(matches!(&snap[1], Message::Subscribed { value, .. } if *value == Value::Num(4.0)));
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
        let sections: Vec<String> = out
            .iter()
            .filter_map(|(_, o)| match o {
                Output::Section { deck: 1, name } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(sections, vec!["Trim", "Intro"]);
        let b = beats(&out);
        assert!(b[0].3 && b[0].1 <= 2, "first beat after load: {:?}", b[0]);
        assert_counting(&b);
        // the capture ends right after the eject (5.03 s of 5.8 s), so the deck must be back at its defaults
        let snap = tr.snapshot(&[
            "deck 1 get_firstbeat".into(),
            "deck 1 get_beatpos".into(),
            "deck 1 play".into(),
        ]);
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
        assert!(
            cf.iter().any(|v| *v < 0.01) && cf.iter().any(|v| *v > 0.9),
            "full sweep"
        );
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
                let mut p = |a: &str, v: f64| {
                    tr.handle(
                        t,
                        &format!("/djay/turntable{}/playback/{}", deck, a),
                        &[Arg::F(v as f32)],
                    )
                };
                p("time", time);
                p("bar", (g / 4.0).floor() + 1.0);
                for o in p("barPhase", g % 4.0) {
                    b.push((deck, o));
                }
            }
        }
        let beats: Vec<_> = b
            .iter()
            .filter(|(_, o)| matches!(o, Output::Beat { .. }))
            .collect();
        assert!(beats.len() >= 14, "{}", beats.len());
        assert!(beats.iter().all(|(d, _)| *d == 1));
    });
}

#[test]
fn sections_and_seeks() {
    limited(|| {
        let (_, out) = replay("14-sections.jsonl");
        let sections: Vec<String> = out
            .iter()
            .filter_map(|(_, o)| match o {
                Output::Section { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        let expect = [
            "Trim",
            "Intro",
            "Verse",
            "Pre-Chorus",
            "Chorus",
            "Pre-Chorus",
            "Break",
            "Chorus",
            "Outro",
            "Trim",
        ];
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
        let v = match &tr.snapshot(&["deck 1 get_firstbeat".into()])[0] {
            Message::Subscribed { value, .. } => n(value),
            _ => 0.0,
        };
        assert!((v - 282.0).abs() < 8.0, "{}", v);
    });
}

#[test]
fn snapshot_answers_real_subscribe() {
    limited(|| {
        let text =
            std::fs::read_to_string(format!("{}/os2l/subscribe_exchange.jsonl", DATA)).unwrap();
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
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
            let (tt, v) = match m {
                Message::Subscribed { trigger, value } => (trigger, value),
                _ => panic!(),
            };
            assert_eq!(tt, t);
            let is_str = t.contains("get_filepath")
                || t.contains("SOUNDSWITCH_ID")
                || t.ends_with(" play")
                || t.ends_with(" loop");
            assert_eq!(matches!(v, Value::Str(_)), is_str, "{} -> {:?}", t, v);
        }
        // identical to VirtualDJ's idle answers for the values both sides define
        let mut compared = 0;
        for r in rows[1..].iter().filter(|r| r["t_ms"] == 133) {
            if let Ok(Message::Subscribed { trigger, value }) =
                serde_json::from_value::<Message>(r["msg"].clone())
            {
                if let Some(Message::Subscribed { value: mine, .. }) = snap
                    .iter()
                    .find(|m| matches!(m, Message::Subscribed { trigger: t, .. } if *t == trigger))
                {
                    let numeric_idle = trigger.contains("level")
                        || trigger.contains("crossfader")
                        || trigger.contains("get_bpm")
                        || trigger.contains("get_loop")
                        || trigger.contains("loop_roll");
                    let str_idle = trigger.ends_with(" play")
                        || trigger.ends_with(" loop")
                        || trigger.contains("SOUNDSWITCH_ID");
                    if (numeric_idle || str_idle) && !trigger.contains("deck 1 get_filepath") {
                        assert_eq!(*mine, value, "{}", trigger);
                        compared += 1;
                    }
                }
            }
        }
        assert!(compared == 29, "only {} idle values compared", compared);
        assert!(matches!(&snap[4], Message::Subscribed { value, .. } if *value == s("/x/y.mp3")));
    });
}

#[test]
fn soundswitch_id_follows_the_track_like_the_path() {
    const T: &str = "deck 1 get_text '%SOUNDSWITCH_ID'";
    const NIL: &str = "{00000000-0000-0000-0000-000000000000}";
    const ID: &str = "{AAAAAAAA-0000-0000-0000-00000000000B}";
    let snap = |tr: &Translator| tr.snapshot(&[T.to_string()]);
    let one = |m: Vec<Message>| match m.as_slice() {
        [Message::Subscribed { value, .. }] => value.clone(),
        m => panic!("{m:?}"),
    };
    let mut tr = Translator::new(2);
    assert_eq!(one(snap(&tr)), s(""), "nothing loaded");
    assert_eq!(tr.set_soundswitch_id(1, NIL).len(), 1, "loaded, no tag yet");
    assert_eq!(
        tr.set_soundswitch_id(1, ID).len(),
        1,
        "the tag arrives later"
    );
    assert!(
        tr.set_soundswitch_id(1, ID).is_empty(),
        "unchanged: nothing sent"
    );
    assert_eq!(one(snap(&tr)), s(ID), "snapshot after a reconnect");
    let out = tr.handle(1.0, "/djay/turntable1/song/loaded", &f(1.0));
    assert!(out.is_empty(), "id kept across the load message");
    assert_eq!(tr.set_soundswitch_id(1, NIL).len(), 1, "new track: cleared");
    tr.set_soundswitch_id(1, ID);
    let out = tr.handle(2.0, "/djay/turntable1/song/loaded", &f(0.0));
    assert!(
        matches!(&out[..], [Output::Changed(Message::Subscribed { trigger, value })]
        if trigger == T && *value == s("")),
        "eject clears it: {out:?}"
    );
}

fn f(v: f32) -> Vec<Arg> {
    vec![Arg::F(v)]
}

#[test]
fn hostile_input_is_bounded() {
    limited(|| {
        let mut tr = Translator::new(2);
        let mut total = 0;
        let mut feed = |tr: &mut Translator, t: f64, a: &str, args: &[Arg]| {
            let o = tr.handle(t, a, args);
            assert!(o.len() < 20, "{} -> {} outputs", a, o.len());
            assert!(
                beat_count(&o) <= 4,
                "{} -> {} beats from one message",
                a,
                beat_count(&o)
            );
            total += o.len();
        };
        // wrong types / counts / unknown and malformed addresses / decks out of range
        for a in [
            "",
            "/",
            "/djay",
            "/djay/",
            "/djay/turntable1",
            "/djay/turntable1/",
            "/djay/mixer",
            "/djay/mixer/turntable1",
            "/djay/mixer/turntableX/lineFader",
            "/djay/turntable0/playback/time",
            "/djay/turntable3/playback/time",
            "/djay/turntable99999999999999999999/playback/time",
            "/other/turntable1/playback/time",
            "/djay/turntable1/nope/x/y/z",
        ] {
            for args in [
                vec![],
                f(1.0),
                vec![Arg::S("x".into())],
                vec![Arg::F(1.0), Arg::F(2.0)],
            ] {
                feed(&mut tr, 1.0, a, &args);
            }
        }
        for key in [
            "playback/time",
            "playback/bar",
            "playback/barPhase",
            "playback/playing",
            "playback/bpm",
            "song/bpm",
            "song/loaded",
            "loop/active",
            "loop/beats",
            "loop/inTime",
            "playback/segment/type",
        ] {
            for args in [
                vec![],
                vec![Arg::S("abc".into())],
                f(f32::NAN),
                f(f32::INFINITY),
                f(f32::NEG_INFINITY),
                f(-1e30),
                f(1e30),
            ] {
                feed(&mut tr, 2.0, &format!("/djay/turntable1/{}", key), &args);
            }
        }
        // a stream of absurd positions while time advances: no beat flood
        for (i, (bar, bp)) in [
            (1e30f32, 1.0f32),
            (f32::NAN, 0.0),
            (5.0, f32::INFINITY),
            (5.0, -3.0),
            (1e9, 1e9),
            (2.0, 1.5),
            (90000.0, 3.0),
            (2.0, 2.5),
        ]
        .iter()
        .enumerate()
        {
            let t = 3.0 + i as f64 * 0.02;
            feed(
                &mut tr,
                t,
                "/djay/turntable1/playback/time",
                &f(10.0 + i as f32 * 0.02),
            );
            feed(&mut tr, t, "/djay/turntable1/playback/bar", &f(*bar));
            feed(&mut tr, t, "/djay/turntable1/playback/barPhase", &f(*bp));
        }
        // crafted jumps right after a steady stream: each call stays within the cap, and a seek-sized step makes no beats
        let mut tr2 = Translator::new(2);
        for i in 0..6 {
            pos(
                &mut tr2,
                i as f64 * 0.02,
                10.0 + i as f32 * 0.02,
                5.0 + i as f32 * 0.04,
            );
        }
        for (i, g) in [1e6f32, 1e30, 50.0, 40.0, f32::MAX].into_iter().enumerate() {
            let t = 0.2 + i as f64 * 0.02;
            let time = 10.12 + i as f32 * 0.02;
            let mut calls = vec![tr2.handle(t, "/djay/turntable1/playback/time", &f(time))];
            calls.push(tr2.handle(
                t,
                "/djay/turntable1/playback/bar",
                &f((g / 4.0).floor() + 1.0),
            ));
            calls.push(tr2.handle(t, "/djay/turntable1/playback/barPhase", &f(g % 4.0)));
            for o in &calls {
                assert!(beat_count(o) <= 4, "jump to {g} -> {} beats", beat_count(o));
            }
            assert_eq!(
                calls.iter().map(|o| beat_count(o)).sum::<usize>(),
                0,
                "jump to {g} must not emit beats"
            );
        }
        feed(&mut tr, 4.0, "/djay/turntable1/playback/time", &f(-5.0));
        feed(&mut tr, 4.0, "/djay/turntable1/playback/barPhase", &f(1.0));
        assert_eq!(
            tr.snapshot(&[
                "deck 0 play".into(),
                "deck 5 play".into(),
                "deck x play".into(),
                "bogus".into(),
                "deck 1".into()
            ])
            .len(),
            0
        );
        assert!(tr.set_filepath(0, "x").is_empty() && tr.set_filepath(9, "x").is_empty());
        let _ = total;
    });
}

fn beat_count(o: &[Output]) -> usize {
    o.iter()
        .filter(|o| matches!(o, Output::Beat { .. }))
        .count()
}

/// Feed one position sample.
fn pos(tr: &mut Translator, t: f64, time: f32, g: f32) -> Vec<Output> {
    let mut out = tr.handle(t, "/djay/turntable1/playback/time", &f(time));
    out.extend(tr.handle(
        t,
        "/djay/turntable1/playback/bar",
        &f((g / 4.0).floor() + 1.0),
    ));
    out.extend(tr.handle(t, "/djay/turntable1/playback/barPhase", &f(g % 4.0)));
    out
}

fn beat_list(o: &[Output]) -> Vec<(i64, bool)> {
    o.iter()
        .filter_map(|o| match o {
            Output::Beat {
                msg: Message::Beat { pos, change, .. },
                ..
            } => Some((*pos, *change)),
            _ => None,
        })
        .collect()
}

#[test]
fn beat_crossing_with_flat_time_is_kept_and_seek_is_not_a_beat() {
    limited(|| {
        let mut tr = Translator::new(2);
        for i in 0..5 {
            pos(
                &mut tr,
                i as f64 * 0.02,
                10.0 + i as f32 * 0.02,
                5.0 + i as f32 * 0.04,
            );
        }
        // `time` quantised flat while the beat position crosses 6: the real beat is still reported
        let o = pos(&mut tr, 0.10, 10.08, 6.01);
        assert_eq!(
            beat_list(&o).iter().map(|b| b.0).collect::<Vec<_>>(),
            vec![6]
        );
        // huge jump in g (a seek): no beat, then the next real beat is flagged change and restarts the count
        assert!(beat_list(&pos(&mut tr, 0.12, 10.10, 400.0)).is_empty());
        let o = pos(&mut tr, 0.14, 10.12, 400.9);
        assert!(beat_list(&o).is_empty());
        let o = beat_list(&pos(&mut tr, 0.16, 10.14, 401.01));
        assert_eq!(o, vec![(401, true)]);
    });
}

#[test]
fn filepath_survives_load_and_clears_on_eject() {
    limited(|| {
        let mut tr = Translator::new(2);
        let get = |tr: &Translator| match &tr.snapshot(&["deck 1 get_filepath".into()])[0] {
            Message::Subscribed {
                value: Value::Str(p),
                ..
            } => p.clone(),
            _ => panic!(),
        };
        tr.handle(0.0, "/djay/turntable1/song/loaded", &f(0.0));
        tr.set_filepath(1, "/a.mp3"); // bridge answers before djay's loaded=1.0 arrives
        tr.handle(0.1, "/djay/turntable1/song/loaded", &f(1.0));
        assert_eq!(get(&tr), "/a.mp3");
        tr.handle(0.2, "/djay/turntable1/song/loaded", &f(0.0));
        assert_eq!(get(&tr), "");
    });
}

#[test]
fn wiggle_nudges_then_settles_on_the_current_value() {
    let mut tr = Translator::new(2);
    let all = [
        "crossfader".to_string(),
        "deck 1 level".to_string(),
        "deck 3 level".to_string(), // not followed
        "deck 2 get_bpm".to_string(),
    ];
    let vals = |tr: &Translator| -> Vec<(String, f64)> {
        tr.wiggle(&all)
            .into_iter()
            .map(|m| match m {
                Message::Subscribed { trigger, value } => (trigger, n(&value)),
                _ => unreachable!(),
            })
            .collect()
    };
    let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
    let v = vals(&tr);
    assert_eq!(v.len(), 4);
    assert!(v[0].0 == "crossfader" && near(v[0].1, 0.48) && near(v[1].1, 0.5));
    assert!(v[2].0 == "deck 1 level" && near(v[2].1, 0.98) && near(v[3].1, 1.0));
    // a real value is the target
    tr.handle(0.0, "/djay/mixer/turntable1/lineFader", &[Arg::F(0.5)]);
    let v = vals(&tr);
    assert!(near(v[2].1, 0.48) && near(v[3].1, 0.5));
    // wiggling does not change state, so no extra Changed follows an unchanged fader
    assert!(tr
        .handle(1.0, "/djay/mixer/crossfader", &[Arg::F(0.5)])
        .is_empty());
}

/// 120 BPM at 50 Hz: g = 2 * t. Returns (sample time, beat pos, at) per emitted beat.
fn synthetic(lead: f64) -> Vec<(f64, i64, f64)> {
    let mut tr = Translator::new(2);
    tr.lead = lead;
    let mut got = vec![];
    for i in 0..300 {
        let t = i as f64 * 0.02;
        for o in pos(&mut tr, t, (10.0 + t) as f32, (4.0 + 2.0 * t) as f32) {
            if let Output::Beat {
                at,
                msg: Message::Beat { pos, .. },
            } = o
            {
                got.push((t, pos, at));
            }
        }
    }
    got
}

#[test]
fn lead_fires_early_and_reports_the_true_time() {
    limited(|| {
        let base = synthetic(0.0);
        let early = synthetic(0.1);
        assert!(base.len() > 8 && early.len() >= base.len() - 1);
        // lead 0: the beat goes out at the first sample at or after the crossing
        for (t, p, at) in &base {
            let true_t = (*p as f64 - 4.0) / 2.0;
            assert!((at - true_t).abs() < 1e-3 && *t >= true_t - 1e-9 && *t - true_t < 0.021);
        }
        // lead 0.1: sent at the first sample at or after (true time - 0.1), `at` still the true time
        for (t, p, at) in &early {
            let true_t = (*p as f64 - 4.0) / 2.0;
            assert!((at - true_t).abs() < 1e-3, "at {at} vs {true_t}");
            assert!(*t >= true_t - 0.1 - 1e-9 && *t - (true_t - 0.1) < 0.021);
        }
    });
}

#[test]
fn lead_changes_nothing_but_timing_on_real_captures() {
    limited(|| {
        for file in ["05-deck2-tempochange.jsonl", "08-loop.jsonl"] {
            let mut a = Translator::new(2);
            let mut b = Translator::new(2);
            b.lead = 0.1;
            let (a, b) = (replay_with(&mut a, file), replay_with(&mut b, file));
            let (ba, bb) = (beats(&a), beats(&b));
            let pb: Vec<_> = bb.iter().map(|x| x.1).collect();
            // (08-loop repeats a beat number at the loop wrap even with lead 0; the lead must not add more)
            let pa: Vec<_> = ba.iter().map(|x| x.1).collect();
            assert_eq!(pb, pa, "{file}");
            let lens = (ba.len(), pb.len());
            assert!(
                lens.0 > 8 && lens.0.abs_diff(lens.1) <= 3,
                "{file}: {lens:?}"
            );
            for (x, y) in ba.iter().zip(bb.iter()).filter(|(x, y)| x.1 == y.1) {
                assert!(
                    (x.0 - y.0).abs() < 0.03,
                    "{file}: beat {} at {} vs {}",
                    x.1,
                    x.0,
                    y.0
                );
            }
        }
    });
}

#[test]
fn time_shift_moves_the_reported_position_and_clamps_at_zero() {
    limited(|| {
        let mut tr = Translator::new(2);
        tr.position_interval = 0.0;
        tr.time_shift = 0.2;
        let mut out = vec![];
        for i in 0..4 {
            let (t, g) = (i as f32 * 0.02, i as f32 * 0.04);
            out.extend(pos(&mut tr, i as f64 * 0.02, 10.0 + t, 4.0 + g));
        }
        let o: Vec<_> = out.into_iter().map(|o| (0.0, o)).collect();
        let t = changes(&o, "deck 1 get_time elapsed absolute");
        let b = changes(&o, "deck 1 get_beatpos");
        // 120 BPM -> 0.2 s = 0.4 beats
        assert_eq!(
            n(t.last().unwrap()),
            (10.06f32 as f64 * 1000.0 - 200.0).round()
        );
        assert!(
            (n(b.last().unwrap()) - (4.12 - 0.4)).abs() < 0.05,
            "{:?}",
            b.last()
        );
        tr.time_shift = 99.0;
        for trig in ["deck 1 get_time elapsed absolute", "deck 1 get_beatpos"] {
            assert_eq!(
                tr.snapshot(&[trig.into()]),
                vec![Message::Subscribed {
                    trigger: trig.into(),
                    value: Value::Num(0.0)
                }]
            );
        }
        let o = pos(&mut tr, 1.0, 10.1, 4.5);
        let o: Vec<_> = o.into_iter().map(|o| (0.0, o)).collect();
        assert!(changes(&o, "deck 1 get_beatpos")
            .iter()
            .all(|v| n(v) >= 0.0));
    });
}

#[test]
fn lead_never_skips_or_repeats_a_beat_across_bpm_changes() {
    limited(|| {
        let mut tr = Translator::new(2);
        tr.lead = 0.1;
        let (mut g, mut got) = (4.0f64, vec![]);
        for i in 0..800 {
            let t = i as f64 * 0.02;
            // tempo alternates 120 / 180 BPM every 0.37 s, so the lead-in-beats jumps both ways
            let fast = (t / 0.37) as i64 % 2 == 1;
            tr.handle(
                t,
                "/djay/turntable1/playback/bpm",
                &f(if fast { 180.0 } else { 120.0 }),
            );
            g += 0.02 * if fast { 3.0 } else { 2.0 };
            got.extend(beat_list(&pos(&mut tr, t, (10.0 + t) as f32, g as f32)));
        }
        assert!(got.len() > 20);
        for w in got.windows(2) {
            assert_eq!(w[1].0, w[0].0 + 1, "{got:?}");
        }
    });
}

#[test]
fn paused_deck_emits_no_beats_even_with_lead() {
    limited(|| {
        let mut tr = Translator::new(2);
        tr.lead = 0.1;
        for i in 0..50 {
            let t = i as f64 * 0.02;
            pos(&mut tr, t, (10.0 + t) as f32, (4.0 + 2.0 * t) as f32);
        }
        for i in 50..150 {
            let o = pos(&mut tr, i as f64 * 0.02, 11.0, 6.0);
            assert!(beat_list(&o).is_empty(), "beat while paused at sample {i}");
        }
    });
}

#[test]
fn offset_zero_replays_keep_their_known_beat_sequences() {
    limited(|| {
        let (_, out) = replay("08-loop.jsonl");
        let p: Vec<_> = beats(&out).iter().map(|b| b.1).collect();
        assert_eq!(p, [206, 207, 208, 215, 216, 217, 217, 218, 219]);
        let (_, out) = replay("05-deck2-tempochange.jsonl");
        let b = beats(&out);
        assert_eq!(b.len(), 15);
        assert_counting(&b);
    });
}
