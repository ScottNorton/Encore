//! SSRF-safe streaming HTTP/HTTPS WAV fetcher for ESPHome TTS and announcements.
//!
//! Security properties:
//! - Only `http://` and `https://` URLs without embedded credentials or control chars.
//! - Rejects loopback, link-local, unspecified, and multicast peer IPs (except in unit tests).
//! - Pins the TCP socket directly to the authenticated Home Assistant peer IP (no DNS).
//! - If the URL host is an IP literal, it must match the connected peer IP.
//! - For HTTPS (e.g., DuckDNS/Let's Encrypt on port 8123), verifies TLS against
//!   `webpki-roots` using the URL hostname as SNI while keeping TCP pinned to `peer_ip`.
//! - Never follows HTTP redirects (any non-200 status is rejected).
//! - Streams chunk-by-chunk with strict timeouts, a 16 MiB raw byte cap, and
//!   support for `Transfer-Encoding: chunked` and streaming WAV lengths (`0xFFFFFFFF`).

use crate::voice::audio::decode_tts_to_mixer_stereo;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_WAV_METADATA_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
const IO_BUF_BYTES: usize = 8192;

/// Errors returned while fetching or decoding a streaming WAV URL.
#[derive(Debug, Clone)]
pub enum AudioStreamError {
    InvalidUrl(String),
    BlockedHost(String),
    Http(String),
    NotWav(String),
    Io(String),
}

impl fmt::Display for AudioStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(m) => write!(f, "invalid audio URL: {m}"),
            Self::BlockedHost(m) => write!(f, "blocked audio host: {m}"),
            Self::Http(m) => write!(f, "HTTP error: {m}"),
            Self::NotWav(m) => write!(f, "not a supported PCM WAV stream: {m}"),
            Self::Io(m) => write!(f, "I/O error: {m}"),
        }
    }
}

impl std::error::Error for AudioStreamError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedUrl {
    https: bool,
    host: String,
    host_header: String,
    port: u16,
    path_and_query: String,
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

fn is_disallowed_peer_ip(ip: IpAddr) -> bool {
    match normalize_ip(ip) {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xFFC0) == 0xFE80 // fe80::/10 link-local
        }
    }
}

fn parse_url(raw: &str) -> Result<ParsedUrl, AudioStreamError> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(AudioStreamError::InvalidUrl(
            "control character in URL".into(),
        ));
    }
    let (https, rest) = if let Some(r) = raw.strip_prefix("http://") {
        (false, r)
    } else if let Some(r) = raw.strip_prefix("https://") {
        (true, r)
    } else {
        return Err(AudioStreamError::InvalidUrl(
            "only http:// and https:// URLs are permitted".into(),
        ));
    };

    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let (auth, tail) = rest.split_at(idx);
            let pq = if tail.starts_with('/') {
                tail.to_string()
            } else {
                format!("/{tail}")
            };
            (auth, pq)
        }
        None => (rest, "/".to_string()),
    };

    if authority.is_empty() || authority.contains('@') {
        return Err(AudioStreamError::InvalidUrl(
            "empty authority or credentials not allowed".into(),
        ));
    }

    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(bracket_rest) = authority.strip_prefix('[') {
        let end = bracket_rest
            .find(']')
            .ok_or_else(|| AudioStreamError::InvalidUrl("unclosed IPv6 literal".into()))?;
        let h = &bracket_rest[..end];
        let after = &bracket_rest[end + 1..];
        let p = if after.is_empty() {
            default_port
        } else if let Some(port_str) = after.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| AudioStreamError::InvalidUrl("invalid port".into()))?
        } else {
            return Err(AudioStreamError::InvalidUrl(
                "malformed IPv6 authority".into(),
            ));
        };
        (h.to_string(), p)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        let p = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| AudioStreamError::InvalidUrl("invalid port".into()))?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), default_port)
    };

    if host.is_empty() {
        return Err(AudioStreamError::InvalidUrl("missing host".into()));
    }

    let host_header = if host.contains(':') {
        if port == default_port {
            format!("[{host}]")
        } else {
            format!("[{host}]:{port}")
        }
    } else if port == default_port {
        host.clone()
    } else {
        format!("{host}:{port}")
    };

    Ok(ParsedUrl {
        https,
        host,
        host_header,
        port,
        path_and_query,
    })
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for Transport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl Transport {
    async fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.write_all(bytes).await,
            Self::Tls(s) => s.write_all(bytes).await,
        }
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush().await,
            Self::Tls(s) => s.flush().await,
        }
    }
}

/// Fetch a PCM WAV stream from `url` pinned to `peer_ip` and emit 48 kHz stereo `i32`
/// sample blocks into `tx`.
pub async fn stream_wav_url(
    url: &str,
    peer_ip: IpAddr,
    tx: mpsc::Sender<Vec<i32>>,
) -> Result<(), AudioStreamError> {
    stream_wav_url_inner(url, peer_ip, tx, false).await
}

#[cfg(test)]
pub(super) async fn stream_wav_url_for_test(
    url: &str,
    peer_ip: IpAddr,
    tx: mpsc::Sender<Vec<i32>>,
) -> Result<(), AudioStreamError> {
    stream_wav_url_inner(url, peer_ip, tx, true).await
}

async fn stream_wav_url_inner(
    url: &str,
    peer_ip: IpAddr,
    tx: mpsc::Sender<Vec<i32>>,
    allow_loopback: bool,
) -> Result<(), AudioStreamError> {
    let peer_ip = normalize_ip(peer_ip);
    if !allow_loopback && is_disallowed_peer_ip(peer_ip) {
        return Err(AudioStreamError::BlockedHost(format!(
            "peer IP {peer_ip} is not allowed"
        )));
    }

    let parsed = parse_url(url)?;

    // If URL specifies an IP literal, it must match the authenticated HA peer IP.
    if let Ok(url_ip) = parsed.host.parse::<IpAddr>() {
        if normalize_ip(url_ip) != peer_ip {
            return Err(AudioStreamError::BlockedHost(format!(
                "URL IP {url_ip} does not match Home Assistant peer {peer_ip}"
            )));
        }
    }

    let target = SocketAddr::new(peer_ip, parsed.port);
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(target))
        .await
        .map_err(|_| AudioStreamError::Io("connect timed out".into()))?
        .map_err(|e| AudioStreamError::Io(format!("connect failed: {e}")))?;

    let mut stream = if parsed.https {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(cfg));
        let server_name = ServerName::try_from(parsed.host.clone())
            .map_err(|_| AudioStreamError::InvalidUrl("invalid TLS server name".into()))?;
        let tls = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .map_err(|_| AudioStreamError::Io("TLS handshake timed out".into()))?
            .map_err(|e| AudioStreamError::Io(format!("TLS handshake failed: {e}")))?;
        Transport::Tls(Box::new(tls))
    } else {
        Transport::Plain(tcp)
    };

    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: Encore\r\n\r\n",
        parsed.path_and_query, parsed.host_header
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| AudioStreamError::Io(format!("send request: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| AudioStreamError::Io(format!("flush request: {e}")))?;

    let (header_bytes, initial_body) = read_http_headers(&mut stream).await?;
    let header_info = parse_http_response_headers(&header_bytes)?;

    let mut body = BodyReader::new(
        stream,
        initial_body,
        header_info.chunked,
        header_info.content_length,
    );

    stream_wav_body(&mut body, tx).await
}

struct HttpHeaderInfo {
    chunked: bool,
    content_length: Option<usize>,
}

async fn read_http_headers(stream: &mut Transport) -> Result<(Vec<u8>, Vec<u8>), AudioStreamError> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    tokio::time::timeout(HEADER_TIMEOUT, async {
        loop {
            if let Some(pos) = find_header_end(&buf) {
                let tail = buf.split_off(pos + 4);
                buf.truncate(pos);
                return Ok((buf, tail));
            }
            if buf.len() >= MAX_HEADER_BYTES {
                return Err(AudioStreamError::Http("response headers too large".into()));
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| AudioStreamError::Io(format!("read headers: {e}")))?;
            if n == 0 {
                return Err(AudioStreamError::Http(
                    "EOF before response headers ended".into(),
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
    })
    .await
    .map_err(|_| AudioStreamError::Http("header read timed out".into()))?
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_response_headers(raw: &[u8]) -> Result<HttpHeaderInfo, AudioStreamError> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| AudioStreamError::Http("non-UTF-8 response headers".into()))?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| AudioStreamError::Http("missing status line".into()))?;
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| AudioStreamError::Http(format!("malformed status line: {status_line}")))?;
    // Strictly reject non-200 (including all 3xx redirects — no cross-host chasing).
    if status_code != 200 {
        return Err(AudioStreamError::Http(format!(
            "unexpected status code {status_code}"
        )));
    }

    let mut chunked = false;
    let mut content_length = None;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let lname = name.trim().to_ascii_lowercase();
            let v = val.trim();
            if lname == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            } else if lname == "content-length" {
                if let Ok(cl) = v.parse::<usize>() {
                    content_length = Some(cl);
                }
            }
        }
    }
    if chunked {
        content_length = None;
    }
    Ok(HttpHeaderInfo {
        chunked,
        content_length,
    })
}

/// Incremental HTTP body reader supporting `Content-Length`, `Transfer-Encoding: chunked`,
/// and connection-close EOF, bounded by `MAX_BODY_BYTES`.
struct BodyReader {
    stream: Transport,
    raw: Vec<u8>,
    raw_pos: usize,
    chunked: bool,
    chunk_remaining: usize,
    chunk_done: bool,
    content_length: Option<usize>,
    total_bytes: usize,
}

impl BodyReader {
    fn new(
        stream: Transport,
        initial: Vec<u8>,
        chunked: bool,
        content_length: Option<usize>,
    ) -> Self {
        Self {
            stream,
            raw: initial,
            raw_pos: 0,
            chunked,
            chunk_remaining: 0,
            chunk_done: false,
            content_length,
            total_bytes: 0,
        }
    }

    async fn fill_raw(&mut self) -> Result<usize, AudioStreamError> {
        if self.raw_pos > 0 {
            self.raw.drain(..self.raw_pos);
            self.raw_pos = 0;
        }
        let mut tmp = [0u8; IO_BUF_BYTES];
        let n = tokio::time::timeout(READ_TIMEOUT, self.stream.read(&mut tmp))
            .await
            .map_err(|_| AudioStreamError::Io("body read timed out".into()))?
            .map_err(|e| AudioStreamError::Io(format!("read body: {e}")))?;
        self.raw.extend_from_slice(&tmp[..n]);
        Ok(n)
    }

    async fn read_raw_line(&mut self) -> Result<String, AudioStreamError> {
        loop {
            let slice = &self.raw[self.raw_pos..];
            if let Some(pos) = slice.windows(2).position(|w| w == b"\r\n") {
                let line = std::str::from_utf8(&slice[..pos])
                    .map_err(|_| AudioStreamError::Http("invalid chunk line encoding".into()))?
                    .to_string();
                self.raw_pos += pos + 2;
                return Ok(line);
            }
            if slice.len() > 256 {
                return Err(AudioStreamError::Http("chunk header line too long".into()));
            }
            if self.fill_raw().await? == 0 {
                return Err(AudioStreamError::Http(
                    "unexpected EOF in chunk header".into(),
                ));
            }
        }
    }

    async fn read_raw_exact(&mut self, len: usize) -> Result<(), AudioStreamError> {
        while self.raw.len() - self.raw_pos < len {
            if self.fill_raw().await? == 0 {
                return Err(AudioStreamError::Http(
                    "unexpected EOF in chunk trailer".into(),
                ));
            }
        }
        self.raw_pos += len;
        Ok(())
    }

    async fn read_chunk(&mut self, out: &mut Vec<u8>) -> Result<usize, AudioStreamError> {
        if self.total_bytes >= MAX_BODY_BYTES {
            return Err(AudioStreamError::Http(
                "audio stream exceeded 16 MiB cap".into(),
            ));
        }

        if self.chunked {
            if self.chunk_done {
                return Ok(0);
            }
            if self.chunk_remaining == 0 {
                let line = self.read_raw_line().await?;
                let hex_part = line.split(';').next().unwrap_or("").trim();
                let size = usize::from_str_radix(hex_part, 16)
                    .map_err(|_| AudioStreamError::Http(format!("bad chunk size: {hex_part}")))?;
                if size == 0 {
                    self.chunk_done = true;
                    return Ok(0);
                }
                self.chunk_remaining = size;
            }

            if self.raw_pos >= self.raw.len() && self.fill_raw().await? == 0 {
                return Err(AudioStreamError::Http("unexpected EOF mid-chunk".into()));
            }

            let avail = self.raw.len() - self.raw_pos;
            let take = avail
                .min(self.chunk_remaining)
                .min(MAX_BODY_BYTES - self.total_bytes);
            out.extend_from_slice(&self.raw[self.raw_pos..self.raw_pos + take]);
            self.raw_pos += take;
            self.chunk_remaining -= take;
            self.total_bytes += take;
            if self.chunk_remaining == 0 {
                self.read_raw_exact(2).await?; // consume trailing CRLF
            }
            Ok(take)
        } else {
            if let Some(cl) = self.content_length {
                if self.total_bytes >= cl {
                    return Ok(0);
                }
            }
            if self.raw_pos >= self.raw.len() && self.fill_raw().await? == 0 {
                return Ok(0);
            }
            let avail = self.raw.len() - self.raw_pos;
            let mut take = avail.min(MAX_BODY_BYTES - self.total_bytes);
            if let Some(cl) = self.content_length {
                take = take.min(cl - self.total_bytes);
            }
            out.extend_from_slice(&self.raw[self.raw_pos..self.raw_pos + take]);
            self.raw_pos += take;
            self.total_bytes += take;
            Ok(take)
        }
    }
}

struct WavFormat {
    sample_rate: u32,
    channels: u16,
}

async fn read_body_exact(
    body: &mut BodyReader,
    buf: &mut Vec<u8>,
    target: usize,
) -> Result<bool, AudioStreamError> {
    while buf.len() < target {
        if body.read_chunk(buf).await? == 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn stream_wav_body(
    body: &mut BodyReader,
    tx: mpsc::Sender<Vec<i32>>,
) -> Result<(), AudioStreamError> {
    let mut pending = Vec::with_capacity(IO_BUF_BYTES);
    if !read_body_exact(body, &mut pending, 12).await? {
        return Err(AudioStreamError::NotWav(
            "stream shorter than RIFF header".into(),
        ));
    }
    if &pending[0..4] != b"RIFF" || &pending[8..12] != b"WAVE" {
        return Err(AudioStreamError::NotWav("missing RIFF/WAVE header".into()));
    }
    pending.drain(..12);

    let mut parsed_fmt: Option<WavFormat> = None;
    let mut meta_bytes = 0usize;
    let data_limit: Option<usize>;

    loop {
        if !read_body_exact(body, &mut pending, 8).await? {
            return Err(AudioStreamError::NotWav("EOF before data chunk".into()));
        }
        let chunk_id: [u8; 4] = [pending[0], pending[1], pending[2], pending[3]];
        let chunk_size = u32::from_le_bytes([pending[4], pending[5], pending[6], pending[7]]);
        pending.drain(..8);

        if &chunk_id == b"fmt " {
            if chunk_size < 16 || chunk_size > 4096 {
                return Err(AudioStreamError::NotWav("invalid fmt chunk size".into()));
            }
            let padded = (chunk_size as usize) + ((chunk_size as usize) & 1);
            meta_bytes += padded;
            if meta_bytes > MAX_WAV_METADATA_BYTES {
                return Err(AudioStreamError::NotWav("WAV header too large".into()));
            }
            if !read_body_exact(body, &mut pending, padded).await? {
                return Err(AudioStreamError::NotWav("truncated fmt chunk".into()));
            }
            let audio_format = u16::from_le_bytes([pending[0], pending[1]]);
            let channels = u16::from_le_bytes([pending[2], pending[3]]);
            let sample_rate = u32::from_le_bytes([pending[4], pending[5], pending[6], pending[7]]);
            let bits_per_sample = u16::from_le_bytes([pending[14], pending[15]]);
            pending.drain(..padded);

            if audio_format != 1 {
                return Err(AudioStreamError::NotWav(format!(
                    "unsupported audio format {audio_format} (expected PCM=1)"
                )));
            }
            if !(1..=2).contains(&channels) {
                return Err(AudioStreamError::NotWav(format!(
                    "unsupported channel count {channels}"
                )));
            }
            if bits_per_sample != 16 {
                return Err(AudioStreamError::NotWav(format!(
                    "unsupported bit depth {bits_per_sample} (expected 16)"
                )));
            }
            if !(8_000..=48_000).contains(&sample_rate) {
                return Err(AudioStreamError::NotWav(format!(
                    "unsupported sample rate {sample_rate}"
                )));
            }
            parsed_fmt = Some(WavFormat {
                sample_rate,
                channels,
            });
        } else if &chunk_id == b"data" {
            if parsed_fmt.is_none() {
                return Err(AudioStreamError::NotWav(
                    "data chunk preceded fmt chunk".into(),
                ));
            }
            // Streaming WAVs (ffmpeg pipe / streaming Piper) set size to 0xFFFFFFFF or 0.
            data_limit = if chunk_size == 0 || chunk_size == u32::MAX {
                None
            } else {
                Some(chunk_size as usize)
            };
            break;
        } else {
            // Skip ancillary subchunks (LIST, INFO, JUNK, fact, etc.).
            let padded = (chunk_size as usize).saturating_add((chunk_size as usize) & 1);
            meta_bytes = meta_bytes.saturating_add(padded);
            if meta_bytes > MAX_WAV_METADATA_BYTES {
                return Err(AudioStreamError::NotWav(
                    "WAV metadata exceeds 64 KiB".into(),
                ));
            }
            if !read_body_exact(body, &mut pending, padded).await? {
                return Err(AudioStreamError::NotWav(
                    "EOF skipping metadata chunk".into(),
                ));
            }
            pending.drain(..padded);
        }
    }

    let fmt = parsed_fmt.expect("checked above");
    let frame_bytes = (fmt.channels as usize) * 2;
    let mut emitted_bytes = 0usize;

    loop {
        if let Some(limit) = data_limit {
            if emitted_bytes >= limit {
                break;
            }
        }

        if pending.len() < frame_bytes {
            let n = body.read_chunk(&mut pending).await?;
            if n == 0 {
                break;
            }
        }

        let mut usable = pending.len();
        if let Some(limit) = data_limit {
            usable = usable.min(limit - emitted_bytes);
        }
        usable -= usable % frame_bytes;
        if usable == 0 {
            if let Some(limit) = data_limit {
                if limit - emitted_bytes < frame_bytes {
                    break;
                }
            }
            let n = body.read_chunk(&mut pending).await?;
            if n == 0 {
                break;
            }
            continue;
        }

        let pcm = pending[..usable].to_vec();
        pending.drain(..usable);
        emitted_bytes += usable;

        let stereo = decode_tts_to_mixer_stereo(&pcm, fmt.sample_rate, fmt.channels);
        if !stereo.is_empty() && tx.send(stereo).await.is_err() {
            // Receiver dropped (playback interrupted/stopped) — abort fetch immediately.
            return Ok(());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn build_wav(sample_rate: u32, channels: u16, samples: &[i16], streaming_len: bool) -> Vec<u8> {
        let mut data = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            data.extend_from_slice(&s.to_le_bytes());
        }
        let riff_len = if streaming_len {
            u32::MAX
        } else {
            36 + data.len() as u32
        };
        let data_len = if streaming_len {
            u32::MAX
        } else {
            data.len() as u32
        };
        let byte_rate = sample_rate * channels as u32 * 2;
        let block_align = channels * 2;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    #[test]
    fn url_and_ssrf_validation() {
        assert!(parse_url("file:///etc/passwd").is_err());
        assert!(parse_url("http://user:pass@192.168.1.10:8123/a.wav").is_err());
        assert!(parse_url("http://192.168.1.10:8123/a\r\n.wav").is_err());
        let p = parse_url("https://ha.example.com:8123/api/tts_proxy/abc.wav?token=1").unwrap();
        assert!(p.https);
        assert_eq!(p.host, "ha.example.com");
        assert_eq!(p.port, 8123);
        assert_eq!(p.path_and_query, "/api/tts_proxy/abc.wav?token=1");

        assert!(is_disallowed_peer_ip("127.0.0.1".parse().unwrap()));
        assert!(is_disallowed_peer_ip("169.254.1.1".parse().unwrap()));
        assert!(is_disallowed_peer_ip("0.0.0.0".parse().unwrap()));
        assert!(is_disallowed_peer_ip("224.0.0.251".parse().unwrap()));
        assert!(is_disallowed_peer_ip("::1".parse().unwrap()));
        assert!(is_disallowed_peer_ip("fe80::1".parse().unwrap()));
        assert!(!is_disallowed_peer_ip("192.168.1.10".parse().unwrap()));
    }

    #[tokio::test]
    async fn blocks_loopback_and_mismatched_ip_in_production_entry() {
        let (tx, _rx) = mpsc::channel(4);
        assert!(matches!(
            stream_wav_url(
                "http://127.0.0.1:8123/a.wav",
                "127.0.0.1".parse().unwrap(),
                tx.clone(),
            )
            .await,
            Err(AudioStreamError::BlockedHost(_))
        ));
        assert!(matches!(
            stream_wav_url(
                "http://192.168.1.99:8123/a.wav",
                "192.168.1.10".parse().unwrap(),
                tx,
            )
            .await,
            Err(AudioStreamError::BlockedHost(_))
        ));
    }

    #[tokio::test]
    async fn fetches_standard_and_chunked_streaming_wav_and_rejects_redirect_and_mp3() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ip = addr.ip();

        // 1. Standard finite WAV
        let wav = build_wav(48_000, 1, &[1000, -1000, 2000, -2000], false);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await.unwrap();
            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", wav.len());
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(&wav).await.unwrap();
            listener
        });
        let (tx, mut rx) = mpsc::channel(8);
        stream_wav_url_inner(&format!("http://{addr}/tts.wav"), ip, tx, true)
            .await
            .unwrap();
        let mut samples = Vec::new();
        while let Some(chunk) = rx.recv().await {
            samples.extend(chunk);
        }
        assert_eq!(samples.len(), 8);
        assert_eq!(samples[0], 1000 << 16);
        let listener = server.await.unwrap();

        // 2. Chunked transfer + 0xFFFFFFFF streaming WAV length
        let swav = build_wav(48_000, 1, &[500, 600], true);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            let part1 = &swav[..20];
            let part2 = &swav[20..];
            sock.write_all(format!("{:x}\r\n", part1.len()).as_bytes())
                .await
                .unwrap();
            sock.write_all(part1).await.unwrap();
            sock.write_all(b"\r\n").await.unwrap();
            sock.write_all(format!("{:x}\r\n", part2.len()).as_bytes())
                .await
                .unwrap();
            sock.write_all(part2).await.unwrap();
            sock.write_all(b"\r\n0\r\n\r\n").await.unwrap();
            listener
        });
        let (tx, mut rx) = mpsc::channel(8);
        stream_wav_url_inner(&format!("http://{addr}/stream.wav"), ip, tx, true)
            .await
            .unwrap();
        let mut samples = Vec::new();
        while let Some(chunk) = rx.recv().await {
            samples.extend(chunk);
        }
        assert_eq!(samples.len(), 4);
        assert_eq!(samples[0], 500 << 16);
        let listener = server.await.unwrap();

        // 3. Redirect (302) rejected
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://evil.example/a.wav\r\n\r\n")
                .await
                .unwrap();
            listener
        });
        let (tx, _rx) = mpsc::channel(4);
        assert!(matches!(
            stream_wav_url_inner(&format!("http://{addr}/redir"), ip, tx, true).await,
            Err(AudioStreamError::Http(_))
        ));
        let listener = server.await.unwrap();

        // 4. Non-WAV (MP3 ID3 header) returns NotWav
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await.unwrap();
            let mp3 = b"ID3\x03\x00\x00\x00\x00\x00\x00abcdef";
            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", mp3.len());
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(mp3).await.unwrap();
        });
        let (tx, _rx) = mpsc::channel(4);
        assert!(matches!(
            stream_wav_url_inner(&format!("http://{addr}/preannounce.mp3"), ip, tx, true).await,
            Err(AudioStreamError::NotWav(_))
        ));
        server.await.unwrap();
    }
}
