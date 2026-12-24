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
use tokio::sync::{mpsc, watch};
#[cfg(target_os = "linux")]
use tracing::{info, warn};

/// Shared handles for an AVCTP/AVRCP session, used by both the passive accept
/// loop (`spawn_avctp`) and the outbound fallback initiator
/// (`spawn_avctp_initiator`).
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct AvrcpHandles {
    /// Carries what the controller has to say. It has to wait while nobody takes
    /// that, or a phone could fill the memory.
    pub news: mpsc::Sender<News>,
    /// What the speaker is set to, for the answers to the controller.
    pub volume: watch::Receiver<u8>,
    /// Last volume percent set by the remote controller (`u8::MAX` = none),
    /// used to suppress echoing `EVENT_VOLUME_CHANGED` back for the
    /// controller's own `SetAbsoluteVolume`.
    pub last_remote_vol: Arc<AtomicU8>,
    /// Active AVCTP socket handle, shared with the subsystem for transport keys
    /// and local volume-change notifications. It holds an `Arc<OwnedFd>` (not a
    /// raw int) so a writer that has cloned it keeps the descriptor alive: the
    /// session can't close it out from under an in-flight write, and the
    /// SEQPACKET socket keeps concurrent writes atomic.
    pub session_fd: Arc<Mutex<Option<Arc<OwnedFd>>>>,
    /// Transaction label registered by the controller for `EVENT_VOLUME_CHANGED`.
    pub vol_label: Arc<AtomicU8>,
    /// Whether `EVENT_VOLUME_CHANGED` notification is currently armed.
    pub vol_registered: Arc<AtomicBool>,
}

/// Send a passthrough key (press then release) to the source on `raw_fd`.
#[cfg(target_os = "linux")]
pub async fn send_passthrough(raw_fd: RawFd, op_id: u8) {
    let _ = l2cap::raw_write(raw_fd, &build_passthrough(6, op_id, true));
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = l2cap::raw_write(raw_fd, &build_passthrough(7, op_id, false));
}

/// What the source has to say.
#[cfg(target_os = "linux")]
pub enum News {
    Connected,
    Disconnected,
    /// It wants this volume, in percent.
    Volume(u8),
    /// It plays something else. Empty if it doesn't say what.
    Track(TrackMeta),
    /// Whether it plays. Its stream may stay open for a while after a pause.
    Plays(bool),
    Position {
        position_ms: u32,
        duration_ms: u32,
    },
}

/// Spawn the passive AVCTP accept loop on L2CAP PSM 23.
#[cfg(target_os = "linux")]
pub fn spawn_avctp(
    listener: OwnedFd,
    door: super::SharedDoor,
    events: tokio::sync::mpsc::Sender<super::avdtp::AvdtpEvent>,
    handles: AvrcpHandles,
) {
    std::thread::Builder::new()
        .name("bt-avctp".into())
        .spawn(move || {
            info!("AVRCP: AVCTP listening on PSM {}", PSM_AVCTP);
            let lfd = listener.as_raw_fd();
            loop {
                match l2cap::l2cap_accept(lfd) {
                    Ok((_, addr)) if !door.lets_in(&addr) => {}
                    Ok((fd, addr)) => {
                        let addr_str = l2cap::bdaddr_to_string(&addr);
                        info!("AVRCP: AVCTP connection from {}", addr_str);
                        let _ = events
                            .blocking_send(super::avdtp::AvdtpEvent::RemoteConnected { addr });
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
    let _ = handles.news.blocking_send(News::Connected);

    avctp_session(fd.as_raw_fd(), handles);

    // Before the next session can begin, or its news could be taken for old.
    let _ = handles.news.blocking_send(News::Disconnected);
    handles.vol_registered.store(false, Ordering::Relaxed);
    handles.last_remote_vol.store(u8::MAX, Ordering::Relaxed);
    *handles.session_fd.lock().unwrap() = None;
    info!("AVRCP: AVCTP session ended");
}

/// Service one AVCTP session: as target, answer volume/handshake; as controller,
/// pull now-playing metadata and follow track/playback changes.
#[cfg(target_os = "linux")]
fn avctp_session(raw: RawFd, handles: &AvrcpHandles) {
    let news = &handles.news;

    // Kick off the controller side: register for track, playback-status, and
    // position changes, and fetch the current track + play status. Responses
    // are matched by PDU, not label, so collisions with the source are harmless.
    let _ = l2cap::raw_write(raw, &build_register(0, EVENT_TRACK_CHANGED, 0));
    let _ = l2cap::raw_write(raw, &build_get_element_attributes(1));
    let _ = l2cap::raw_write(raw, &build_get_play_status(3));
    let _ = l2cap::raw_write(raw, &build_register(4, EVENT_PLAYBACK_POS_CHANGED, 1));
    let _ = l2cap::raw_write(raw, &build_register(5, EVENT_PLAYBACK_STATUS_CHANGED, 0));
    let mut cur_duration: u32 = 0;
    let tell_position = |position_ms, duration_ms| {
        let _ = news.blocking_send(News::Position {
            position_ms,
            duration_ms,
        });
    };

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
                    let _ = news.blocking_send(News::Track(t));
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
                CtEvent::PlayStatus(length_ms, position_ms, plays) => {
                    cur_duration = length_ms;
                    tell_position(position_ms, cur_duration);
                    if let Some(plays) = plays {
                        let _ = news.blocking_send(News::Plays(plays));
                    }
                }
                CtEvent::Position(position_ms) => {
                    tell_position(position_ms, cur_duration);
                    // Position notifications are one-shot; re-arm for the next tick.
                    let _ =
                        l2cap::raw_write(raw, &build_register(4, EVENT_PLAYBACK_POS_CHANGED, 1));
                }
                CtEvent::None => {}
            }
            continue;
        }

        // Target side: a command addressed to us.
        let cur = *handles.volume.borrow();
        let action = handle_frame(frame, cur);
        if let Some(pct) = action.set_volume_pct {
            handles.last_remote_vol.store(pct, Ordering::Relaxed);
            let _ = news.blocking_send(News::Volume(pct));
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
