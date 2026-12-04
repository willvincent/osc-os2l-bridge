#!/usr/bin/env python3
"""Read-only dump / lookup of djay Pro's media library (title+artist+duration -> file path).

DB: ~/Music/djay/djay Media Library.djayMediaLibrary/MediaLibrary.db (YapDatabase), opened with
sqlite3 URI mode=ro (works while djay is running). Table database2(collection, key, data, ...).

Reverse-engineered 'TSAF' blob format (only what we need):
  - Header "TSAF" + a few binary bytes, then a token stream. Values come BEFORE their key name:
    string value = 0x08 <utf8> 0x00, then key = 0x08 <name> 0x00  (e.g. "...Ray Parker Jr.\\0" "\\x08artist\\0").
  - duration: tag 0x13 (sometimes a 0x00 pad) then little-endian float32 seconds, then "\\x08duration\\0".
    We take the 4 bytes just before the key (0x43759a70 -> ~245.6 for Ghostbusters).
  - Each record's DB `key` == its `uuid` field. Join key across collections = that uuid
    (mediaItemTitleIDs = title/artist/duration/isrc; localMediaItemLocations = same + sourceURIs;
    mediaItemAnalyzedData/UserData = bpm, playcount etc, unused here).
  - File path: sourceURIs holds a percent-encoded file:// URL string (0x08 file://... 0x00); the same
    blob also has a macOS 'book' bookmark (ignored). Streaming items (globalMediaItemLocations) have
    algoriddim:item:N URIs instead -> no path.
"""
import argparse, os, re, sqlite3, struct
from urllib.parse import quote, unquote, urlparse

DB = os.path.expanduser("~/Music/djay/djay Media Library.djayMediaLibrary/MediaLibrary.db")
FIELD = re.compile(rb"\x08([^\x00]*)\x00\x08(title|artist|album|isrc)\x00")
DUR = re.compile(rb"(.{4})\x08duration\x00", re.S)
URL = re.compile(rb"\x08(file://[^\x00]*)\x00")


def load(db=DB):
    c = sqlite3.connect(f"file:{quote(db)}?mode=ro", uri=True)
    paths = {}
    for k, d in c.execute("select key,data from database2 where collection='localMediaItemLocations'"):
        m = URL.search(d)  # shortcut: first file:// URL only, multi-source items ignored
        if m:
            paths[k] = unquote(urlparse(m.group(1).decode()).path)
    tracks = []
    for k, d in c.execute("select key,data from database2 where collection='mediaItemTitleIDs'"):
        f = {n.decode(): v.decode("utf8", "replace") for v, n in FIELD.findall(d)}
        m = DUR.search(d)
        tracks.append(dict(uuid=k, title=f.get("title", ""), artist=f.get("artist", ""), album=f.get("album", ""),
                           duration=struct.unpack("<f", m.group(1))[0] if m else None, path=paths.get(k)))
    # shortcut: locations absent from mediaItemTitleIDs are ignored, assumed never to happen
    return tracks, c.execute("select count(*) from database2").fetchone()[0]


def find(tracks, title, artist=None, duration=None, tol=1.0):
    n = lambda s: re.sub(r"\s+", " ", s).strip().casefold()
    hits = [t for t in tracks if n(t["title"]) == n(title) and (not artist or n(t["artist"]) == n(artist))]
    if duration is not None:
        hits = [t for t in hits if t["duration"] is not None and abs(t["duration"] - duration) <= tol]
        hits.sort(key=lambda t: abs(t["duration"] - duration))
    return hits


def row(t):
    d = "?" if t["duration"] is None else f"{t['duration']:.2f}"
    return f"{t['title']} | {t['artist']} | {d} | {t['path'] or '-'}"


def grep(tracks, sub):
    """Lines for rows whose title or artist contains `sub` (case-insensitive). repr() shows NBSP, odd dashes and
    double spaces; only the file's basename is shown, so the output is safe to send."""
    s = sub.casefold()
    hits = [t for t in tracks if s in t["title"].casefold() or s in t["artist"].casefold()]
    out = []
    for t in hits:
        dur = "?" if t["duration"] is None else format(t["duration"], ".3f")
        where = f"local {os.path.basename(t['path'])!r}" if t["path"] else "streaming"
        out.append(f"title={t['title']!r} artist={t['artist']!r} duration={dur} {where}")
    out.append(f"# {len(hits)} rows, {len({t['path'] for t in hits if t['path']})} distinct paths")
    return out


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--find"); ap.add_argument("--grep", metavar="SUBSTR"); ap.add_argument("--artist"); ap.add_argument("--duration", type=float)
    ap.add_argument("--tolerance", type=float, default=1.0); ap.add_argument("--db", default=DB)
    a = ap.parse_args()
    if a.grep == "":
        ap.error("--grep needs a non-empty substring (use no option to list everything)")
    tracks, rows = load(a.db)
    if a.grep is not None:
        print("\n".join(grep(tracks, a.grep)))
    elif not a.find:
        print("title | artist | duration | path")
        for t in sorted(tracks, key=lambda t: (t["artist"].casefold(), t["title"].casefold())):
            print(row(t))
        print(f"# {len(tracks)} tracks from {rows} rows, {sum(bool(t['path']) for t in tracks)} with file path")
    else:
        hits = find(tracks, a.find, a.artist, a.duration, a.tolerance)
        for i, t in enumerate(hits, 1):
            print(f"{i}. {row(t)}")
        if not hits:
            print("no match")
        elif len(hits) > 1:
            print(f"AMBIGUOUS: {len(hits)} tracks tie on title+artist within tolerance")
