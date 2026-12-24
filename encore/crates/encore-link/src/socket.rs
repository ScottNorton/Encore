//! The live connection: JSON messages both ways over a WebSocket.

use crate::{unreachable, Address, Stream};
use bytes::Bytes;
use encore_common::app_link::LinkError;
use futures::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{interval, timeout, Instant};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async_with_config, WebSocketStream};

const QUEUE: usize = 256;
/// The longest thing a speaker says is a batch of log lines, which stays well below 1 MB.
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// A speaker that loses its power says no goodbye. So the app asks for a sign of life, and
/// gives up when nothing at all comes back.
const PING: Duration = Duration::from_secs(5);
const MAX_SILENCE: Duration = Duration::from_secs(15);

pub struct Socket {
    /// Messages for the speaker. Dropping it closes the connection.
    pub outgoing: mpsc::Sender<String>,
    /// Messages from the speaker. It ends when the connection does.
    pub incoming: mpsc::Receiver<String>,
}

impl Socket {
    pub(crate) async fn open(stream: Stream, address: &Address) -> Result<Self, LinkError> {
        let limits = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let url = format!("wss://{address}/ws");
        let (socket, _) = client_async_with_config(url, stream, Some(limits))
            .await
            .map_err(|e| unreachable(&e.to_string()))?;
        let (outgoing, to_speaker) = mpsc::channel(QUEUE);
        let (from_speaker, incoming) = mpsc::channel(QUEUE);
        tokio::spawn(carry(socket, to_speaker, from_speaker));
        Ok(Self { outgoing, incoming })
    }
}

async fn carry(
    socket: WebSocketStream<Stream>,
    mut to_speaker: mpsc::Receiver<String>,
    from_speaker: mpsc::Sender<String>,
) {
    let (mut write, mut read) = socket.split();
    let mut ping = interval(PING);
    let mut last_heard = Instant::now();
    loop {
        let message = tokio::select! {
            message = to_speaker.recv() => {
                let Some(message) = message else {
                    timeout(PING, write.close()).await.ok();
                    return;
                };
                Message::text(message)
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > MAX_SILENCE {
                    return;
                }
                Message::Ping(Bytes::new())
            }
            message = read.next() => {
                last_heard = Instant::now();
                match message {
                Some(Ok(Message::Text(text))) => {
                    if from_speaker.send(text.to_string()).await.is_err() {
                        return;
                    }
                }
                // Pings are answered by the library.
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
                }
                continue;
            }
        };
        if !matches!(timeout(MAX_SILENCE, write.send(message)).await, Ok(Ok(()))) {
            return;
        }
    }
}
