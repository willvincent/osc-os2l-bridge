//! SoundSwitch MIDI-mapping export. The file format is reverse-engineered and undocumented (little-endian).

use std::io;
use std::path::{Path, PathBuf};

/// md5 of "ControlManagerPrivate::NamedControlMapCollections".
pub const FILE_NAME: &str = "7ce5eb8b689a957b8032d703a1ace534.dat";
const MAGIC: [u8; 4] = [0xef, 0xbe, 0xad, 0xde];
const DEVICE: &str = "OSC to OS2L Bridge";
const INSTRUCTIONS_NAME: &str = "INSTRUCTIONS.txt";

pub const INSTRUCTIONS: &str = "OSC to OS2L Bridge: SoundSwitch MIDI mapping (experimental)

This file maps the bridge's MIDI notes 0-127 (autoloops 1-128) and Group CCs 102-105 (Group Intensity 1-4) on channel 1, plus note 0 on channel 2 (Override Scripted Tracks). It is based on SoundSwitch's undocumented file format and has not been verified against every SoundSwitch version.

WARNING: it REPLACES SoundSwitch's whole MIDI mapping store for the project. Mappings for other MIDI controllers in that project are lost unless you back them up. The bridge does not merge.

1) Quit SoundSwitch.
2) In Finder open Music > SoundSwitch > your project's .ssproj package (right click > Show Package Contents) > recordable.
3) Back up the existing 7ce5eb8b689a957b8032d703a1ace534.dat if there is one (copy it somewhere safe).
4) Copy the exported 7ce5eb8b689a957b8032d703a1ace534.dat there, replacing it.
5) Start SoundSwitch. Notes 0-127 and Group CCs 102-105 from the bridge should show as mapped.

If SoundSwitch doesn't pick it up, restore your backup. If the Override Scripted Tracks button isn't mapped after importing, map it with the 'Send Override toggle' button in the bridge's Settings > MIDI (right-click the button in SoundSwitch, choose Map, then click it).
";

/// One mapping: (is_cc, number, 0-based channel, SoundSwitch control key).
type Entry = (bool, u8, u8, String);

fn tag(t: u8) -> [u8; 4] {
    [t, 3, 0x38, 1]
}

fn generate(name: &str, maps: &[Entry], idx: u64) -> Vec<u8> {
    let mut b = [&MAGIC[..], &1u16.to_le_bytes(), &[1]].concat();
    b.extend(tag(8));
    b.extend(1u64.to_le_bytes()); // collection count
    b.extend(tag(5));
    b.extend(name.as_bytes());
    b.push(0);
    b.extend(tag(6));
    b.extend(idx.to_le_bytes());
    b.extend([0; 4]);
    b.extend(tag(6));
    b.extend((maps.len() as u64).to_le_bytes());
    for (cc, num, ch, key) in maps {
        b.extend(tag(7));
        b.push(*cc as u8);
        b.extend((*num as u16 | (*ch as u16) << 8).to_le_bytes());
        b.extend(tag(5));
        b.extend(key.as_bytes());
        b.extend([0, 1]);
    }
    b.extend(tag(6));
    b.extend(0u64.to_le_bytes());
    b.extend(MAGIC);
    b
}

fn group(g: u8) -> Entry {
    (
        true,
        101 + g,
        0,
        format!("SoundSwitch.Controls.GroupIntensityOverride{g}"),
    )
}

// Unverified: the channel is encoded as the high byte of the u16 (note | channel0 << 8); the real reference file
// only has channel index 0, so SoundSwitch may read channel 2 differently.
fn override_entry() -> Entry {
    (
        false,
        crate::midi::OVERRIDE_NOTE,
        crate::midi::OVERRIDE_CH,
        "SoundSwitch.Controls.OverrideScriptedTracks".into(),
    )
}

fn note(n: u8, key: u8) -> Entry {
    (
        false,
        n,
        0,
        format!("SoundSwitch.Controls.AutoLoopsPlayAutoloop{key}"),
    )
}

/// Notes 0..127 -> AutoLoopsPlayAutoloopN, then CC 102..105 -> GroupIntensityOverride1..4 on channel 1, and note 0 on channel 2 -> OverrideScriptedTracks.
pub fn build() -> Vec<u8> {
    let mut maps: Vec<Entry> = (0..128).map(|n| note(n, n)).collect();
    maps.extend((1..=4).map(group));
    maps.push(override_entry());
    generate(DEVICE, &maps, 1)
}

/// Writes the mapping file and instructions into `dir` (created if missing); returns the .dat path.
pub fn write_export(dir: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(INSTRUCTIONS_NAME), INSTRUCTIONS)?;
    let path = dir.join(FILE_NAME);
    std::fs::write(&path, build())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regenerates_reference() {
        let mut maps = vec![note(60, 0), note(61, 32), note(62, 64), note(63, 96)];
        maps.extend((1..=4).map(group));
        let fixture = include_bytes!("../tests/fixtures/reference_8_entries.dat");
        assert_eq!(generate(DEVICE, &maps, 1), fixture);
    }

    /// Minimal reader: returns the entries and checks the framing.
    fn parse(b: &[u8]) -> Vec<Entry> {
        assert_eq!(&b[..4], &MAGIC);
        assert_eq!(&b[b.len() - 4..], &MAGIC);
        let name_at = 4 + 2 + 1 + 4 + 8 + 4; // magic, version, flag, tag + count, tag
        let name_end = name_at + b[name_at..].iter().position(|&c| c == 0).unwrap();
        assert_eq!(&b[name_at..name_end], DEVICE.as_bytes());
        let mut i = name_end + 1 + 4 + 8 + 4 + 4; // NUL, tag, idx, pad, tag
        let count = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        i += 8;
        let mut out = vec![];
        for _ in 0..count {
            assert_eq!(&b[i..i + 4], &tag(7));
            let cc = b[i + 4] == 1;
            let v = u16::from_le_bytes([b[i + 5], b[i + 6]]);
            i += 7 + 4; // type, number/channel, tag
            let end = i + b[i..].iter().position(|&c| c == 0).unwrap();
            let key = String::from_utf8(b[i..end].to_vec()).unwrap();
            out.push((cc, v as u8, (v >> 8) as u8, key));
            assert_eq!(b[end + 1], 1);
            i = end + 2;
        }
        assert_eq!(&b[i..i + 4], &tag(6));
        assert_eq!(u64::from_le_bytes(b[i + 4..i + 12].try_into().unwrap()), 0);
        assert_eq!(i + 12 + 4, b.len(), "trailing bytes");
        out
    }

    #[test]
    fn full_export_parses_back() {
        let e = parse(&build());
        assert_eq!(e.len(), 133);
        for n in 0..128u8 {
            assert_eq!(e[n as usize], note(n, n));
        }
        for g in 1..=4u8 {
            assert_eq!(e[127 + g as usize], group(g));
        }
        let key = "SoundSwitch.Controls.OverrideScriptedTracks".to_string();
        assert_eq!(e[132], (false, 0, 1, key), "note 0, channel index 1");
    }

    #[test]
    fn writes_files() {
        let dir = std::env::temp_dir().join(format!("ss-mapping-test-{}", std::process::id()));
        let path = write_export(&dir).unwrap();
        // md5 of the class string; no md5 dependency, so the literal is asserted.
        assert_eq!(
            path.file_name().unwrap(),
            "7ce5eb8b689a957b8032d703a1ace534.dat"
        );
        assert_eq!(std::fs::read(&path).unwrap(), build());
        assert_eq!(
            std::fs::read_to_string(dir.join("INSTRUCTIONS.txt")).unwrap(),
            INSTRUCTIONS
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
