//! WebSocket handler for real-time messaging.
//!
//! Text frames carry JSON-serialized ServerMsg (server->client)
//! and ClientMsg (client->server). Binary frames still accepted
//! via rkyv for backward compatibility.

use super::AppState;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use encore_common::protocol::{ClientMsg, EncoreConfig};
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Far more than any message needs. Without a limit of our own it would be 64 MiB, on a speaker
/// with 512 MB, from anyone on the network.
const MAX_MESSAGE: usize = 256 * 1024;

/// Each message goes out before the next one, so this only has to fit the biggest.
const MAX_WAITING: usize = 512 * 1024;

/// WebSocket upgrade handler at /ws.
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    // Memory for a frame is set aside as soon as its size is known, so that needs the limit too.
    // The same goes for what waits to be sent: every ping is answered, and whoever sends them
    // without reading the answers could fill the memory with those.
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_WAITING)
        .on_upgrade(move |socket| handle_socket(socket, state))
}

/// Maximum time to wait for a WebSocket write before dropping the client.
/// If WiFi is congested, we drop the slow client rather than let backpressure
/// stall the tokio runtime (which would starve the watchdog and other tasks).
const WS_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Returns whether the client is still there. If the Wi-Fi is too slow for it, it isn't.
async fn send(socket: &mut WebSocket, text: String) -> bool {
    let sent = socket.send(Message::Text(text.into()));
    match tokio::time::timeout(WS_WRITE_TIMEOUT, sent).await {
        Ok(sent) => sent.is_ok(),
        Err(_) => {
            warn!("WebSocket: write timeout, dropping slow client");
            false
        }
    }
}

async fn handle_socket(mut socket: WebSocket, state: Arc<AppState>) {
    info!("WebSocket: client connected");
    let mut rx = state.ws_tx.subscribe();

    // Send boot mode on connect so the dashboard knows if we're in safe mode
    {
        let msg = encore_common::protocol::ServerMsg::BootMode {
            safe_mode: state.safe_mode,
            boot_source: state.boot_source.clone(),
            chips_stuck: crate::mcu::i2c::is_stuck(),
        };
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = socket.send(Message::Text(json.into())).await;
        }
    }

    // Send cached WiFi connect result if available (client may have missed it
    // during the AP/WiFi transition that drops the WebSocket)
    {
        let cached = state.wifi_result_cache.lock().ok().and_then(|g| g.clone());
        if let Some(result) = cached {
            let msg = encore_common::protocol::ServerMsg::WifiConnectResult(result);
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = socket.send(Message::Text(json.into())).await;
            }
        }
    }

    // Send cached network state so dashboard doesn't show "Loading..."
    {
        let cached = state
            .network_state_cache
            .lock()
            .ok()
            .and_then(|g| g.clone());
        if let Some(net_state) = cached {
            let msg = encore_common::protocol::ServerMsg::NetworkChanged(net_state);
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = socket.send(Message::Text(json.into())).await;
            }
        }
    }

    // Which services there are and what they do, or the page would stay empty
    // until the next change.
    for json in state.services.desk.greeting() {
        let _ = socket.send(Message::Text(json.into())).await;
    }

    'connected: loop {
        tokio::select! {
            // Forward ServerMsg broadcasts to this client (JSON text)
            msg = rx.recv() => {
                match msg {
                    Ok(text) => {
                        if !send(&mut socket, text).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        debug!("WebSocket: client lagged, skipped {} messages", n);
                        // What a service does is only said once. The page would show the wrong
                        // song until the next one. And it sends all settings back when it saves
                        // one, which would undo a change that it has missed.
                        let config = EncoreConfig::for_pages(&state.services.settings.read());
                        let config = serde_json::to_string(&config).ok();
                        for json in state.services.desk.greeting().into_iter().chain(config) {
                            if !send(&mut socket, json).await {
                                break 'connected;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            // Receive ClientMsg from this client
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        debug!("WebSocket: received text: {}", text);
                        match serde_json::from_str::<ClientMsg>(&text) {
                            Ok(client_msg) => {
                                debug!("WebSocket: ClientMsg: {:?}", client_msg);
                                if let Err(e) = state.client_tx.try_send(client_msg) {
                                    warn!("WebSocket: ClientMsg route failed: {}", e);
                                }
                            }
                            Err(e) => {
                                warn!("WebSocket: JSON parse failed: {}", e);
                            }
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        // Legacy rkyv binary path
                        debug!("WebSocket: received {} binary bytes", data.len());
                        match rkyv::from_bytes::<ClientMsg, rkyv::rancor::Error>(&data) {
                            Ok(client_msg) => {
                                debug!("WebSocket: ClientMsg (rkyv): {:?}", client_msg);
                                if let Err(e) = state.client_tx.try_send(client_msg) {
                                    warn!("WebSocket: ClientMsg route failed: {}", e);
                                }
                            }
                            Err(e) => {
                                warn!("WebSocket: rkyv deserialize failed: {}", e);
                            }
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if socket.send(Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(e)) => {
                        debug!("WebSocket: error: {}", e);
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    info!("WebSocket: client disconnected");
}
