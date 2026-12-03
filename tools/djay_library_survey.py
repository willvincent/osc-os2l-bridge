#!/usr/bin/env python3
"""Anonymous, counts-only survey of how djay stores file locations (for bug reports).

Reads djay's MediaLibrary.db (a copy in a temp dir, so it is safe while djay runs) and prints only
counts: no titles, artists, paths or volume names. See tools/djay_library_dump.py for the database
format. Run: python3 tools/djay_library_survey.py   (options: --json, --db PATH, --self-test)
"""
import argparse, collections, datetime, glob, json, os, platform, plistlib, re, shutil, sqlite3, sys, tempfile
from urllib.parse import unquote_to_bytes

VERSION = "1"
NOTE = "This report contains counts only: no titles, artists, paths or volume names."
DB = os.path.expanduser("~/Music/djay/djay Media Library.djayMediaLibrary/MediaLibrary.db")
URL = re.compile(rb"\x08(file://[^\x00]*)\x00")
EXTS = {"mp3", "m4a", "mp4", "flac", "wav", "aiff", "aif", "aac", "ogg", "alac", "m4v", "mov"}
# (label, regex on the raw URL bytes)
FLAGS = [
    ("percent escape", rb"%"), ("%27 (apostrophe)", rb"%27"), ("raw apostrophe", rb"'"),
    ("%26 or raw &", rb"%26|&"), ("%25", rb"%25"), ("raw # or ?", rb"[#?]"), ("plus", rb"\+"),
    ("raw non-ASCII", rb"[\x80-\xff]"), ("percent-encoded non-ASCII", rb"(?i)%(?:c[3-9a-f]|d.|e.)"),
    ("combining mark (likely NFD)", rb"(?i)%cc%8|%cd%"),
]
PREFIXES = [("/Volumes", ("/Volumes/",)), ("/Users", ("/Users/",)),
            ("/Applications|/System|/private", ("/Applications/", "/System/", "/private/")), ("/Library", ("/Library/",))]


def prefix_class(path):
    if not path.startswith(b"/"):
        return "relative"
    p = path.decode("latin-1")
    return next((n for n, ps in PREFIXES if p.startswith(ps)), "other absolute")


def survey(db):
    """Count-only statistics for the locations table of a database file."""
    C = collections.Counter
    r = dict(total=0, with_file_url=0, without_file_url=0, no_url_blobs=C(), host=C(), prefix=C(), flags=C(),
             multiple_urls=0, extensions=C(), exists=0, missing=0, exists_external=0)
    with tempfile.TemporaryDirectory() as tmp:  # copy (with WAL) so djay's own files are never opened
        for sfx in ("", "-wal", "-shm"):
            if os.path.exists(db + sfx):
                shutil.copy(db + sfx, os.path.join(tmp, "m.db" + sfx))
        con = sqlite3.connect(os.path.join(tmp, "m.db"))
        rows = con.execute("select data from database2 where collection='localMediaItemLocations'").fetchall()
        con.close()
    for (d,) in rows:
        d = bytes(d)
        r["total"] += 1
        urls = URL.findall(d)
        if not urls:
            r["without_file_url"] += 1
            magic = "book" if d[:4] == b"book" else "bplist" if b"bplist" in d else "none"
            r["no_url_blobs"][f"length {len(d).bit_length()}-bit bucket, first 4 bytes {d[:4].hex()}, magic {magic}, "
                              f"contains 'bookmark' {b'bookmark' in d}"] += 1
            continue
        r["with_file_url"] += 1
        r["multiple_urls"] += len(urls) > 1
        u = urls[0]
        rest = u[len(b"file://"):]
        r["host"]["file:///" if rest.startswith(b"/") else "file://localhost/" if rest.startswith(b"localhost/") else "other host"] += 1
        path = rest[rest.find(b"/"):] if b"/" in rest else b"relative"
        for label, rx in FLAGS:
            r["flags"][label] += bool(re.search(rx, u))
        raw = unquote_to_bytes(path)
        try:
            raw.decode("utf-8")
        except UnicodeDecodeError:
            r["flags"]["invalid UTF-8 after decoding"] += 1
        r["flags"]["en/em dash"] += bool(re.search(b"\xe2\x80[\x93\x94]", raw))
        r["prefix"][prefix_class(raw)] += 1
        ext = os.path.splitext(raw)[1][1:].decode("latin-1").lower()
        r["extensions"][ext if ext in EXTS else "other"] += 1
        p = os.fsdecode(raw)
        if os.path.exists(p):
            r["exists"] += 1
            r["exists_external"] += os.path.realpath(p).startswith("/Volumes/")
        else:
            r["missing"] += 1
    return {k: dict(sorted(v.items())) if isinstance(v, C) else v for k, v in r.items()}


def header(db):
    st = os.stat(db)
    h = dict(script_version=VERSION, python=platform.python_version(), macos=platform.mac_ver()[0],
             db_size_bytes=st.st_size, db_mtime_date=datetime.date.fromtimestamp(st.st_mtime).isoformat())
    for plist in glob.glob("/Applications/djay*.app/Contents/Info.plist"):
        try:
            with open(plist, "rb") as f:
                h["djay_version"] = plistlib.load(f)["CFBundleShortVersionString"]
            break
        except Exception:
            pass
    return h


def text(rep, indent=""):
    out = []
    for k, v in rep.items():
        if isinstance(v, dict):
            out += [f"{indent}{k}:"] + text(v, indent + "  ")
        else:
            out.append(f"{indent}{k}: {v}")
    return out


def render(db, as_json=False):
    rep = dict(header=header(db), survey=survey(db))
    return json.dumps(rep, indent=2) if as_json else "\n".join([NOTE, *text(rep), NOTE])


def self_test():
    with tempfile.TemporaryDirectory() as tmp:
        real = os.path.join(tmp, "real_synthetic.mp3")
        open(real, "w").close()
        blobs = {
            "plain": b"TSAF\x01\x02\x03\x08file://" + real.replace("%", "%25").encode() + b"\x00\x08sourceURIs\x00",
            "bookmark": b"book\x00\x00\x00\x00\x00mark\x00bookmarkSYNTH",
            "nfd": b"\x08file:///Users/synth/Cafe%CC%81%20SynthTitle.m4a\x00",
            "apos": b"\x08file:///Users/synth/Don%27t%20SynthStop.flac\x00",
            "raw apos": b"\x08file:///Users/synth/It's.wav\x00",
            "plus": b"\x08file:///Users/synth/a+b.mp3\x00\x08file:///Users/synth/second.mp3\x00",
            "volume": b"\x08file://localhost/Volumes/SynthDrive%20X/Dj%20Set/t.aiff\x00",
            "weird": b"\x08file:///Library/x%FF%E2%80%93.xyz\x00",
        }
        db = os.path.join(tmp, "MediaLibrary.db")
        c = sqlite3.connect(db)
        c.execute("create table database2 (collection text, key text, data blob)")
        c.executemany("insert into database2 values ('localMediaItemLocations', ?, ?)", blobs.items())
        c.execute("insert into database2 values ('mediaItemTitleIDs', 'k', ?)", (b"\x08SynthTitle\x00\x08title\x00",))
        c.commit()
        c.close()
        r = survey(db)
        f = r["flags"]
        assert (r["total"], r["with_file_url"], r["without_file_url"], r["multiple_urls"]) == (8, 7, 1, 1), r
        assert list(r["no_url_blobs"]) == ["length 5-bit bucket, first 4 bytes 626f6f6b, magic book, contains 'bookmark' True"], r
        assert r["host"] == {"file://localhost/": 1, "file:///": 6}, r
        assert r["prefix"] == {"/Library": 1, "/Users": 4, "/Volumes": 1, "other absolute": 1}, r
        assert (f["%27 (apostrophe)"], f["raw apostrophe"], f["plus"], f["combining mark (likely NFD)"]) == (1, 1, 1, 1), f
        assert (f["percent-encoded non-ASCII"], f["invalid UTF-8 after decoding"], f["en/em dash"], f["%25"]) == (2, 1, 1, 0), f
        assert r["extensions"] == {"aiff": 1, "flac": 1, "m4a": 1, "mp3": 2, "other": 1, "wav": 1}, r
        assert (r["exists"], r["missing"], r["exists_external"]) == (1, 6, 0), r
        for out in (render(db), render(db, True)):
            for secret in ("Synth", "Cafe", "Dj", "real_", "It's", os.path.basename(tmp)):
                assert secret not in out, secret
        assert render(db).startswith(NOTE) and render(db).endswith(NOTE)
        print(render(db))
    print("self-test ok")


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--db", default=DB, help="path to MediaLibrary.db")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--self-test", action="store_true")
    a = ap.parse_args()
    if a.self_test:
        return self_test()
    try:
        print(render(a.db, a.json))
    except Exception:  # never echo exception text: it could contain file names
        sys.exit("error: could not find or read the djay database")


if __name__ == "__main__":
    main()
