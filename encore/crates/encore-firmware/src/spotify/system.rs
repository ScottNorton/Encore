//! Reading what Linux and Soloist say. No system calls, so the tests run anywhere.

use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One line of `/proc/net/tcp` or `tcp6`.
struct Tcp {
    local: (IpAddr, u16),
    remote: (IpAddr, u16),
    listens: bool,
    /// Whose socket it is. The kernel forgets when it is closed.
    owner: Option<u32>,
}

fn sockets(table: &str) -> impl Iterator<Item = Tcp> + '_ {
    let place = |s: &str| {
        let (address, port) = s.split_once(':')?;
        // The kernel prints addresses as numbers in its own byte order, 32 bits at a time.
        let word = |i: usize| u32::from_str_radix(address.get(i * 8..i * 8 + 8)?, 16).ok();
        let address = match address.len() {
            8 => IpAddr::from(word(0)?.to_le_bytes()),
            32 => {
                let mut all = [0; 16];
                for (i, part) in all.chunks_mut(4).enumerate() {
                    part.copy_from_slice(&word(i)?.to_le_bytes());
                }
                IpAddr::from(all).to_canonical()
            }
            _ => return None,
        };
        Some((address, u16::from_str_radix(port, 16).ok()?))
    };
    table.lines().skip(1).filter_map(move |line| {
        let field: Vec<&str> = line.split_whitespace().collect();
        let open = field.get(9)? != &"0";
        Some(Tcp {
            local: place(field[1])?,
            remote: place(field[2])?,
            listens: field[3] == "0A",
            owner: field[7].parse().ok().filter(|_| open),
        })
    })
}

/// Ports on which `uid` accepts connections, from `/proc/net/tcp` or `tcp6`.
pub fn listening_ports(table: &str, uid: u32) -> Vec<u16> {
    let ours = sockets(table).filter(|s| s.listens && s.owner == Some(uid));
    let mut ports: Vec<u16> = ours.map(|s| s.local.1).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// Whether a connection from `peer`, an address of this speaker, was made by a program that isn't
/// `uid`'s, beyond doubt. Several can share a port, so all of them have to be someone else's.
pub fn made_by_another(tables: &[String], peer: SocketAddr, uid: u32) -> bool {
    let peer = (peer.ip().to_canonical(), peer.port());
    let all = tables.iter().flat_map(|t| sockets(t));
    let mut found = all.filter(|s| s.local == peer && !s.listens).peekable();
    found.peek().is_some() && found.all(|s| s.owner.is_some_and(|owner| owner != uid))
}

/// Whether `uid` is connecting to something else that runs on this speaker, such as SSH, or has
/// opened far more connections than a player needs. `ours` says which addresses are the speaker's
/// own.
pub fn trespasses(tables: &[String], uid: u32, ours: impl Fn(IpAddr) -> bool) -> bool {
    const DNS: u16 = 53;
    const MOST: usize = 500;
    // From all tables together: an IPv6 socket can lead to an IPv4 service, and the reverse.
    let all = || tables.iter().flat_map(|t| sockets(t));
    let doors: Vec<u16> = all()
        .filter(|s| s.listens && s.owner != Some(uid))
        .map(|s| s.local.1)
        .filter(|port| *port != DNS)
        .collect();
    let made = all().filter(|s| !s.listens && s.owner == Some(uid));
    let mut made = made.enumerate();
    made.any(|(i, s)| i >= MOST || ours(s.remote.0) && doors.contains(&s.remote.1))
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
    // A program whose first thread has ended looks dead although the others go on.
    let threads = field("Threads:\t").and_then(|n| n.trim().parse::<u32>().ok());
    if field("State:\t")?.starts_with(['Z', 'X']) && threads.unwrap_or(0) < 2 {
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

/// Whether a line is about a problem. Others aren't worth keeping, and say more about people.
pub fn is_problem(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    let signs = [
        "error",
        "fail",
        "fatal",
        "cannot",
        "can't",
        "could not",
        "unable",
        "invalid",
        "missing",
        "not found",
        "no such",
        "denied",
        "refused",
        "unsupported",
        "too old",
        "abort",
        "panic",
        "expired",
        "timeout",
        "timed out",
        "another",
    ];
    signs.iter().any(|sign| line.contains(sign))
}

/// What a line is about, in words that can't be the name of a song or a person. Spotify's rules
/// don't allow storing what someone listens to, and the log is on flash.
pub fn gist(line: &str) -> String {
    const WORDS: [&str; 36] = [
        "api",
        "audio",
        "auth",
        "authentication",
        "backend",
        "buffer",
        "cache",
        "certificate",
        "code",
        "command",
        "connection",
        "context",
        "device",
        "dns",
        "error",
        "expired",
        "failed",
        "forbidden",
        "http",
        "invalid",
        "key",
        "license",
        "login",
        "memory",
        "network",
        "option",
        "premium",
        "pulse",
        "pulseaudio",
        "session",
        "stream",
        "timeout",
        "tls",
        "token",
        "underrun",
        "websocket",
    ];
    let line = line.to_ascii_lowercase();
    let words = line.split(|c: char| !c.is_ascii_alphanumeric());
    let mut known: Vec<&str> = words.filter(|w| WORDS.contains(w)).collect();
    known.dedup();
    known.truncate(8);
    match known.join(", ") {
        none if none.is_empty() => "something it can't put into known words".to_string(),
        known => known,
    }
}

/// Takes out what isn't for a log: everything in quotes, links to music, accounts, keys and other
/// long codes.
pub fn redact(line: &str) -> String {
    let line: String = line
        .chars()
        .take(300)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let quote = |c: char| matches!(c, '"' | '`' | '\'' | '\u{2018}'..='\u{201f}');
    // From the first quote to the last one, because there may be more of them in a title. An
    // apostrophe inside a word doesn't begin one.
    let mut before = ' ';
    let first = line.char_indices().find_map(|(at, c)| {
        let begins = quote(c) && !(c == '\'' && before.is_alphanumeric());
        before = c;
        begins.then_some(at)
    });
    let last = line.char_indices().rev().find(|(_, c)| quote(*c));
    let line = match (first, last) {
        (Some(from), Some((to, _))) if to > from => {
            let inside = line[from..to].trim_matches(quote);
            // Except for the one thing in quotes that helps when Soloist doesn't start.
            let symbols = ["GLIBC_", "GLIBCXX_", "CXXABI_", "GCC_"];
            let version = |c: char| c.is_ascii_digit() || c == '.';
            let library = symbols.iter().any(|s| {
                let rest = inside.strip_prefix(s);
                rest.is_some_and(|r| !r.is_empty() && r.chars().all(version))
            });
            let inside = if library { inside } else { "[...]" };
            format!(
                "{}\"{inside}\"{}",
                &line[..from],
                line[to..].trim_start_matches(quote)
            )
        }
        (Some(from), _) => format!("{}[...]", &line[..from]),
        _ => line,
    };
    let mut out = String::with_capacity(line.len());
    let ends = |c: char| c.is_whitespace() || ",;()[]{}=<>\"".contains(c);
    for word in line.split_inclusive(ends) {
        let text = word.trim_end_matches(ends);
        let code = text.len() >= 16 && text.contains(|c: char| c.is_ascii_digit());
        let private = text.contains("spotify:") || text.contains('@') || text.starts_with("spak");
        out.push_str(if private || code { "[...]" } else { text });
        out.push_str(&word[text.len()..]);
    }
    if let Some(at) = out.to_ascii_lowercase().find("logged in as") {
        out.truncate(at + "logged in as".len());
        out.push_str(" [...]");
    }
    out
}

/// Soloist decides how often it gives a reason to write to the log, and the log is on flash. So
/// there is a limit for everything it can cause.
pub struct Quota(Mutex<Option<(Instant, u32)>>);

pub static LOG: Quota = Quota(Mutex::new(None));

impl Quota {
    const LINES: u32 = 12;
    const PERIOD: Duration = Duration::from_secs(300);

    /// Whether there is room for one more line.
    pub fn take(&self) -> bool {
        self.take_at(Instant::now())
    }

    fn take_at(&self, now: Instant) -> bool {
        let mut used = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (since, lines) = match *used {
            Some((since, lines)) if now.duration_since(since) < Quota::PERIOD => (since, lines + 1),
            _ => (now, 1),
        };
        *used = Some((since, lines));
        if lines == Quota::LINES + 1 {
            tracing::warn!("Spotify: too much to log, leaving out the next few minutes");
        }
        lines <= Quota::LINES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_soloists_own_open_ports_count() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            \x20  0: 0100007F:A1B2 00000000:0000 0A 00000000:00000000 00:00000000 00000000  5317        0 11 1 0 100 0 0 10 0\n\
            \x20  1: 00000000:BC10 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 12 1 0 100 0 0 10 0\n\
            \x20  2: 0F02000A:9C41 00000000:0000 0A 00000000:00000000 00:00000000 00000000  5317        0 13 1 0 100 0 0 10 0\n\
            \x20  3: 0F02000A:9C42 01020304:01BB 01 00000000:00000000 00:00000000 00000000  5317        0 14 1 0 100 0 0 10 0\n";
        assert_eq!(listening_ports(tcp, 5317), [0x9C41, 0xA1B2]);
        let tcp6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            \x20  0: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  5317        0 15 1 0 100 0 0 10 0\n";
        assert_eq!(listening_ports(tcp6, 5317), [8080]);
        assert!(listening_ports(tcp6, 0).is_empty());
        assert!(listening_ports("", 0).is_empty());
    }

    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
        \x20  0: 0100007F:C350 0100007F:01BB 01 00000000:00000000 00:00000000 00000000  5317        0 11 1 0 100 0 0 10 0\n\
        \x20  1: 0100007F:C351 0100007F:01BB 01 00000000:00000000 00:00000000 00000000     0        0 12 1 0 100 0 0 10 0\n\
        \x20  2: 0F02000A:C352 08080808:01BB 01 00000000:00000000 00:00000000 00000000  5317        0 13 1 0 100 0 0 10 0\n\
        \x20  3: 0100007F:C353 0100007F:0050 05 00000000:00000000 00:00000000 00000000     0        0 0 1 0 100 0 0 10 0\n\
        \x20  4: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 14 1 0 100 0 0 10 0\n\
        \x20  5: 00000000:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 15 1 0 100 0 0 10 0\n\
        \x20  6: 00000000:B000 00000000:0000 0A 00000000:00000000 00:00000000 00000000  5317        0 16 1 0 100 0 0 10 0\n\
        ";

    #[test]
    fn connections_from_this_speaker_are_told_apart() {
        let tables = [TCP.to_string(), String::new()];
        let another = |peer: &str| made_by_another(&tables, peer.parse().unwrap(), 5317);
        assert!(another("127.0.0.1:50001"));
        assert!(!another("127.0.0.1:50000"), "that is Soloist");
        assert!(!another("10.0.2.15:50002") && !another("[::ffff:10.0.2.15]:50002"));
        assert!(!another("127.0.0.1:50003"), "closed before anyone looked");
        assert!(!another("127.0.0.1:9"), "nobody knows");
        let peer = "127.0.0.1:50001".parse().unwrap();
        let shared = "h\n 9: 0100007F:C351 0100007F:0050 01 00000000:00000000 00:00000000 00000000 5317 0 99 1\n";
        let both = [TCP.to_string(), shared.to_string()];
        assert!(
            !made_by_another(&both, peer, 5317),
            "Soloist uses the same port"
        );
        let six = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            \x20  0: 0000000000000000FFFF00000100007F:C351 0000000000000000FFFF00000100007F:01BB 01 00000000:00000000 00:00000000 00000000  1000        0 15 1 0 100 0 0 10 0\n";
        assert!(made_by_another(&[six.to_string()], peer, 5317));
        assert!(!made_by_another(&[], peer, 5317));
        let nonsense = "header\nnonsense\n0: x y z\n".to_string();
        assert!(!made_by_another(&[nonsense], peer, 5317));
    }

    #[test]
    fn reaching_for_other_parts_of_the_speaker_is_noticed() {
        let ours = |a: IpAddr| {
            let a = a.to_canonical();
            a.is_loopback() || ["10.0.2.15", "fe80::1"].contains(&a.to_string().as_str())
        };
        let line = |from: &str, to: &str, uid: u32| {
            format!("   9: {from} {to} 02 00000000:00000000 00:00000000 00000000 {uid} 0 99 1 0 100 0 0 10 0\n")
        };
        let to = |to: &str, uid| {
            [
                TCP.to_string() + &line("0100007F:D000", to, uid),
                String::new(),
            ]
        };
        let caught = |tables: &[String]| trespasses(tables, 5317, ours);
        assert!(!caught(&[TCP.to_string()]), "443 isn't open here");
        assert!(caught(&to("0100007F:0016", 5317)), "SSH");
        assert!(caught(&to("0F02000A:0016", 5317)), "at the other address");
        assert!(!caught(&to("0100007F:0016", 0)), "someone else may");
        assert!(!caught(&to("08080808:0016", 5317)), "not here");
        assert!(!caught(&to("0100007F:0035", 5317)), "asking for a name");
        assert!(!caught(&to("0100007F:B000", 5317)), "its own port");

        // The service is in one table and the connection in the other.
        let mapped = "0000000000000000FFFF00000100007F";
        let six = |to: &str| "h\n".to_string() + &line(&format!("{mapped}:D000"), to, 5317);
        assert!(caught(&[TCP.to_string(), six(&format!("{mapped}:0016"))]));
        assert!(!caught(&[TCP.to_string(), six(&format!("{mapped}:0017"))]));
        assert!(caught(&[
            TCP.to_string(),
            six("000080FE000000000000000001000000:0016")
        ]));
        assert!(!caught(&[
            TCP.to_string(),
            six("B80D0120000000000000000001000000:0016")
        ]));

        let many = |n| "h\n".to_string() + &line("0F02000A:D000", "08080808:01BB", 5317).repeat(n);
        assert!(!caught(&[many(500)]) && caught(&[many(501)]));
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
        let dead = s.replace("S (sleeping)", "Z (zombie)");
        assert_eq!(owner(&dead), None);
        assert_eq!(owner(&format!("{dead}Threads:\t1\n")), None);
        let hiding = format!("{dead}Threads:\t3\n");
        assert_eq!(
            owner(&hiding),
            Some(5317),
            "only its first thread has ended"
        );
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
                "failed 'Don't Stop Me Now' by 'The Artist' now",
                "failed \"[...]\" now",
            ),
            (
                "failed to play \"\"Heroes\"\" today",
                "failed to play \"[...]\" today",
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
            (
                "libc.so.6: version `GLIBC_2.43' not found (by /bin/soloist)",
                "libc.so.6: version \"GLIBC_2.43\" not found (by /bin/soloist)",
            ),
            (
                "version `GLIBC_My Song' not found",
                "version \"[...]\" not found",
            ),
            ("never \"closed", "never [...]"),
            ("red\u{1b}[31m and\ttab", "red [31m and tab"),
        ] {
            assert_eq!(redact(line), clean);
        }
        assert!(redact(&"x ".repeat(5000)).len() <= 300);
        assert_eq!(redact(""), "");
    }

    #[test]
    fn a_gist_has_no_names_in_it() {
        assert_eq!(
            gist("E failed to load Key West by The Network: HTTP error 404"),
            "failed, key, network, http, error"
        );
        assert!(gist("Hello by Adele").contains("can't"));
        assert!(is_problem("E Login error") && !is_problem("I now playing Hello by Adele"));
    }

    #[test]
    fn soloist_cannot_fill_the_log() {
        let (quota, start) = (Quota(Mutex::new(None)), Instant::now());
        let at = |seconds| start + Duration::from_secs(seconds);
        let lines = (0..100).filter(|i| quota.take_at(at(*i))).count();
        assert_eq!(lines, Quota::LINES as usize);
        assert!(!quota.take_at(at(299)));
        assert!(quota.take_at(at(300)));
    }
}
