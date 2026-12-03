//! Detects SoundSwitch-scripted tracks: SoundSwitch writes a `SOUNDSWITCH_ID` tag into files that have a script.
//! A heuristic on that tag, not a documented API. Tags are read without decoding any audio.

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

fn id3(t: Option<&Id3v2Tag>) -> bool {
    t.is_some_and(|t| {
        t.into_iter().any(|f| {
            matches!(f, Frame::UserText(x) if x.description.eq_ignore_ascii_case(TAG) && !x.content.trim().is_empty())
        })
    })
}

fn vorbis(t: &VorbisComments) -> bool {
    t.get(TAG).is_some_and(|v| !v.trim().is_empty())
}

/// True if the file has a non-empty `SOUNDSWITCH_ID` tag; unreadable or untagged files are "not scripted".
/// MP3/AIFF/WAV/FLAC: ID3v2 TXXX; FLAC/Ogg/Opus: Vorbis comment; MP4: freeform atom (any namespace).
pub fn read_scripted(path: &Path) -> bool {
    let Ok(Some(ty)) = Probe::open(path)
        .map_err(|_| ())
        .and_then(|p| p.guess_file_type().map_err(|_| ()))
        .map(|p| p.file_type())
    else {
        return false;
    };
    let Ok(f) = File::open(path) else {
        return false;
    };
    let r = &mut BufReader::new(f);
    let o = ParseOptions::new().read_properties(false);
    match ty {
        FileType::Mpeg => MpegFile::read_from(r, o).is_ok_and(|f| id3(f.id3v2())),
        FileType::Aiff => AiffFile::read_from(r, o).is_ok_and(|f| id3(f.id3v2())),
        FileType::Wav => WavFile::read_from(r, o).is_ok_and(|f| id3(f.id3v2())),
        FileType::Flac => FlacFile::read_from(r, o)
            .is_ok_and(|f| id3(f.id3v2()) || f.vorbis_comments().is_some_and(vorbis)),
        FileType::Vorbis => VorbisFile::read_from(r, o).is_ok_and(|f| vorbis(f.vorbis_comments())),
        FileType::Opus => OpusFile::read_from(r, o).is_ok_and(|f| vorbis(f.vorbis_comments())),
        FileType::Mp4 => Mp4File::read_from(r, o).is_ok_and(|f| {
            f.ilst().is_some_and(|l| {
                l.into_iter().any(|a| {
                    matches!(a.ident(), AtomIdent::Freeform { name, .. } if name.eq_ignore_ascii_case(TAG))
                        && a.data().any(|d| matches!(d, AtomData::UTF8(s) | AtomData::UTF16(s) if !s.trim().is_empty()))
                })
            })
        }),
        _ => false,
    }
}

/// `read_scripted` per path, re-read when the file's modification time changes.
#[derive(Default)]
pub struct Cache(Mutex<HashMap<PathBuf, (SystemTime, bool)>>);

impl Cache {
    pub fn scripted(&self, path: &str) -> bool {
        let path = Path::new(path);
        let Ok(mtime) = std::fs::metadata(path).and_then(|m| m.modified()) else {
            return false;
        };
        if let Some((t, v)) = self.0.lock().unwrap_or_else(|e| e.into_inner()).get(path) {
            if *t == mtime {
                return *v;
            }
        }
        let v = read_scripted(path); // outside the lock: tag reads touch the disk
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.into(), (mtime, v));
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

    #[test]
    fn reads_the_tag_case_insensitively() {
        let id = "{B71EC92A-4AFB-4372-B145-9200CFAD085A}";
        assert!(read_scripted(&write("a.mp3", &mp3("SOUNDSWITCH_ID", id))));
        assert!(read_scripted(&write("b.mp3", &mp3("soundswitch_id", id))));
        assert!(!read_scripted(&write("c.mp3", &mp3("SOUNDSWITCH_ID", ""))));
        assert!(!read_scripted(&write("d.mp3", &mp3("OTHER", id))));
    }

    #[test]
    fn absent_corrupt_or_missing_files_are_not_scripted() {
        assert!(!read_scripted(&write("e.mp3", b"")));
        assert!(!read_scripted(&write(
            "f.mp3",
            b"ID3\x03\x00\x00\x00\x00\x00\x7fgarbage"
        )));
        assert!(!read_scripted(&write("g.m4a", &[0xFF; 64])));
        assert!(!read_scripted(Path::new("/nonexistent/x.mp3")));
        assert!(!Cache::default().scripted("/nonexistent/x.mp3"));
    }

    #[test]
    fn cache_rereads_when_the_file_changes() {
        let c = Cache::default();
        let p = write("h.mp3", &mp3("OTHER", "x"));
        let s = p.to_str().unwrap();
        assert!(!c.scripted(s));
        // Same mtime: the cached answer wins even though the content changed.
        let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::fs::write(&p, mp3("SOUNDSWITCH_ID", "x")).unwrap();
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(mtime).unwrap();
        assert!(!c.scripted(s), "cached while mtime is unchanged");
        f.set_modified(mtime + std::time::Duration::from_secs(5))
            .unwrap();
        assert!(c.scripted(s), "re-read after the mtime moved");
    }
}
