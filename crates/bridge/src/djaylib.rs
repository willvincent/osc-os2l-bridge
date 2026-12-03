//! Read-only lookup of a track's file path in djay's media library (title + artist + duration -> path).
//! Port of tools/djay_library_dump.py; see its docstring for the reverse-engineered 'TSAF' blob format.
//! The database is opened read-only per lookup (never written or copied), so it works while djay runs and
//! sees rows djay adds just after a load. Accepted side effect: a read-only open of a WAL database can create
//! the -wal/-shm sidecar files when djay is not running (not `immutable=1`, which would hide rows djay is writing).
//! shortcut: undocumented format, a djay update can break it (lookups then return None); first file:// URL only;
//! the whole table is parsed per lookup (fine for a few thousand tracks, index it if that gets slow).

use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

pub trait PathResolver: Send + Sync {
    /// Path of the unique library track matching these, or None (no match, ambiguous, or no local file).
    fn resolve(&self, title: &str, artist: &str, duration: f64) -> Option<String>;
}

pub const DURATION_TOLERANCE: f64 = 1.0;

pub fn default_db() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Music/djay/djay Media Library.djayMediaLibrary/MediaLibrary.db")
}

pub struct DjayLibrary {
    db: PathBuf,
}

impl DjayLibrary {
    pub fn new(db: impl Into<PathBuf>) -> Self {
        DjayLibrary { db: db.into() }
    }

    pub fn lookup(&self, title: &str, artist: &str, duration: f64, tol: f64) -> Option<PathBuf> {
        let tracks = load(&self.db).ok()?;
        let norm = |s: &str| {
            s.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        };
        let hits: Vec<&Track> = tracks
            .iter()
            .filter(|t| {
                norm(&t.title) == norm(title)
                    && (artist.is_empty() || norm(&t.artist) == norm(artist))
            })
            .filter(|t| {
                t.duration
                    .is_some_and(|d| (d as f64 - duration).abs() <= tol)
            })
            .collect();
        // the same file listed twice is not ambiguous; several different files, or a streaming item, is
        let first = hits.first()?.path.as_ref()?;
        hits.iter()
            .all(|t| t.path.as_ref() == Some(first))
            .then(|| first.clone())
    }
}

impl PathResolver for DjayLibrary {
    fn resolve(&self, title: &str, artist: &str, duration: f64) -> Option<String> {
        self.lookup(title, artist, duration, DURATION_TOLERANCE)
            .map(|p| p.to_string_lossy().into_owned())
    }
}

struct Track {
    title: String,
    artist: String,
    duration: Option<f32>,
    path: Option<PathBuf>,
}

fn load(db: &Path) -> rusqlite::Result<Vec<Track>> {
    let c = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let rows = |coll: &str| -> rusqlite::Result<Vec<(String, Vec<u8>)>> {
        c.prepare("select key, data from database2 where collection = ?1")?
            .query_map([coll], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    };
    let paths: std::collections::HashMap<String, PathBuf> = rows("localMediaItemLocations")?
        .into_iter()
        .filter_map(|(k, d)| Some((k, file_url(&d)?)))
        .collect();
    Ok(rows("mediaItemTitleIDs")?
        .into_iter()
        .map(|(k, d)| Track {
            title: string_field(&d, "title"),
            artist: string_field(&d, "artist"),
            duration: duration(&d),
            path: paths.get(&k).cloned(),
        })
        .collect())
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Value stored before its key: `\x08<value>\0\x08<name>\0` (last occurrence wins, like the Python dict).
fn string_field(d: &[u8], name: &str) -> String {
    let key = [&b"\x08"[..], name.as_bytes(), b"\0"].concat();
    let mut found = String::new();
    let mut from = 0;
    while let Some(p) = find(&d[from..], &key).map(|p| p + from) {
        from = p + 1;
        if p == 0 || d[p - 1] != 0 {
            continue;
        }
        // the regex `\x08([^\0]*)\0\x08name\0` starts at the first \x08 after the previous \0 (or the blob start)
        let lo = d[..p - 1]
            .iter()
            .rposition(|&b| b == 0)
            .map_or(0, |i| i + 1);
        if let Some(i) = d[lo..p - 1].iter().position(|&b| b == 8) {
            found = String::from_utf8_lossy(&d[lo + i + 1..p - 1]).into_owned();
        }
    }
    found
}

/// Little-endian float32 seconds in the 4 bytes before `\x08duration\0`.
fn duration(d: &[u8]) -> Option<f32> {
    let p = find(d, b"\x08duration\0").filter(|&p| p >= 4)?;
    Some(f32::from_le_bytes(d[p - 4..p].try_into().ok()?))
}

/// First `file://` URL in a locations blob, percent-decoded to a path (host part dropped).
fn file_url(d: &[u8]) -> Option<PathBuf> {
    let s = find(d, b"\x08file://")? + 1 + "file://".len();
    let end = d[s..]
        .iter()
        .position(|&b| b == 0)
        .map_or(d.len(), |e| s + e);
    let rest = &d[s..end];
    let rest = &rest[rest.iter().position(|&b| b == b'/')?..];
    let hex = |b: Option<&u8>| b.and_then(|&b| (b as char).to_digit(16));
    let (mut out, mut i) = (Vec::with_capacity(rest.len()), 0);
    while i < rest.len() {
        match (rest[i], hex(rest.get(i + 1)), hex(rest.get(i + 2))) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    Some(PathBuf::from(String::from_utf8_lossy(&out).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tsaf(fields: &[(&str, &str)], dur: Option<f32>, url: Option<&str>) -> Vec<u8> {
        let mut b = b"TSAF\x01\x02\x03".to_vec();
        for (k, v) in fields {
            b.extend_from_slice(format!("\x08{v}\0\x08{k}\0").as_bytes());
        }
        if let Some(d) = dur {
            b.extend_from_slice(b"\x13");
            b.extend_from_slice(&d.to_le_bytes());
            b.extend_from_slice(b"\x08duration\0");
        }
        if let Some(u) = url {
            b.extend_from_slice(format!("\x08{u}\0\x08sourceURIs\0").as_bytes());
        }
        b
    }

    /// Items are (uuid, title, artist, duration, file url or None for a streaming item).
    fn make_db(dir: &Path, items: &[(&str, &str, &str, f32, Option<&str>)]) -> PathBuf {
        let p = dir.join("MediaLibrary.db");
        let c = Connection::open(&p).unwrap();
        c.execute(
            "create table database2 (collection text, key text, data blob)",
            [],
        )
        .unwrap();
        for (k, title, artist, dur, url) in items {
            let t = tsaf(&[("title", title), ("artist", artist)], Some(*dur), None);
            c.execute(
                "insert into database2 values ('mediaItemTitleIDs', ?1, ?2)",
                rusqlite::params![k, t],
            )
            .unwrap();
            let (coll, u) = match url {
                Some(u) => ("localMediaItemLocations", u.to_string()),
                None => ("globalMediaItemLocations", "algoriddim:item:7".to_string()),
            };
            c.execute(
                "insert into database2 values (?1, ?2, ?3)",
                rusqlite::params![coll, k, tsaf(&[], None, Some(&u))],
            )
            .unwrap();
        }
        p
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("djaylib-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn lookup_cases() {
        let dir = tmp("cases");
        let db = make_db(
            &dir,
            &[
                (
                    "u1",
                    "Ghost Song",
                    "Ray  Parker",
                    245.56,
                    Some("file:///Users/me/Music/Ghost%20Song%20%C3%A9.mp3"),
                ),
                ("u2", "Twin", "A", 200.0, Some("file:///m/twin-short.mp3")),
                ("u3", "Twin", "A", 200.5, Some("file:///m/twin-long.mp3")),
                ("u4", "Twin", "B", 200.0, Some("file:///m/twin-b.mp3")),
                ("u5", "Dup", "A", 100.0, Some("file:///m/dup.mp3")),
                ("u6", "Dup", "A", 100.0, Some("file:///m/dup.mp3")),
                ("u7", "Stream", "S", 180.0, None),
            ],
        );
        let lib = DjayLibrary::new(&db);
        let l = |t, a, d| lib.lookup(t, a, d, 1.0);
        // match, case/whitespace insensitive, percent-decoding incl. UTF-8
        assert_eq!(
            l("ghost song", "Ray Parker", 245.5),
            Some("/Users/me/Music/Ghost Song \u{e9}.mp3".into())
        );
        // wrong duration, unknown title
        assert_eq!(l("Ghost Song", "Ray Parker", 250.0), None);
        assert_eq!(l("Nope", "A", 200.0), None);
        // ambiguous: two versions within tolerance; artist and a tighter tolerance disambiguate
        assert_eq!(l("Twin", "A", 200.2), None);
        assert_eq!(l("Twin", "B", 200.2), Some("/m/twin-b.mp3".into()));
        assert_eq!(
            lib.lookup("Twin", "A", 200.0, 0.1),
            Some("/m/twin-short.mp3".into())
        );
        // the same file listed twice is fine
        assert_eq!(l("Dup", "A", 100.0), Some("/m/dup.mp3".into()));
        // streaming item: matches but has no path
        assert_eq!(l("Stream", "S", 180.0), None);
        // PathResolver impl, and a missing database
        assert_eq!(
            lib.resolve("Dup", "A", 100.0).as_deref(),
            Some("/m/dup.mp3")
        );
        assert_eq!(
            DjayLibrary::new(dir.join("absent.db")).resolve("Dup", "A", 100.0),
            None
        );
    }

    #[test]
    fn never_writes() {
        let dir = tmp("ro");
        let db = make_db(&dir, &[("u1", "T", "A", 10.0, Some("file:///x.mp3"))]);
        let before = std::fs::read(&db).unwrap();
        DjayLibrary::new(&db).resolve("T", "A", 10.0);
        assert_eq!(std::fs::read(&db).unwrap(), before);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }
}
