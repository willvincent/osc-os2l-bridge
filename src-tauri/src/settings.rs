//! User settings: defaults, validation and JSON persistence in the app config dir.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// djay's TrackSense section names. Mirrored in src/lib/sections.js.
pub const SECTIONS: [&str; 14] = [
    "Intro",
    "Outro",
    "Buildup",
    "Drop",
    "Groove",
    "Breakdown",
    "Pre-Chorus",
    "Post-Chorus",
    "Chorus",
    "Verse",
    "Bridge",
    "Break",
    "Instrumental",
    "Trim",
];

fn canonical_section(name: &str) -> Option<&'static str> {
    SECTIONS.into_iter().find(|s| s.eq_ignore_ascii_case(name))
}

/// A chosen MIDI output port. `id` is the backend's stable id when it has one (survives renames and duplicate names).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct OutputChoice {
    pub name: String,
    pub id: Option<String>,
}

/// What one section triggers. Blank = nothing.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(default)]
pub struct SectionCfg {
    /// Autoloop bank 1-4.
    pub bank: Option<u8>,
    /// Percent (0-100) for Group 1-4.
    pub groups: [Option<u8>; 4],
    /// Autoloops 1-32 the bank may press (sorted, unique). Empty = all 32.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub loops: Vec<u8>,
}

impl SectionCfg {
    /// `loops` as a bit mask (bit k-1 = loop k); 0 = all 32.
    pub fn loop_mask(&self) -> u32 {
        let m = self
            .loops
            .iter()
            .filter(|k| (1..=32).contains(*k))
            .fold(0u32, |m, &k| m | 1 << (k - 1));
        if m == u32::MAX {
            0
        } else {
            m
        } // a hand-edited file may list all 32
    }
}

/// A table of section settings used while the driving deck's tempo is in `min <= bpm < max` (a blank end is open).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct BpmRange {
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub sections: BTreeMap<String, SectionCfg>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    #[default]
    Auto,
    Manual,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub osc_port: u16,
    pub decks: u8,
    pub target: Target,
    /// Auto mode: only use a service whose name contains this (empty = any).
    pub service_filter: String,
    /// Manual mode: "HOST:PORT".
    pub manual_addr: String,
    /// Turn OS2L off: no discovery, no dialing; MIDI keeps working from djay's OSC.
    pub midi_only: bool,
    /// Empty = djay's default library location.
    pub db_path: String,
    pub auto_start: bool,
    /// Send MIDI on section change (a virtual MIDI port exists while this is on).
    pub midi_enabled: bool,
    /// Output port to use instead of the default (macOS/Linux: our virtual port; Windows: the loopMIDI port).
    /// Matched by `id` first, then by exact `name`. None = the default.
    pub midi_output: Option<OutputChoice>,
    /// Also send MIDI Clock (24 per beat, from the driving deck's beats) on the output port.
    pub midi_clock: bool,
    /// With the clock: also send Start / Stop / Continue and Song Position Pointer.
    pub midi_transport: bool,
    /// With the clock: keep ticking between beats at the last tempo instead of one beat's worth per driver beat.
    pub midi_clock_free_run: bool,
    /// Pause all automatic MIDI output (section lighting and the connect nudge); the port stays open.
    pub lighting_paused: bool,
    /// System-wide shortcut (Tauri accelerator, e.g. "CmdOrCtrl+Shift+P") that toggles `lighting_paused`; empty = off.
    pub pause_hotkey: String,
    /// MIDI input port whose note toggles `lighting_paused`; empty = off.
    pub pause_midi_port: String,
    /// The note (0-127) that toggles the pause; None = unmapped.
    pub pause_midi_note: Option<u8>,
    /// Channel (0-15) the note must arrive on; None = any channel (also what older settings files get).
    pub pause_midi_channel: Option<u8>,
    /// Send no automatic MIDI while the driving deck plays a SoundSwitch-scripted track (SOUNDSWITCH_ID tag).
    pub skip_scripted_tracks: bool,
    /// Send SoundSwitch a made-up file path for tracks with no local file (applies on next start).
    pub placeholder_paths: bool,
    /// Last-resort library match by title and length when the artist differs (applies on next start).
    pub title_length_match: bool,
    /// Light timing in ms (-200..=500): positive delays beats and section MIDI, negative sends beats earlier
    /// (section MIDI cannot go earlier and is left alone). Applies live.
    pub light_offset_ms: i16,
    /// Group fader easing in ms (0..=10000): group CCs ramp to a new level over this long; 0 snaps.
    pub group_ease_ms: u32,
    /// Section name -> autoloop bank and Group 1-4 percents; blank sends nothing. Default: every section at
    /// 100% on all four groups, no bank (mirrored in DEFAULTS in src/lib/validate.js).
    pub section_levels: BTreeMap<String, SectionCfg>,
    /// Tables for tempo ranges (never overlapping, so order does not matter); `section_levels` covers every other BPM.
    pub bpm_ranges: Vec<BpmRange>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            osc_port: 8000,
            decks: 4,
            target: Target::Auto,
            service_filter: String::new(),
            manual_addr: String::new(),
            midi_only: false,
            db_path: String::new(),
            auto_start: false,
            midi_enabled: false,
            midi_output: None,
            midi_clock: false,
            midi_transport: false,
            midi_clock_free_run: false,
            lighting_paused: false,
            pause_hotkey: String::new(),
            pause_midi_port: String::new(),
            pause_midi_note: None,
            pause_midi_channel: None,
            skip_scripted_tracks: true,
            placeholder_paths: true,
            title_length_match: true,
            light_offset_ms: 0,
            group_ease_ms: 0,
            section_levels: SECTIONS
                .map(|n| {
                    (
                        n.to_string(),
                        SectionCfg {
                            bank: None,
                            groups: [Some(100); 4],
                            ..Default::default()
                        },
                    )
                })
                .into(),
            bpm_ranges: Vec::new(),
        }
    }
}

fn check_sections(table: &BTreeMap<String, SectionCfg>) -> Result<(), String> {
    for (name, levels) in table {
        if canonical_section(name).is_none() {
            return Err(format!("Unknown section name: {name}"));
        }
        if levels.groups.iter().flatten().any(|&p| p > 100) {
            return Err("Section levels must be 0-100".into());
        }
        if levels.bank.is_some_and(|b| !(1..=4).contains(&b)) {
            return Err("Bank must be 1 to 4".into());
        }
        if levels.loops.iter().any(|k| !(1..=32).contains(k)) {
            return Err("Loops must be 1 to 32".into());
        }
    }
    Ok(())
}

fn normalize_sections(table: BTreeMap<String, SectionCfg>) -> BTreeMap<String, SectionCfg> {
    table
        .into_iter()
        .map(|(k, mut v)| {
            v.loops.sort_unstable();
            v.loops.dedup();
            if v.loops.iter().copied().eq(1..=32) {
                v.loops.clear();
            }
            (canonical_section(&k).map_or(k, str::to_string), v)
        })
        .collect()
}

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        if self.osc_port == 0 {
            return Err("OSC port must be 1-65535".into());
        }
        if !matches!(self.decks, 2 | 4) {
            return Err("Decks must be 2 or 4".into());
        }
        if !self.midi_only && self.target == Target::Manual && !valid_addr(self.manual_addr.trim()) {
            return Err("Manual target must look like HOST:PORT (IPv6 in brackets; a zone must be the numeric interface index, e.g. [fe80::1%4]:5000)".into());
        }
        if !(-200..=500).contains(&self.light_offset_ms) {
            return Err("Light timing must be -200 to 500 ms".into());
        }
        if self.group_ease_ms > 10_000 {
            return Err("Group fader easing must be 0 to 10000 ms".into());
        }
        let hk = self.pause_hotkey.trim();
        if !hk.is_empty() {
            hk.parse::<tauri_plugin_global_shortcut::Shortcut>()
                .map_err(|e| format!("Pause hotkey: {e}"))?;
        }
        if self.pause_midi_note.is_some_and(|n| n > 127) {
            return Err("Pause MIDI note must be 0 to 127".into());
        }
        if self.pause_midi_channel.is_some_and(|c| c > 15) {
            return Err("Pause MIDI channel must be 0 to 15".into());
        }
        check_sections(&self.section_levels)?;
        let bad = |v: Option<f64>| v.is_some_and(|v| !(1.0..=999.0).contains(&v));
        for r in &self.bpm_ranges {
            if r.min.is_none() && r.max.is_none() {
                return Err("A BPM range needs a From or a To".into());
            }
            if bad(r.min) || bad(r.max) {
                return Err("BPM range limits must be 1 to 999".into());
            }
            if r.min.zip(r.max).is_some_and(|(lo, hi)| lo >= hi) {
                return Err("BPM range: From must be below To".into());
            }
            check_sections(&r.sections)?;
        }
        // Half-open ranges overlap when each starts below the other's end (a blank end is infinite).
        let span = |r: &BpmRange| (r.min.unwrap_or(f64::MIN), r.max.unwrap_or(f64::MAX));
        for (i, a) in self.bpm_ranges.iter().enumerate() {
            for b in &self.bpm_ranges[i + 1..] {
                if span(a).0 < span(b).1 && span(b).0 < span(a).1 {
                    return Err("BPM ranges overlap".into());
                }
            }
        }
        Ok(())
    }

    /// Stores section names in their canonical spelling and loop lists sorted and unique, with all 32 stored as
    /// empty (call before `validate`; unknown names and out-of-range loops are left for it).
    pub fn normalize(&mut self) {
        self.pause_hotkey = self.pause_hotkey.trim().to_string();
        self.pause_midi_port = self.pause_midi_port.trim().to_string();
        self.midi_output = self
            .midi_output
            .take()
            .filter(|o| !o.name.trim().is_empty());
        self.section_levels = normalize_sections(std::mem::take(&mut self.section_levels));
        let tenth = |v: f64| (v * 10.0).round() / 10.0;
        for r in &mut self.bpm_ranges {
            (r.min, r.max) = (r.min.map(tenth), r.max.map(tenth));
            r.sections = normalize_sections(std::mem::take(&mut r.sections));
        }
    }

    /// Missing file gives the defaults. A file that does not parse is moved to `settings.json.bad` (so the next
    /// save does not destroy it) and the defaults are used; a bad file must not stop the app from opening.
    pub fn load(path: &Path) -> Settings {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Settings::default();
        };
        serde_json::from_str(&text).unwrap_or_else(|_| {
            let mut bad = path.as_os_str().to_owned();
            bad.push(".bad");
            let _ = std::fs::rename(path, bad);
            Settings::default()
        })
    }

    /// Writes a temp file next to the target, then renames it over, so a crash never leaves half a file.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create settings folder: {e}"))?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // unique name, so two concurrent saves never write the same temp file
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::write(&tmp, json)
            .and_then(|_| std::fs::rename(&tmp, path))
            .map_err(|e| format!("cannot save settings: {e}"))
    }
}

/// HOST:PORT where an IPv6 host must be bracketed ("[::1]:8000"), so "fe80::1" is not mistaken for host:port.
fn valid_addr(a: &str) -> bool {
    a.rsplit_once(':').is_some_and(|(h, p)| {
        let host_ok = match h.strip_prefix('[') {
            Some(v6) => v6.strip_suffix(']').is_some_and(|ip| {
                // std can only dial a numeric scope id, not an interface name
                ip.split_once('%')
                    .map_or(Some(ip), |(a, zone)| {
                        (zone.bytes().all(|b| b.is_ascii_digit()) && zone.parse::<u32>().is_ok())
                            .then_some(a)
                    })
                    .is_some_and(|a| a.parse::<std::net::Ipv6Addr>().is_ok())
            }),
            None => !h.is_empty() && !h.contains(':'),
        };
        host_ok && p.parse::<u16>().is_ok_and(|p| p > 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("bridge-settings-{}-{name}", std::process::id()))
    }

    #[test]
    fn defaults() {
        let s = Settings::default();
        assert_eq!(
            (s.osc_port, s.decks, s.target, s.auto_start),
            (8000, 4, Target::Auto, false)
        );
        assert!(s.validate().is_ok());
        assert_eq!(s.pause_hotkey, "", "hotkey is off by default");
        assert_eq!(s.section_levels.len(), 14);
        assert!(s
            .section_levels
            .values()
            .all(|c| c.bank.is_none() && c.groups == [Some(100); 4]));
    }

    #[test]
    fn pause_hotkey_validation() {
        let with = |k: &str| Settings {
            pause_hotkey: k.into(),
            ..Settings::default()
        };
        assert!(with("CmdOrCtrl+Shift+P").validate().is_ok());
        assert!(with("").validate().is_ok());
        assert!(with("Ctrl+Nonsense").validate().is_err());
        let mut s = with("  Alt+K ");
        s.normalize();
        assert_eq!(s.pause_hotkey, "Alt+K");
        // a settings file from before this field falls back to off
        let old: Settings = serde_json::from_str(r#"{"oscPort":9000}"#).unwrap();
        assert_eq!(old.pause_hotkey, "");
    }

    #[test]
    fn pause_midi_note_defaults_and_validation() {
        let s = Settings::default();
        assert_eq!((s.pause_midi_port.as_str(), s.pause_midi_note), ("", None));
        let with = |n| Settings {
            pause_midi_note: Some(n),
            ..Settings::default()
        };
        assert!(with(127).validate().is_ok());
        assert!(with(128).validate().is_err());
        let ch = |c| Settings {
            pause_midi_channel: Some(c),
            ..Settings::default()
        };
        assert!(ch(15).validate().is_ok());
        assert!(ch(16).validate().is_err());
        assert_eq!(s.pause_midi_channel, None);
        let old: Settings = serde_json::from_str(r#"{"oscPort":9000}"#).unwrap();
        assert_eq!((old.pause_midi_note, old.pause_midi_channel), (None, None));
    }

    #[test]
    fn validation() {
        let ok = Settings::default();
        assert!(Settings {
            osc_port: 0,
            ..ok.clone()
        }
        .validate()
        .is_err());
        for d in [0, 1, 3, 5] {
            assert!(
                Settings {
                    decks: d,
                    ..ok.clone()
                }
                .validate()
                .is_err(),
                "decks {d}"
            );
        }
        assert!(Settings {
            decks: 2,
            ..ok.clone()
        }
        .validate()
        .is_ok());
        let manual = |a: &str| Settings {
            target: Target::Manual,
            manual_addr: a.into(),
            ..ok.clone()
        };
        for bad in [
            "",
            "host",
            "host:",
            ":5",
            "host:abc",
            "host:70000",
            "host:0",
            "fe80::1",
            "fe80::1:8000",
            "[nothex]:5",
            "[::1:5",
        ] {
            assert!(manual(bad).validate().is_err(), "{bad:?}");
        }
        assert!(manual("10.0.0.2:5000").validate().is_ok());
        assert!(manual(" [fd00::1]:5000 ").validate().is_ok());
        assert!(manual("[::1]:8000").validate().is_ok());
        assert!(manual("[fe80::1%4]:5000").validate().is_ok());
        assert!(manual("[fe80::1%4294967296]:5000").validate().is_err());
        assert!(manual("[fe80::1%en0]:5000")
            .validate()
            .unwrap_err()
            .contains("numeric"));
        assert!(manual("[fe80::1%]:5000").validate().is_err());
        // MIDI-only never dials, so a bad manual address does not block it
        assert!(Settings {
            midi_only: true,
            ..manual("junk")
        }
        .validate()
        .is_ok());
        // an unused bad manual address does not block auto mode
        assert!(Settings {
            manual_addr: "junk".into(),
            ..ok
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn save_load_roundtrip_and_fallbacks() {
        let p = tmp("rt").join("sub").join("settings.json");
        let s = Settings {
            osc_port: 9001,
            decks: 2,
            target: Target::Manual,
            manual_addr: "h:1".into(),
            auto_start: true,
            lighting_paused: true,
            ..Default::default()
        };
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p), s);
        assert_eq!(Settings::load(&tmp("missing")), Settings::default());
        std::fs::write(&p, "{ not json").unwrap();
        assert_eq!(Settings::load(&p), Settings::default());
        assert!(!p.exists(), "corrupt file moved aside");
        assert_eq!(
            std::fs::read_to_string(p.with_file_name("settings.json.bad")).unwrap(),
            "{ not json"
        );
        let leftovers = std::fs::read_dir(p.parent().unwrap())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count();
        assert_eq!(leftovers, 0);
        std::fs::write(&p, r#"{"oscPort": 9100}"#).unwrap(); // partial file: other fields default
        assert_eq!(
            Settings::load(&p),
            Settings {
                osc_port: 9100,
                ..Default::default()
            }
        );
        let _ = std::fs::remove_dir_all(tmp("rt"));
    }

    #[test]
    fn light_offset_bounds() {
        for (v, ok) in [
            (-200, true),
            (0, true),
            (500, true),
            (-201, false),
            (501, false),
        ] {
            let s = Settings {
                light_offset_ms: v,
                ..Default::default()
            };
            assert_eq!(s.validate().is_ok(), ok, "{v}");
        }
    }

    #[test]
    fn midi_output_round_trips_and_blank_means_default() {
        let p = tmp("outsel").join("settings.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            &p,
            r#"{"midiOutput":{"name":"IAC Driver Bus 1"},"midiClock":true}"#,
        )
        .unwrap();
        let s = Settings::load(&p);
        let want = OutputChoice {
            name: "IAC Driver Bus 1".into(),
            id: None,
        };
        assert_eq!(s.midi_output, Some(want));
        assert!(s.midi_clock && !s.midi_transport && !s.midi_clock_free_run);
        std::fs::write(&p, r#"{"midiTransport":true,"midiClockFreeRun":true}"#).unwrap();
        let t = Settings::load(&p);
        assert!(t.midi_transport && t.midi_clock_free_run, "camelCase keys");
        let blank = OutputChoice {
            name: " ".into(),
            id: None,
        };
        let mut s = Settings {
            midi_output: Some(blank),
            ..Default::default()
        };
        s.normalize();
        assert_eq!(s.midi_output, None);
        let _ = std::fs::remove_dir_all(tmp("outsel"));
    }

    #[test]
    fn group_ease_bounds_and_old_files_default_to_off() {
        for (v, ok) in [(0, true), (10_000, true), (10_001, false)] {
            let s = Settings {
                group_ease_ms: v,
                ..Default::default()
            };
            assert_eq!(s.validate().is_ok(), ok, "{v}");
        }
        let p = tmp("ease").join("settings.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, r#"{"oscPort":9000,"lightOffsetMs":20}"#).unwrap();
        let s = Settings::load(&p);
        assert_eq!((s.osc_port, s.light_offset_ms, s.group_ease_ms), (9000, 20, 0));
        std::fs::write(&p, r#"{"groupEaseMs":750}"#).unwrap();
        assert_eq!(Settings::load(&p).group_ease_ms, 750);
        let _ = std::fs::remove_dir_all(tmp("ease"));
    }

    #[test]
    fn v0_2_0_file_without_midi_fields_loads_with_defaults() {
        let p = tmp("old").join("settings.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, r#"{"oscPort":9000,"decks":2,"target":"manual","serviceFilter":"","manualAddr":"h:1","dbPath":"","autoStart":true}"#).unwrap();
        let s = Settings::load(&p);
        assert_eq!((s.osc_port, s.decks, s.auto_start), (9000, 2, true));
        assert!(
            !s.midi_enabled
                && !s.midi_only
                && !s.lighting_paused
                && s.skip_scripted_tracks
                && s.placeholder_paths
                && s.title_length_match
        );
        assert_eq!(s.section_levels, Settings::default().section_levels);
        assert_eq!(s.light_offset_ms, 0);
        assert_eq!(
            (s.midi_output, s.midi_clock),
            (None, false),
            "old behaviour"
        );
        assert!(
            !s.midi_transport && !s.midi_clock_free_run,
            "new clock options default off"
        );
        assert!(p.exists(), "not moved to .bad");
        std::fs::write(&p, r#"{"placeholderPaths":false}"#).unwrap();
        assert!(
            !Settings::load(&p).placeholder_paths,
            "explicit false is honoured"
        );
        std::fs::write(&p, r#"{"titleLengthMatch":false}"#).unwrap();
        assert!(!Settings::load(&p).title_length_match);
        std::fs::write(&p, r#"{"sectionLevels":{}}"#).unwrap();
        assert!(
            Settings::load(&p).section_levels.is_empty(),
            "a cleared table stays cleared"
        );
        let _ = std::fs::remove_dir_all(tmp("old"));
    }

    // Same cases as src/lib/validate.test.js ("section levels").
    #[test]
    fn section_level_validation() {
        let with = |name: &str, v: Option<u8>| Settings {
            section_levels: [(
                name.to_string(),
                SectionCfg {
                    bank: None,
                    groups: [v, None, None, None],
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        };
        for (name, v) in [
            ("Verse", 0),
            ("chorus", 100),
            ("PRE-CHORUS", 50),
            ("Trim", 1),
        ] {
            assert!(with(name, Some(v)).validate().is_ok(), "{name} {v}");
        }
        assert!(with("Verse", None).validate().is_ok());
        for (name, v) in [("Verse", 101), ("Nope", 50), ("", 50), ("Pre Chorus", 50)] {
            assert!(with(name, Some(v)).validate().is_err(), "{name} {v}");
        }
        // negatives and fractions never reach validate: they do not parse into u8
        for bad in ["-1", "50.5", "\"x\""] {
            let j =
                format!(r#"{{"sectionLevels":{{"Verse":{{"groups":[{bad},null,null,null]}}}}}}"#);
            assert!(serde_json::from_str::<Settings>(&j).is_err(), "{bad}");
        }
        let mut s = with("pre-chorus", Some(5));
        s.normalize();
        assert_eq!(s.section_levels.keys().collect::<Vec<_>>(), ["Pre-Chorus"]);
    }

    // Same cases as src/lib/validate.test.js ("section banks").
    #[test]
    fn bank_validation() {
        let with = |b: Option<u8>| Settings {
            section_levels: [(
                "Verse".to_string(),
                SectionCfg {
                    bank: b,
                    groups: [None; 4],
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        };
        for b in [None, Some(1), Some(2), Some(3), Some(4)] {
            assert!(with(b).validate().is_ok(), "{b:?}");
        }
        for b in [0, 5, 255] {
            assert!(with(Some(b)).validate().is_err(), "{b}");
        }
    }

    #[test]
    fn section_cfg_round_trips() {
        let mut s = Settings::default();
        s.section_levels.insert(
            "Chorus".into(),
            SectionCfg {
                bank: Some(2),
                groups: [Some(100), None, Some(0), None],
                ..Default::default()
            },
        );
        let j = serde_json::to_string(&s).unwrap();
        assert!(
            j.contains(r#""Chorus":{"bank":2,"groups":[100,null,0,null]}"#),
            "{j}"
        );
        assert_eq!(serde_json::from_str::<Settings>(&j).unwrap(), s);
        let p: Settings = serde_json::from_str(r#"{"sectionLevels":{"Drop":{"bank":3}}}"#).unwrap();
        assert_eq!(p.section_levels["Drop"].bank, Some(3));
        assert!(
            p.section_levels["Drop"].loops.is_empty(),
            "old files mean all 32"
        );
    }

    #[test]
    fn loops_round_trip_validate_and_normalise() {
        let with = |loops: Vec<u8>| {
            let mut s = Settings::default();
            s.section_levels.insert(
                "Chorus".into(),
                SectionCfg {
                    bank: Some(2),
                    loops,
                    ..Default::default()
                },
            );
            s.normalize();
            s
        };
        let s = with(vec![5, 1, 5, 9]);
        assert_eq!(s.section_levels["Chorus"].loops, [1, 5, 9]);
        assert_eq!(s.section_levels["Chorus"].loop_mask(), 0b1_0001_0001);
        let j = serde_json::to_string(&s).unwrap();
        assert!(j.contains(r#""loops":[1,5,9]"#), "{j}");
        assert_eq!(serde_json::from_str::<Settings>(&j).unwrap(), s);
        assert!(s.validate().is_ok());
        let all = with((1..=32).rev().collect());
        assert!(all.section_levels["Chorus"].loops.is_empty());
        assert_eq!(all.section_levels["Chorus"].loop_mask(), 0);
        assert!(!serde_json::to_string(&all).unwrap().contains("loops"));
        assert!(with(vec![]).validate().is_ok());
        for bad in [0, 33] {
            assert!(with(vec![bad]).validate().is_err(), "{bad}");
        }
    }

    // Same cases as src/lib/validate.test.js ("bpm ranges").
    #[test]
    fn bpm_range_validation() {
        let with = |rs: &[(Option<f64>, Option<f64>)]| Settings {
            bpm_ranges: rs
                .iter()
                .map(|&(min, max)| BpmRange {
                    min,
                    max,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let (a, b, c) = (Some(100.0), Some(125.0), Some(150.0));
        for ok in [
            vec![(None, a)],
            vec![(a, None)],
            vec![(Some(1.0), Some(999.0))],
            vec![(None, a), (a, b), (b, None)], // touching edges are not an overlap
            vec![(b, c), (None, a)],
        ] {
            assert!(with(&ok).validate().is_ok(), "{ok:?}");
        }
        for bad in [
            vec![(None, None)],
            vec![(Some(0.0), a)],
            vec![(a, Some(1000.0))],
            vec![(b, a)],
            vec![(a, a)],
            vec![(None, b), (a, c)],
            vec![(None, a), (None, b)],
            vec![(a, None), (b, None)],
            vec![(None, a), (Some(50.0), None)],
            vec![(a, c), (b, Some(130.0))], // one inside the other
            vec![(a, b), (a, b)],           // identical bounds
        ] {
            assert!(with(&bad).validate().is_err(), "{bad:?}");
        }
        assert_eq!(
            with(&[(None, b), (a, c)]).validate().unwrap_err(),
            "BPM ranges overlap"
        );
    }

    #[test]
    fn bpm_ranges_load_round_trip_and_normalise() {
        let old: Settings = serde_json::from_str(r#"{"decks":2}"#).unwrap();
        assert!(old.bpm_ranges.is_empty());
        let mut s: Settings = serde_json::from_str(
            r#"{"bpmRanges":[{"min":99.96,"max":null,"sections":{"chorus":{"bank":2,"loops":[3,1,3]},"Nope":{}}}]}"#,
        )
        .unwrap();
        assert!(s.validate().is_err(), "unknown section inside a range");
        s.bpm_ranges[0].sections.remove("Nope");
        s.normalize();
        let r = &s.bpm_ranges[0];
        assert_eq!((r.min, r.max), (Some(100.0), None));
        assert_eq!(r.sections["Chorus"].loops, [1, 3]);
        assert!(s.validate().is_ok());
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&j).unwrap(), s);
        s.bpm_ranges[0].sections.get_mut("Chorus").unwrap().bank = Some(5);
        assert!(s.validate().is_err());
    }

    #[test]
    fn bounds_round_to_a_tenth_before_validating() {
        let mut s = Settings {
            bpm_ranges: vec![
                BpmRange {
                    min: None,
                    max: Some(99.95),
                    ..Default::default()
                },
                BpmRange {
                    min: Some(100.000_000_1),
                    max: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        s.normalize();
        assert_eq!(s.bpm_ranges[0].max, Some(100.0));
        assert_eq!(s.bpm_ranges[1].min, Some(100.0));
        assert!(s.validate().is_ok(), "edges touch after rounding");
    }
}
