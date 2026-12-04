//! Read-only lookup of a track's file path in djay's media library (title + artist + duration -> path).
//! Port of tools/djay_library_dump.py; see its docstring for the reverse-engineered 'TSAF' blob format.
//! The database is opened read-only (never written or copied), so it works while djay runs. Accepted side
//! effect: a read-only open of a WAL database can create the -wal/-shm sidecar files when djay is not running
//! (not `immutable=1`, which would hide rows djay is writing).
//! Lookups are indexed: the library is scanned once, when `DjayLibrary` is created, on background threads into
//! a compact in-memory index (64-bit key hashes, index size ~86 bytes per row; lookups answer `Lookup::Building` meanwhile).
//! Every candidate is re-read from the database and compared exactly, so a hash collision or a reused rowid can
//! never cause a wrong match. The index is rebuilt only on request (`refresh`), e.g. after adding local tracks.
//! shortcut: undocumented format, a djay update can break it (lookups then return None); first file:// URL only.
//!
//! Optional stage 3, NOT built: persist the decoded index (small file in the app data folder) keyed by a hash
//! of each row's blob, so a rebuild only re-decodes changed rows. Only worth it if the measured build time of
//! a ~200k-track library is too slow (more than about 2-3 s); see the `bench_large_libraries` test.

use rusqlite::{Connection, OpenFlags};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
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
    /// The library index is still being built; ask again shortly (not a miss).
    Building,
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
    /// State of the library index, for resolvers that have one.
    fn index_info(&self) -> Option<IndexInfo> {
        None
    }
    /// Rebuilds the library index in the background while the old one keeps answering.
    fn rebuild_index(&self) {}
    /// Stops any index build and waits for it (the app is stopping).
    fn stop_index(&self) {}
}

pub const DURATION_TOLERANCE: f64 = 1.0;

pub fn default_db() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Music/djay/djay Media Library.djayMediaLibrary/MediaLibrary.db")
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const TITLES: &str = "mediaItemTitleIDs";
const LOCATIONS: &str = "localMediaItemLocations";

#[derive(Default)]
struct State {
    index: Mutex<Option<Arc<Index>>>,
    building: AtomicBool,
    /// The last build failed (unreadable database, or an internal error); cleared by the next success.
    failed: AtomicBool,
    /// Set by `shutdown`: builds stop at their next batch and no new one starts.
    stopped: AtomicBool,
    /// Entry count and build time (ms) of the index currently served.
    entries: AtomicUsize,
    millis: AtomicU64,
    /// Read-only connection for verifying candidates and fetching paths; reopened after each rebuild.
    conn: Mutex<Option<Connection>>,
    /// The latest build thread, joined by `shutdown`.
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// What the Settings page shows about the index.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IndexInfo {
    pub building: bool,
    pub entries: usize,
    pub millis: u64,
    /// The last build failed (e.g. the database exists but cannot be read).
    pub failed: bool,
}

pub struct DjayLibrary {
    db: PathBuf,
    st: Arc<State>,
}

impl DjayLibrary {
    /// Starts building the index on a background thread; lookups answer `Lookup::Building` until it is done
    /// (or has failed, e.g. no database: lookups then answer NoMatch). Dropping the library stops the build.
    pub fn new(db: impl Into<PathBuf>) -> Self {
        let lib = DjayLibrary {
            db: db.into(),
            st: Arc::default(),
        };
        lib.refresh();
        lib
    }

    /// Rebuilds the index in the background; the old one keeps answering until the new one is swapped in.
    /// Ignored while a build is already running or after `shutdown`.
    pub fn refresh(&self) {
        if self.st.stopped.load(Ordering::SeqCst) || self.st.building.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut slot = guard(&self.st.thread);
        if let Some(old) = slot.take() {
            let _ = old.join(); // it cleared `building` already, so this is brief
        }
        let (weak, db) = (Arc::downgrade(&self.st), self.db.clone());
        let spawned = std::thread::Builder::new()
            .name("library-index".into())
            .spawn(move || {
                run_build(&weak, &db, default_workers());
            });
        match spawned {
            Ok(h) => *slot = Some(h),
            Err(_) => {
                self.st.failed.store(true, Ordering::SeqCst);
                self.st.building.store(false, Ordering::SeqCst);
            }
        }
    }

    /// Stops a running build and waits for its thread, so none outlives the caller or overlaps a later build
    /// on the same database. Idempotent; the library keeps answering from the current index.
    pub fn shutdown(&self) {
        self.st.stopped.store(true, Ordering::SeqCst);
        let handle = guard(&self.st.thread).take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    pub fn index_info(&self) -> IndexInfo {
        IndexInfo {
            building: self.st.building.load(Ordering::SeqCst),
            entries: self.st.entries.load(Ordering::SeqCst),
            millis: self.st.millis.load(Ordering::SeqCst),
            failed: self.st.failed.load(Ordering::SeqCst),
        }
    }

    /// Blocks until no build is running (tests and benchmarks).
    pub fn wait_ready(&self) {
        while self.st.building.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn lookup(&self, title: &str, artist: &str, duration: f64, tol: f64) -> Option<PathBuf> {
        match self.lookup_detail(title, artist, duration, tol) {
            Lookup::Matched(p) => Some(p.into()),
            _ => None,
        }
    }

    pub fn lookup_detail(&self, title: &str, artist: &str, duration: f64, tol: f64) -> Lookup {
        let Some(ix) = guard(&self.st.index).clone() else {
            // no index yet: still building, or the build failed (no database): a definite miss
            return if self.st.building.load(Ordering::SeqCst) {
                Lookup::Building
            } else {
                Lookup::NoMatch
            };
        };
        let mut conn = guard(&self.st.conn);
        if conn.is_none() {
            *conn = open_ro(&self.db).ok();
        }
        conn.as_ref().map_or(Lookup::NoMatch, |c| {
            ix.lookup(c, title, artist, duration, tol)
        })
    }
}

impl Drop for DjayLibrary {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Half the cores, at most 4, so startup does not starve audio or other work.
fn default_workers() -> usize {
    workers_for(std::thread::available_parallelism().map_or(1, |n| n.get()))
}

fn workers_for(cores: usize) -> usize {
    (cores / 2).clamp(1, 4)
}

/// The build thread: builds with `workers` workers and publishes the result.
fn run_build(weak: &Weak<State>, db: &Path, workers: usize) -> bool {
    run_with(weak, |alive| build(db, alive, workers))
}

/// Runs `f` (a build) and publishes its index. Every exit path clears `building`, so the startup gate always
/// opens; a failure (error or panic) is reported on stderr (no titles or paths) and keeps the previous index.
/// Returns false when the library was already gone.
fn run_with(
    weak: &Weak<State>,
    f: impl FnOnce(&(dyn Fn() -> bool + Sync)) -> rusqlite::Result<Option<Index>>,
) -> bool {
    let t0 = Instant::now();
    let alive = || {
        weak.upgrade()
            .is_some_and(|s| !s.stopped.load(Ordering::SeqCst))
    };
    let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&alive)));
    let Some(st) = weak.upgrade() else {
        return false;
    };
    match built {
        Ok(Ok(Some(ix))) => {
            let millis = t0.elapsed().as_millis() as u64;
            if std::env::var_os("OSC_OS2L_LOG_INDEX").is_some() {
                eprintln!(
                    "djay library index: {} entries, {} KiB, built in {millis} ms",
                    ix.rows.len(),
                    ix.heap_bytes() / 1024,
                );
            }
            st.entries.store(ix.rows.len(), Ordering::SeqCst);
            st.millis.store(millis, Ordering::SeqCst);
            *guard(&st.index) = Some(Arc::new(ix));
            *guard(&st.conn) = None;
            st.failed.store(false, Ordering::SeqCst);
        }
        Ok(Ok(None)) => {} // stopped
        Ok(Err(e)) => {
            let kind = e
                .sqlite_error_code()
                .map_or("unreadable data".to_string(), |c| format!("{c:?}"));
            eprintln!("library index build failed: {kind}");
            st.failed.store(true, Ordering::SeqCst);
        }
        Err(_) => {
            eprintln!("library index build failed: internal error");
            st.failed.store(true, Ordering::SeqCst);
        }
    }
    st.building.store(false, Ordering::SeqCst);
    true
}

const TIERS: [Tier; 3] = [Tier::Norm, Tier::Fold, Tier::Loose];

/// One library row, kept small: strings are not stored, only hashes and where to re-read the row.
struct Row {
    title_row: i64,
    /// Rowid of the local-file location blob, 0 for a streaming (pathless) row.
    loc_row: i64,
    /// NaN when the row has no duration (never within tolerance).
    duration: f32,
    /// Hashes of the norm and fold artist keys.
    artist: [u64; 2],
}

/// Rows plus, per tier (Norm, Fold, Loose), the title-key hashes sorted for binary search.
/// A hash only proposes candidates; `lookup` re-reads each from SQLite and compares exactly.
struct Index {
    rows: Vec<Row>,
    by_title: [Vec<(u64, u32)>; 3],
    /// Peak size of the build's arrays (location list, then rows and key lists before trimming; Vec growth
    /// included, in-flight batches not), for the benchmark.
    peak_bytes: usize,
}

fn hash(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn open_ro(db: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
}

/// (key, data) of the row at `rowid` if it is still in `collection`: rowids can be reused after djay
/// deletes rows, so an index entry may point at an unrelated row by now.
fn fetch(c: &Connection, rowid: i64, collection: &str) -> Option<(String, Vec<u8>)> {
    c.prepare_cached("select collection, key, data from database2 where rowid = ?1")
        .ok()?
        .query_row([rowid], |r| {
            Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))
        })
        .ok()
        .filter(|(coll, ..)| coll == collection)
        .map(|(_, k, d)| (k, d))
}

struct Track {
    title: String,
    artist: String,
    duration: Option<f32>,
}

fn decode(d: &[u8]) -> Track {
    Track {
        title: string_field(d, "title"),
        artist: string_field(d, "artist"),
        duration: duration(d),
    }
}

/// (rowid, key, data) of a collection's rows.
type Raw = (i64, String, Vec<u8>);
const BATCH: usize = 1024;

/// Streams a collection's rows in batches to `push` (which returns false to stop); `alive` is polled
/// per batch. Ok(false) means stopped early.
fn read_batches(
    db: &Path,
    collection: &str,
    alive: &(dyn Fn() -> bool + Sync),
    push: &mut dyn FnMut(Vec<Raw>) -> bool,
) -> rusqlite::Result<bool> {
    let c = open_ro(db)?;
    let mut st = c.prepare("select rowid, key, data from database2 where collection = ?1")?;
    let mut rows = st.query([collection])?;
    let mut batch = Vec::with_capacity(BATCH);
    while let Some(r) = rows.next()? {
        batch.push((r.get(0)?, r.get(1)?, r.get(2)?));
        if batch.len() == BATCH && !(alive() && push(std::mem::take(&mut batch))) {
            return Ok(false);
        }
    }
    Ok(alive() && push(batch))
}

/// Runs `read` on a thread that feeds batches to `workers` threads running `work`; `sink` gets the results
/// in batch order (so the outcome does not depend on thread timing). Ok(false): stopped early.
fn pipeline<B: Send, O: Send>(
    workers: usize,
    read: impl FnOnce(&mut dyn FnMut(B) -> bool) -> rusqlite::Result<bool> + Send,
    work: impl Fn(B) -> O + Sync,
    mut sink: impl FnMut(O),
) -> rusqlite::Result<bool> {
    let (btx, brx) = std::sync::mpsc::sync_channel::<(usize, B)>(workers * 2);
    let (rtx, rrx) = std::sync::mpsc::channel::<(usize, O)>();
    // only the workers hold the receiver: if they all die the reader's send fails instead of blocking forever
    let (brx, work) = (Arc::new(Mutex::new(brx)), &work);
    std::thread::scope(|s| {
        for _ in 0..workers {
            let (rtx, brx) = (rtx.clone(), brx.clone());
            s.spawn(move || loop {
                let msg = guard(&brx).recv();
                let Ok((seq, b)) = msg else { break };
                if rtx.send((seq, work(b))).is_err() {
                    break;
                }
            });
        }
        drop(rtx);
        drop(brx);
        let reader = s.spawn(move || {
            let mut seq = 0;
            read(&mut |b| {
                seq += 1;
                btx.send((seq - 1, b)).is_ok()
            })
        });
        let (mut pending, mut next) = (std::collections::BTreeMap::new(), 0);
        for (seq, o) in rrx {
            pending.insert(seq, o);
            while let Some(o) = pending.remove(&next) {
                sink(o);
                next += 1;
            }
        }
        reader
            .join()
            .unwrap_or_else(|p| std::panic::resume_unwind(p))
    })
}

/// A title row reduced to its index fields (keys already hashed).
struct Prep {
    row: Row,
    title: [u64; 3],
    /// An empty loose key (punctuation-only title) would match every such title; it is not indexed.
    loose_ok: bool,
}

/// None when `alive` said stop. Location rows are matched to title rows by a sorted (key hash, rowid) list
/// instead of a map of all keys; a hash clash is caught when a lookup compares the location row's key.
fn build(
    db: &Path,
    alive: &(dyn Fn() -> bool + Sync),
    workers: usize,
) -> rusqlite::Result<Option<Index>> {
    let workers = workers.max(1);
    let mut locs: Vec<(u64, i64)> = vec![];
    let done = pipeline(
        workers,
        |push| read_batches(db, LOCATIONS, alive, push),
        |batch: Vec<Raw>| {
            let mut v = vec![];
            for (rowid, key, data) in batch {
                if file_url(&data).is_some() {
                    v.push((hash(&key), rowid));
                }
            }
            v
        },
        |v| locs.extend(v),
    )?;
    if !done {
        return Ok(None);
    }
    locs.sort_unstable();
    let locs_bytes = locs.capacity() * std::mem::size_of::<(u64, i64)>();
    let mut ix = Index {
        rows: vec![],
        by_title: Default::default(),
        peak_bytes: 0,
    };
    let locs = &locs;
    let done = pipeline(
        workers,
        |push| read_batches(db, TITLES, alive, push),
        |batch: Vec<Raw>| -> Vec<Prep> {
            batch
                .into_iter()
                .map(|(title_row, key, data)| {
                    let t = decode(&data);
                    let h = hash(&key);
                    let at = locs.partition_point(|e| e.0 <= h);
                    let loc = (at > 0 && locs[at - 1].0 == h).then(|| locs[at - 1].1);
                    let loose = loose_title(&t.title).0;
                    Prep {
                        row: Row {
                            title_row,
                            loc_row: loc.unwrap_or(0),
                            duration: t.duration.unwrap_or(f32::NAN),
                            artist: [hash(&norm(&t.artist)), hash(&fold(&t.artist))],
                        },
                        title: [hash(&norm(&t.title)), hash(&fold(&t.title)), hash(&loose)],
                        loose_ok: !loose.is_empty(),
                    }
                })
                .collect()
        },
        |preps| {
            for p in preps {
                let i = ix.rows.len() as u32;
                for (k, v) in ix.by_title.iter_mut().enumerate() {
                    if k < 2 || p.loose_ok {
                        v.push((p.title[k], i));
                    }
                }
                ix.rows.push(p.row);
            }
        },
    )?;
    if !done {
        return Ok(None);
    }
    ix.peak_bytes = locs_bytes
        + ix.rows.capacity() * std::mem::size_of::<Row>()
        + ix.by_title.iter().map(|v| v.capacity() * 16).sum::<usize>();
    ix.rows.shrink_to_fit();
    std::thread::scope(|s| {
        for v in &mut ix.by_title {
            s.spawn(move || {
                v.sort_unstable(); // (hash, row) pairs are unique, so the order is total
                v.shrink_to_fit();
            });
        }
    });
    Ok(Some(ix))
}

impl Index {
    fn heap_bytes(&self) -> usize {
        self.rows.len() * std::mem::size_of::<Row>()
            + self.by_title.iter().map(|v| v.len() * 16).sum::<usize>()
    }

    fn lookup(&self, c: &Connection, title: &str, artist: &str, duration: f64, tol: f64) -> Lookup {
        let mut reason = Lookup::NoMatch;
        // exact (NFC, case, whitespace), then accents/quotes/dashes folded, then the loose feat/version-tolerant tier;
        // a tier that finds no unique file lets the next one try, and the last informative reason is reported
        for tier in TIERS {
            if tier == Tier::Loose && reason != Lookup::NoMatch {
                break; // an ambiguous or streaming-only hit is more informative than a looser guess
            }
            let want = tier.key(title, artist);
            if tier == Tier::Loose && want.0.is_empty() {
                continue;
            }
            let (map, h) = (&self.by_title[tier as usize], hash(&want.0));
            let artist_hash = (tier != Tier::Loose && !artist.is_empty()).then(|| hash(&want.1));
            let (mut any, mut paths) = (false, Vec::<PathBuf>::new());
            for &(k, i) in &map[map.partition_point(|e| e.0 < h)..] {
                let row = &self.rows[i as usize];
                if k != h {
                    break;
                }
                let near = (row.duration as f64 - duration).abs() <= tol; // false for NaN
                if !near || artist_hash.is_some_and(|a| row.artist[tier as usize] != a) {
                    continue;
                }
                // verify against the rows as they are now, so a hash collision, a changed row or a reused
                // rowid never matches (it counts as no hit)
                let Some((key, d)) = fetch(c, row.title_row, TITLES) else {
                    continue;
                };
                let t = decode(&d);
                if !t
                    .duration
                    .is_some_and(|d| (d as f64 - duration).abs() <= tol)
                    || !tier.matches(&t, &want, artist.is_empty())
                {
                    continue;
                }
                // streaming rows share metadata with local files but can never be the answer
                let path = if row.loc_row == 0 {
                    None
                } else {
                    let loc = fetch(c, row.loc_row, LOCATIONS).filter(|(k, _)| *k == key);
                    match loc.and_then(|(_, d)| file_url(&d)) {
                        Some(p) => Some(p),
                        None => continue,
                    }
                };
                any = true;
                paths.extend(path);
            }
            if !any {
                continue;
            }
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

    fn index_info(&self) -> Option<IndexInfo> {
        Some(DjayLibrary::index_info(self))
    }

    fn rebuild_index(&self) {
        self.refresh();
    }

    fn stop_index(&self) {
        self.shutdown();
    }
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

    type Item<'a> = (&'a str, &'a str, &'a str, f32, Option<&'a str>);

    /// Items are (uuid, title, artist, duration, file url or None for a streaming item).
    fn make_db(dir: &Path, items: &[Item]) -> PathBuf {
        let p = dir.join("MediaLibrary.db");
        let c = Connection::open(&p).unwrap();
        c.execute(
            "create table database2 (collection text, key text, data blob)",
            [],
        )
        .unwrap();
        add_items(&p, items);
        p
    }

    fn add_items(db: &Path, items: &[Item]) {
        let mut c = Connection::open(db).unwrap();
        let tx = c.transaction().unwrap();
        for (k, title, artist, dur, url) in items {
            let t = tsaf(&[("title", title), ("artist", artist)], Some(*dur), None);
            tx.execute(
                "insert into database2 values ('mediaItemTitleIDs', ?1, ?2)",
                rusqlite::params![k, t],
            )
            .unwrap();
            let (coll, u) = match url {
                Some(u) => ("localMediaItemLocations", u.to_string()),
                None => ("globalMediaItemLocations", "algoriddim:item:7".to_string()),
            };
            tx.execute(
                "insert into database2 values (?1, ?2, ?3)",
                rusqlite::params![coll, k, tsaf(&[], None, Some(&u))],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    struct RefTrack {
        title: String,
        artist: String,
        duration: Option<f32>,
        path: Option<PathBuf>,
    }

    /// The pre-index loader: every row decoded and joined to its path by uuid.
    fn load(db: &Path) -> rusqlite::Result<Vec<RefTrack>> {
        let c = open_ro(db)?;
        let rows = |coll: &str| -> rusqlite::Result<Vec<(String, Vec<u8>)>> {
            c.prepare("select key, data from database2 where collection = ?1")?
                .query_map([coll], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        };
        let paths: std::collections::HashMap<String, PathBuf> = rows(LOCATIONS)?
            .into_iter()
            .filter_map(|(k, d)| Some((k, file_url(&d)?)))
            .collect();
        Ok(rows(TITLES)?
            .into_iter()
            .map(|(k, d)| {
                let t = decode(&d);
                RefTrack {
                    title: t.title,
                    artist: t.artist,
                    duration: t.duration,
                    path: paths.get(&k).cloned(),
                }
            })
            .collect())
    }

    /// A library whose index build has finished.
    fn open(db: impl Into<PathBuf>) -> DjayLibrary {
        let l = DjayLibrary::new(db);
        l.wait_ready();
        l
    }

    /// The pre-index implementation: every row's keys recomputed per query (reference for the differential test).
    fn scan(tracks: &[RefTrack], title: &str, artist: &str, duration: f64, tol: f64) -> Lookup {
        let mut reason = Lookup::NoMatch;
        for tier in TIERS {
            if tier == Tier::Loose && reason != Lookup::NoMatch {
                break;
            }
            let want = tier.key(title, artist);
            let hits: Vec<&RefTrack> = tracks
                .iter()
                .filter(|t| {
                    t.duration
                        .is_some_and(|d| (d as f64 - duration).abs() <= tol)
                })
                .filter(|t| {
                    let have = tier.key(&t.title, &t.artist);
                    if have.0 != want.0 || (tier == Tier::Loose && have.0.is_empty()) {
                        return false;
                    }
                    if artist.is_empty() {
                        return true;
                    }
                    match tier {
                        Tier::Loose => {
                            let (a, b) = (&have.2, &want.2);
                            a.iter().any(|x| b.contains(x))
                                && (a.iter().all(|x| b.contains(x))
                                    || b.iter().all(|x| a.contains(x)))
                        }
                        _ => have.1 == want.1,
                    }
                })
                .collect();
            if hits.is_empty() {
                continue;
            }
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
        let lib = open(&db);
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
        assert_eq!(open(dir.join("absent.db")).resolve("Dup", "A", 100.0), None);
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
        let lib = open(&db);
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
        let lib = open(&amb);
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
        open(db).lookup_detail(q.0, q.1, q.2, 1.0)
    }

    #[test]
    fn forgiving_tiers() {
        let hit = || Lookup::Matched("/m/a.mp3".into());
        let t = "Title (feat. Guest A & Guest B)";
        type Case<'a> = ((&'a str, &'a str, f32), (&'a str, &'a str, f64), bool);
        let cases: &[Case] = &[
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
            let lib = open(make_db(&tmp("mix"), &items));
            assert_eq!(
                lib.lookup_detail("T", "A", 100.0, 1.0),
                Lookup::Matched("/m/a.mp3".into())
            );
        }
        let lib = open(make_db(&tmp("so"), &[stream]));
        assert_eq!(
            lib.lookup_detail("T", "A", 100.0, 1.0),
            Lookup::StreamingOnly
        );
        assert_eq!(lib.lookup_detail("Q", "A", 100.0, 1.0), Lookup::NoMatch);
        let two = [local, ("l2", "T", "A", 100.0, Some("file:///m/b.mp3"))];
        let lib = open(make_db(&tmp("amb"), &two));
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
        open(&db).resolve("T", "A", 10.0);
        assert_eq!(std::fs::read(&db).unwrap(), before);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    /// Tiny deterministic generator (no rand dependency).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize % n
        }
    }

    fn pick<'a>(r: &mut Rng, v: &[&'a str]) -> &'a str {
        v[r.next(v.len())]
    }

    /// Invented names heavy on special characters: accents, curly quotes, dashes, ampersands, brackets, NBSP,
    /// fullwidth, Latin-1, non-Latin scripts and emoji; many pairs differ only by accents, punctuation or case.
    const TITLE_POOL: [&str; 22] = [
        "Caf\u{e9} Ni\u{f1}o",
        "Cafe Nino",
        "CAF\u{c9} NI\u{d1}O",
        "Z\u{fc}rich \u{f8}l",
        "Zurich ol",
        "Gar\u{e7}on \u{e5}ngstr\u{f6}m",
        "H\u{f4}tel",
        "Don't Stop",
        "Don\u{2019}t Stop",
        "Re-Edit",
        "Re\u{2010}Edit",
        "Re\u{2212}Edit",
        "Night \u{2013} Day",
        "Night \u{2014} Day",
        "Night - Day",
        "Rock & Roll",
        "Rock &amp; Roll",
        "Rock \u{ff06} Roll",
        "!!!",
        "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442} \u{3b1}\u{3b2}\u{3b3} \u{4f60}\u{597d}",
        "\u{915}\u{93f} \u{915}\u{940} \u{1f3b5}",
        "Full\u{ff57}idth \u{ff21}\u{ff22}",
    ];

    /// A title or artist drawn from the pools, with random decoration (feat, versions, spacing, case, NFD).
    fn variant(r: &mut Rng, titles: bool) -> String {
        if titles {
            let mut b = pick(r, &TITLE_POOL).to_string();
            if r.next(3) == 0 {
                b = format!("{b} {}", r.next(3));
            }
            match r.next(12) {
                0 => b.to_uppercase(),
                1 => format!("{b} (feat. Guest {})", r.next(3)),
                2 => format!("{b} (Original Mix)"),
                3 => format!("{b} [Radio Edit]"),
                4 => format!("{b} (Extended Mix)"),
                5 => format!("{b} (Live) [feat. \u{e9}mile]"),
                6 => b.replace('\u{e9}', "e\u{301}").replace('\'', "\u{2019}"),
                7 => b.replace(' ', "\u{a0}"),
                8 => b.replace(' ', "  "),
                9 => format!("  {b} "),
                _ => b,
            }
        } else {
            let base = [
                "Ann",
                "B\u{e9}b",
                "Beb",
                "Cy\u{f8}",
                "Dee & Co",
                "\u{41f}\u{435}\u{442}\u{44f}",
                "!!!",
                "",
            ];
            let (a, b) = (pick(r, &base), pick(r, &base));
            match r.next(10) {
                0 => format!("{a} & {b}"),
                1 => format!("{b} and {a}"),
                2 => format!("{a}, {b}"),
                3 => format!("{a} \u{ff06} {b}"),
                4 => format!("{a} &amp; {b}"),
                5 => a.replace('\u{e9}', "e"),
                6 => a.to_uppercase(),
                7 => format!("{a} feat. {b}"),
                _ => a.to_string(),
            }
        }
    }

    /// A query title written differently from the stored one.
    fn variant_of(r: &mut Rng, t: &str) -> String {
        match r.next(8) {
            0 => t.to_lowercase(),
            1 => format!("{t} (Original Mix)"),
            2 => t.replace('\u{e9}', "e"),
            3 => t.replace('\'', "\u{2019}").replace('-', "\u{2010}"),
            4 => t.replace('&', "&amp;"),
            5 => t.replace(' ', "\u{a0}"),
            _ => t.to_string(),
        }
    }

    type Row = (String, String, String, f32, Option<String>);

    fn items(rows: &[Row]) -> Vec<Item<'_>> {
        rows.iter()
            .map(|(k, t, a, d, u)| (&k[..], &t[..], &a[..], *d, u.as_deref()))
            .collect()
    }

    #[test]
    fn indexed_lookup_equals_full_scan() {
        let mut r = Rng(7);
        let rows: Vec<Row> = (0..400)
            .map(|i| {
                let url = (r.next(4) > 0).then(|| format!("file:///m/f{}.mp3", r.next(250)));
                let dur = [100.0, 100.4, 100.9, 101.6, 180.0][r.next(5)];
                (
                    format!("u{i}"),
                    variant(&mut r, true),
                    variant(&mut r, false),
                    dur,
                    url,
                )
            })
            .collect();
        let db = make_db(&tmp("diff"), &items(&rows));
        let lib = open(&db);
        let tracks = load(&db).unwrap();
        let mut seen = [0; 4];
        for q in 0..2500 {
            let (title, artist, dur) = if q % 3 == 0 {
                let d = 100.0 + r.next(8) as f64 * 0.3;
                (variant(&mut r, true), variant(&mut r, false), d)
            } else {
                // mostly queries derived from a stored row, so hits and collisions are common
                let row = &rows[r.next(rows.len())];
                let a = if r.next(5) == 0 {
                    String::new()
                } else {
                    row.2.clone()
                };
                let d = row.3 as f64 + [0.0, 0.5, 1.2][r.next(3)];
                (variant_of(&mut r, &row.1), a, d)
            };
            let tol = [1.0, 0.1][r.next(2)];
            let got = lib.lookup_detail(&title, &artist, dur, tol);
            let want = scan(&tracks, &title, &artist, dur, tol);
            assert_eq!(got, want, "{title:?} {artist:?} {dur}");
            seen[match got {
                Lookup::Matched(_) => 0,
                Lookup::NoMatch => 1,
                Lookup::Ambiguous(_) => 2,
                _ => 3,
            }] += 1;
        }
        assert!(seen.iter().all(|&n| n > 20), "weak coverage: {seen:?}");
    }

    #[test]
    fn building_outcome_and_manual_refresh() {
        let db = make_db(
            &tmp("refresh"),
            &[("u1", "T", "A", 10.0, Some("file:///m/a.mp3"))],
        );
        let lib = open(&db);
        assert_eq!(lib.index_info().entries, 1);
        lib.st.building.store(true, Ordering::SeqCst);
        let kept = guard(&lib.st.index).take();
        assert_eq!(lib.lookup_detail("T", "A", 10.0, 1.0), Lookup::Building);
        lib.st.building.store(false, Ordering::SeqCst);
        *guard(&lib.st.index) = kept;
        assert_eq!(lib.lookup("T", "A", 10.0, 1.0), Some("/m/a.mp3".into()));

        // misses never rebuild by themselves; only an explicit refresh picks up new rows
        add_items(&db, &[("u2", "New", "A", 20.0, Some("file:///m/new.mp3"))]);
        assert_eq!(lib.lookup("New", "A", 20.0, 1.0), None);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(lib.lookup("New", "A", 20.0, 1.0), None);
        lib.refresh();
        lib.refresh(); // coalesced
        assert_eq!(lib.lookup("T", "A", 10.0, 1.0), Some("/m/a.mp3".into())); // old index still serves
        lib.wait_ready();
        assert_eq!(lib.lookup("New", "A", 20.0, 1.0), Some("/m/new.mp3".into()));
        assert_eq!(lib.index_info().entries, 2);
    }

    fn sql(db: &Path, sql: &str) {
        Connection::open(db).unwrap().execute_batch(sql).unwrap();
    }

    fn insert_raw(db: &Path, coll: &str, key: &str, title: Option<&str>, url: Option<&str>) {
        let blob = match title {
            Some(t) => tsaf(&[("title", t), ("artist", "A")], Some(10.0), None),
            None => tsaf(&[], None, url),
        };
        Connection::open(db)
            .unwrap()
            .execute(
                "insert into database2 values (?1, ?2, ?3)",
                rusqlite::params![coll, key, blob],
            )
            .unwrap();
    }

    #[test]
    fn reused_or_moved_rowids_never_give_another_tracks_path() {
        let two = [
            ("u1", "One", "A", 10.0, Some("file:///m/one.mp3")),
            ("u2", "Two", "A", 10.0, Some("file:///m/two.mp3")),
        ];
        // rowids: u1 title 1, u1 location 2, u2 title 3, u2 location 4 (the helper's table has no rowid alias)
        let hit = |lib: &DjayLibrary, t| lib.lookup_detail(t, "A", 10.0, 1.0);
        let fresh = |name| {
            let db = make_db(&tmp(name), &two);
            (open(&db), db)
        };
        let (lib, db) = fresh("reuse-loc");
        assert_eq!(hit(&lib, "Two"), Lookup::Matched("/m/two.mp3".into()));
        sql(&db, "delete from database2 where rowid = 4");
        insert_raw(&db, LOCATIONS, "other", None, Some("file:///m/other.mp3"));
        assert_eq!(hit(&lib, "Two"), Lookup::NoMatch); // rowid 4 is now another key's location
        assert_eq!(hit(&lib, "One"), Lookup::Matched("/m/one.mp3".into()));

        let (lib, db) = fresh("wrong-collection");
        sql(
            &db,
            "update database2 set collection = 'globalMediaItemLocations' where rowid = 2",
        );
        assert_eq!(hit(&lib, "One"), Lookup::NoMatch);

        let (lib, db) = fresh("reuse-title");
        sql(&db, "delete from database2 where rowid in (3, 4)");
        insert_raw(&db, TITLES, "other", Some("Two"), None); // same tags, another uuid, rowid 3
        insert_raw(&db, LOCATIONS, "u2", None, Some("file:///m/moved.mp3")); // rowid 4
        assert_eq!(hit(&lib, "Two"), Lookup::NoMatch);

        let (lib, db) = fresh("title-changed");
        sql(&db, "delete from database2 where rowid in (3, 4)");
        insert_raw(&db, TITLES, "u2", Some("Different"), None);
        assert_eq!(hit(&lib, "Two"), Lookup::NoMatch);
        assert_eq!(hit(&lib, "Different"), Lookup::NoMatch); // not indexed until a refresh
        lib.refresh();
        lib.wait_ready();
        assert_eq!(hit(&lib, "Different"), Lookup::StreamingOnly);
    }

    /// Runs `f` on a thread and fails the test if it does not finish (a hang is the bug under test).
    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(20)).expect("hung")
    }

    #[test]
    fn default_workers_is_half_the_cores_clamped() {
        let got: Vec<usize> = [1, 2, 3, 4, 8, 12, 64].map(workers_for).into();
        assert_eq!(got, [1, 1, 1, 2, 4, 4, 4]);
        assert!((1..=4).contains(&default_workers()));
    }

    #[test]
    fn a_pipeline_with_dead_workers_or_a_dead_reader_ends_instead_of_hanging() {
        let all_workers_panic = within(|| {
            std::panic::catch_unwind(|| {
                pipeline(
                    2,
                    |push| {
                        for i in 0..1000usize {
                            if !push(i) {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    },
                    |_: usize| -> usize { panic!("injected worker panic") },
                    |_| {},
                )
            })
            .is_err()
        });
        assert!(all_workers_panic, "a worker panic fails the build");
        let reader_panics = within(|| {
            std::panic::catch_unwind(|| {
                pipeline(
                    2,
                    |_push| -> rusqlite::Result<bool> { panic!("injected reader panic") },
                    |b: usize| b,
                    |_| {},
                )
            })
            .is_err()
        });
        assert!(
            reader_panics,
            "a reader panic is a failure, not a silent stop"
        );
    }

    #[test]
    fn a_failed_or_panicking_build_clears_building_and_is_flagged() {
        let st = Arc::new(State::default());
        let weak = Arc::downgrade(&st);
        st.building.store(true, Ordering::SeqCst);
        assert!(run_with(&weak, |_| panic!("injected")));
        assert!(!st.building.load(Ordering::SeqCst) && st.failed.load(Ordering::SeqCst));
        st.building.store(true, Ordering::SeqCst);
        st.failed.store(false, Ordering::SeqCst);
        assert!(run_with(&weak, |_| Err(rusqlite::Error::InvalidQuery)));
        assert!(!st.building.load(Ordering::SeqCst) && st.failed.load(Ordering::SeqCst));
        st.building.store(true, Ordering::SeqCst);
        assert!(run_with(&weak, |_| Ok(None))); // stopped: not a failure
        assert!(!st.building.load(Ordering::SeqCst));
    }

    fn big_db(name: &str) -> PathBuf {
        let rows: Vec<Row> = (0..30_000)
            .map(|i| (format!("u{i}"), format!("T{i}"), "A".into(), 10.0, None))
            .collect();
        make_db(&tmp(name), &items(&rows))
    }

    #[test]
    fn shutdown_joins_the_build_and_refresh_then_does_nothing() {
        let lib = DjayLibrary::new(big_db("shutdown"));
        lib.shutdown();
        assert!(!lib.index_info().building && guard(&lib.st.thread).is_none());
        lib.refresh();
        assert!(!lib.index_info().building, "no build starts after shutdown");
    }

    #[test]
    fn shutdown_during_a_manual_rebuild_keeps_the_old_index() {
        let db = big_db("shutdown-rebuild");
        let lib = open(&db);
        assert_eq!(lib.index_info().entries, 30_000);
        lib.refresh();
        lib.shutdown();
        assert!(!lib.index_info().building);
        assert_eq!(lib.index_info().entries, 30_000);
        assert_eq!(
            lib.lookup_detail("T5", "A", 10.0, 1.0),
            Lookup::StreamingOnly
        );
    }

    #[test]
    fn missing_or_unreadable_db_is_a_definite_no_match() {
        let dir = tmp("nodb");
        let junk = dir.join("junk.db");
        std::fs::write(&junk, b"not a database at all, just text").unwrap();
        for db in [dir.join("absent.db"), junk] {
            let lib = open(&db);
            assert!(!lib.index_info().building && lib.index_info().failed);
            assert_eq!(lib.lookup_detail("T", "A", 1.0, 1.0), Lookup::NoMatch);
        }
    }

    #[test]
    fn abandoned_builds_stop() {
        let rows: Vec<Row> = (0..5000)
            .map(|i| (format!("u{i}"), format!("T{i}"), "A".into(), 10.0, None))
            .collect();
        let db = make_db(&tmp("abandon"), &items(&rows));
        // the library is already gone when its build thread starts
        let weak = Arc::downgrade(&Arc::new(State::default()));
        assert!(!run_build(&weak, &db, 2));
        // a stop request mid-read ends the read without reaching the end of the table
        let mut pushed = 0;
        let n = std::sync::atomic::AtomicUsize::new(0);
        let stop_after_two = || n.fetch_add(1, Ordering::SeqCst) < 2;
        let done = read_batches(&db, TITLES, &stop_after_two, &mut |b| {
            pushed += b.len();
            true
        })
        .unwrap();
        assert!(!done && pushed <= 2 * BATCH, "{done} {pushed}");
    }

    #[test]
    fn parallel_build_equals_serial_build() {
        let mut r = Rng(3);
        let rows: Vec<Row> = (0..3500)
            .map(|i| {
                let url = (r.next(3) > 0).then(|| format!("file:///m/f{}.mp3", r.next(2000)));
                (
                    format!("u{i}"),
                    variant(&mut r, true),
                    variant(&mut r, false),
                    100.0 + r.next(5) as f32,
                    url,
                )
            })
            .collect();
        let db = make_db(&tmp("par"), &items(&rows));
        let b = |w| build(&db, &|| true, w).unwrap().unwrap();
        let (one, four) = (b(1), b(4));
        assert_eq!(one.rows.len(), 3500);
        assert_eq!(one.by_title, four.by_title);
        for (x, y) in one.rows.iter().zip(&four.rows) {
            assert_eq!(
                (x.title_row, x.loc_row, x.artist),
                (y.title_row, y.loc_row, y.artist)
            );
            assert_eq!(x.duration.to_bits(), y.duration.to_bits());
        }
    }

    /// `cargo test -p bridge --release bench_large_libraries -- --ignored --nocapture`; synthetic data only.
    #[test]
    #[ignore]
    fn bench_large_libraries() {
        fn rss_kb() -> u64 {
            let out = std::process::Command::new("ps")
                .args(["-o", "rss=", "-p", &std::process::id().to_string()])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse()
                .unwrap_or(0)
        }
        let n_workers = default_workers();
        for n in [1_000usize, 50_000, 200_000, 500_000, 1_000_000] {
            let rows: Vec<Row> = (0..n)
                .map(|i| {
                    // a quarter of the titles carry accents/punctuation; neighbours differ only by those
                    let feat = if i % 7 == 0 { " (feat. Guest)" } else { "" };
                    let special = [
                        "",
                        "",
                        "\u{e9}\u{f1}\u{fc}",
                        "\u{2019}s \u{2013} &amp; \u{4f60}\u{597d}",
                    ][i % 4];
                    (
                        format!("u{i}"),
                        format!("Track {:06}{special}{feat}", i / 2),
                        format!("Artist {:03}\u{f8}", i % 997),
                        100.0 + (i % 300) as f32,
                        Some(format!("file:///m/f{i}.mp3")),
                    )
                })
                .collect();
            let db = make_db(&tmp(&format!("bench{n}")), &items(&rows));
            let times = |w: usize| -> Vec<String> {
                (0..3)
                    .map(|_| {
                        let t0 = Instant::now();
                        build(&db, &|| true, w).unwrap().unwrap();
                        format!("{:.2?}", t0.elapsed())
                    })
                    .collect()
            };
            println!(
                "rows {n:>7}: build 1 thread {:?}  {n_workers} threads {:?}",
                times(1),
                times(n_workers)
            );
            let q = |i: usize| {
                let r = &rows[i * 7919 % n];
                let title = if i.is_multiple_of(2) {
                    r.1.clone()
                } else {
                    format!("Missing {i}")
                };
                (title, r.2.clone(), r.3 as f64)
            };
            let rss0 = rss_kb();
            let lib = open(&db);
            let rss1 = rss_kb();
            let t0 = Instant::now();
            for i in 0..10_000 {
                let (t, a, d) = q(i);
                lib.lookup_detail(&t, &a, d, 1.0);
            }
            let idx_t = t0.elapsed() / 10_000;
            let reps: u32 = if n >= 500_000 { 2 } else { 5 };
            let t0 = Instant::now();
            for i in 0..reps as usize {
                let (t, a, d) = q(i);
                scan(&load(&db).unwrap(), &t, &a, d, 1.0);
            }
            let scan_t = t0.elapsed() / reps;
            let ix = guard(&lib.st.index).clone().unwrap();
            println!(
                "              indexed lookup {idx_t:.2?}  old per-lookup scan {scan_t:.2?}  index {} KiB, build peak of the arrays {} KiB, rss +{} MB",
                ix.heap_bytes() / 1024,
                ix.peak_bytes / 1024,
                rss1.saturating_sub(rss0) / 1024
            );
            let _ = std::fs::remove_dir_all(db.parent().unwrap());
        }
    }
}
