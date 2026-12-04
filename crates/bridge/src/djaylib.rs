//! Read-only lookup of a track's file path in djay's media library (title + artist + duration -> path).
//! Port of tools/djay_library_dump.py; see its docstring for the reverse-engineered 'TSAF' blob format.
//! The database is opened read-only per lookup (never written or copied), so it works while djay runs and
//! sees rows djay adds just after a load. Accepted side effect: a read-only open of a WAL database can create
//! the -wal/-shm sidecar files when djay is not running (not `immutable=1`, which would hide rows djay is writing).
//! shortcut: undocumented format, a djay update can break it (lookups then return None); first file:// URL only;
//! the whole table is parsed per lookup (fine for a few thousand tracks, index it if that gets slow).

use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// Outcome of a library lookup; the non-match cases tell the user why.
#[derive(Clone, Debug, PartialEq)]
pub enum Lookup {
    Matched(String),
    NoMatch,
    /// This many distinct local files share the matching tags.
    Ambiguous(usize),
    /// Only streaming (pathless) rows match.
    StreamingOnly,
}

pub trait PathResolver: Send + Sync {
    /// Path of the unique library track matching these, or None (no match, ambiguous, or no local file).
    fn resolve(&self, title: &str, artist: &str, duration: f64) -> Option<String>;
    /// `resolve` with the miss reason; resolvers that only know `resolve` report every miss as NoMatch.
    fn resolve_detail(&self, title: &str, artist: &str, duration: f64) -> Lookup {
        self.resolve(title, artist, duration)
            .map_or(Lookup::NoMatch, Lookup::Matched)
    }
    /// Whether a resolved path exists on disk (diagnostic only; the path is sent either way).
    fn exists(&self, _path: &str) -> bool {
        true
    }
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
        match self.lookup_detail(title, artist, duration, tol) {
            Lookup::Matched(p) => Some(p.into()),
            _ => None,
        }
    }

    pub fn lookup_detail(&self, title: &str, artist: &str, duration: f64, tol: f64) -> Lookup {
        let Ok(tracks) = load(&self.db) else {
            return Lookup::NoMatch;
        };
        let mut reason = Lookup::NoMatch;
        // exact (NFC, case, whitespace), then accents/quotes/dashes folded, then the loose feat/version-tolerant tier;
        // a tier that finds no unique file lets the next one try, and the last informative reason is reported
        for tier in [Tier::Norm, Tier::Fold, Tier::Loose] {
            if tier == Tier::Loose && reason != Lookup::NoMatch {
                break; // an ambiguous or streaming-only hit is more informative than a looser guess
            }
            let want = tier.key(title, artist);
            let hits: Vec<&Track> = tracks
                .iter()
                .filter(|t| {
                    t.duration
                        .is_some_and(|d| (d as f64 - duration).abs() <= tol)
                })
                .filter(|t| tier.matches(t, &want, artist.is_empty()))
                .collect();
            if hits.is_empty() {
                continue;
            }
            // streaming rows share metadata with local files but can never be the answer
            let mut paths: Vec<&PathBuf> = hits.iter().filter_map(|t| t.path.as_ref()).collect();
            paths.sort();
            paths.dedup();
            reason = match paths.as_slice() {
                [] => Lookup::StreamingOnly,
                [p] => return Lookup::Matched(p.to_string_lossy().into_owned()),
                many => Lookup::Ambiguous(many.len()),
            };
        }
        reason
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tier {
    Norm,
    Fold,
    Loose,
}

/// What a tier compares: normalised title and artist, plus (loose tier) the artist token set.
struct Key(String, String, Vec<String>);

impl Tier {
    fn key(self, title: &str, artist: &str) -> Key {
        match self {
            Tier::Norm => Key(norm(title), norm(artist), vec![]),
            Tier::Fold => Key(fold(title), fold(artist), vec![]),
            Tier::Loose => {
                let (t, feat) = loose_title(title);
                Key(t, String::new(), artist_tokens(artist, &feat))
            }
        }
    }

    fn matches(self, t: &Track, want: &Key, no_artist: bool) -> bool {
        let have = self.key(&t.title, &t.artist);
        // an empty loose key (punctuation-only title) would match every such title
        if have.0 != want.0 || (self == Tier::Loose && have.0.is_empty()) {
            return false;
        }
        if no_artist {
            return true;
        }
        match self {
            Tier::Loose => {
                let (a, b) = (&have.2, &want.2);
                a.iter().any(|x| b.contains(x))
                    && (a.iter().all(|x| b.contains(x)) || b.iter().all(|x| a.contains(x)))
            }
            _ => have.1 == want.1,
        }
    }
}

// no "with": "(With You)" is part of a title, not a credit
const FEAT_PREFIXES: [&str; 5] = ["feat. ", "feat ", "ft. ", "ft ", "featuring "];
// Only versions that are the same recording; never Remix/Extended/Dub/Edit/VIP/Acoustic/Live.
const SAME_VERSIONS: [&str; 5] = [
    "original",
    "original mix",
    "original version",
    "radio edit",
    "album version",
];

/// Folded lowercase title without feat groups and same-recording version suffixes, punctuation stripped;
/// plus the featured names found in the removed groups.
fn loose_title(s: &str) -> (String, String) {
    let (mut out, mut feat, mut rest) = (String::new(), String::new(), fold(s));
    while let Some(i) = rest.find(['(', '[']) {
        let close = if rest[i..].starts_with('(') { ')' } else { ']' };
        let Some(j) = rest[i..].find(close).map(|j| i + j) else {
            break;
        };
        let inner = rest[i + 1..j].trim();
        out.push_str(&rest[..i]);
        if let Some(names) = FEAT_PREFIXES.iter().find_map(|p| inner.strip_prefix(p)) {
            feat.push_str(names);
            feat.push(',');
        } else if !SAME_VERSIONS.contains(&inner) {
            out.push_str(&rest[i..=j]);
        }
        rest = rest[j + 1..].to_string();
    }
    out.push_str(&rest);
    (alnum(&out), feat)
}

fn alnum(s: &str) -> String {
    let plain: String = s
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    norm(&plain)
}

/// Artist names from the artist field and title feat groups, split on joiners, as a sorted set.
fn artist_tokens(artist: &str, feat: &str) -> Vec<String> {
    let mut toks: Vec<String> = vec![];
    for part in fold(&format!("{artist},{feat}")).split([',', ';', '/', '&']) {
        let mut cur: Vec<&str> = vec![];
        let words: Vec<&str> = part.split_whitespace().collect();
        for (i, w) in words.iter().enumerate() {
            let joiner = matches!(
                *w,
                "and" | "x" | "vs" | "vs." | "feat." | "feat" | "ft." | "ft" | "featuring" | "with"
            );
            if joiner && !cur.is_empty() && i + 1 < words.len() {
                toks.push(alnum(&cur.join(" ")));
                cur.clear();
            } else {
                cur.push(w);
            }
        }
        toks.push(alnum(&cur.join(" ")));
    }
    toks.retain(|t| !t.is_empty());
    toks.sort();
    toks.dedup();
    toks
}

fn norm(s: &str) -> String {
    s.nfc()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// `norm` with diacritics stripped and typographic quotes/dashes/ampersands mapped to ASCII.
/// Marks are stripped only after Latin letters, so other scripts' vowel signs keep distinct titles distinct.
fn fold(s: &str) -> String {
    let mut latin = false;
    let plain: String = s
        .replace("&amp;", "&")
        .nfd()
        .filter(|&c| {
            if is_combining_mark(c) {
                return !latin;
            }
            latin = c.is_alphabetic() && (c <= '\u{24F}' || ('\u{1E00}'..='\u{1EFF}').contains(&c));
            true
        })
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201C}' | '\u{201D}' => '"',
            '\u{2010}'..='\u{2014}' | '\u{2212}' | '\u{FF0D}' => '-',
            '\u{FF06}' => '&',
            c => c,
        })
        .collect();
    norm(&plain)
}

impl PathResolver for DjayLibrary {
    fn resolve(&self, title: &str, artist: &str, duration: f64) -> Option<String> {
        self.lookup(title, artist, duration, DURATION_TOLERANCE)
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn resolve_detail(&self, title: &str, artist: &str, duration: f64) -> Lookup {
        self.lookup_detail(title, artist, duration, DURATION_TOLERANCE)
    }

    fn exists(&self, path: &str) -> bool {
        std::fs::metadata(path).is_ok()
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

    fn url(u: &str) -> Option<String> {
        file_url(&tsaf(&[], None, Some(u))).map(|p| p.to_string_lossy().into_owned())
    }

    #[test]
    fn file_url_decoding() {
        assert_eq!(url("file:///a/It's.mp3").as_deref(), Some("/a/It's.mp3"));
        assert_eq!(url("file:///a/It%27s.mp3").as_deref(), Some("/a/It's.mp3"));
        assert_eq!(
            url("file:///a/A%20%26%20B.mp3").as_deref(),
            Some("/a/A & B.mp3")
        );
        assert_eq!(url("file:///a/A&B+C.mp3").as_deref(), Some("/a/A&B+C.mp3"));
        assert_eq!(
            url("file:///a/A%E2%80%93B.mp3").as_deref(),
            Some("/a/A\u{2013}B.mp3")
        );
        assert_eq!(
            url("file:///Volumes/Some%20Name's%20SSD/Main%20Music/Artist%20-%20Title.mp4")
                .as_deref(),
            Some("/Volumes/Some Name's SSD/Main Music/Artist - Title.mp4")
        );
        assert_eq!(url("file://localhost/a/b.mp3").as_deref(), Some("/a/b.mp3"));
        // NFD accent stays decomposed: the path is never normalized
        assert_eq!(
            url("file:///a/e%CC%81.mp3").as_deref(),
            Some("/a/e\u{301}.mp3")
        );
        // documents current behaviour: invalid UTF-8 becomes U+FFFD
        assert_eq!(url("file:///a/%FF.mp3").as_deref(), Some("/a/\u{fffd}.mp3"));
        // only the first file:// entry is used
        let mut two = tsaf(&[], None, Some("file:///first.mp3"));
        two.extend(tsaf(&[], None, Some("file:///second.mp3")));
        assert_eq!(file_url(&two), Some("/first.mp3".into()));
    }

    #[test]
    fn unicode_matching() {
        let dir = tmp("unicode");
        let db = make_db(
            &dir,
            &[
                (
                    "u1",
                    "Caf\u{e9}",
                    "Beyonc\u{e9}",
                    100.0,
                    Some("file:///m/nfc.mp3"),
                ),
                (
                    "u2",
                    "Cafe\u{301}2",
                    "Zo\u{eb}",
                    100.0,
                    Some("file:///m/nfd.mp3"),
                ),
                (
                    "u3",
                    "Don't Stop",
                    "Mo\u{e9}",
                    100.0,
                    Some("file:///m/quote.mp3"),
                ),
                (
                    "u4",
                    "Fold",
                    "Andr\u{e9}",
                    100.0,
                    Some("file:///m/fold-a.mp3"),
                ),
                ("u5", "Fold", "Andre", 100.0, Some("file:///m/fold-b.mp3")),
                ("u6", "A \u{2013} B", "X", 100.0, Some("file:///m/dash.mp3")),
            ],
        );
        let lib = DjayLibrary::new(&db);
        let l = |t, a| lib.lookup(t, a, 100.0, 1.0);
        // NFC vs NFD in both directions
        assert_eq!(
            l("Cafe\u{301}", "Beyonce\u{301}"),
            Some("/m/nfc.mp3".into())
        );
        assert_eq!(l("Caf\u{e9}2", "Zo\u{eb}"), Some("/m/nfd.mp3".into()));
        // accent-folded fallback
        assert_eq!(l("Cafe", "Beyonce"), Some("/m/nfc.mp3".into()));
        // curly vs straight apostrophe, en dash vs hyphen
        assert_eq!(l("Don\u{2019}t Stop", "Moe"), Some("/m/quote.mp3".into()));
        assert_eq!(l("A - B", "X"), Some("/m/dash.mp3".into()));
        // an exact match wins over the fold; a fold matching two files stays ambiguous
        assert_eq!(l("Fold", "Andre"), Some("/m/fold-b.mp3".into()));
        assert_eq!(l("Fold", "ANDR\u{c9}"), Some("/m/fold-a.mp3".into()));
        assert_eq!(l("Fold", "andre\u{301}x"), None);
        let amb = make_db(
            &tmp("ambig"),
            &[
                ("u1", "T", "Ren\u{e9}", 10.0, Some("file:///m/a.mp3")),
                ("u2", "T", "Ren\u{e8}", 10.0, Some("file:///m/b.mp3")),
                ("u3", "S", "Ren\u{e9}", 10.0, Some("file:///m/a.mp3")),
                ("u4", "S", "Rene", 10.0, Some("file:///m/b.mp3")),
            ],
        );
        let lib = DjayLibrary::new(&amb);
        assert_eq!(lib.lookup("S", "Rene", 10.0, 1.0), Some("/m/b.mp3".into()));
        assert_eq!(
            lib.lookup("S", "Ren\u{e9}", 10.0, 1.0),
            Some("/m/a.mp3".into())
        );
        assert_eq!(lib.lookup("T", "Rene", 10.0, 1.0), None);
    }

    /// One local row (stored title/artist/duration) and the OSC query that should or should not find it.
    fn one(stored: (&str, &str, f32), q: (&str, &str, f64)) -> Lookup {
        let db = make_db(
            &tmp("one"),
            &[("u1", stored.0, stored.1, stored.2, Some("file:///m/a.mp3"))],
        );
        DjayLibrary::new(db).lookup_detail(q.0, q.1, q.2, 1.0)
    }

    #[test]
    fn forgiving_tiers() {
        let hit = || Lookup::Matched("/m/a.mp3".into());
        let t = "Title (feat. Guest A & Guest B)";
        let cases: &[((&str, &str, f32), (&str, &str, f64), bool)] = &[
            (
                ("Title", "Main One", 200.0),
                ("  Title ", "main\u{a0}one", 200.9),
                true,
            ),
            (
                ("Title", "Main One", 200.0),
                ("Title", "Main One", 201.5),
                false,
            ),
            // feat in the artist field on one side, in the title on the other
            (
                (t, "Main One", 200.0),
                ("Title", "Main One, Guest A, Guest B", 200.0),
                true,
            ),
            (
                ("Title", "Main One, Guest A, Guest B", 200.0),
                (t, "Main One", 200.0),
                true,
            ),
            // joiners and order
            (
                ("T", "Main One, Main Two", 200.0),
                ("T", "Main One & Main Two", 200.0),
                true,
            ),
            (
                ("T", "Main One & Main Two", 200.0),
                ("T", "Main Two and Main One", 200.0),
                true,
            ),
            (
                ("T", "Main One &amp; Main Two", 200.0),
                ("T", "Main One & Main Two", 200.0),
                true,
            ),
            (
                ("T", "Main One", 200.0),
                ("T", "Main One \u{ff06} Main Two", 200.0),
                true,
            ),
            // same-recording version suffix on either side
            (("T", "A", 200.0), ("T (Original Mix)", "A", 200.0), true),
            (
                ("T (Original Version)", "A", 200.0),
                ("T", "A", 200.0),
                true,
            ),
            // a different version is a different track
            (("T (Extended Mix)", "A", 200.0), ("T", "A", 200.0), false),
            (("T", "A", 200.0), ("T (Extended Mix)", "A", 200.0), false),
            (("T (X Remix)", "A", 200.0), ("T", "A", 200.0), false),
            (("T", "A", 200.0), ("T (X Remix)", "A", 200.0), false),
            // dash variants
            (
                ("Re-Edit", "A", 200.0),
                ("Re\u{2010}Edit", "A", 200.0),
                true,
            ),
            (
                ("Re-Edit", "A", 200.0),
                ("Re\u{2212}Edit", "A", 200.0),
                true,
            ),
            // disjoint artists never match
            (("T", "Main One", 200.0), ("T", "Main Two", 200.0), false),
            // empty loose keys never match
            (("!!!", "A", 200.0), ("???", "A", 200.0), false),
            (("T", "!!!", 200.0), ("T", "???", 200.0), false),
            // "(With ...)" belongs to the title
            (
                ("Hold On (With You)", "A", 200.0),
                ("Hold On", "A", 200.0),
                false,
            ),
            (
                ("Hold On", "A", 200.0),
                ("Hold On (With You)", "A", 200.0),
                false,
            ),
            // vowel signs of non-Latin scripts are not accents
            (
                ("\u{915}\u{93f}", "A", 200.0),
                ("\u{915}\u{940}", "A", 200.0),
                false,
            ),
            (
                ("\u{915}\u{93f}", "A", 200.0),
                ("\u{915}\u{93f}", "A", 200.0),
                true,
            ),
        ];
        for (i, (st, q, ok)) in cases.iter().enumerate() {
            assert_eq!(one(*st, *q) == hit(), *ok, "case {i}: {st:?} vs {q:?}");
        }
    }

    #[test]
    fn streaming_rows_never_block_a_local_file() {
        let local = ("l", "T", "A", 100.0, Some("file:///m/a.mp3"));
        let stream = ("s", "T", "A", 100.0, None);
        for items in [[local, stream], [stream, local]] {
            let lib = DjayLibrary::new(make_db(&tmp("mix"), &items));
            assert_eq!(
                lib.lookup_detail("T", "A", 100.0, 1.0),
                Lookup::Matched("/m/a.mp3".into())
            );
        }
        let lib = DjayLibrary::new(make_db(&tmp("so"), &[stream]));
        assert_eq!(
            lib.lookup_detail("T", "A", 100.0, 1.0),
            Lookup::StreamingOnly
        );
        assert_eq!(lib.lookup_detail("Q", "A", 100.0, 1.0), Lookup::NoMatch);
        let two = [local, ("l2", "T", "A", 100.0, Some("file:///m/b.mp3"))];
        let lib = DjayLibrary::new(make_db(&tmp("amb"), &two));
        assert_eq!(
            lib.lookup_detail("T", "A", 100.0, 1.0),
            Lookup::Ambiguous(2)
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
