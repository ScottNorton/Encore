//! Reading what Linux and Soloist say. No system calls, so the tests run anywhere.

use std::net::{IpAddr, SocketAddr};

/// Ports of the TCP sockets on which `uid` accepts connections, from `/proc/net/tcp` or `tcp6`.
pub fn listening_ports(table: &str, uid: u32) -> Vec<u16> {
    const LISTENING: &str = "0A";
    let mut ports: Vec<u16> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let field: Vec<&str> = line.split_whitespace().collect();
            let ours = field.len() > 7 && field[3] == LISTENING && field[7].parse() == Ok(uid);
            let (_, port) = field.get(1).filter(|_| ours)?.rsplit_once(':')?;
            u16::from_str_radix(port, 16).ok()
        })
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// Whether the program at the other end of a connection belongs to `uid`. Only programs on this
/// speaker have an entry in `/proc/net/tcp` or `tcp6`, so for everyone else the answer is no.
pub fn comes_from(table: &str, peer: SocketAddr, uid: u32) -> bool {
    let IpAddr::V4(address) = peer.ip().to_canonical() else {
        return false;
    };
    // The kernel prints addresses as numbers in its own byte order. An IPv4 address inside an
    // IPv6 one is at the end.
    let ours = format!("{:08X}", u32::from_le_bytes(address.octets()));
    table.lines().skip(1).any(|line| {
        let field: Vec<&str> = line.split_whitespace().collect();
        let Some((at, port)) = field.get(1).and_then(|f| f.rsplit_once(':')) else {
            return false;
        };
        at.ends_with(&ours)
            && u16::from_str_radix(port, 16) == Ok(peer.port())
            && field.get(7).is_some_and(|u| u.parse() == Ok(uid))
    })
}

/// Memory that can still be used, in MB, from `/proc/meminfo`.
pub fn free_memory(meminfo: &str) -> u64 {
    let kb = |name: &str| {
        meminfo.lines().find_map(|line| {
            let rest = line.strip_prefix(name)?.strip_prefix(':')?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
    };
    // The Invoke's kernel is too old to say it itself. Files in RAM disks count as cache there,
    // but can't be given back.
    let guess = || {
        let v = |name| kb(name).unwrap_or(0);
        (v("MemFree") + v("Buffers") + v("Cached")).saturating_sub(v("Shmem"))
    };
    kb("MemAvailable").unwrap_or_else(guess) / 1024
}

/// The user of a running process, from `/proc/<pid>/status`. `None` for one that has ended.
pub fn owner(status: &str) -> Option<u32> {
    let field = |name: &str| status.lines().find_map(|l| l.strip_prefix(name));
    if field("State:\t")?.starts_with(['Z', 'X']) {
        return None;
    }
    field("Uid:\t")?.split_whitespace().next()?.parse().ok()
}

/// The version in the first line `soloist --version` prints, such as "2.1.0.123".
pub fn version(line: &str) -> Option<String> {
    let is_version = |w: &&str| {
        let parts: Vec<&str> = w.trim_start_matches('v').split('.').collect();
        let number = |p: &&str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
        (2..=5).contains(&parts.len()) && parts.iter().all(number)
    };
    let word = line.split_whitespace().find(is_version)?;
    Some(word.trim_start_matches('v').to_string())
}

/// Something Soloist writes to its log that explains what is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clue {
    /// The key isn't accepted.
    Key,
    /// Signing in failed. Soloist keeps running but won't try again.
    LoginFailed,
}

pub fn clue(line: &str) -> Option<Clue> {
    let line = line.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| line.contains(w));
    let key = has(&["api key", "api-key", "api_key", "apikey"]);
    if key
        && has(&[
            "invalid",
            "check your",
            "reject",
            "revoked",
            "unauthor",
            "not accepted",
            "denied",
            "wrong",
            "missing",
        ])
    {
        Some(Clue::Key)
    } else if line.contains("login failed") {
        Some(Clue::LoginFailed)
    } else {
        None
    }
}

/// Takes out what isn't for a log: names in quotes, links to music, accounts, keys and other
/// long codes. Spotify's rules don't allow keeping what someone listens to, either.
pub fn redact(line: &str) -> String {
    let line: String = line.chars().take(300).collect();
    let mut out = String::with_capacity(line.len());
    let mut quoted = None;
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        let code = word.len() >= 16 && word.contains(|c: char| c.is_ascii_digit());
        let private = word.contains("spotify:") || word.contains('@') || word.starts_with("spak");
        out.push_str(if private || code { "[...]" } else { word });
        word.clear();
    };
    for c in line.chars() {
        if let Some(end) = quoted {
            if c == end {
                quoted = None;
                out.push_str("[...]");
                out.push(c);
            }
            continue;
        }
        let end = match c {
            '"' | '`' => Some(c),
            '\u{201c}' => Some('\u{201d}'),
            // An apostrophe inside a word doesn't start a quotation.
            '\'' if word.is_empty() => Some(c),
            _ => None,
        };
        if end.is_some() {
            flush(&mut word, &mut out);
            out.push(c);
            quoted = end;
        } else if c.is_whitespace() || ",;()[]{}=<>".contains(c) {
            flush(&mut word, &mut out);
            out.push(if c.is_control() { ' ' } else { c });
        } else {
            word.push(c);
        }
    }
    flush(&mut word, &mut out);
    if quoted.is_some() {
        out.push_str("[...]");
    }
    if let Some(at) = out.to_ascii_lowercase().find("logged in as") {
        out.truncate(at + "logged in as".len());
        out.push_str(" [...]");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_soloists_own_open_ports_count() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            \x20  0: 0100007F:A1B2 00000000:0000 0A 00000000:00000000 00:00000000 00000000  5317        0 11 1 0 100 0 0 10 0\n\
            \x20  1: 00000000:BC10 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 12 1 0 100 0 0 10 0\n\
            \x20  2: 6501A8C0:9C41 00000000:0000 0A 00000000:00000000 00:00000000 00000000  5317        0 13 1 0 100 0 0 10 0\n\
            \x20  3: 6501A8C0:9C42 01020304:01BB 01 00000000:00000000 00:00000000 00000000  5317        0 14 1 0 100 0 0 10 0\n";
        assert_eq!(listening_ports(tcp, 5317), [0x9C41, 0xA1B2]);
        let tcp6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            \x20  0: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  5317        0 15 1 0 100 0 0 10 0\n";
        assert_eq!(listening_ports(tcp6, 5317), [8080]);
        assert!(listening_ports(tcp6, 0).is_empty());
        assert!(listening_ports("", 0).is_empty());
    }

    #[test]
    fn connections_from_soloist_are_told_apart() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            \x20  0: 0100007F:C350 0100007F:01BB 01 00000000:00000000 00:00000000 00000000  5317        0 11 1 0 100 0 0 10 0\n\
            \x20  1: 0100007F:C351 0100007F:01BB 01 00000000:00000000 00:00000000 00000000     0        0 12 1 0 100 0 0 10 0\n\
            \x20  2: 6501A8C0:C352 08080808:01BB 01 00000000:00000000 00:00000000 00000000  5317        0 13 1 0 100 0 0 10 0\n";
        let from = |peer: &str| comes_from(tcp, peer.parse().unwrap(), 5317);
        assert!(from("127.0.0.1:50000"));
        assert!(!from("127.0.0.1:50001"), "someone else on this speaker");
        assert!(from("192.168.1.101:50002") && from("[::ffff:192.168.1.101]:50002"));
        assert!(!from("192.168.1.55:50002"), "the same port on a phone");
        assert!(!from("[2001:db8::1]:50000"));
        let tcp6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            \x20  0: 0000000000000000FFFF00000100007F:C350 0000000000000000FFFF00000100007F:01BB 01 00000000:00000000 00:00000000 00000000  5317        0 15 1 0 100 0 0 10 0\n";
        assert!(comes_from(tcp6, "127.0.0.1:50000".parse().unwrap(), 5317));
    }

    #[test]
    fn files_in_ram_are_not_free_memory() {
        let old = "MemTotal:         253952 kB\nMemFree:           60000 kB\nBuffers:            1000 kB\nCached:            90000 kB\nShmem:             40000 kB\n";
        assert_eq!(free_memory(old), 108);
        assert_eq!(free_memory(&format!("{old}MemAvailable:   99000 kB\n")), 96);
        assert_eq!(free_memory(""), 0);
    }

    #[test]
    fn ended_processes_have_no_owner() {
        let s = "Name:\tsoloist\nState:\tS (sleeping)\nUid:\t5317\t5317\t5317\t5317\n";
        assert_eq!(owner(s), Some(5317));
        assert_eq!(owner(&s.replace("S (sleeping)", "Z (zombie)")), None);
    }

    #[test]
    fn versions_are_found() {
        let is = |line, v: Option<&str>| assert_eq!(version(line).as_deref(), v, "{line}");
        is(
            "soloist 1.3.7.345 build 1787077868 (20260818) (gb24005ef46) (linux/aarch64)",
            Some("1.3.7.345"),
        );
        is("Spotify Soloist v2.1.0", Some("2.1.0"));
        is("something else entirely", None);
        is("1 2 3", None);
        is("1.a.2 ...", None);
    }

    #[test]
    fn clues_in_the_log() {
        assert_eq!(clue("E Login error: check your API key"), Some(Clue::Key));
        assert_eq!(clue("Invalid api-key"), Some(Clue::Key));
        assert_eq!(clue("W Login failed, code 12"), Some(Clue::LoginFailed));
        assert_eq!(clue("I Using the saved API key"), None);
        assert_eq!(clue("I waiting for login"), None);
    }

    #[test]
    fn the_log_says_nothing_about_people_or_music() {
        for (line, clean) in [
            (
                "I Logged in as someone.1234 on device",
                "I Logged in as [...]",
            ),
            (
                "Playing \"My Song\" by 'The Artist' now",
                "Playing \"[...]\" by '[...]' now",
            ),
            (
                "loading spotify:track:2JRo0gjbX4GrCqBYdRohoo, ok",
                "loading [...], ok",
            ),
            ("key=spak_abc123 used", "key=[...] used"),
            (
                "deviceID=0a1b2c3d4e5f60718293a4b5c6d7e8f901234567 up",
                "deviceID=[...] up",
            ),
            ("mail me@example.com", "mail [...]"),
            ("can't open the device", "can't open the device"),
            (
                "soloist 2.1.0 build 1797508876 (linux/armv7)",
                "soloist 2.1.0 build 1797508876 (linux/armv7)",
            ),
            ("never \"closed", "never \"[...]"),
        ] {
            assert_eq!(redact(line), clean);
        }
        assert!(redact(&"x ".repeat(5000)).len() <= 300);
    }
}
