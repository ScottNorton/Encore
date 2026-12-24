//! What the dashboard may ask of the connection to the speaker.
//!
//! The rules about certificates are in `encore-link`. The dashboard's side of these commands is
//! `encore-wasm/src/link.rs`.

use base64::{engine::general_purpose::STANDARD, Engine};
use encore_common::app_link::{Answer, LinkError, SocketEvent};
use encore_link::{Address, Link, Newcomers, Upload, ANSWER_TIMEOUT};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tauri::ipc::Channel;
use tauri::State;
use tokio::sync::mpsc;

pub struct Connections {
    link: Link,
    last_id: AtomicU32,
    /// The live connection. There is one, whatever happens to the page that opened it.
    socket: Mutex<Option<Live>>,
    uploads: Mutex<HashMap<u32, Arc<tokio::sync::Mutex<Upload>>>>,
}

struct Live {
    id: u32,
    outgoing: mpsc::Sender<String>,
}

impl Connections {
    pub fn new(file: PathBuf) -> Self {
        Self {
            link: Link::new(file),
            last_id: AtomicU32::new(0),
            socket: Mutex::new(None),
            uploads: Mutex::default(),
        }
    }

    fn next_id(&self) -> u32 {
        self.last_id.fetch_add(1, Ordering::Relaxed) + 1
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn broken(detail: &str) -> LinkError {
    LinkError::Unreachable {
        detail: detail.to_string(),
    }
}

/// Opens the live connection and closes the one before it. `chosen` means that the owner has
/// just picked this speaker, which is enough if it is the first one.
#[tauri::command]
pub async fn speaker_open(
    connections: State<'_, Connections>,
    host: String,
    chosen: bool,
    events: Channel<SocketEvent>,
) -> Result<u32, LinkError> {
    let id = connections.next_id();
    let new = if chosen {
        Newcomers::WelcomeTheFirst
    } else {
        Newcomers::Refuse
    };
    let address = Address::parse(&host)?;
    let mut socket = connections.link.open(&address, new).await?;

    {
        let mut live = lock(&connections.socket);
        if live.as_ref().is_some_and(|live| live.id > id) {
            return Err(broken("a newer connection took its place"));
        }
        *live = Some(Live {
            id,
            outgoing: socket.outgoing,
        });
    }
    tauri::async_runtime::spawn(async move {
        while let Some(text) = socket.incoming.recv().await {
            if events.send(SocketEvent::Message(text)).is_err() {
                return;
            }
        }
        events.send(SocketEvent::Closed).ok();
    });
    Ok(id)
}

/// Sends messages over the live connection, in this order.
#[tauri::command]
pub async fn speaker_send(
    connections: State<'_, Connections>,
    id: u32,
    messages: Vec<String>,
) -> Result<(), LinkError> {
    let outgoing = lock(&connections.socket)
        .as_ref()
        .filter(|live| live.id == id)
        .map(|live| live.outgoing.clone())
        .ok_or_else(|| broken("closed"))?;
    for message in messages {
        outgoing.send(message).await.map_err(|_| broken("closed"))?;
    }
    Ok(())
}

#[tauri::command]
pub async fn speaker_close(connections: State<'_, Connections>, id: u32) -> Result<(), LinkError> {
    lock(&connections.socket).take_if(|live| live.id == id);
    Ok(())
}

/// The owner accepts the certificate with this fingerprint at this address.
#[tauri::command]
pub async fn speaker_accept(
    connections: State<'_, Connections>,
    host: String,
    fingerprint: String,
) -> Result<(), LinkError> {
    let address = Address::parse(&host)?;
    connections.link.accept(&address, &fingerprint).await
}

#[tauri::command]
pub async fn speaker_request(
    connections: State<'_, Connections>,
    host: String,
    method: String,
    path: String,
    json: Option<String>,
    limit_ms: Option<u64>,
) -> Result<Answer, LinkError> {
    let address = Address::parse(&host)?;
    let limit = limit_ms.map_or(ANSWER_TIMEOUT, Duration::from_millis);
    let method = method.parse().map_err(|_| broken("not a method"))?;
    (connections.link)
        .request(&address, method, &path, json, limit)
        .await
}

#[tauri::command]
pub async fn speaker_picture(
    connections: State<'_, Connections>,
    host: String,
    path: String,
) -> Result<String, LinkError> {
    let address = Address::parse(&host)?;
    connections.link.picture(&address, &path).await
}

/// Files go over in pieces, because on Android a command can only carry text.
#[tauri::command]
pub async fn speaker_upload_start(
    connections: State<'_, Connections>,
    host: String,
    path: String,
    size: u64,
) -> Result<u32, LinkError> {
    let address = Address::parse(&host)?;
    let upload = connections.link.upload(&address, &path, size).await?;
    let id = connections.next_id();
    lock(&connections.uploads).insert(id, Arc::new(tokio::sync::Mutex::new(upload)));
    Ok(id)
}

/// Sends the next piece, as base64. False if the speaker takes no more.
#[tauri::command]
pub async fn speaker_upload_piece(
    connections: State<'_, Connections>,
    id: u32,
    piece: String,
) -> Result<bool, LinkError> {
    let upload = lock(&connections.uploads).get(&id).cloned();
    let upload = upload.ok_or_else(|| broken("no such upload"))?;
    let piece = STANDARD
        .decode(piece)
        .map_err(|_| broken("a damaged piece"))?;
    let taken = upload.lock().await.send(piece).await;
    Ok(taken)
}

#[tauri::command]
pub async fn speaker_upload_finish(
    connections: State<'_, Connections>,
    id: u32,
) -> Result<Answer, LinkError> {
    let upload = lock(&connections.uploads).remove(&id);
    let upload = upload
        .and_then(Arc::into_inner)
        .ok_or_else(|| broken("no such upload"))?;
    upload.into_inner().finish().await
}
