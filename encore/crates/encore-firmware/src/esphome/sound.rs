//! Fetches the sound of an answer or an announcement from Home Assistant.
//!
//! ESPHome only sends its address. That could be any address, and Encore runs in the middle of
//! somebody's home, so it doesn't just go there:
//!
//! - It only ever connects to the Home Assistant that has sent the address, whatever name stands in
//!   it. No name is looked up, and no redirect is followed.
//! - If the address is encrypted, the name in it has to match the certificate, as in a browser.
//! - It reads no faster than people can listen, so a long announcement doesn't fill the memory.

use crate::home::{is_private, SERVICES};
use crate::http;
use crate::voice::Format;
use anyhow::{bail, ensure, Context, Result};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Response, StatusCode, Uri};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{sleep_until, timeout, Instant};

const CONNECT: Duration = Duration::from_secs(5);
/// An answer may have to be spoken first. The core gives up after 60 seconds.
const ANSWER: Duration = Duration::from_secs(50);
/// Whoever is still thinking about the rest of an answer may take a while.
const STALLED: Duration = Duration::from_secs(30);
/// How often to say that more is coming.
const SIGN_OF_LIFE: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 3_000 });
/// How far ahead of the ear it reads.
const AHEAD: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// Where the sound begins at the latest.
const MOST_BEFORE: usize = 64 * 1024;
/// How much is passed on at once.
const PIECE: usize = 16 * 1024;

pub enum Piece {
    /// It begins.
    Format(Format),
    Sound(Vec<u8>),
}

/// Plays the last one, and the others before it. Those may be missing: Home Assistant sends a chime
/// before an announcement, sometimes as an MP3, and the announcement matters more. Nothing plays
/// before all of them are there, or there would be a gap after the chime.
pub async fn fetch(addresses: Vec<String>, home: IpAddr, to: mpsc::Sender<Piece>) -> Result<()> {
    let mut all = JoinSet::new();
    let last = addresses.len().checked_sub(1);
    let last = last.context("there is no address")?;
    for (i, address) in addresses.into_iter().enumerate() {
        all.spawn(async move { (i, open(&address, home).await) });
    }
    let mut files = BTreeMap::new();
    while let Some(opened) = all.join_next().await {
        match opened? {
            (i, Ok(file)) => {
                files.insert(i, file);
            }
            (i, Err(why)) if i == last => return Err(why),
            _ => {}
        }
    }
    let mut out = Out {
        to,
        format: None,
        began: Instant::now(),
        sent: 0,
    };
    for (_, file) in files {
        file.play(&mut out).await?;
    }
    Ok(())
}

/// Where the sound goes, and how much of it there was.
struct Out {
    to: mpsc::Sender<Piece>,
    format: Option<Format>,
    began: Instant,
    sent: u64,
}

impl Out {
    async fn begin(&mut self, format: Format) -> Result<()> {
        match self.format {
            None => {
                self.format = Some(format);
                self.began = Instant::now();
                self.to.send(Piece::Format(format)).await?;
            }
            // Home Assistant converts both parts into the format that it was asked for.
            Some(first) => ensure!(first == format, "its parts don't fit together"),
        }
        Ok(())
    }

    async fn sound(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(format) = self.format else {
            return Ok(());
        };
        for piece in bytes.chunks(PIECE) {
            let played = self.began + format.duration(self.sent);
            // `None` if it is time already.
            if let Some(at) = played.checked_sub(AHEAD) {
                sleep_until(at).await;
            }
            self.sent += piece.len() as u64;
            self.to.send(Piece::Sound(piece.to_vec())).await?;
        }
        Ok(())
    }
}

/// A WAV file on its way, of which the beginning is here.
struct File {
    body: Incoming,
    format: Format,
    data: Vec<u8>,
    /// How much sound there still is.
    left: u64,
}

async fn open(address: &str, home: IpAddr) -> Result<File> {
    let place = Place::of(address, home)?;
    let answer = timeout(ANSWER, place.ask()).await;
    let answer = answer.context("no answer in time")??;
    ensure!(
        answer.status() == StatusCode::OK,
        "Home Assistant answers {}",
        answer.status().as_u16()
    );
    let mut body = answer.into_body();
    let mut start = Vec::new();
    loop {
        let data = timeout(ANSWER, next(&mut body)).await;
        let data = data.context("the sound doesn't begin")??;
        start.extend(data.context("no sound in it")?);
        if let Some((format, at, left)) = header(&start)? {
            return Ok(File {
                body,
                format,
                data: start.split_off(at),
                left,
            });
        }
        ensure!(start.len() < MOST_BEFORE, "no sound in it");
    }
}

impl File {
    async fn play(mut self, out: &mut Out) -> Result<()> {
        out.begin(self.format).await?;
        loop {
            // What comes after the sound, such as a title, isn't sound.
            let most = usize::try_from(self.left).unwrap_or(usize::MAX);
            let take = self.data.len().min(most);
            out.sound(&self.data[..take]).await?;
            self.left -= take as u64;
            if self.left == 0 {
                return Ok(());
            }
            let more = next(&mut self.body);
            tokio::pin!(more);
            let began = Instant::now();
            self.data = loop {
                match timeout(SIGN_OF_LIFE, &mut more).await {
                    Ok(data) => match data? {
                        Some(data) => break data,
                        None => return Ok(()),
                    },
                    Err(_) => {
                        ensure!(began.elapsed() < STALLED, "the sound stalled");
                        out.to.send(Piece::Sound(vec![])).await?;
                    }
                }
            };
        }
    }
}

async fn next(body: &mut Incoming) -> Result<Option<Vec<u8>>> {
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.context("the sound broke off")?.into_data() {
            return Ok(Some(data.into()));
        }
    }
    Ok(None)
}

/// Where to go for an address.
#[derive(Debug, PartialEq)]
struct Place {
    home: IpAddr,
    port: u16,
    is_encrypted: bool,
    name: String,
    /// The name with the port, if it was in the address.
    host: String,
    path: String,
}

impl Place {
    fn of(address: &str, home: IpAddr) -> Result<Place> {
        // Something on this speaker can't be Home Assistant.
        ensure!(cfg!(test) || !home.is_loopback(), "that is this speaker");
        let uri: Uri = address.parse().ok().context("the address can't be read")?;
        let is_encrypted = match uri.scheme_str() {
            Some("http") => false,
            Some("https") => true,
            _ => bail!("not an address on the web"),
        };
        let authority = uri.authority().context("the address has no name")?;
        ensure!(
            !authority.as_str().contains('@'),
            "an address with a password"
        );
        let name = authority.host();
        ensure!(!name.is_empty(), "the address has no name");
        if let Ok(address) = name.trim_matches(['[', ']']).parse::<IpAddr>() {
            ensure!(
                address == home,
                "it isn't on Home Assistant, but on another device"
            );
        }
        let usual = if is_encrypted { 443 } else { 80 };
        let port = authority.port_u16().unwrap_or(usual);
        // The firewall keeps everything on this speaker away from other devices' dashboards. Without
        // this, the log would only say that there is no connection.
        let is_blocked = is_private(home) && SERVICES.contains(&port);
        ensure!(
            !is_blocked,
            "the speaker blocks port {port} at home, use Home Assistant's own port"
        );
        let path = uri.path_and_query().map_or("/", |path| path.as_str());
        Ok(Place {
            home,
            port,
            is_encrypted,
            name: name.to_string(),
            host: authority.to_string(),
            path: path.to_string(),
        })
    }

    async fn ask(&self) -> Result<Response<Incoming>> {
        let tcp = timeout(CONNECT, TcpStream::connect((self.home, self.port))).await;
        let tcp = tcp
            .context("no connection in time")?
            .context("no connection")?;
        let trusted = self.is_encrypted.then(http::browsers);
        http::ask(tcp, trusted, &self.name, &self.host, &self.path).await
    }
}

/// Reads the beginning of a WAV file. Returns the format, where the sound begins and how long it is, or
/// `None` if more is needed.
fn header(bytes: &[u8]) -> Result<Option<(Format, usize, u64)>> {
    if bytes.len() < 12 {
        return Ok(None);
    }
    ensure!(
        bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WAVE",
        "not a WAV file"
    );
    let (mut at, mut format) = (12, None);
    loop {
        let Some(head) = bytes.get(at..at + 8) else {
            return Ok(None);
        };
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        at += 8;
        if head.starts_with(b"data") {
            let format = format.context("a WAV file without a format")?;
            // Whoever is still speaking can't know how long it gets.
            let is_known = size != 0 && size < 0x7FFF_0000;
            let length = if is_known { size.into() } else { u64::MAX };
            return Ok(Some((format, at, length)));
        }
        if head.starts_with(b"fmt ") {
            let Some(fields) = bytes.get(at..at + 16) else {
                return Ok(None);
            };
            let number = |i: usize| u64::from(u16::from_le_bytes([fields[i], fields[i + 1]]));
            // 1 is plain samples, and 0xFFFE says that more about it follows.
            ensure!(matches!(number(0), 1 | 0xFFFE), "compressed sound");
            let rate = number(4) | number(6) << 16;
            ensure!(number(14) % 8 == 0, "odd samples");
            format = Some(Format::new(rate, number(14) / 8, number(2))?);
        }
        let size = size as usize;
        ensure!(size < MOST_BEFORE, "no sound in it");
        at += size + size % 2;
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A WAV file with `ms` of sound. If it is `open`, it doesn't say how long it is.
    pub fn wav(ms: usize, open: bool) -> Vec<u8> {
        let sound = 9_000i16.to_le_bytes().repeat(48 * ms);
        let size = if open { u32::MAX } else { sound.len() as u32 };
        let mut wav = b"RIFF\0\0\0\0WAVE".to_vec();
        wav.extend(b"LIST\x03\0\0\0abc\0"); // with a byte to fill up
        wav.extend(b"fmt \x10\0\0\0\x01\0\x01\0");
        wav.extend(48_000u32.to_le_bytes());
        wav.extend(96_000u32.to_le_bytes());
        wav.extend([2, 0, 16, 0]);
        wav.extend(b"data");
        wav.extend(size.to_le_bytes());
        wav.extend(sound);
        wav
    }

    /// Home Assistant's web server, with an answer for each path. It notes who has asked for what.
    pub async fn serve(answers: Vec<(&'static str, Vec<u8>)>) -> (u16, mpsc::Receiver<String>) {
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = door.local_addr().unwrap().port();
        let (note, asked) = mpsc::channel(16);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = door.accept().await {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                let path = request.split(' ').nth(1).unwrap().to_string();
                let _ = note.try_send(request);
                let answer = answers.iter().find(|(p, _)| *p == path);
                let (status, body) = match answer {
                    Some((_, body)) => ("200 OK", body.clone()),
                    None => ("302 Found\r\nLocation: /good", vec![]),
                };
                tokio::spawn(async move {
                    let head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n");
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        (port, asked)
    }

    const HERE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    /// Everything that arrives, in bytes, and how it ended.
    async fn all(addresses: Vec<String>) -> (usize, Result<()>) {
        let (to, mut from) = mpsc::channel(4);
        let work = tokio::spawn(fetch(addresses, HERE, to));
        let mut bytes = 0;
        while let Some(piece) = from.recv().await {
            if let Piece::Sound(sound) = piece {
                bytes += sound.len();
            }
        }
        (bytes, work.await.unwrap())
    }

    #[tokio::test]
    async fn both_parts_are_played_and_a_missing_chime_does_no_harm() {
        let (port, mut asked) = serve(vec![
            ("/chime", wav(100, false)),
            ("/good?x=1", wav(200, true)),
            ("/mp3", b"ID3 and something".to_vec()),
        ])
        .await;
        let at = |path: &str| format!("http://home.example:{port}{path}");
        let (bytes, end) = all(vec![at("/chime"), at("/good?x=1")]).await;
        assert!(end.is_ok());
        assert_eq!(bytes, 300 * 96);
        // The name stays in the request, but isn't looked up.
        let request = asked.recv().await.unwrap().to_lowercase();
        assert!(request.contains(&format!("host: home.example:{port}\r\n")));

        for chime in ["/mp3", "/nothing"] {
            let (bytes, end) = all(vec![at(chime), at("/good?x=1")]).await;
            assert!(end.is_ok() && bytes == 200 * 96, "{chime}");
        }
        for bad in ["/mp3", "/nothing"] {
            assert!(all(vec![at(bad)]).await.1.is_err());
        }
    }

    #[tokio::test]
    async fn it_reads_no_faster_than_people_listen() {
        let (port, _asked) = serve(vec![("/long", wav(60_000, true))]).await;
        let (to, mut from) = mpsc::channel(4);
        let work = tokio::spawn(fetch(vec![format!("http://x:{port}/long")], HERE, to));
        let (began, mut bytes) = (Instant::now(), 0);
        while began.elapsed() < Duration::from_millis(500) {
            if let Ok(Some(Piece::Sound(sound))) =
                timeout(Duration::from_millis(50), from.recv()).await
            {
                bytes += sound.len();
            }
        }
        let ms = bytes / 96;
        assert!((1_000..2_500).contains(&ms), "{ms} ms in half a second");
        work.abort();
    }

    #[tokio::test]
    async fn an_answer_may_pause() {
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = door.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = door.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            stream.write_all(&wav(100, true)).await.unwrap();
            tokio::time::sleep(SIGN_OF_LIFE * 5).await;
            stream.write_all(&[7; 9_600]).await.unwrap();
        });
        let (to, mut from) = mpsc::channel(16);
        tokio::spawn(fetch(vec![format!("http://x:{port}/")], HERE, to));
        let (mut bytes, mut signs) = (0, 0);
        while let Some(piece) = from.recv().await {
            if let Piece::Sound(sound) = piece {
                bytes += sound.len();
                signs += usize::from(sound.is_empty());
            }
        }
        assert_eq!(bytes, 2 * 9_600);
        assert!((2..=6).contains(&signs), "{signs}");
    }

    #[test]
    fn it_only_goes_to_home_assistant() {
        let home: IpAddr = "192.168.1.10".parse().unwrap();
        let place = Place::of("https://ha.example:8123/api/tts?x=1", home).unwrap();
        assert_eq!((place.home, place.port), (home, 8123));
        assert!(place.is_encrypted);
        assert_eq!((&*place.name, &*place.path), ("ha.example", "/api/tts?x=1"));
        // The firewall doesn't let these through at home, but on the internet it does.
        for address in ["http://192.168.1.10/x", "https://ha.example/x"] {
            let why = Place::of(address, home).unwrap_err().to_string();
            assert!(why.contains("Home Assistant's own port"), "{why}");
        }
        let away: IpAddr = "8.8.8.8".parse().unwrap();
        assert_eq!(Place::of("http://ha.example/x", away).unwrap().port, 80);
        assert_eq!(Place::of("https://ha.example/x", away).unwrap().port, 443);
        for bad in [
            "http://192.168.1.11/x",
            "http://127.0.0.1/x",
            "http://[::1]/x",
            "http://me:secret@ha.example/x",
            "ftp://ha.example/x",
            "file:///etc/shadow",
            "http://ha.example/x\r\nHost: evil",
            "http://",
            "/x",
            "",
        ] {
            assert!(Place::of(bad, home).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_wav_file_is_read_as_it_comes() {
        let wav = wav(1, false);
        let (format, at, length) = header(&wav).unwrap().unwrap();
        assert_eq!(format, Format::new(48_000, 2, 1).unwrap());
        assert_eq!((wav.len() - at, length), (96, 96));
        for part in 0..at {
            assert!(header(&wav[..part]).unwrap().is_none(), "{part}");
        }
        let broken = |i: usize, byte: u8| {
            let mut wav = wav.clone();
            wav[i] = byte;
            header(&wav).is_err()
        };
        assert!(broken(0, b'X') && broken(8, b'X'));
        assert!(broken(32, 3), "compressed");
        assert!(broken(34, 9), "nine channels");
        assert!(broken(46, 24), "samples of 24 bits");
        assert!(broken(19, 0xFF), "a part of 4 GB");
    }
}
