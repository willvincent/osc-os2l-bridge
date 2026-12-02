//! User settings: defaults, validation and JSON persistence in the app config dir.

use serde::{Deserialize, Serialize};
use std::path::Path;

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
    /// Empty = djay's default library location.
    pub db_path: String,
    pub auto_start: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { osc_port: 8000, decks: 4, target: Target::Auto, service_filter: String::new(), manual_addr: String::new(), db_path: String::new(), auto_start: false }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        if self.osc_port == 0 {
            return Err("OSC port must be 1-65535".into());
        }
        if !matches!(self.decks, 2 | 4) {
            return Err("Decks must be 2 or 4".into());
        }
        if self.target == Target::Manual && !valid_addr(self.manual_addr.trim()) {
            return Err("Manual target must look like HOST:PORT".into());
        }
        Ok(())
    }

    /// Missing or unreadable file gives the defaults (a bad file must not stop the app from opening).
    pub fn load(path: &Path) -> Settings {
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create settings folder: {e}"))?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, json).map_err(|e| format!("cannot save settings: {e}"))
    }
}

fn valid_addr(a: &str) -> bool {
    a.rsplit_once(':').is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok_and(|p| p > 0))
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
        assert_eq!((s.osc_port, s.decks, s.target, s.auto_start), (8000, 4, Target::Auto, false));
        assert!(s.validate().is_ok());
    }

    #[test]
    fn validation() {
        let ok = Settings::default();
        assert!(Settings { osc_port: 0, ..ok.clone() }.validate().is_err());
        for d in [0, 1, 3, 5] {
            assert!(Settings { decks: d, ..ok.clone() }.validate().is_err(), "decks {d}");
        }
        assert!(Settings { decks: 2, ..ok.clone() }.validate().is_ok());
        let manual = |a: &str| Settings { target: Target::Manual, manual_addr: a.into(), ..ok.clone() };
        for bad in ["", "host", "host:", ":5", "host:abc", "host:70000", "host:0"] {
            assert!(manual(bad).validate().is_err(), "{bad:?}");
        }
        assert!(manual("10.0.0.2:5000").validate().is_ok());
        assert!(manual(" [fd00::1]:5000 ").validate().is_ok());
        // an unused bad manual address does not block auto mode
        assert!(Settings { manual_addr: "junk".into(), ..ok }.validate().is_ok());
    }

    #[test]
    fn save_load_roundtrip_and_fallbacks() {
        let p = tmp("rt").join("sub").join("settings.json");
        let s = Settings { osc_port: 9001, decks: 2, target: Target::Manual, manual_addr: "h:1".into(), auto_start: true, ..Default::default() };
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p), s);
        assert_eq!(Settings::load(&tmp("missing")), Settings::default());
        std::fs::write(&p, "{ not json").unwrap();
        assert_eq!(Settings::load(&p), Settings::default());
        std::fs::write(&p, r#"{"oscPort": 9100}"#).unwrap(); // partial file: other fields default
        assert_eq!(Settings::load(&p), Settings { osc_port: 9100, ..Default::default() });
        let _ = std::fs::remove_dir_all(tmp("rt"));
    }
}
