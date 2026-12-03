//! User-customised djay section colors, read (never written) from djay's preferences plist.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const NAMES: [&str; 14] = [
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
/// djay's 16-swatch picker, in order.
const PALETTE: [&str; 16] = [
    "#eb143a", "#f17906", "#017efd", "#f2b50a", "#1dc712", "#d02ab5", "#0fcbc9", "#694cfd",
    "#33a9fd", "#884cfd", "#0de486", "#0bddf3", "#fddd06", "#f25102", "#fe3178", "#f53ed7",
];

pub fn default_plist() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Library/Containers/com.algoriddim.djay-iphone-free/Data/Library/Preferences/com.algoriddim.djay-iphone-free.plist")
}

/// Section name -> "#rrggbb" for every override djay stored. Anything unreadable or invalid is skipped.
pub fn read_overrides(path: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(plist::Value::Dictionary(root)) = plist::Value::from_file(path) else {
        return out;
    };
    let Some(plist::Value::Dictionary(map)) = root.get("DJSegmentTypeCustomColorIndexes") else {
        return out;
    };
    for (id, v) in map {
        let name = id.parse::<usize>().ok().and_then(|i| NAMES.get(i));
        let color = v
            .as_signed_integer()
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| PALETTE.get(i));
        if let (Some(n), Some(c)) = (name, color) {
            out.insert(n.to_string(), c.to_string());
        }
    }
    out
}

/// Re-parses only when the file's mtime changes.
#[derive(Default)]
pub struct Cache {
    mtime: Option<SystemTime>,
    value: BTreeMap<String, String>,
}

impl Cache {
    pub fn get(&mut self, path: &Path) -> BTreeMap<String, String> {
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if mtime.is_none() || mtime != self.mtime {
            self.value = read_overrides(path);
            self.mtime = mtime;
        }
        self.value.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::{Dictionary, Value};

    fn write(dir: &Path, name: &str, key: Value, binary: bool) -> PathBuf {
        let mut root = Dictionary::new();
        root.insert("DJSegmentTypeCustomColorIndexes".into(), key);
        let p = dir.join(name);
        if binary {
            plist::to_file_binary(&p, &Value::Dictionary(root)).unwrap();
        } else {
            plist::to_file_xml(&p, &Value::Dictionary(root)).unwrap();
        }
        p
    }

    fn dict(items: &[(&str, Value)]) -> Value {
        let mut d = Dictionary::new();
        for (k, v) in items {
            d.insert((*k).into(), v.clone());
        }
        Value::Dictionary(d)
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sc-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn maps_overrides_xml_and_binary() {
        let d = tmp("map");
        let v = dict(&[("0", 15.into()), ("1", 10.into()), ("8", 0.into())]);
        for (i, bin) in [false, true].into_iter().enumerate() {
            let m = read_overrides(&write(&d, &format!("p{i}.plist"), v.clone(), bin));
            assert_eq!(m.len(), 3);
            assert_eq!(m["Intro"], "#f53ed7");
            assert_eq!(m["Outro"], "#0de486");
            assert_eq!(m["Chorus"], "#eb143a");
        }
    }

    #[test]
    fn skips_bad_entries() {
        let d = tmp("bad");
        let v = dict(&[
            ("3", 12.into()),
            ("4", 16.into()),
            ("5", (-1).into()),
            ("14", 0.into()),
            ("x", 0.into()),
            ("6", Value::String("1".into())),
        ]);
        let m = read_overrides(&write(&d, "p.plist", v, false));
        assert_eq!(m.len(), 1);
        assert_eq!(m["Drop"], "#fddd06");
    }

    #[test]
    fn wrong_types_and_missing_file_give_empty() {
        let d = tmp("wrong");
        assert!(read_overrides(&write(&d, "a.plist", Value::String("x".into()), false)).is_empty());
        assert!(read_overrides(&d.join("nope.plist")).is_empty());
    }

    #[test]
    fn cache_refreshes_on_mtime_change() {
        let d = tmp("cache");
        let p = write(&d, "p.plist", dict(&[("0", 15.into())]), false);
        let mut c = Cache::default();
        assert_eq!(c.get(&p)["Intro"], "#f53ed7");
        write(&d, "p.plist", dict(&[("0", 0.into())]), false);
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(c.get(&p)["Intro"], "#eb143a");
        std::fs::remove_file(&p).unwrap();
        assert!(c.get(&p).is_empty());
    }
}
