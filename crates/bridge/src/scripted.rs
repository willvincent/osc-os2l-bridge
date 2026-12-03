//! Reads the `SOUNDSWITCH_ID` tag SoundSwitch writes into files that have a script. A real (non-empty, non-nil)
//! value means the track is scripted (a heuristic, not a documented API), and SoundSwitch asks for the value
//! itself over OS2L. Tags are read without decoding any audio.

use lofty::config::ParseOptions;
use lofty::file::FileType;
use lofty::flac::FlacFile;
use lofty::id3::v2::{Frame, Id3v2Tag};
use lofty::iff::{aiff::AiffFile, wav::WavFile};
use lofty::mp4::{AtomData, AtomIdent, Mp4File};
use lofty::mpeg::MpegFile;
use lofty::ogg::tag::VorbisComments;
use lofty::ogg::{OpusFile, VorbisFile};
use lofty::prelude::AudioFile;
use lofty::probe::Probe;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

const TAG: &str = "SOUNDSWITCH_ID";
/// What VirtualDJ answers for a loaded track without the tag.
pub const NIL_ID: &str = "{00000000-0000-0000-0000-000000000000}";

fn id3(t: Option<&Id3v2Tag>) -> Option<String> {
    t?.into_iter().find_map(|f| match f {
        Frame::UserText(x) if x.description.eq_ignore_ascii_case(TAG) => non_empty(&x.content),
        _ => None,
    })
}

fn vorbis(t: &VorbisComments) -> Option<String> {
    non_empty(t.get(TAG)?)
}

/// The trimmed value, verbatim otherwise (braces and case kept); empty and nil ids count as no tag.
fn non_empty(s: &str) -> Option<String> {
    Some(s.trim().to_string()).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(NIL_ID))
}

/// The file's `SOUNDSWITCH_ID` tag value as stored (trimmed); empty for unreadable or untagged files.
/// MP3/AIFF/WAV/FLAC: ID3v2 TXXX; FLAC/Ogg/Opus: Vorbis comment; MP4: freeform atom (any namespace).
pub fn read_id(path: &Path) -> String {
    let Ok(Some(ty)) = Probe::open(path)
        .map_err(|_| ())
        .and_then(|p| p.guess_file_type().map_err(|_| ()))
        .map(|p| p.file_type())
    else {
        return String::new();
    };
    let Ok(f) = File::open(path) else {
        return String::new();
    };
    let r = &mut BufReader::new(f);
    let o = ParseOptions::new().read_properties(false);
    let id = match ty {
        FileType::Mpeg => MpegFile::read_from(r, o).ok().and_then(|f| id3(f.id3v2())),
        FileType::Aiff => AiffFile::read_from(r, o).ok().and_then(|f| id3(f.id3v2())),
        FileType::Wav => WavFile::read_from(r, o).ok().and_then(|f| id3(f.id3v2())),
        FileType::Flac => FlacFile::read_from(r, o)
            .ok()
            .and_then(|f| id3(f.id3v2()).or_else(|| f.vorbis_comments().and_then(vorbis))),
        FileType::Vorbis => VorbisFile::read_from(r, o)
            .ok()
            .and_then(|f| vorbis(f.vorbis_comments())),
        FileType::Opus => OpusFile::read_from(r, o)
            .ok()
            .and_then(|f| vorbis(f.vorbis_comments())),
        // freeform atom `----:com.soundswitch.soundswitch:soundswitch_id` (any namespace, any case)
        FileType::Mp4 => Mp4File::read_from(r, o).ok().and_then(|f| {
            f.ilst()?.into_iter().find_map(|a| {
                if !matches!(a.ident(), AtomIdent::Freeform { name, .. } if name.eq_ignore_ascii_case(TAG)) {
                    return None;
                }
                a.data().find_map(|d| match d {
                    AtomData::UTF8(s) | AtomData::UTF16(s) => non_empty(s),
                    _ => None,
                })
            })
        }),
        _ => None,
    };
    id.unwrap_or_default()
}

/// `read_id` per path, re-read when the file's modification time changes.
#[derive(Default)]
pub struct Cache(Mutex<HashMap<PathBuf, (SystemTime, String)>>);

impl Cache {
    pub fn id(&self, path: &str) -> String {
        let path = Path::new(path);
        let Ok(mtime) = std::fs::metadata(path).and_then(|m| m.modified()) else {
            return String::new();
        };
        if let Some((t, v)) = self.0.lock().unwrap_or_else(|e| e.into_inner()).get(path) {
            if *t == mtime {
                return v.clone();
            }
        }
        let v = read_id(path); // outside the lock: tag reads touch the disk
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.into(), (mtime, v.clone()));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal MP3: an ID3v2.3 tag holding one TXXX frame, then one MPEG frame so the file probes as MP3.
    fn mp3(desc: &str, value: &str) -> Vec<u8> {
        let mut body = vec![0u8]; // ISO-8859-1
        body.extend(desc.as_bytes());
        body.push(0);
        body.extend(value.as_bytes());
        let mut frame = b"TXXX".to_vec();
        frame.extend((body.len() as u32).to_be_bytes());
        frame.extend([0, 0]);
        frame.extend(&body);
        let n = frame.len();
        let mut f = b"ID3\x03\x00\x00".to_vec();
        f.extend([
            (n >> 21) as u8 & 0x7f,
            (n >> 14) as u8 & 0x7f,
            (n >> 7) as u8 & 0x7f,
            n as u8 & 0x7f,
        ]);
        f.extend(frame);
        f.extend([0xFF, 0xFB, 0x90, 0x00]);
        f.extend(vec![0u8; 413]); // MPEG1 L3 128 kbps 44.1 kHz frame = 417 bytes
        f
    }

    fn write(name: &str, bytes: &[u8]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("scripted-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    /// A minimal M4A: ftyp + moov/udta/meta/ilst holding one freeform atom `----:<mean>:<name>`.
    fn m4a(mean: &str, name: &str, value: &str) -> Vec<u8> {
        fn atom(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut a = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            a.extend(ty);
            a.extend(body);
            a
        }
        let text = |ty: &[u8; 4], s: &str| atom(ty, &[&[0u8; 4][..], s.as_bytes()].concat());
        let data = atom(
            b"data",
            &[&[0, 0, 0, 1, 0, 0, 0, 0][..], value.as_bytes()].concat(),
        );
        let free = atom(
            b"----",
            &[text(b"mean", mean), text(b"name", name), data].concat(),
        );
        let meta = atom(b"meta", &[&[0u8; 4][..], &atom(b"ilst", &free)].concat());
        let mut f = atom(b"ftyp", b"M4A \0\0\0\0M4A ");
        f.extend(atom(b"moov", &atom(b"udta", &meta)));
        f
    }

    #[test]
    fn reads_the_tag_value_verbatim_and_case_insensitively() {
        let id = "{B71EC92A-4AFB-4372-B145-9200CFAD085A}";
        assert_eq!(read_id(&write("a.mp3", &mp3("SOUNDSWITCH_ID", id))), id);
        assert_eq!(read_id(&write("b.mp3", &mp3("soundswitch_id", id))), id);
        assert_eq!(
            read_id(&write("i.mp3", &mp3("SOUNDSWITCH_ID", " {ab-12} "))),
            "{ab-12}"
        );
        assert_eq!(read_id(&write("c.mp3", &mp3("SOUNDSWITCH_ID", ""))), "");
        assert_eq!(read_id(&write("d.mp3", &mp3("OTHER", id))), "");
        // the nil id is the bridge's own "no tag" answer: a tag holding it is not a script
        assert_eq!(read_id(&write("n.mp3", &mp3("SOUNDSWITCH_ID", NIL_ID))), "");
    }

    #[test]
    fn reads_the_soundswitch_m4a_atom() {
        let id = "{B71EC92A-4AFB-4372-B145-9200CFAD085A}";
        let p = write(
            "a.m4a",
            &m4a("com.soundswitch.soundswitch", "soundswitch_id", id),
        );
        assert_eq!(read_id(&p), id);
        assert_eq!(read_id(&write("b.m4a", &m4a("com.x", "other", id))), "");
        // an audio MP4 named .mp4, in a path with a space and an apostrophe, is read by content
        let p = write(
            "it's a track.mp4",
            &m4a("com.soundswitch.soundswitch", "soundswitch_id", id),
        );
        assert_eq!(Cache::default().id(p.to_str().unwrap()), id);
    }

    #[test]
    fn absent_corrupt_or_missing_files_have_no_id() {
        assert_eq!(read_id(&write("e.mp3", b"")), "");
        assert_eq!(
            read_id(&write("f.mp3", b"ID3\x03\x00\x00\x00\x00\x00\x7fgarbage")),
            ""
        );
        assert_eq!(read_id(&write("g.m4a", &[0xFF; 64])), "");
        assert_eq!(read_id(Path::new("/nonexistent/x.mp3")), "");
        assert_eq!(Cache::default().id("/nonexistent/x.mp3"), "");
    }

    #[test]
    fn cache_rereads_when_the_file_changes() {
        let c = Cache::default();
        let p = write("h.mp3", &mp3("OTHER", "x"));
        let s = p.to_str().unwrap();
        assert_eq!(c.id(s), "");
        // Same mtime: the cached answer wins even though the content changed.
        let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::fs::write(&p, mp3("SOUNDSWITCH_ID", "x")).unwrap();
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(mtime).unwrap();
        assert_eq!(c.id(s), "", "cached while mtime is unchanged");
        f.set_modified(mtime + std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(c.id(s), "x", "re-read after the mtime moved");
    }
}
