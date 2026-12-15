//! AVRCP Target over AVCTP (L2CAP PSM 23) — socket/session I/O layer.
//!
//! Implements the sink-side AVRCP **Target**: the A2DP source (phone/PC) acts as
//! the AVRCP Controller and sends us absolute-volume commands, which we apply to
//! the master volume. We also answer the AV/C handshake (Unit/Subunit Info),
//! GetCapabilities and RegisterNotification so the controller's volume slider
//! works and stays live.
//!
//! Audio (A2DP/AVDTP) is independent — a malformed or unhandled AVRCP command
//! never affects playback.
//!
//! The wire codec (frame encode/decode) is pure and lives in
//! `encore_common::avrcp`, re-exported here under the same `avrcp::` path so
//! callers in this crate don't need to change. It was split out so those unit
//! tests run on any host — this module is `#[cfg(target_os = "linux")]`-gated
//! end to end (raw sockets), which meant they never ran on a non-Linux dev
//! machine.

pub use encore_common::avrcp::*;

#[cfg(target_os = "linux")]
use super::l2cap;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use std::time::Duration;
#[cfg(target_os = "linux")]
use tokio::sync::{broadcast, mpsc};
#[cfg(target_os = "linux")]
use tracing::{info, warn};

/// Shared handles for an AVCTP/AVRCP session, used by both the passive accept
/// loop (`spawn_avctp`) and the outbound fallback initiator
/// (`spawn_avctp_initiator`).
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct AvrcpHandles {
    /// Carries master-volume percents (0..=100) set by the remote controller.
    pub vol_tx: Option<mpsc::Sender<u8>>,
    /// Current master volume (0..=100), read to answer volume notifications.
    pub cur_vol: Arc<AtomicU8>,
    /// Last volume percent set by the remote controller (`u8::MAX` = none),
    /// used to suppress echoing `EVENT_VOLUME_CHANGED` back for the
    /// controller's own `SetAbsoluteVolume`.
    pub last_remote_vol: Arc<AtomicU8>,
    /// Dashboard broadcast channel for `BluetoothTrack` / `BluetoothPlayStatus`.
    pub ws_tx: Option<broadcast::Sender<String>>,
    /// Active AVCTP socket handle, shared with the subsystem for transport keys
    /// and local volume-change notifications.
    pub session_fd: Arc<Mutex<Option<Arc<OwnedFd>>>>,
    /// Transaction label registered by the controller for `EVENT_VOLUME_CHANGED`.
    pub vol_label: Arc<AtomicU8>,
    /// Whether `EVENT_VOLUME_CHANGED` notification is currently armed.
    pub vol_registered: Arc<AtomicBool>,
}

/// Send a passthrough key (press then release) to the source on `raw_fd`.
#[cfg(target_os = "linux")]
pub fn send_passthrough(raw_fd: std::os::fd::RawFd, op_id: u8) {
    let _ = l2cap::raw_write(raw_fd, &build_passthrough(6, op_id, true));
    std::thread::sleep(Duration::from_millis(20));
    let _ = l2cap::raw_write(raw_fd, &build_passthrough(7, op_id, false));
}

/// Spawn the passive AVCTP accept loop on L2CAP PSM 23.
#[cfg(target_os = "linux")]
pub fn spawn_avctp(listener: OwnedFd, handles: AvrcpHandles) {
    std::thread::Builder::new()
        .name("bt-avctp".into())
        .spawn(move || {
            info!("AVRCP: AVCTP listening on PSM {}", PSM_AVCTP);
            let lfd = listener.as_raw_fd();
            loop {
                match l2cap::l2cap_accept(lfd) {
                    Ok((fd, addr)) => {
                        let addr_str = l2cap::bdaddr_to_string(&addr);
                        info!("AVRCP: AVCTP connection from {}", addr_str);
                        run_avctp_session(fd, "inbound", &handles);
                    }
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        warn!("AVRCP: accept error: {}", e);
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        })
        .expect("failed to spawn AVCTP thread");
}

/// Spawn an outbound AVCTP fallback connector for `bdaddr` after `delay`.
///
/// Gives the remote source `delay` to connect to our passive PSM 23 listener
/// first; if no AVCTP session is active by then, connects outbound to the
/// peer's PSM 23 so volume sync and track metadata still work with sources
/// that expect the sink to open AVRCP.
#[cfg(target_os = "linux")]
pub fn spawn_avctp_initiator(bdaddr: [u8; 6], delay: Duration, handles: AvrcpHandles) {
    std::thread::Builder::new()
        .name("bt-avctp-init".into())
        .spawn(move || {
            std::thread::sleep(delay);
            if handles.session_fd.lock().unwrap().is_some() {
                return;
            }
            let addr_str = l2cap::bdaddr_to_string(&bdaddr);
            info!(
                "AVRCP: no inbound AVCTP yet, connecting outbound to {} PSM {}",
                addr_str, PSM_AVCTP
            );
            match l2cap::l2cap_connect(&bdaddr, PSM_AVCTP) {
                Ok(fd) => {
                    info!("AVRCP: outbound AVCTP connected to {}", addr_str);
                    run_avctp_session(fd, "outbound", &handles);
                }
                Err(e) => {
                    info!("AVRCP: outbound AVCTP to {} failed: {}", addr_str, e);
                }
            }
        })
        .expect("failed to spawn AVCTP initiator thread");
}

/// Publish `fd` as the active AVCTP session (if none is already active), run
/// the session loop, and clean up on disconnect.
#[cfg(target_os = "linux")]
fn run_avctp_session(fd: OwnedFd, direction: &str, handles: &AvrcpHandles) {
    let fd = Arc::new(fd);
    {
        let mut guard = handles.session_fd.lock().unwrap();
        if guard.is_some() {
            info!(
                "AVRCP: {} AVCTP connection ignored (session already active)",
                direction
            );
            return;
        }
        *guard = Some(fd.clone());
    }

    avctp_session(fd.as_raw_fd(), handles);

    *handles.session_fd.lock().unwrap() = None;
    handles.vol_registered.store(false, Ordering::Relaxed);
    handles.last_remote_vol.store(u8::MAX, Ordering::Relaxed);
    info!("AVRCP: AVCTP session ended");
    // Clear now-playing + progress on disconnect.
    broadcast_track(handles.ws_tx.as_ref(), &TrackMeta::default());
    broadcast_play_status(handles.ws_tx.as_ref(), 0, 0);
}

/// Broadcast now-playing metadata to the dashboard as a `BluetoothTrack`.
#[cfg(target_os = "linux")]
fn broadcast_track(ws_tx: Option<&broadcast::Sender<String>>, t: &TrackMeta) {
    let Some(ws) = ws_tx else { return };
    let msg =
        encore_common::protocol::ServerMsg::BluetoothTrack(encore_common::protocol::BtTrack {
            title: t.title.clone(),
            artist: t.artist.clone(),
            album: t.album.clone(),
        });
    if let Ok(json) = serde_json::to_string(&msg) {
        let _ = ws.send(json);
    }
}

/// Broadcast playback position/duration to the dashboard.
#[cfg(target_os = "linux")]
fn broadcast_play_status(
    ws_tx: Option<&broadcast::Sender<String>>,
    position_ms: u32,
    duration_ms: u32,
) {
    let Some(ws) = ws_tx else { return };
    let msg = encore_common::protocol::ServerMsg::BluetoothPlayStatus(
        encore_common::protocol::BtPlayStatus {
            position_ms,
            duration_ms,
        },
    );
    if let Ok(json) = serde_json::to_string(&msg) {
        let _ = ws.send(json);
    }
}

/// Service one AVCTP session: as target, answer volume/handshake; as controller,
/// pull now-playing metadata and follow track/playback changes.
#[cfg(target_os = "linux")]
fn avctp_session(raw: RawFd, handles: &AvrcpHandles) {
    // Kick off the controller side: register for track, playback-status, and
    // position changes, and fetch the current track + play status. Responses
    // are matched by PDU, not label, so collisions with the source are harmless.
    let _ = l2cap::raw_write(raw, &build_register(0, EVENT_TRACK_CHANGED, 0));
    let _ = l2cap::raw_write(raw, &build_get_element_attributes(1));
    let _ = l2cap::raw_write(raw, &build_get_play_status(3));
    let _ = l2cap::raw_write(raw, &build_register(4, EVENT_PLAYBACK_POS_CHANGED, 1));
    let _ = l2cap::raw_write(raw, &build_register(5, EVENT_PLAYBACK_STATUS_CHANGED, 0));
    let mut last_track = TrackMeta::default();
    let mut cur_duration: u32 = 0;

    let mut buf = [0u8; 1024];
    loop {
        let n = match l2cap::raw_read(raw, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
        };
        let frame = &buf[..n];
        let is_response = frame.first().is_some_and(|b| (b >> 1) & 0x01 == 1);

        if is_response {
            // Controller side: a response to one of our queries.
            match parse_ct_response(frame) {
                CtEvent::Track(t) => {
                    if t != last_track {
                        info!("AVRCP: now playing: {} — {}", t.artist, t.title);
                        broadcast_track(handles.ws_tx.as_ref(), &t);
                        last_track = t;
                    }
                }
                CtEvent::TrackChanged => {
                    // Re-register (notifications are one-shot) and re-query the
                    // new track's metadata + play status (duration).
                    let _ = l2cap::raw_write(raw, &build_register(0, EVENT_TRACK_CHANGED, 0));
                    let _ = l2cap::raw_write(raw, &build_get_element_attributes(1));
                    let _ = l2cap::raw_write(raw, &build_get_play_status(3));
                }
                CtEvent::PlaybackStatusChanged => {
                    // Re-register and refresh metadata + play status (handles
                    // sources that start playing after connect without emitting
                    // EVENT_TRACK_CHANGED).
                    let _ =
                        l2cap::raw_write(raw, &build_register(5, EVENT_PLAYBACK_STATUS_CHANGED, 0));
                    let _ = l2cap::raw_write(raw, &build_get_element_attributes(1));
                    let _ = l2cap::raw_write(raw, &build_get_play_status(3));
                }
                CtEvent::PlayStatus(length_ms, position_ms) => {
                    cur_duration = length_ms;
                    broadcast_play_status(handles.ws_tx.as_ref(), position_ms, length_ms);
                }
                CtEvent::Position(position_ms) => {
                    broadcast_play_status(handles.ws_tx.as_ref(), position_ms, cur_duration);
                    // Position notifications are one-shot; re-arm for the next tick.
                    let _ =
                        l2cap::raw_write(raw, &build_register(4, EVENT_PLAYBACK_POS_CHANGED, 1));
                }
                CtEvent::None => {}
            }
            continue;
        }

        // Target side: a command addressed to us.
        let cur = handles.cur_vol.load(Ordering::Relaxed);
        let action = handle_frame(frame, cur);
        if let Some(pct) = action.set_volume_pct {
            handles.cur_vol.store(pct, Ordering::Relaxed);
            handles.last_remote_vol.store(pct, Ordering::Relaxed);
            if let Some(ref tx) = handles.vol_tx {
                let _ = tx.try_send(pct);
            }
            info!("AVRCP: absolute volume -> {}%", pct);
        }
        if let Some(label) = action.register_vol_label {
            // Controller wants volume-change notifications: remember the label so
            // the subsystem can send a CHANGED when our local volume moves.
            handles.vol_label.store(label, Ordering::Relaxed);
            handles.vol_registered.store(true, Ordering::Relaxed);
            info!(
                "AVRCP: controller registered EVENT_VOLUME_CHANGED (reporting {}%)",
                cur
            );
        }
        if let Some(resp) = action.response {
            if l2cap::raw_write(raw, &resp).is_err() {
                break;
            }
        }
    }
}
