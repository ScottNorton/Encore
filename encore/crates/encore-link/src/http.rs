//! Requests over a connection that is already open and checked. One connection per request.

use crate::{unreachable, Address, Stream};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use encore_common::app_link::{Answer, LinkError};
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Body, Frame};
use hyper::client::conn::http1;
use hyper::{header, Method, Request};
use hyper_util::rt::TokioIo;
use std::error::Error;
use std::io;
use std::time::Duration;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

/// More than the speaker's longest log.
const MAX_ANSWER: usize = 16 * 1024 * 1024;
/// How long either side of an upload may keep the other waiting for the next piece.
const MAX_PAUSE: Duration = Duration::from_secs(60);
/// The speaker answers a firmware image only once it is written to flash.
const MAX_FLASHING: Duration = Duration::from_secs(15 * 60);

pub async fn request(
    stream: Stream,
    address: &Address,
    method: Method,
    path: &str,
    json: Option<String>,
) -> Result<Answer, LinkError> {
    let mut request = start(address, method, path)?;
    if json.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let request = request
        .body(Full::new(Bytes::from(json.unwrap_or_default())))
        .map_err(|e| unreachable(&e.to_string()))?;
    exchange(stream, request).await.map(text)
}

/// A picture as a `data:` address, which a page can show without a connection of its own.
pub async fn picture(stream: Stream, address: &Address, path: &str) -> Result<String, LinkError> {
    let request = start(address, Method::GET, path)?
        .body(Full::new(Bytes::new()))
        .map_err(|e| unreachable(&e.to_string()))?;
    let (status, body) = exchange(stream, request).await?;
    let kind = match &body[..] {
        [0xFF, 0xD8, 0xFF, ..] => "jpeg",
        [0x89, b'P', b'N', b'G', ..] => "png",
        [b'G', b'I', b'F', b'8', ..] => "gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "webp",
        _ => return Err(unreachable("not a picture")),
    };
    if status != 200 {
        return Err(unreachable("no picture"));
    }
    Ok(format!(
        "data:image/{kind};base64,{}",
        STANDARD.encode(body)
    ))
}

fn start(
    address: &Address,
    method: Method,
    path: &str,
) -> Result<hyper::http::request::Builder, LinkError> {
    if !path.starts_with('/') {
        return Err(unreachable("not a path"));
    }
    Ok(Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, address.to_string()))
}

async fn exchange<B>(stream: Stream, request: Request<B>) -> Result<(u16, Bytes), LinkError>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let broken = |e: hyper::Error| unreachable(&e.to_string());
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(broken)?;
    // Ends the connection when nobody waits for the answer any more.
    let mut task = JoinSet::new();
    task.spawn(connection);
    let response = sender.send_request(request).await.map_err(broken)?;
    let status = response.status().as_u16();
    let body = Limited::new(response.into_body(), MAX_ANSWER)
        .collect()
        .await
        .map_err(|e| unreachable(&e.to_string()))?
        .to_bytes();
    Ok((status, body))
}

fn text((status, body): (u16, Bytes)) -> Answer {
    Answer {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// A file on its way to the speaker, piece by piece.
pub struct Upload {
    pieces: mpsc::Sender<Bytes>,
    answer: JoinHandle<Result<Answer, LinkError>>,
}

impl Upload {
    pub(crate) async fn start(
        stream: Stream,
        address: &Address,
        path: &str,
        size: u64,
    ) -> Result<Self, LinkError> {
        let (pieces, waiting) = mpsc::channel::<Bytes>(1);
        // A file that stops halfway has to break the connection. The speaker must never
        // take half a file for a whole one.
        let body = futures::stream::try_unfold((waiting, size), |(mut waiting, left)| async move {
            if left == 0 {
                return Ok(None);
            }
            let piece = timeout(MAX_PAUSE, waiting.next()).await;
            let piece = piece.ok().flatten().ok_or(io::ErrorKind::UnexpectedEof)?;
            let left = left
                .checked_sub(piece.len() as u64)
                .ok_or(io::ErrorKind::InvalidData)?;
            Ok::<_, io::Error>(Some((Frame::data(piece), (waiting, left))))
        });
        let request = start(address, Method::POST, path)?
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, size)
            .body(StreamBody::new(body))
            .map_err(|e| unreachable(&e.to_string()))?;
        Ok(Self {
            pieces,
            answer: tokio::spawn(async { exchange(stream, request).await.map(text) }),
        })
    }

    /// Hands over the next piece, and waits while the network is behind. False if the speaker
    /// takes no more; [`Upload::finish`] says why. One that has gone silent is given up.
    pub async fn send(&mut self, piece: Vec<u8>) -> bool {
        match timeout(MAX_PAUSE, self.pieces.send(piece.into())).await {
            Ok(sent) => sent.is_ok(),
            Err(_) => {
                self.answer.abort();
                false
            }
        }
    }

    /// Waits for the speaker's answer.
    pub async fn finish(self) -> Result<Answer, LinkError> {
        drop(self.pieces);
        let task = self.answer.abort_handle();
        match timeout(MAX_FLASHING, self.answer).await {
            Ok(Ok(answer)) => answer,
            _ => {
                task.abort();
                Err(unreachable("no answer to the upload"))
            }
        }
    }
}
