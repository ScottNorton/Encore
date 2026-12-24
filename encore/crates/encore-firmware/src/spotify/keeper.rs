//! Starts programs in the locked folder and notices how they end.

use super::room::Room;
use super::system::{self, Clue};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Soloist's build has passed its 90 days.
const EXPIRED: i32 = 10;
/// Lines to remember for the log, in case it doesn't even start.
const REMEMBER: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// By itself, without an error.
    Fine,
    Expired,
    Code(i32),
    Signal(i32),
}

impl Ended {
    fn from(status: ExitStatus) -> Ended {
        match (status.code(), status.signal()) {
            (Some(0), _) => Ended::Fine,
            (Some(EXPIRED), _) => Ended::Expired,
            (Some(code), _) => Ended::Code(code),
            (None, signal) => Ended::Signal(signal.unwrap_or(0)),
        }
    }
}

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ended::Fine => write!(f, "without an error"),
            Ended::Expired => write!(f, "because this version has expired"),
            Ended::Code(code) => write!(f, "with code {code}"),
            Ended::Signal(libc::SIGILL) => write!(f, "over an instruction this chip lacks"),
            Ended::Signal(libc::SIGKILL) => write!(f, "by force, maybe for lack of memory"),
            Ended::Signal(signal) => write!(f, "with signal {signal}"),
        }
    }
}

/// What Soloist wrote, as far as anyone needs to know: clues, and its last few problems without
/// anything private. It stays in RAM.
#[derive(Default)]
pub struct Notes {
    pub clue: Option<Clue>,
    /// Someone has signed in, so from now on any line may be about their music.
    pub in_use: bool,
    lines: VecDeque<String>,
}

impl Notes {
    fn add(&mut self, line: &str) {
        self.clue = system::clue(line).or(self.clue);
        if !system::is_problem(line) {
            return;
        }
        if self.lines.len() == REMEMBER {
            self.lines.pop_front();
        }
        self.lines.push_back(if self.in_use {
            format!("a problem with {}", system::gist(line))
        } else {
            system::redact(line)
        });
    }

    pub fn lines(&self) -> impl Iterator<Item = &String> {
        self.lines.iter()
    }
}

/// Reads a program's output to its end, so that the program never has to wait.
fn read_along(from: impl Read, notes: &Mutex<Notes>) {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    while matches!(from.by_ref().take(4096).read_until(b'\n', &mut line), Ok(n) if n > 0) {
        let text = String::from_utf8_lossy(&line);
        if !text.trim().is_empty() {
            let mut notes = notes.lock().unwrap_or_else(|e| e.into_inner());
            notes.add(text.trim());
        }
        line.clear();
    }
}

/// Soloist while it runs.
pub struct Running {
    ended: watch::Receiver<Option<Ended>>,
    notes: Arc<Mutex<Notes>>,
}

impl Running {
    /// Starts the program on a thread of its own, which stays until the program has ended. The
    /// kernel ends the program together with the thread that started it, so that thread must not
    /// be one that comes and goes.
    ///
    /// `in_use` says whether someone may be signed in from the start.
    pub fn start(mut command: Command, in_use: bool) -> io::Result<Running> {
        let (started, start) = channel();
        let (tell, ended) = watch::channel(None);
        let notes = Arc::new(Mutex::new(Notes {
            in_use,
            ..Notes::default()
        }));
        let (out_notes, err_notes) = (notes.clone(), notes.clone());
        std::thread::Builder::new()
            .name("spotify-keeper".into())
            .spawn(move || {
                let mut child = match command.spawn() {
                    Ok(child) => {
                        let _ = started.send(Ok(()));
                        child
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                        return;
                    }
                };
                let errors = child
                    .stderr
                    .take()
                    .map(|from| std::thread::spawn(move || read_along(from, &err_notes)));
                if let Some(from) = child.stdout.take() {
                    read_along(from, &out_notes);
                }
                let end = child.wait().map_or(Ended::Signal(0), Ended::from);
                if let Some(t) = errors {
                    let _ = t.join();
                }
                let _ = tell.send(Some(end));
            })?;
        start
            .recv()
            .unwrap_or_else(|_| Err(io::ErrorKind::Other.into()))?;
        Ok(Running { ended, notes })
    }

    pub fn has_ended(&self) -> Option<Ended> {
        *self.ended.borrow()
    }

    /// Waits for the end.
    pub async fn ended(&mut self) -> Ended {
        match self.ended.wait_for(|e| e.is_some()).await {
            Ok(end) => end.unwrap_or(Ended::Signal(0)),
            Err(_) => Ended::Signal(0),
        }
    }

    pub fn clue(&self) -> Option<Clue> {
        self.notes().clue
    }

    pub fn notes(&self) -> std::sync::MutexGuard<'_, Notes> {
        self.notes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What came of a short run.
pub struct Answer {
    pub end: Ended,
    /// The first thing it said.
    pub text: String,
    /// What it complained about first, without anything private.
    pub problem: Option<String>,
}

/// Runs a program to its end. Blocks, for at most `limit`.
pub fn ask(mut command: Command, input: Option<&[u8]>, limit: Duration) -> io::Result<Answer> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn()?;
    let until = Instant::now() + limit;
    let answer = child.stdout.take().map(first_words);
    let errors = child.stderr.take().map(first_words);
    if let (Some(input), Some(mut to)) = (input, child.stdin.take()) {
        // It may end without reading, which its exit code explains better than a broken pipe.
        let _ = to.write_all(input).and_then(|()| to.write_all(b"\n"));
    }
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= until {
            child.kill()?;
            child.wait()?;
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let hear = |words: Option<Receiver<String>>| {
        let left = until.saturating_duration_since(Instant::now());
        words.and_then(|w| w.recv_timeout(left).ok())
    };
    let (answer, errors) = (hear(answer).unwrap_or_default(), hear(errors));
    let errors = errors.unwrap_or_default();
    let said = |text: &'_ str| {
        text.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string)
    };
    let problem = errors
        .lines()
        .map(str::trim)
        .find(|l| system::is_problem(l));
    Ok(Answer {
        end: Ended::from(status),
        text: said(&answer).unwrap_or_default(),
        problem: problem
            .map(str::to_string)
            .or_else(|| said(&errors))
            .map(|l| system::redact(&l)),
    })
}

/// The beginning of a program's output, as soon as all of it is there. The thread for this ends
/// when nobody holds the other end any more. That may be long after the program itself has ended,
/// so don't wait for it without a limit.
fn first_words(mut from: impl Read + Send + 'static) -> Receiver<String> {
    let (tell, heard) = channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = from.by_ref().take(4096).read_to_end(&mut text);
        let _ = tell.send(String::from_utf8_lossy(&text).into_owned());
        let _ = io::copy(&mut from, &mut io::sink());
    });
    heard
}

/// Which version is this, and does it run here at all?
pub fn version(room: &Room) -> io::Result<Answer> {
    ask(room.soloist(&["--version"])?, None, Duration::from_secs(30))
}

/// Has Soloist store a key in its own folder. This way it never shows up in a list of processes.
pub fn store_key(room: &Room, key: &str) -> io::Result<Ended> {
    let command = room.soloist(&["setup-api-key", "--data-dir", "/rw/data"])?;
    Ok(ask(command, Some(key.as_bytes()), Duration::from_secs(30))?.end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    #[tokio::test]
    async fn the_end_and_the_last_words_are_noticed() {
        let mut r = Running::start(
            shell(
                "echo now playing Secret Song; echo 'failed: \"Secret Song\"'; \
             echo 'error: check your API key' >&2; exit 3",
            ),
            false,
        )
        .unwrap();
        assert_eq!(r.ended().await, Ended::Code(3));
        assert_eq!(r.has_ended(), Some(Ended::Code(3)));
        assert_eq!(r.clue(), Some(Clue::Key));
        let lines: Vec<String> = r.notes().lines().cloned().collect();
        assert_eq!(lines.len(), 2, "only problems: {lines:?}");
        assert!(!lines.concat().contains("Secret Song"));

        for (script, end) in [
            ("exit 0", Ended::Fine),
            ("exit 10", Ended::Expired),
            ("kill -9 $$", Ended::Signal(9)),
        ] {
            let mut r = Running::start(shell(script), false).unwrap();
            assert_eq!(r.ended().await, end, "{script}");
        }
        assert!(Running::start(Command::new("/no/such/program"), false).is_err());
    }

    #[tokio::test]
    async fn a_talkative_program_is_not_held_up() {
        let mut r = Running::start(
            shell("i=0; while [ $i -lt 20000 ]; do echo \"error $i\"; i=$((i+1)); done"),
            false,
        )
        .unwrap();
        let end = tokio::time::timeout(Duration::from_secs(20), r.ended()).await;
        assert_eq!(end.unwrap(), Ended::Fine);
        assert_eq!(r.notes().lines().count(), REMEMBER);
    }

    #[test]
    fn questions_are_answered_or_given_up() {
        let limit = Duration::from_secs(10);
        let echo = shell("read -r k; echo; echo \"  got $k\"; echo more; exit 1");
        let a = ask(echo, Some(b"it"), limit).unwrap();
        assert_eq!((a.end, a.text.as_str()), (Ended::Code(1), "got it"));
        assert_eq!(a.problem, None);
        // One that doesn't listen.
        let a = ask(shell("exit 0"), Some(&[b'x'; 100_000]), limit).unwrap();
        assert_eq!(a.end, Ended::Fine);
        let slow = ask(shell("exec sleep 30"), None, Duration::from_millis(200));
        assert_eq!(slow.err().unwrap().kind(), io::ErrorKind::TimedOut);
        // One that leaves a child behind, which keeps the output open.
        let (start, short) = (Instant::now(), Duration::from_millis(500));
        let a = ask(shell("echo hi; sleep 5 & exit 0"), None, short).unwrap();
        assert_eq!(a.end, Ended::Fine);
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_program_that_cannot_start_says_why() {
        // What the loader says when something is missing. It's the first thing to know then.
        let a = ask(
            shell(
                "echo hello >&2; echo \"/bin/soloist: /rt/libc.so.6: version \\`GLIBC_2.43' \
                 not found (required by /bin/soloist)\" >&2; exit 1",
            ),
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(a.end, Ended::Code(1));
        let problem = a.problem.unwrap();
        assert!(
            problem.contains("GLIBC_2.43") && problem.contains("not found"),
            "{problem}"
        );
        let other = ask(
            shell("echo Killed >&2; exit 2"),
            None,
            Duration::from_secs(10),
        );
        assert_eq!(other.unwrap().problem.as_deref(), Some("Killed"));
    }

    #[test]
    fn once_someone_has_signed_in_only_known_words_are_kept() {
        let mut notes = Notes::default();
        notes.add("E can't open the device");
        notes.in_use = true;
        notes.add("E failed to load My Secret Song: network timeout");
        notes.add("I now playing My Secret Song");
        let lines: Vec<&String> = notes.lines().collect();
        assert_eq!(
            lines,
            [
                "E can't open the device",
                "a problem with failed, network, timeout"
            ]
        );
    }
}
