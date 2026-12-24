//! Reads `.tar.gz` archives without trusting them.
//!
//! Spotify's download is unpacked by a program running as root, so this reader does as little as
//! possible: it hands over plain files with harmless names, one by one, and the caller decides
//! which to keep. Links, devices and odd names never reach the caller.

use std::io::{self, Read};

const BLOCK: usize = 512;
/// Longest name or extra header worth reading.
const MOST_EXTRA: u64 = 64 * 1024;

#[derive(Debug)]
pub enum Bad {
    /// Reading failed, usually because the download broke off.
    Read(io::Error),
    /// The archive is damaged or not what it should be.
    Archive(&'static str),
    /// More data than there should be.
    TooBig,
}

impl From<io::Error> for Bad {
    fn from(e: io::Error) -> Self {
        // The decompressor reports damaged data as an I/O error too.
        match e.kind() {
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
                Bad::Archive("damaged data")
            }
            _ => Bad::Read(e),
        }
    }
}

impl std::fmt::Display for Bad {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Bad::Read(e) => write!(f, "{e}"),
            Bad::Archive(what) => write!(f, "unusable archive: {what}"),
            Bad::TooBig => write!(f, "larger than expected"),
        }
    }
}

impl std::error::Error for Bad {}

/// Passes every plain file in the archive to `file`: its path, whether it is a program, and its
/// contents. `most` limits the unpacked size of the whole archive.
pub fn read(
    archive: impl Read,
    most: u64,
    mut file: impl FnMut(&str, bool, &mut dyn Read) -> io::Result<()>,
) -> Result<(), Bad> {
    let mut from = flate2::read::GzDecoder::new(archive).take(most + 1);
    let (mut long_name, mut long_size) = (None::<String>, None::<u64>);
    loop {
        let mut header = [0u8; BLOCK];
        from.read_exact(&mut header).map_err(|e| match e.kind() {
            _ if from.limit() == 0 => Bad::TooBig,
            io::ErrorKind::UnexpectedEof => Bad::Read(e),
            _ => e.into(),
        })?;
        if header.iter().all(|b| *b == 0) {
            // The end marker. The compressed data ends with a checksum, which is only looked at
            // by reading on.
            io::copy(&mut from, &mut io::sink())?;
            return if from.limit() == 0 {
                Err(Bad::TooBig)
            } else {
                Ok(())
            };
        }
        if !checksum_fits(&header) {
            return Err(Bad::Archive("damaged header"));
        }
        let size = match long_size.take() {
            Some(n) => n,
            None => number(&header[124..136]).ok_or(Bad::Archive("bad size"))?,
        };
        if size > from.limit() {
            return Err(Bad::TooBig);
        }
        let mut data = (&mut from).take(size);
        match header[156] {
            b'0' | 0 => {
                let name = long_name.take().or_else(|| name(&header));
                let name = name.ok_or(Bad::Archive("bad name"))?;
                let program = number(&header[100..108]).unwrap_or(0) & 0o111 != 0;
                match clean(&name) {
                    Some(path) => file(path, program, &mut data)?,
                    None => return Err(Bad::Archive("unsafe name")),
                }
            }
            // GNU tar's and POSIX's ways of storing long names and sizes for the next file.
            b'L' | b'x' if size > MOST_EXTRA => return Err(Bad::Archive("oversized header")),
            b'L' => {
                let mut text = String::new();
                data.read_to_string(&mut text)
                    .map_err(|_| Bad::Archive("bad name"))?;
                long_name = Some(text.trim_end_matches('\0').to_string());
            }
            b'x' => {
                let mut text = Vec::new();
                data.read_to_end(&mut text)?;
                for (key, value) in records(&text).ok_or(Bad::Archive("bad extra header"))? {
                    match key {
                        "path" => long_name = Some(value.to_string()),
                        "size" => {
                            let n = value.parse().map_err(|_| Bad::Archive("bad size"))?;
                            long_size = Some(n);
                        }
                        _ => {}
                    }
                }
            }
            // Folders, links, devices and global settings.
            _ => long_name = None,
        }
        // Whatever the caller left unread, and the padding up to the next block.
        let left = data.limit() + (size.next_multiple_of(BLOCK as u64) - size);
        let skipped = io::copy(&mut (&mut from).take(left), &mut io::sink())?;
        if skipped < left {
            return Err(if from.limit() == 0 {
                Bad::TooBig
            } else {
                Bad::Read(io::ErrorKind::UnexpectedEof.into())
            });
        }
    }
}

fn checksum_fits(header: &[u8; BLOCK]) -> bool {
    // The checksum counts itself as spaces.
    let sum: u64 = header
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                32
            } else {
                *b as u64
            }
        })
        .sum();
    number(&header[148..156]) == Some(sum)
}

/// An octal number padded with spaces and zero bytes.
fn number(field: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(field).ok()?;
    let digits = text.trim_matches(|c: char| c == ' ' || c == '\0');
    if digits.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(digits, 8).ok()
}

fn name(header: &[u8; BLOCK]) -> Option<String> {
    let text = |field: &[u8]| {
        let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
        String::from_utf8(field[..end].to_vec()).ok()
    };
    let name = text(&header[..100])?;
    // Only the POSIX format has a second part here. GNU's keeps other things in its place.
    let prefix = if &header[257..263] == b"ustar\0" {
        text(&header[345..500])?
    } else {
        String::new()
    };
    Some(if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    })
}

/// POSIX extra headers: lines of `<length> <key>=<value>`, where the length counts the whole line.
fn records(mut data: &[u8]) -> Option<Vec<(&str, &str)>> {
    let mut all = Vec::new();
    while !data.is_empty() {
        let space = data.iter().position(|b| *b == b' ')?;
        let len: usize = std::str::from_utf8(&data[..space]).ok()?.parse().ok()?;
        let line = data.get(space + 1..len)?.strip_suffix(b"\n")?;
        // Values in other encodings belong to keys that don't matter here.
        if let Ok(line) = std::str::from_utf8(line) {
            all.push(line.split_once('=')?);
        }
        data = &data[len..];
    }
    Some(all)
}

/// A relative path that stays where it is put, without a leading `./`.
fn clean(name: &str) -> Option<&str> {
    let path = name.strip_prefix("./").unwrap_or(name);
    let fine = |part: &str| {
        !matches!(part, "" | "." | "..") && !part.contains(['\\', ':']) && !part.contains('\0')
    };
    path.split('/').all(fine).then_some(path)
}

/// Whether a file starts like a program this speaker can run: 32 bit ARM, little-endian.
pub fn is_arm_program(start: &[u8]) -> bool {
    let word = |at| u16::from_le_bytes([start[at], start[at + 1]]);
    start.len() >= 20
        && start.starts_with(b"\x7fELF\x01\x01")
        && matches!(word(16), 2 | 3)
        && word(18) == 40
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    pub struct Entry<'a> {
        pub name: &'a str,
        pub kind: u8,
        pub mode: u32,
        pub data: &'a [u8],
    }

    pub fn plain<'a>(name: &'a str, data: &'a [u8]) -> Entry<'a> {
        Entry {
            name,
            kind: b'0',
            mode: 0o644,
            data,
        }
    }

    fn tar(entries: &[Entry]) -> Vec<u8> {
        let mut out = Vec::new();
        for e in entries {
            let mut h = [0u8; BLOCK];
            h[..e.name.len().min(100)].copy_from_slice(&e.name.as_bytes()[..e.name.len().min(100)]);
            h[100..108].copy_from_slice(format!("{:07o}\0", e.mode).as_bytes());
            h[124..136].copy_from_slice(format!("{:011o}\0", e.data.len()).as_bytes());
            h[156] = e.kind;
            h[257..265].copy_from_slice(b"ustar\x0000");
            h[148..156].fill(b' ');
            let sum: u32 = h.iter().map(|b| *b as u32).sum();
            h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            out.extend(h);
            out.extend(e.data);
            out.resize(out.len().next_multiple_of(BLOCK), 0);
        }
        out.resize(out.len() + 2 * BLOCK, 0);
        out
    }

    pub fn gz(data: &[u8]) -> Vec<u8> {
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(data).unwrap();
        z.finish().unwrap()
    }

    pub fn tgz(entries: &[Entry]) -> Vec<u8> {
        gz(&tar(entries))
    }

    fn list(archive: &[u8]) -> Result<Vec<(String, bool, Vec<u8>)>, Bad> {
        let mut all = Vec::new();
        read(archive, 1 << 20, |name, program, data| {
            let mut v = Vec::new();
            data.read_to_end(&mut v)?;
            all.push((name.to_string(), program, v));
            Ok(())
        })?;
        Ok(all)
    }

    #[test]
    fn files_come_out_as_they_went_in() {
        let big: Vec<u8> = (0..5000u32).map(|n| n as u8).collect();
        let got = list(&tgz(&[
            Entry {
                name: "soloist-2.1.0/",
                kind: b'5',
                mode: 0o755,
                data: b"",
            },
            Entry {
                mode: 0o755,
                ..plain("./soloist-2.1.0/soloist", &big)
            },
            plain("CHANGELOG.md", b"hi"),
            plain("empty", b""),
        ]))
        .unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], ("soloist-2.1.0/soloist".into(), true, big));
        assert_eq!(got[1], ("CHANGELOG.md".into(), false, b"hi".to_vec()));
        assert_eq!(got[2].2, b"");
    }

    #[test]
    fn unread_files_are_skipped() {
        let archive = tgz(&[plain("a", &[7; 1500]), plain("b", b"second")]);
        let mut names = Vec::new();
        read(&archive[..], 1 << 20, |name, _, data| {
            let mut one = [0];
            data.read_exact(&mut one)?;
            names.push((name.to_string(), one[0]));
            Ok(())
        })
        .unwrap();
        assert_eq!(names, [("a".into(), 7), ("b".into(), b's')]);
    }

    #[test]
    fn long_names_are_understood() {
        let long = format!("{}/soloist", "d".repeat(120));
        let gnu = format!("{long}\0");
        let line = format!(" path={long}\n");
        let len = line.len() + 3;
        let posix = format!("{len}{line}13 mtime=1.5\n");
        for (kind, data) in [(b'L', gnu.as_bytes()), (b'x', posix.as_bytes())] {
            let extra = Entry {
                kind,
                ..plain("extra", data)
            };
            let got = list(&tgz(&[extra, plain("short", b"x"), plain("next", b"y")])).unwrap();
            assert_eq!(got[0].0, long, "kind {}", kind as char);
            assert_eq!(got[1].0, "next", "only the next file");
        }
    }

    #[test]
    fn names_that_could_escape_are_refused() {
        for name in [
            "/etc/passwd",
            "../soloist",
            "a/../../b",
            "a//b",
            "a/./b",
            "a\\b",
            "c:x",
            "..",
        ] {
            let r = list(&tgz(&[plain(name, b"x")]));
            assert!(matches!(r, Err(Bad::Archive(_))), "accepted {name:?}");
        }
        assert!(list(&tgz(&[plain("..soloist", b"x")])).is_ok());
    }

    #[test]
    fn links_and_devices_never_reach_the_caller() {
        let odd = |kind| Entry {
            kind,
            ..plain("soloist", b"")
        };
        let all = [
            odd(b'1'),
            odd(b'2'),
            odd(b'3'),
            odd(b'4'),
            odd(b'6'),
            odd(b'g'),
        ];
        assert_eq!(list(&tgz(&all)).unwrap(), []);
    }

    #[test]
    fn damage_is_noticed() {
        let good = tar(&[plain("soloist", &[1; 3000])]);
        let mut header = good.clone();
        header[0] ^= 1;
        assert!(matches!(list(&gz(&header)), Err(Bad::Archive(_))));
        assert!(matches!(
            list(b"<html>not found</html>"),
            Err(Bad::Archive(_))
        ));
        // Broken off, both inside the compressed stream and at the end of a file.
        let whole = gz(&good);
        assert!(matches!(list(&whole[..whole.len() / 2]), Err(Bad::Read(_))));
        assert!(matches!(list(&gz(&good[..2000])), Err(Bad::Read(_))));
        assert!(matches!(list(&gz(&good[..3584])), Err(Bad::Read(_))));
        let mut silent = whole.clone();
        let at = silent.len() / 2;
        silent[at] ^= 0x55;
        assert!(list(&silent).is_err(), "the checksum catches it");
    }

    #[test]
    fn a_small_download_cannot_fill_the_memory() {
        let bomb = tgz(&[plain("soloist", &vec![0; 3 << 20])]);
        assert!(bomb.len() < 100_000);
        assert!(matches!(list(&bomb), Err(Bad::TooBig)));
        let many: Vec<Entry> = (0..3000).map(|_| plain("x", b"1")).collect();
        assert!(matches!(list(&tgz(&many)), Err(Bad::TooBig)));
        // A header that promises more than follows.
        let mut lie = tar(&[plain("soloist", b"x")]);
        lie[124..136].copy_from_slice(b"77777777777\0");
        lie[148..156].fill(b' ');
        let sum: u32 = lie[..BLOCK].iter().map(|b| *b as u32).sum();
        lie[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        assert!(matches!(list(&gz(&lie)), Err(Bad::TooBig)));
    }

    #[test]
    fn programs_for_this_speaker() {
        let mut elf = b"\x7fELF\x01\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\x28\0".to_vec();
        assert!(is_arm_program(&elf));
        assert!(!is_arm_program(&elf[..19]));
        elf[18] = 0x3e;
        assert!(!is_arm_program(&elf), "a PC program");
        elf[18] = 0x28;
        elf[4] = 2;
        assert!(!is_arm_program(&elf), "64 bit");
        assert!(!is_arm_program(b"#!/bin/sh\nexec something else"));
    }
}
