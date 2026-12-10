//! Reads an `OSC_OS2L_TRACE` CSV (see crates/bridge/src/trace.rs) and compares, per beat, djay's OSC beat, the
//! OS2L beat the bridge sent and tick 0 of the MIDI clock: BPM each one carries and when each one lands.
//!
//! usage: trace-report FILE [--per-beat] [--csv-out OUT.csv] [--watch]

use std::fmt::Write as _;
use std::io::Write as _;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
struct Row {
    /// ms since the trace started
    t: f64,
    source: String,
    event: String,
    deck: Option<u8>,
    bpm: Option<f64>,
    pos: Option<i64>,
    /// ms: osc_beat = interpolated beat time, midi_tick0 = scheduled tick time
    reff: Option<f64>,
    note: String,
}

#[derive(Debug, Default)]
struct Trace {
    rows: Vec<Row>,
    /// (t ms, offset ms)
    offsets: Vec<(f64, i64)>,
    dropped: u64,
}

fn parse(text: &str) -> Trace {
    let mut tr = Trace::default();
    for l in text.lines() {
        if let Some(c) = l.strip_prefix('#') {
            let kv = |k: &str| {
                c.split_whitespace()
                    .find_map(|w| w.strip_prefix(k)?.strip_prefix('=')?.parse::<i64>().ok())
            };
            if let (Some(ms), Some(t)) = (kv("light_offset_ms"), kv("t_us")) {
                tr.offsets.push((t as f64 / 1000.0, ms));
            }
            if let Some(d) = kv("dropped") {
                tr.dropped = d as u64;
            }
            continue;
        }
        let f: Vec<&str> = l.split(',').collect();
        let Some(t) = f.first().and_then(|v| v.parse::<i64>().ok()) else {
            continue; // header or a half-written last line
        };
        if f.len() < 8 {
            continue;
        }
        tr.rows.push(Row {
            t: t as f64 / 1000.0,
            source: f[1].into(),
            event: f[2].into(),
            deck: f[3].parse().ok(),
            bpm: f[4].parse().ok(),
            pos: f[5].parse().ok(),
            reff: f[6].parse::<i64>().ok().map(|v| v as f64 / 1000.0),
            note: f[7].into(),
        });
    }
    tr
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Stats {
    n: usize,
    mean: f64,
    sd: f64,
    min: f64,
    max: f64,
    /// 95th percentile of |x| (nearest rank)
    p95: f64,
}

fn stats(v: &[f64]) -> Option<Stats> {
    if v.is_empty() {
        return None;
    }
    let n = v.len() as f64;
    let mean = v.iter().sum::<f64>() / n;
    let sd = (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt();
    let mut a: Vec<f64> = v.iter().map(|x| x.abs()).collect();
    a.sort_by(|x, y| x.total_cmp(y));
    let p95 = a[((0.95 * n).ceil() as usize).clamp(1, a.len()) - 1];
    let fold = |f: fn(f64, f64) -> f64, s| v.iter().copied().fold(s, f);
    Some(Stats {
        n: v.len(),
        mean,
        sd,
        min: fold(f64::min, f64::INFINITY),
        max: fold(f64::max, f64::NEG_INFINITY),
        p95,
    })
}

/// Means of every `w` consecutive values.
fn rolling(v: &[f64], w: usize) -> Vec<f64> {
    v.windows(w)
        .map(|s| s.iter().sum::<f64>() / w as f64)
        .collect()
}

/// BPM measured from beat times (ms) over `n` beats, per beat (None for the first `n`).
fn measured_bpm(t: &[f64], n: usize) -> Vec<Option<f64>> {
    (0..t.len())
        .map(|i| (i >= n && t[i] > t[i - n]).then(|| 60_000.0 * n as f64 / (t[i] - t[i - n])))
        .collect()
}

/// Index of the time in `ts` nearest `t`, if within `win` ms.
fn nearest(ts: &[f64], t: f64, win: f64) -> Option<usize> {
    ts.iter()
        .enumerate()
        .map(|(i, x)| (i, (x - t).abs()))
        .filter(|&(_, d)| d <= win)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

#[derive(Debug, Clone, PartialEq)]
struct Beat {
    deck: Option<u8>,
    pos: i64,
    /// arrival of the OSC sample that showed the beat, and the interpolated beat time
    osc: f64,
    osc_at: Option<f64>,
    osc_bpm: Option<f64>,
    os2l: Option<usize>,
    midi: Option<usize>,
}

fn of<'a>(rows: &'a [Row], ev: &str) -> Vec<&'a Row> {
    rows.iter().filter(|r| r.event == ev).collect()
}

/// Pairs every OSC beat with the OS2L beat of the same `pos` nearest in time (within 2 s: positions restart after
/// a seek), and with the MIDI tick 0 nearest the OS2L beat (else the OSC beat), within half a beat.
fn match_beats(osc: &[&Row], os2l: &[&Row], midi: &[&Row]) -> Vec<Beat> {
    let midi_t: Vec<f64> = midi.iter().map(|r| r.t).collect();
    osc.iter()
        .filter_map(|o| {
            let pos = o.pos?;
            let same: Vec<f64> = os2l
                .iter()
                .map(|r| {
                    if r.pos == Some(pos) {
                        r.t
                    } else {
                        f64::INFINITY
                    }
                })
                .collect();
            let k = nearest(&same, o.t, 2000.0);
            let bpm = o.bpm.or(k.and_then(|k| os2l[k].bpm)).unwrap_or(120.0);
            let anchor = k.map_or(o.t, |k| os2l[k].t);
            Some(Beat {
                deck: o.deck,
                pos,
                osc: o.t,
                osc_at: o.reff,
                osc_bpm: o.bpm,
                os2l: k,
                midi: nearest(&midi_t, anchor, 30_000.0 / bpm),
            })
        })
        .collect()
}

fn fmt_stats(out: &mut String, label: &str, s: Option<Stats>) {
    match s {
        Some(s) => {
            let _ = writeln!(
                out,
                "{label:<22}{:>5}{:>9.2}{:>8.2}{:>9.2}{:>9.2}{:>8.2}",
                s.n, s.mean, s.sd, s.min, s.max, s.p95
            );
        }
        None => {
            let _ = writeln!(out, "{label:<22}    0");
        }
    }
}

struct Opts {
    per_beat: bool,
    csv_out: Option<String>,
}

fn report(tr: &Trace, o: &Opts) -> (String, String) {
    let (osc, os2l, midi) = (
        of(&tr.rows, "osc_beat"),
        of(&tr.rows, "os2l_beat"),
        of(&tr.rows, "midi_tick0"),
    );
    let beats = match_beats(&osc, &os2l, &midi);
    let midi_t: Vec<f64> = midi.iter().map(|r| r.t).collect();
    let (m4, m16) = (measured_bpm(&midi_t, 4), measured_bpm(&midi_t, 16));
    let mut out = String::new();
    let offs: Vec<String> = tr.offsets.iter().map(|o| o.1.to_string()).collect();
    let free = midi.iter().any(|r| r.note == "free_run");
    let _ = writeln!(
        out,
        "beats: osc {}  os2l {}  midi tick0 {}  dropped rows {}  light offset {} ms{}",
        osc.len(),
        os2l.len(),
        midi.len(),
        tr.dropped,
        if offs.is_empty() {
            "?".into()
        } else {
            offs.join("->")
        },
        if free { "  free-run" } else { "" }
    );
    let _ = writeln!(
        out,
        "{:<22}{:>5}{:>9}{:>8}{:>9}{:>9}{:>8}",
        "BPM", "n", "mean", "sd", "min", "max", "p95"
    );
    let bpm_line = |out: &mut String, label: &str, v: Vec<f64>| {
        fmt_stats(out, label, stats(&v));
        let r = rolling(&v, 24);
        if let (Some(lo), Some(hi)) = (
            r.iter().copied().reduce(f64::min),
            r.iter().copied().reduce(f64::max),
        ) {
            let _ = writeln!(out, "{:<22}24-beat means {lo:.2}..{hi:.2}", "");
        }
    };
    let mut decks: Vec<u8> = osc.iter().filter_map(|r| r.deck).collect();
    decks.sort();
    decks.dedup();
    for d in decks {
        let v = osc
            .iter()
            .filter(|r| r.deck == Some(d))
            .filter_map(|r| r.bpm)
            .collect();
        bpm_line(&mut out, &format!("osc deck {d} (djay)"), v);
    }
    bpm_line(
        &mut out,
        "os2l (sent)",
        os2l.iter().filter_map(|r| r.bpm).collect(),
    );
    bpm_line(
        &mut out,
        "midi tick spacing",
        midi.iter().filter_map(|r| r.bpm).collect(),
    );
    bpm_line(
        &mut out,
        "midi measured 4 beats",
        m4.iter().flatten().copied().collect(),
    );
    bpm_line(
        &mut out,
        "midi measured 16",
        m16.iter().flatten().copied().collect(),
    );

    let diff = |f: &dyn Fn(&Beat) -> Option<f64>| beats.iter().filter_map(f).collect::<Vec<f64>>();
    let os2l_bpm = |b: &Beat| b.os2l.and_then(|k| os2l[k].bpm);
    let _ = writeln!(
        out,
        "{:<22}{:>5}{:>9}{:>8}{:>9}{:>9}{:>8}",
        "BPM difference", "n", "mean", "sd", "min", "max", "p95"
    );
    fmt_stats(
        &mut out,
        "os2l - osc",
        stats(&diff(&|b| Some(os2l_bpm(b)? - b.osc_bpm?))),
    );
    fmt_stats(
        &mut out,
        "midi 4 - osc",
        stats(&diff(&|b| Some(m4[b.midi?]? - b.osc_bpm?))),
    );
    fmt_stats(
        &mut out,
        "midi 16 - osc",
        stats(&diff(&|b| Some(m16[b.midi?]? - b.osc_bpm?))),
    );

    let os2l_t = |b: &Beat| b.os2l.map(|k| os2l[k].t);
    let midi_at = |b: &Beat| b.midi.map(|k| midi[k].t);
    let _ = writeln!(
        out,
        "{:<22}{:>5}{:>9}{:>8}{:>9}{:>9}{:>8}",
        "Beat timing (ms)", "n", "mean", "sd", "min", "max", "p95"
    );
    fmt_stats(
        &mut out,
        "os2l - osc arrival",
        stats(&diff(&|b| Some(os2l_t(b)? - b.osc))),
    );
    fmt_stats(
        &mut out,
        "midi - osc arrival",
        stats(&diff(&|b| Some(midi_at(b)? - b.osc))),
    );
    fmt_stats(
        &mut out,
        "midi - os2l",
        stats(&diff(&|b| Some(midi_at(b)? - os2l_t(b)?))),
    );
    fmt_stats(
        &mut out,
        "midi - osc beat",
        stats(&diff(&|b| Some(midi_at(b)? - b.osc_at?))),
    );
    fmt_stats(
        &mut out,
        "osc arrival - beat",
        stats(&diff(&|b| Some(b.osc - b.osc_at?))),
    );
    let late: Vec<f64> = midi.iter().filter_map(|r| Some(r.t - r.reff?)).collect();
    fmt_stats(&mut out, "midi write - sched", stats(&late));
    let _ = writeln!(
        out,
        "matched: os2l {}/{}  midi {}/{}",
        beats.iter().filter(|b| b.os2l.is_some()).count(),
        beats.len(),
        beats.iter().filter(|b| b.midi.is_some()).count(),
        beats.len()
    );

    let mut csv = String::from("deck,pos,osc_ms,osc_beat_ms,osc_bpm,os2l_ms,os2l_bpm,midi_ms,midi_bpm4,os2l_minus_osc,midi_minus_osc,midi_minus_os2l\n");
    let f = |v: Option<f64>| v.map_or(String::new(), |x| format!("{x:.3}"));
    for b in &beats {
        let (s, m) = (os2l_t(b), midi_at(b));
        let _ = writeln!(
            csv,
            "{},{},{:.3},{},{},{},{},{},{},{},{},{}",
            b.deck.map_or(String::new(), |d| d.to_string()),
            b.pos,
            b.osc,
            f(b.osc_at),
            f(b.osc_bpm),
            f(s),
            f(os2l_bpm(b)),
            f(m),
            f(b.midi.and_then(|k| m4[k])),
            f(s.map(|s| s - b.osc)),
            f(m.map(|m| m - b.osc)),
            f(m.zip(s).map(|(m, s)| m - s)),
        );
    }
    if o.per_beat {
        let _ = writeln!(
            out,
            "\n{:>6} {:>4} {:>10} {:>8} {:>8} {:>8} {:>8}",
            "pos", "deck", "osc ms", "osc bpm", "os2l-osc", "midi-osc", "midi4"
        );
        for b in &beats {
            let g = |v: Option<f64>| v.map_or("-".into(), |x| format!("{x:.2}"));
            let _ = writeln!(
                out,
                "{:>6} {:>4} {:>10.1} {:>8} {:>8} {:>8} {:>8}",
                b.pos,
                b.deck.map_or("-".into(), |d| d.to_string()),
                b.osc,
                g(b.osc_bpm),
                g(os2l_t(b).map(|s| s - b.osc)),
                g(midi_at(b).map(|m| m - b.osc)),
                g(b.midi.and_then(|k| m4[k])),
            );
        }
    }
    (out, csv)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut file = None;
    let mut o = Opts {
        per_beat: false,
        csv_out: None,
    };
    let mut watch = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--per-beat" => o.per_beat = true,
            "--watch" => watch = true,
            "--csv-out" => o.csv_out = it.next().cloned(),
            "-h" | "--help" => file = None,
            f if !f.starts_with('-') => file = Some(f.to_string()),
            _ => file = None,
        }
    }
    let Some(file) = file else {
        eprintln!("usage: trace-report FILE [--per-beat] [--csv-out OUT.csv] [--watch]");
        std::process::exit(2);
    };
    let read = || {
        std::fs::read_to_string(&file).unwrap_or_else(|e| {
            eprintln!("error: cannot read {file}: {e}");
            std::process::exit(1);
        })
    };
    if !watch {
        let (out, csv) = report(&parse(&read()), &o);
        print!("{out}");
        println!("midi - os2l is ~+25 ms without free-run (the clock's lag), ~0 with it;");
        println!("os2l - osc includes the light offset. All times: the bridge's monotonic clock.");
        if let Some(p) = &o.csv_out {
            if let Err(e) = std::fs::write(p, csv) {
                eprintln!("error: cannot write {p}: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    // live: redraw the summary in place every second (Ctrl-C to quit)
    let o = Opts {
        per_beat: false,
        csv_out: None,
    };
    let mut drawn = 0;
    loop {
        let (out, _) = report(&parse(&read()), &o);
        let mut frame = if drawn > 0 {
            format!("\x1b[{drawn}A")
        } else {
            String::new()
        };
        for l in out.lines() {
            frame += &format!("\r{l}\x1b[K\n");
        }
        drawn = out.lines().count();
        let mut so = std::io::stdout().lock();
        let _ = so.write_all(frame.as_bytes());
        let _ = so.flush();
        drop(so);
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# osc-os2l-bridge trace v1
t_us,source,event,deck,bpm,pos,ref_us,note
# light_offset_ms=0 t_us=5
1000,osc,osc_bpm,1,120.000,,,
10000,osc,osc_beat,1,120.000,1,8000,
10200,os2l,os2l_beat,,120.000,1,,
35000,midi,midi_tick0,,120.000,1,34900,
510000,osc,osc_beat,1,120.000,2,508000,
510300,os2l,os2l_beat,,120.000,2,,
535100,midi,midi_tick0,,120.000,2,535000,
900000,osc,osc_beat,1,120.000,3,898000,
# dropped=4
950000,os2l,os2l_beat,,120.0
";

    #[test]
    fn parses_rows_comments_and_skips_partial_lines() {
        let tr = parse(SAMPLE);
        assert_eq!(tr.rows.len(), 8);
        assert_eq!(tr.offsets, [(0.005, 0)]);
        assert_eq!(tr.dropped, 4);
        assert_eq!(tr.rows[1].reff, Some(8.0));
        assert_eq!((tr.rows[0].pos, tr.rows[2].deck), (None, None));
    }

    #[test]
    fn beats_match_by_position_and_nearest_time() {
        let tr = parse(SAMPLE);
        let (osc, os2l, midi) = (
            of(&tr.rows, "osc_beat"),
            of(&tr.rows, "os2l_beat"),
            of(&tr.rows, "midi_tick0"),
        );
        let b = match_beats(&osc, &os2l, &midi);
        assert_eq!(b.len(), 3);
        assert_eq!((b[0].os2l, b[0].midi), (Some(0), Some(0)));
        assert_eq!((b[1].os2l, b[1].midi), (Some(1), Some(1)));
        assert_eq!((b[2].os2l, b[2].midi), (None, None)); // no beat 3 sent; the nearest tick is a beat away
                                                          // same pos far away (a seek) does not match
        let far = Row {
            t: 9000.0,
            ..os2l[0].clone()
        };
        assert_eq!(match_beats(&osc[..1], &[&far], &[])[0].os2l, None);
    }

    #[test]
    fn stats_and_measured_bpm() {
        let s = stats(&[1.0, -3.0, 2.0, 4.0]).unwrap();
        assert_eq!((s.n, s.mean, s.min, s.max, s.p95), (4, 1.0, -3.0, 4.0, 4.0));
        assert!((s.sd - 2.5495).abs() < 1e-3);
        assert!(stats(&[]).is_none());
        let t: Vec<f64> = (0..6).map(|i| i as f64 * 500.0).collect();
        let m = measured_bpm(&t, 4);
        assert_eq!((m[3], m[4], m[5]), (None, Some(120.0), Some(120.0)));
        assert_eq!(rolling(&[1.0, 2.0, 3.0], 2), [1.5, 2.5]);
    }

    #[test]
    fn report_has_the_offsets() {
        let (out, csv) = report(
            &parse(SAMPLE),
            &Opts {
                per_beat: true,
                csv_out: None,
            },
        );
        assert!(out.contains("light offset 0 ms"), "{out}");
        assert!(out.contains("matched: os2l 2/3  midi 2/3"), "{out}");
        assert_eq!(csv.lines().count(), 4);
        assert!(
            csv.lines()
                .nth(1)
                .unwrap()
                .ends_with(",0.200,25.000,24.800"),
            "{csv}"
        );
    }
}
