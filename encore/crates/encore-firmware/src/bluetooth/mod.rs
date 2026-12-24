//! Bluetooth A2DP sink subsystem - pure interface
//!
//! Manages the entire Bluetooth lifecycle using three kernel sockets:
//! 1. Management API (HCI channel 3) — adapter config, pairing, link keys
//! 2. SDP server (L2CAP PSM 1) — advertises A2DP Sink service record
//! 3. AVDTP (L2CAP PSM 25) — codec negotiation and media transport
//!
//! Incoming A2DP audio is decoded (RTP → SBC/aptX/aptX HD → PCM) and pushed into a MixerSlot for playback.

#[cfg(target_os = "linux")]
mod aptx;
mod avdtp;
mod avrcp;
mod knock;
mod l2cap;
mod mgmt;
mod phone;
#[cfg(target_os = "linux")]
mod sbc;
mod sdp;
#[cfg(target_os = "linux")]
mod transport;

use crate::crashlog::LOGBOOK;
use crate::lights::Bluetooth as Light;
use crate::plugin::settings::SettingsFile;
use crate::plugin::{Plug, Quiet};
use crate::subsystem::{Subsystem, SubsystemContext};
use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use encore_common::door::{self, Verdict};
use encore_common::door::{Address, Door};
use encore_common::protocol::SubsystemState;
#[cfg(target_os = "linux")]
use knock::{Knocks, Wants};
use phone::Phone;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::time::interval;
use tracing::{debug, info, warn};

/// Which A2DP codec was negotiated. Lives in `encore_common::avdtp` (pure,
/// host-tested); re-exported here so existing `crate::bluetooth::A2dpCodec` /
/// `super::A2dpCodec` references need no change.
pub use encore_common::avdtp::A2dpCodec;
pub use phone::CARD;

/// What this part keeps: the keys of paired devices, their names, and the last one.
pub const FILES: [&str; 3] = [mgmt::BT_KEYS_PATH, BT_NAMES_PATH, BT_LAST_PATH];
/// Path to the bt8xxx kernel module.
const BT_MODULE_PATH: &str =
    "/lib/modules/3.8.13-yocto-standard/kernel/arch/arm/mach-berlin/modules/bt_sd8887/bt8xxx.ko";
/// HCI sysfs path — appears when bt8xxx is loaded.
const HCI_SYSFS_PATH: &str = "/sys/class/bluetooth/hci0";
/// WiFi MAC sysfs path — used to derive BT MAC.
const WIFI_MAC_PATH: &str = "/sys/class/net/wlan0/address";
/// Remembers the last connected source so the speaker can re-page it on boot.
#[cfg(target_os = "linux")]
const BT_LAST_PATH: &str = "/lsync/encore/bt_last";

const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Persist the address of the source we just connected to (atomic write).
#[cfg(target_os = "linux")]
fn save_last_device(addr: &str) {
    if load_last_device().as_deref() == Some(addr) {
        return; // and spare the flash
    }
    let tmp = format!("{}.tmp", BT_LAST_PATH);
    let _ = LOGBOOK.write(|| {
        std::fs::write(&tmp, addr)?;
        std::fs::rename(&tmp, BT_LAST_PATH)
    });
}

/// The address of the last source we connected to, if any.
#[cfg(target_os = "linux")]
fn load_last_device() -> Option<String> {
    std::fs::read_to_string(BT_LAST_PATH)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

const BT_NAMES_PATH: &str = "/lsync/encore/bt_names";

/// Load the persisted MAC -> friendly-name map (tab-separated `MAC\tname` lines)
/// so the paired list can show readable names across reboots.
fn load_paired_names() -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    if let Ok(s) = std::fs::read_to_string(BT_NAMES_PATH) {
        for line in s.lines() {
            if let Some((addr, name)) = line.split_once('\t') {
                if !addr.is_empty() && !name.is_empty() {
                    m.insert(addr.to_string(), name.to_string());
                }
            }
        }
    }
    m
}

/// Persist the MAC -> friendly-name map (atomic write so an interrupted save
/// can't truncate the file).
fn save_paired_names(map: &std::collections::HashMap<String, String>) {
    let mut out = String::new();
    for (addr, name) in map {
        out.push_str(addr);
        out.push('\t');
        out.push_str(name);
        out.push('\n');
    }
    let tmp = format!("{}.tmp", BT_NAMES_PATH);
    let _ = LOGBOOK.write(|| {
        std::fs::write(&tmp, out)?;
        std::fs::rename(&tmp, BT_NAMES_PATH)
    });
}

/// Whoever causes more events than that at once is up to something, and doesn't get in.
#[cfg(target_os = "linux")]
const MOST_NEWS: usize = 500;

/// More than that can wait at the door to be paired.
#[cfg(target_os = "linux")]
const MOST_STRANGERS: usize = 4;

/// The [`Door`], also for whoever closes it when all else fails.
#[derive(Clone, Default)]
struct SharedDoor(Arc<std::sync::Mutex<Door>>);

/// Closes the [`Door`] when the Bluetooth part ends, even in a crash. The threads that accept
/// connections go on.
struct ClosesDoor(SharedDoor);

impl Drop for ClosesDoor {
    fn drop(&mut self) {
        self.0.ask(|d| d.close());
    }
}

impl SharedDoor {
    /// Nobody else gets at the door until `what` is done, and that can't be forgotten: a guard would
    /// last until the end of the statement it is used in, and could wait for itself there.
    fn ask<T>(&self, what: impl FnOnce(&mut Door) -> T) -> T {
        what(&mut crate::plugin::lock(&self.0))
    }
}

/// Bluetooth connection state.
#[derive(Debug, Clone, PartialEq)]
pub enum BtState {
    Off,
    Discoverable,
    Connected { name: String, address: String },
}

/// Bluetooth A2DP sink subsystem.
pub struct BluetoothSubsystem {
    plug: Plug,
    settings: Arc<SettingsFile>,
    device_name: String,
    state: BtState,
    /// Codec negotiated for the active stream (for dashboard status).
    cur_codec: Option<A2dpCodec>,
    /// Whether the stream is open. See [`phone::plays`].
    streaming: bool,
    streaming_since: Option<Instant>,
    /// What the source says over AVRCP, while it is connected for that.
    remote: Option<Remote>,
    /// Bonded devices (address + persisted friendly name), mirrored from mgmt
    /// for dashboard status.
    paired: Vec<encore_common::protocol::BtPairedDevice>,
    /// Persisted MAC -> friendly-name map, so the paired list shows readable
    /// names across reboots (link keys store only the address).
    paired_names: std::collections::HashMap<String, String>,
    /// Remaining boot-time auto-reconnect attempts (the source may not be ready
    /// the instant we boot). Counts down on the poll ticker, zeroed on connect.
    auto_reconnect_retries: u8,
    /// Friendly name (or address) of the source being auto-reconnected, for the
    /// dashboard "Reconnecting to X…" hint. Only surfaced while
    /// `auto_reconnect_retries > 0` and nothing is connected.
    reconnect_name: Option<String>,
    /// Mesh name override: `Some(group_name)` when grouped and mesh is on, else
    /// `None` (advertise our own `device_name`).
    mesh_name: Option<String>,
    /// Whether we may be BT-discoverable. Set false only when meshed and this
    /// node is not the coordinator, so a phone sees the group as one device.
    /// Defaults true (a normal, un-meshed speaker is discoverable when idle).
    mesh_discoverable_allowed: bool,
    /// Last name applied via SET_LOCAL_NAME, to skip redundant updates.
    applied_name: String,
    /// Name sent to SET_LOCAL_NAME but not yet confirmed by CMD_COMPLETE;
    /// `applied_name` is only updated once the controller accepts it.
    pending_bt_name: Option<String>,
    /// Receives mesh-name updates from the group subsystem.
    mesh_rx: mpsc::Receiver<crate::group::BtMeshSignal>,
    cmd_rx: mpsc::Receiver<encore_common::protocol::BtAction>,
    ws_tx: tokio::sync::broadcast::Sender<String>,
    led_tx: Option<mpsc::Sender<crate::led::LedCmd>>,
    group_tx: Option<mpsc::Sender<crate::group::GroupCmd>>,
    /// Who may pair and connect.
    door: SharedDoor,
    /// The kernel didn't open or close it when it was told to.
    door_is_stuck: bool,
    /// What went wrong when somebody last paired or forgot a phone, in words for the page.
    problem: String,
    /// Those that are connected, but haven't proven yet who they are, or aren't paired. Anyone can
    /// use the address of a paired phone.
    #[cfg(target_os = "linux")]
    arriving: Vec<(Address, Option<String>)>,
    /// Those that were sent away, until they have left. The kernel only takes one such request at a
    /// time.
    #[cfg(target_os = "linux")]
    leaving: Vec<(Address, Instant)>,
    /// A2DP latency-servo target (ms), resolved from config at construction.
    latency_target_ms: u32,
    /// What the listening threads say. They last as long as Encore does, even if this part has to
    /// start over: nobody else can listen on their ports.
    #[cfg(target_os = "linux")]
    avdtp: (
        mpsc::Sender<avdtp::AvdtpEvent>,
        mpsc::Receiver<avdtp::AvdtpEvent>,
    ),
    #[cfg(target_os = "linux")]
    news_rx: mpsc::Receiver<avrcp::News>,
    #[cfg(target_os = "linux")]
    knocks: (Knocks, mpsc::Receiver<knock::Knock>),
    #[cfg(target_os = "linux")]
    avrcp_handles: avrcp::AvrcpHandles,
    #[cfg(target_os = "linux")]
    is_listening: bool,
    /// This source has already been asked for an AVRCP connection.
    #[cfg(target_os = "linux")]
    reached_out: bool,
}

struct Remote {
    /// `None` until it says so. See [`phone::plays`].
    says_it_plays: Option<bool>,
    /// Since when it has said that it plays.
    says_since: Option<Instant>,
    track: avrcp::TrackMeta,
    /// Where it was at `since`. Not every source says it again regularly.
    position_ms: u32,
    since: Instant,
    duration_ms: u32,
}

impl Remote {
    fn new() -> Remote {
        Remote {
            says_it_plays: None,
            says_since: None,
            track: Default::default(),
            position_ms: 0,
            since: Instant::now(),
            duration_ms: 0,
        }
    }

    fn position_ms(&self, playing: bool) -> u32 {
        let passed = if playing {
            self.since.elapsed().as_millis() as u32
        } else {
            0
        };
        self.position_ms
            .saturating_add(passed)
            .min(self.duration_ms)
    }

    fn set_position(&mut self, position_ms: u32) {
        (self.position_ms, self.since) = (position_ms, Instant::now());
    }
}

impl BluetoothSubsystem {
    pub fn new(
        plug: Plug,
        settings: Arc<SettingsFile>,
        device_name: String,
        cmd_rx: mpsc::Receiver<encore_common::protocol::BtAction>,
        mesh_rx: mpsc::Receiver<crate::group::BtMeshSignal>,
        ws_tx: tokio::sync::broadcast::Sender<String>,
    ) -> Self {
        #[cfg(target_os = "linux")]
        let (news_tx, news_rx) = mpsc::channel(16);
        // The remote control of a phone sets the volume here, and hears of it.
        #[cfg(target_os = "linux")]
        let avrcp_handles = avrcp::AvrcpHandles {
            news: news_tx,
            volume: plug.volume.level.clone(),
            last_remote_vol: Arc::new(u8::MAX.into()),
            session_fd: Arc::default(),
            vol_label: Arc::default(),
            vol_registered: Arc::default(),
        };
        Self {
            plug,
            settings,
            applied_name: device_name.clone(),
            pending_bt_name: None,
            device_name,
            state: BtState::Off,
            cur_codec: None,
            streaming: false,
            streaming_since: None,
            remote: None,
            paired: Vec::new(),
            paired_names: load_paired_names(),
            auto_reconnect_retries: 0,
            reconnect_name: None,
            mesh_name: None,
            mesh_discoverable_allowed: true,
            mesh_rx,
            cmd_rx,
            ws_tx,
            led_tx: None,
            group_tx: None,
            door: SharedDoor::default(),
            door_is_stuck: false,
            problem: String::new(),
            #[cfg(target_os = "linux")]
            arriving: Vec::new(),
            #[cfg(target_os = "linux")]
            leaving: Vec::new(),
            latency_target_ms: transport::resolve_latency_target_ms(0),
            #[cfg(target_os = "linux")]
            avdtp: mpsc::channel(8),
            #[cfg(target_os = "linux")]
            knocks: Knocks::new(),
            #[cfg(target_os = "linux")]
            news_rx,
            #[cfg(target_os = "linux")]
            avrcp_handles,
            #[cfg(target_os = "linux")]
            is_listening: false,
            #[cfg(target_os = "linux")]
            reached_out: false,
        }
    }

    /// Set the A2DP latency-servo target from config (0 = default).
    pub fn set_latency_target_ms(&mut self, configured: u16) {
        self.latency_target_ms = transport::resolve_latency_target_ms(configured);
    }

    /// Set where to ask the speaker of the group that takes new phones.
    pub fn set_group_tx(&mut self, tx: mpsc::Sender<crate::group::GroupCmd>) {
        self.group_tx = Some(tx);
    }

    /// Set the channel to the light at the Bluetooth button.
    pub fn set_led_tx(&mut self, tx: mpsc::Sender<crate::led::LedCmd>) {
        self.led_tx = Some(tx);
    }

    fn broadcast_bt_event(&self, event: encore_common::protocol::BtEvent) {
        let msg = encore_common::protocol::ServerMsg::BluetoothEvent(event);
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = self.ws_tx.send(json);
        }
    }

    /// Whether music comes from the source.
    fn plays(&self) -> bool {
        let says = self.remote.as_ref().and_then(|r| r.says_it_plays);
        phone::plays(self.streaming, says, &phone::SOUND)
    }

    fn waits_for_s(&self) -> u16 {
        let left = self.door.ask(|d| d.waits_for(Instant::now()));
        left.map_or(0, |left| left.as_secs_f32().ceil() as u16)
    }

    /// Tell what plays, or what to do so that something plays.
    fn show_playing(&self) {
        let plays = self.plays();
        let remote = self.remote.as_ref();
        let phone = Phone {
            name: match &self.state {
                BtState::Connected { name, .. } => Some(name.clone()),
                // The stream proves that something is connected.
                _ if self.streaming => Some("Bluetooth".into()),
                _ => None,
            },
            reconnecting: self.reconnecting(),
            is_open: self.door.ask(|d| d.is_open(Instant::now())),
            is_playing: plays,
            is_music: phone::is_music(self.streaming_since, remote.and_then(|r| r.says_since)),
            codec: self.cur_codec,
            has_remote: remote.is_some(),
            track: remote.map(|r| r.track.clone()).unwrap_or_default(),
            position_ms: remote.map_or(0, |r| r.position_ms(plays)),
            duration_ms: remote.map_or(0, |r| r.duration_ms),
        };
        self.plug.show.playing(phone.describe(&self.applied_name));
    }

    /// The source that the speaker is looking for.
    ///
    /// Reconnecting = the boot-time paging window is still open and nothing
    /// has connected. Derived from the retry budget so the four sites that
    /// zero it (connect, cancel paths, natural exhaustion) all end the hint
    /// without needing to clear reconnect_name.
    fn reconnecting(&self) -> Option<String> {
        let connected = matches!(self.state, BtState::Connected { .. });
        let looking = self.auto_reconnect_retries > 0 && !connected;
        self.reconnect_name.clone().filter(|_| looking)
    }

    /// Tell the desk what plays, and dashboards about the connection.
    /// Called on every state change and periodically, so a late-joining
    /// client sees the live codec/playing state, not just events.
    fn report(&self) {
        self.show_playing();
        let connected = if let BtState::Connected { name, address } = &self.state {
            Some(encore_common::protocol::BtConnectedDevice {
                name: name.clone(),
                addr: address.clone(),
                codec: self.cur_codec.map(|c| c.to_string()).unwrap_or_default(),
            })
        } else {
            None
        };
        if let Some(ref tx) = self.led_tx {
            let light = if connected.is_some() {
                Light::Connected
            } else if self.door.ask(|d| d.waits_for(Instant::now())).is_some() {
                Light::Pairing
            } else {
                Light::Off
            };
            let _ = tx.try_send(crate::led::LedCmd::Bluetooth(light));
        }
        // Buffered audio depth = how far this speaker is behind the live
        // stream; the latency servo holds it at its target while streaming.
        let latency_ms = if self.streaming {
            (self.plug.sound.available() / 96).min(u16::MAX as usize) as u16
        } else {
            0
        };
        let status = encore_common::protocol::BtStatus {
            connected,
            playing: self.plays(),
            paired: self.paired.clone(),
            name: self.applied_name.clone(),
            reconnecting: self.reconnecting(),
            // The advertised name is the group name whenever a mesh name is set.
            meshed: self.mesh_name.is_some(),
            latency_ms,
            is_open: self.door.ask(|d| d.is_open(Instant::now())),
            waits_for: self.waits_for_s(),
            pairs_elsewhere: !self.mesh_discoverable_allowed,
            problem: self.problem.clone(),
        };
        let msg = encore_common::protocol::ServerMsg::BluetoothStatus(status);
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = self.ws_tx.send(json);
        }
    }

    /// Mirror the bonded-device list out of the mgmt socket so dashboard status
    /// reflects pairings (call after setup and whenever link keys change).
    #[cfg(target_os = "linux")]
    fn refresh_paired(&mut self, mgmt: &mgmt::MgmtSocket) {
        self.door
            .ask(|d| d.set_paired(mgmt.paired_addrs(), mgmt.is_new()));
        self.paired = mgmt
            .paired_addrs()
            .iter()
            .map(|a| {
                let addr = l2cap::bdaddr_to_string(a);
                let name = self.paired_names.get(&addr).cloned().unwrap_or_default();
                encore_common::protocol::BtPairedDevice { addr, name }
            })
            .collect();
        // Keep the name cache aligned to bonded devices (plus the live
        // connection, which may not be bonded yet) so names a scan once cached
        // for transient/foreign devices don't linger — and existing cruft from
        // before the DeviceFound fix is dropped on the next refresh.
        let keep: std::collections::HashSet<String> =
            self.paired.iter().map(|p| p.addr.clone()).collect();
        let connected = match &self.state {
            BtState::Connected { address, .. } => Some(address.clone()),
            _ => None,
        };
        let before = self.paired_names.len();
        self.paired_names
            .retain(|addr, _| keep.contains(addr) || connected.as_deref() == Some(addr));
        if self.paired_names.len() != before {
            save_paired_names(&self.paired_names);
        }
    }

    /// Record a device's friendly name (learned on connect) so the paired list
    /// shows it across reboots. Returns true if the map changed.
    #[cfg(target_os = "linux")]
    fn remember_name(&mut self, addr: &str, name: &str) -> bool {
        if name.is_empty() || name == "Unknown" || name == addr {
            return false;
        }
        if self.paired_names.get(addr).map(String::as_str) == Some(name) {
            return false;
        }
        self.paired_names.insert(addr.to_string(), name.to_string());
        save_paired_names(&self.paired_names);
        true
    }

    /// Apply the effective BT name — the mesh group name when set, else our own
    /// device name — via SET_LOCAL_NAME, skipping redundant updates.
    #[cfg(target_os = "linux")]
    async fn apply_bt_name(&mut self, mgmt: &mgmt::MgmtSocket) {
        let desired = self
            .mesh_name
            .clone()
            .unwrap_or_else(|| self.device_name.clone());
        // Send only if it's not already on air and not already in flight; commit
        // `applied_name` (and report it) from the SET_LOCAL_NAME CMD_COMPLETE, so a
        // controller-rejected name isn't reported as the live one.
        if desired != self.applied_name && self.pending_bt_name.as_deref() != Some(&desired) {
            info!("Bluetooth: advertised name -> {} (pending)", desired);
            mgmt.set_local_name(&desired).await;
            self.pending_bt_name = Some(desired);
        }
    }

    /// Tells the kernel whether new devices can see the speaker and pair with it. While a phone is
    /// connected, nobody needs to see it.
    #[cfg(target_os = "linux")]
    async fn apply_door(&mut self, mgmt: &mgmt::MgmtSocket) {
        let is_open = self.door.ask(|d| d.is_open(Instant::now()));
        mgmt.set_pairable(is_open).await;
        let is_idle = matches!(self.state, BtState::Discoverable);
        mgmt.set_discoverable(is_open && is_idle).await;
        let arriving = self.arriving.iter().map(|(addr, _)| *addr);
        let too_late: Vec<_> = {
            let now = Instant::now();
            let has_to_go = |door: &Door, a: &Address| door.judge(a, now) == Verdict::SendAway;
            (self.door).ask(|door| arriving.filter(|a| has_to_go(door, a)).collect())
        };
        for addr in too_late {
            self.send_away(mgmt, addr);
        }
    }

    #[cfg(target_os = "linux")]
    fn send_away(&mut self, mgmt: &mgmt::MgmtSocket, addr: Address) {
        self.expect_to_leave(addr);
        mgmt.disconnect(&addr);
    }

    #[cfg(target_os = "linux")]
    fn expect_to_leave(&mut self, addr: Address) {
        self.arriving.retain(|(a, _)| *a != addr);
        self.leaving.retain(|(a, _)| *a != addr);
        self.leaving.push((addr, Instant::now()));
    }

    /// Asks again for what the kernel had no time for, and forgets what is over.
    #[cfg(target_os = "linux")]
    async fn look_after_leaving(&mut self, mgmt: &mgmt::MgmtSocket) {
        self.leaving
            .retain(|(_, since)| since.elapsed() < door::REFUSED);
        for (addr, _) in &self.leaving {
            // For whoever has a key, there is a way that also works while the kernel is busy.
            let has_key = (self.door).ask(|door| door.is_refused(addr) || door.is_paired(addr));
            if has_key {
                mgmt.refuse_key(addr).await;
            } else {
                mgmt.disconnect(addr);
            }
        }
        let is_over = self.door.ask(|d| d.forget_refused(Instant::now()));
        if is_over {
            mgmt.restore_keys().await;
        }
    }

    #[cfg(target_os = "linux")]
    fn is_phone(&self, addr: &str) -> bool {
        matches!(&self.state, BtState::Connected { address, .. } if address == addr)
    }
}

#[async_trait::async_trait]
impl Subsystem for BluetoothSubsystem {
    fn name(&self) -> &'static str {
        "bluetooth"
    }

    fn can_restart(&self) -> bool {
        true
    }

    async fn run(&mut self, mut ctx: SubsystemContext) -> Result<()> {
        ctx.health.set_state(SubsystemState::Running);
        // Nothing is left of what was before a crash.
        let mut quiet = Quiet::new(&self.plug.sound, &self.plug.show, CARD.broken());
        (self.streaming, self.remote, self.cur_codec) = (false, None, None);
        // Nor does anything count that somebody pressed while this wasn't running, and whoever
        // knocked meanwhile stays out.
        while self.cmd_rx.try_recv().is_ok() || self.plug.orders.try_recv().is_ok() {}
        #[cfg(target_os = "linux")]
        while self.avdtp.1.try_recv().is_ok()
            || self.news_rx.try_recv().is_ok()
            || self.knocks.1.try_recv().is_ok()
        {}

        // ── Phase 1: Hardware setup ──
        // Load kernel module and wait for HCI adapter.
        #[cfg(target_os = "linux")]
        {
            if let Err(e) = ensure_bt_module_loaded().await {
                warn!(
                    "Bluetooth: module load failed (may already be loaded): {}",
                    e
                );
            }
            if let Err(e) = wait_for_hci().await {
                warn!("Bluetooth: hci0 not found ({}), continuing anyway", e);
            }
        }

        // ── Phase 1.5: Unblock rfkill, bring adapter UP, set device class ──
        #[cfg(target_os = "linux")]
        {
            unblock_bt_rfkill().await; // This may not affect states anymore
            hci_dev_up().await;
            set_device_class_hci();
        }

        // ── Phase 2: Management socket — configure adapter ──
        #[cfg(target_os = "linux")]
        let mut mgmt = {
            let m = mgmt::MgmtSocket::open().context("failed to open management socket")?;
            info!("Bluetooth: management socket opened");
            m
        };
        // This one goes first, while the other still says what happens.
        #[cfg(target_os = "linux")]
        let _closes = ClosesDoor(self.door.clone());

        #[cfg(target_os = "linux")]
        {
            match mgmt.setup_adapter(&self.device_name).await {
                Ok(bdaddr) => {
                    info!(
                        "Bluetooth: adapter ready ({})",
                        l2cap::bdaddr_to_string(&bdaddr)
                    );
                    self.state = BtState::Discoverable;
                    self.arriving.clear();
                    self.leaving.clear();
                    // Whoever is connected already may have made a key while nobody was watching.
                    // Paired phones come back with the right one.
                    let linked = l2cap::everyone_linked().context("who is connected?")?;
                    for addr in linked {
                        self.refuse(&mgmt, addr).await;
                    }
                    self.refresh_paired(&mgmt);
                    self.apply_door(&mgmt).await;
                    // The setup has set this one. In a group, it may be another.
                    self.applied_name = self.device_name.clone();
                    self.pending_bt_name = None;
                    self.apply_bt_name(&mgmt).await;
                }
                Err(e) => {
                    return Err(e).context("adapter setup failed");
                }
            }
        }

        // ── Phase 3: Open SDP, AVDTP and AVCTP sockets ──
        #[cfg(target_os = "linux")]
        if !self.is_listening {
            self.listen()?;
        }
        #[cfg(target_os = "linux")]
        let (avrcp, knocks) = (self.avrcp_handles.clone(), self.knocks.0.clone());

        // ── Phase 4: Event loop ──
        #[cfg(target_os = "linux")]
        {
            let mut ticker = interval(POLL_INTERVAL);
            // Nobody says when a stream falls silent.
            let mut look = interval(Duration::from_millis(250));
            look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            // Auto-reconnect: A2DP sinks wait for the source, so a reboot left
            // the speaker silent until a manual reconnect. Page the last-used
            // source (if still bonded) on the poll ticker for a short window —
            // retries cover the case where the source isn't ready the instant
            // we boot. Zeroed once any device connects.
            let auto_reconnect_addr =
                load_last_device().filter(|a| self.paired.iter().any(|p| p.addr == *a));
            if let Some(ref addr) = auto_reconnect_addr {
                self.auto_reconnect_retries = 3;
                // Resolve a readable label now (paired is already populated —
                // the addr was just filtered against it); fall back to the MAC.
                self.reconnect_name = Some(
                    self.paired
                        .iter()
                        .find(|p| &p.addr == addr)
                        .map(|p| p.name.clone())
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| addr.clone()),
                );
            }

            loop {
                let waits_for = self.door.ask(|d| d.waits_for(Instant::now()));
                tokio::select! {
                    // Management events (pairing, connect/disconnect, discovery)
                    Ok(event) = mgmt.read_event() => {
                        self.handle_mgmt_event(&mut mgmt, event).await;
                    }

                    // Somebody wants to come in, and a thread waits for the answer.
                    Some(knock) = self.knocks.1.recv() => {
                        // The end of the last connection belongs before the start of this one.
                        while let Ok(event) = self.avdtp.1.try_recv() {
                            self.handle_avdtp_event(&mgmt, &knocks, event).await;
                        }
                        let yes = self.may_come_in(&mut mgmt, knock.who, knock.wants).await;
                        let _ = knock.answer.send(yes);
                    }

                    // AVDTP events (start/pause/resume/stop/disconnect).
                    // The AVDTP loop owns the reader thread; these events only
                    // drive mixer-slot and UI state.
                    Some(event) = self.avdtp.1.recv() => {
                        self.handle_avdtp_event(&mgmt, &knocks, event).await;
                    }

                    // Dashboard commands
                    Some(action) = self.cmd_rx.recv() => {
                        match action {
                            encore_common::protocol::BtAction::SetName { name } => {
                                info!("Bluetooth: visible-as name -> {}", name);
                                self.device_name = name.clone();
                                let saved = self.settings.change(|c| c.device.name = name);
                                if let Err(e) = saved {
                                    warn!("Bluetooth: failed to persist device name: {}", e);
                                }
                                // Applies now if not meshed; if meshed, the mesh
                                // name stays on air and this takes effect later.
                                self.apply_bt_name(&mgmt).await;
                            }
                            encore_common::protocol::BtAction::Forget { addr } => {
                                let forgotten = match l2cap::string_to_bdaddr(&addr) {
                                    Some(bdaddr) => mgmt.remove_link_key(&bdaddr),
                                    None => Ok(()),
                                };
                                if let Err(e) = forgotten {
                                    warn!("Bluetooth: can't forget {addr}: {e:#}");
                                    self.problem = "The phone couldn't be forgotten, because the \
                                        speaker can't save that. It may be out of space."
                                        .into();
                                    self.report();
                                    continue;
                                }
                                self.problem.clear();
                                // Drop the persisted friendly name too, so a
                                // forgotten device doesn't leave a stale entry.
                                if self.paired_names.remove(&addr).is_some() {
                                    save_paired_names(&self.paired_names);
                                }
                                mgmt.handle_action(
                                    encore_common::protocol::BtAction::Forget { addr },
                                )
                                .await;
                                self.refresh_paired(&mgmt);
                                self.apply_door(&mgmt).await;
                                self.report();
                            }
                            encore_common::protocol::BtAction::RequestStatus => {
                                self.report();
                            }
                            encore_common::protocol::BtAction::TogglePairing => {
                                self.toggle_pairing(&mgmt).await;
                                self.report();
                            }
                            encore_common::protocol::BtAction::Connect { addr } => {
                                // Sink-initiated A2DP: connect PSM 25 ourselves
                                // and drive the stream up. A bare paged ACL is
                                // not enough — sources (Windows included) only
                                // stream over sessions somebody actually opens,
                                // which is why headphones do exactly this.
                                if self.streaming || self.cur_codec.is_some() {
                                    info!("Bluetooth: Connect ignored (already streaming)");
                                } else if let Some(bdaddr) = l2cap::string_to_bdaddr(&addr)
                                    .filter(|a| self.door.ask(|d| d.is_paired(a)))
                                {
                                    info!("Bluetooth: sink-initiated connect -> {}", addr);
                                    avdtp::spawn_initiator(
                                        bdaddr,
                                        self.plug.sound.clone(),
                                        self.avdtp.0.clone(),
                                        knocks.clone(),
                                        self.latency_target_ms,
                                    );
                                } else {
                                    warn!("Bluetooth: Connect to a device that isn't paired");
                                }
                            }
                            encore_common::protocol::BtAction::Pair { addr } => {
                                // Whoever picks a device in the dashboard says that it may come.
                                if self.wait_for_phone(&mgmt).await {
                                    mgmt.handle_action(
                                        encore_common::protocol::BtAction::Pair { addr },
                                    )
                                    .await;
                                }
                                self.report();
                            }
                            other => {
                                mgmt.handle_action(other).await;
                            }
                        }
                    }

                    // Play, pause and so on, from wherever
                    Some(order) = self.plug.orders.recv() => {
                        // Clone the owning fd handle; holding the Arc keeps
                        // the socket alive for the duration of the write.
                        let session = avrcp.session_fd.lock().unwrap().clone();
                        match (avrcp::passthrough_op(order), session) {
                            (Some(op), Some(fd)) => {
                                info!("Bluetooth: AVRCP {order:?}");
                                avrcp::send_passthrough(fd.as_raw_fd(), op).await;
                            }
                            (Some(_), None) => {
                                info!("Bluetooth: {order:?} ignored (no AVRCP session)")
                            }
                            (None, _) => {}
                        }
                    }

                    // What the source has to say over AVRCP
                    Some(news) = self.news_rx.recv() => {
                        self.take_news(news);
                    }

                    // Another speaker of the group takes over, or stops. The
                    // reader keeps running meanwhile, so this resumes instantly
                    // without re-handshaking the source.
                    Ok(()) = self.plug.following.changed() => {
                        self.let_through();
                    }

                    // Mesh name + discoverability updates from the group subsystem.
                    Some(signal) = self.mesh_rx.recv() => {
                        self.mesh_name = signal.name;
                        let discoverable_changed =
                            self.mesh_discoverable_allowed != signal.discoverable;
                        self.mesh_discoverable_allowed = signal.discoverable;
                        self.door.ask(|d| d.set_elsewhere(!signal.discoverable));
                        self.apply_bt_name(&mgmt).await;
                        // Reflect a coordinator change immediately (a node that
                        // just became a meshed non-coordinator hides now), but only
                        // on an actual flip — this signal arrives on every status
                        // broadcast, so don't re-issue set_discoverable each time.
                        if discoverable_changed {
                            self.apply_door(&mgmt).await;
                        }
                    }

                    // Local volume changed → tell a registered AVRCP controller
                    // (skipping echoes of its own SetAbsoluteVolume per AVRCP
                    // §6.13.3).
                    Ok(()) = self.plug.volume.level.changed() => {
                        let level = *self.plug.volume.level.borrow_and_update();
                        use std::sync::atomic::Ordering;
                        if avrcp.last_remote_vol.swap(u8::MAX, Ordering::Relaxed) == level {
                            // Echo of SetAbsoluteVolume from controller; do not
                            // consume the armed EVENT_VOLUME_CHANGED notification.
                            continue;
                        }
                        if avrcp.vol_registered.swap(false, Ordering::Relaxed) {
                            // Clone the owning fd handle so it stays
                            // alive across the write (no use-after-close).
                            if let Some(fd) = avrcp.session_fd.lock().unwrap().clone() {
                                let label = avrcp.vol_label.load(Ordering::Relaxed);
                                let told = l2cap::raw_write(
                                    fd.as_raw_fd(),
                                    &avrcp::build_volume_changed(label, level),
                                );
                                if told.is_ok() {
                                    info!("AVRCP: local volume -> {}% (notified controller)", level);
                                }
                            }
                        }
                    }

                    // A paused source may fall silent, or begin a game
                    _ = look.tick(), if self.streaming => self.show_playing(),

                    // The time for a new phone is over.
                    () = tokio::time::sleep(waits_for.unwrap_or_default()), if waits_for.is_some() => {
                        if self.door.ask(|d| d.waits_for(Instant::now())).is_none() {
                            info!("Bluetooth: no new phone came, no longer waiting");
                            self.door.ask(|d| d.stop_waiting());
                            self.apply_door(&mgmt).await;
                            self.report();
                        }
                    }

                    // Health heartbeat
                    _ = ticker.tick() => {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs();
                        ctx.health.beat(now);
                        self.look_after_leaving(&mgmt).await;
                        if std::mem::take(&mut self.door_is_stuck) {
                            self.apply_door(&mgmt).await;
                        }
                        // Rebroadcast BT status so dashboards that connected
                        // mid-stream pick up the live codec/playing state.
                        self.report();
                        // Boot-time auto-reconnect: page the last source until
                        // it connects or the retry budget runs out.
                        if self.auto_reconnect_retries > 0
                            && matches!(self.state, BtState::Discoverable)
                            && self.cur_codec.is_none()
                            && !self.streaming
                        {
                            if let Some(ref addr) = auto_reconnect_addr {
                                info!(
                                    "Bluetooth: auto-reconnect attempt ({} left) -> {}",
                                    self.auto_reconnect_retries, addr
                                );
                                mgmt.handle_action(
                                    encore_common::protocol::BtAction::Connect {
                                        addr: addr.clone(),
                                    },
                                )
                                .await;
                            }
                            self.auto_reconnect_retries -= 1;
                        }
                    }

                    // Shutdown
                    _ = ctx.shutdown.recv() => {
                        info!("Bluetooth: shutdown");
                        break;
                    }
                }
            }

            // Clean shutdown — the detached AVDTP thread and its reader exit
            // with the process.
        }

        // Non-Linux: nothing to do (module is cfg-gated but this compiles)
        #[cfg(not(target_os = "linux"))]
        {
            let _ = ctx.shutdown.recv().await;
        }

        quiet.after = CARD.starting();
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl BluetoothSubsystem {
    fn set_streaming(&mut self, streaming: bool) {
        let plays = self.plays();
        if let Some(remote) = &mut self.remote {
            remote.set_position(remote.position_ms(plays));
        }
        self.streaming = streaming;
        self.streaming_since = streaming.then(|| self.streaming_since.unwrap_or_else(Instant::now));
        self.let_through();
    }

    /// Connects to the source for AVRCP if it doesn't do that itself, so that the volume and the
    /// titles work. The speaker only does that once it streams, and never to a device that isn't
    /// paired: anyone nearby can connect.
    fn reach_out(&mut self, knocks: &Knocks) {
        let BtState::Connected { address, .. } = &self.state else {
            return;
        };
        let is_paired = self.paired.iter().any(|p| p.addr == *address);
        let Some(address) = l2cap::string_to_bdaddr(address).filter(|_| is_paired) else {
            return;
        };
        if !std::mem::replace(&mut self.reached_out, true) {
            // It gets this long to do it itself.
            let (knocks, handles) = (knocks.clone(), self.avrcp_handles.clone());
            avrcp::spawn_avctp_initiator(address, Duration::from_millis(1500), knocks, handles);
        }
    }

    /// Lets the sound through while there is some and no other speaker leads.
    fn let_through(&self) {
        let following = *self.plug.following.borrow();
        self.plug.sound.set_active(self.streaming && !following);
    }

    fn take_news(&mut self, news: avrcp::News) {
        match (news, &mut self.remote) {
            (avrcp::News::Connected, remote) => *remote = Some(Remote::new()),
            (avrcp::News::Disconnected, remote) => *remote = None,
            // Phones also say this when they connect, which is no reason for all speakers of a
            // group to change.
            (avrcp::News::Volume(level), _) => return self.plug.volume.set_here(level),
            (avrcp::News::Track(track), Some(remote)) => remote.track = track,
            (avrcp::News::Plays(plays), Some(remote)) => {
                remote.says_it_plays = Some(plays);
                remote.says_since = plays.then(|| remote.says_since.unwrap_or_else(Instant::now));
            }
            (
                avrcp::News::Position {
                    position_ms,
                    duration_ms,
                },
                Some(remote),
            ) => {
                remote.set_position(position_ms);
                remote.duration_ms = duration_ms;
            }
            (_, None) => return,
        }
        self.show_playing();
    }

    /// The Bluetooth button: wait for a new phone, or stop waiting.
    async fn toggle_pairing(&mut self, mgmt: &mgmt::MgmtSocket) {
        if self.door.ask(|d| d.waits_for(Instant::now())).is_some() {
            info!("Bluetooth: no longer waiting for a new phone");
            self.door.ask(|d| d.stop_waiting());
            self.apply_door(mgmt).await;
            return;
        }
        if !self.wait_for_phone(mgmt).await {
            info!("Bluetooth: another speaker of the group takes new phones");
            if let Some(tx) = &self.group_tx {
                let _ = tx.try_send(crate::group::GroupCmd::WaitForPhone);
            }
        }
    }

    /// Start, pause, resume, stop, and disconnect.
    async fn handle_avdtp_event(
        &mut self,
        mgmt: &mgmt::MgmtSocket,
        knocks: &Knocks,
        event: avdtp::AvdtpEvent,
    ) {
        match event {
            avdtp::AvdtpEvent::Streaming { codec } | avdtp::AvdtpEvent::Resumed { codec } => {
                self.cur_codec = Some(codec);
                self.set_streaming(true);
                // A live stream proves the source is connected even
                // if mgmt's DeviceConnected was missed (e.g. an Encore
                // restart over a surviving ACL); cancel auto-reconnect.
                self.auto_reconnect_retries = 0;
                info!("Bluetooth: A2DP {} streaming", codec);
                self.report();
                self.reach_out(knocks);
            }
            // While paused, the reader stays alive for a fast resume.
            avdtp::AvdtpEvent::Paused | avdtp::AvdtpEvent::Stopped => {
                self.set_streaming(false);
                self.report();
            }
            avdtp::AvdtpEvent::Disconnected => {
                self.cur_codec = None;
                self.reached_out = false;
                self.set_streaming(false);
                self.plug.sound.clear();
                if let BtState::Connected { address, .. } = &self.state {
                    let addr = address.clone();
                    info!("Bluetooth: DISCONNECTED (AVDTP)");
                    self.broadcast_bt_event(encore_common::protocol::BtEvent::DeviceDisconnected {
                        addr,
                    });
                    self.state = BtState::Discoverable;
                    // Re-advertise here too: an AVDTP teardown can be
                    // the only disconnect we see, and once state has
                    // left Connected the mgmt DeviceDisconnected arm
                    // skips its own set_discoverable(true).
                    self.apply_door(mgmt).await;
                }
                self.report();
            }
        }
    }

    /// The answer to a [`Knock`](knock::Knock).
    async fn may_come_in(
        &mut self,
        mgmt: &mut mgmt::MgmtSocket,
        who: Address,
        wants: Wants,
    ) -> bool {
        // If this device has just made a key, the kernel has already said so. But if it has left since
        // then, it isn't refused any more. So there has to be an encrypted link, and no news after
        // that is known.
        let mut news = 0;
        loop {
            if !l2cap::is_encrypted(&who) {
                return false;
            }
            let before = news;
            loop {
                match mgmt.try_event() {
                    Ok(Some(event)) => self.handle_mgmt_event(mgmt, event).await,
                    Ok(None) => break,
                    Err(e) => {
                        warn!("Bluetooth: can't tell who has made a key: {e:#}");
                        return false;
                    }
                }
                news += 1;
                if news == MOST_NEWS {
                    return false;
                }
            }
            if news == before {
                break;
            }
        }
        if self.door.ask(|d| d.judge(&who, Instant::now())) != Verdict::Welcome {
            return false;
        }
        let is_new_here = match wants {
            Wants::Sound => !self.is_phone(&l2cap::bdaddr_to_string(&who)),
            // A second phone doesn't take the place of the one that plays, nor does one that has
            // left again by now.
            Wants::Remote => {
                matches!(self.state, BtState::Discoverable)
                    && self.arriving.iter().any(|(a, _)| *a == who)
            }
            Wants::Media => false,
        };
        if is_new_here {
            self.phone_is_here(mgmt, who).await;
        }
        true
    }

    /// Turns a device away that has just made a key.
    async fn refuse(&mut self, mgmt: &mgmt::MgmtSocket, addr: Address) {
        self.door.ask(|d| d.refuse(addr, Instant::now()));
        self.expect_to_leave(addr);
        mgmt.refuse_key(&addr).await;
    }

    /// Returns whether this speaker takes new phones at all.
    async fn wait_for_phone(&mut self, mgmt: &mgmt::MgmtSocket) -> bool {
        // Only one phone can be connected, so the current one makes room.
        let connected = match &self.state {
            BtState::Connected { address, .. } => l2cap::string_to_bdaddr(address),
            _ => None,
        };
        if !self.door.ask(|d| d.wait(connected, Instant::now())) {
            return false;
        }
        info!("Bluetooth: waiting for a new phone");
        self.problem.clear();
        self.auto_reconnect_retries = 0;
        if let Some(phone) = connected {
            self.send_away(mgmt, phone);
        }
        self.apply_door(mgmt).await;
        true
    }

    /// A paired phone has connected and proven who it is, or a new one has just been paired.
    async fn phone_is_here(&mut self, mgmt: &mgmt::MgmtSocket, addr: Address) {
        let arrived = self.arriving.iter().position(|(a, _)| *a == addr);
        let name = arrived.and_then(|i| self.arriving.remove(i).1);
        let addr_str = l2cap::bdaddr_to_string(&addr);
        // Prefer the EIR name; if the source didn't send one, fall back to
        // a name we learned on a past connection, then to "Unknown".
        let name_str = name
            .filter(|n| !n.is_empty())
            .or_else(|| self.paired_names.get(&addr_str).cloned())
            .unwrap_or_else(|| "Unknown".to_string());
        info!("Bluetooth: CONNECTED: {} ({})", name_str, addr_str);

        self.state = BtState::Connected {
            name: name_str.clone(),
            address: addr_str.clone(),
        };
        // Remember the friendly name so the paired list can show it
        // later (link keys store only the address).
        if self.remember_name(&addr_str, &name_str) {
            self.refresh_paired(mgmt);
        }
        save_last_device(&addr_str);
        // Connected — stop any pending boot auto-reconnect retries.
        self.auto_reconnect_retries = 0;
        // Whoever was waited for is here, or somebody has made up their mind. This also hides the
        // speaker.
        self.door.ask(|d| d.stop_waiting());
        self.apply_door(mgmt).await;
        self.broadcast_bt_event(encore_common::protocol::BtEvent::DeviceConnected {
            name: name_str,
            addr: addr_str,
        });
        self.report();
    }

    /// Opens the three ports, and starts the threads that wait there. All or none, so that this can
    /// be tried again.
    fn listen(&mut self) -> Result<()> {
        let open = |name: &str, psm: u16, is_for_paired: bool, waiting: i32| {
            let fd = l2cap::l2cap_socket().with_context(|| format!("{name}: socket"))?;
            if is_for_paired {
                let mode = l2cap::L2CAP_LM_AUTH | l2cap::L2CAP_LM_ENCRYPT;
                l2cap::l2cap_set_link_mode(fd.as_raw_fd(), mode)
                    .with_context(|| format!("{name}: set link mode"))?;
            }
            l2cap::l2cap_bind(fd.as_raw_fd(), psm)
                .with_context(|| format!("{name}: bind PSM {psm}"))?;
            l2cap::l2cap_listen(fd.as_raw_fd(), waiting)
                .with_context(|| format!("{name}: listen"))?;
            anyhow::Ok(fd)
        };
        // What this speaker can do is for everybody, the rest only for paired devices.
        let sdp_fd = open("SDP", 1, false, 1)?;
        let avdtp_fd = open("AVDTP", 25, true, 2)?;
        let avctp_fd = open("AVCTP", avrcp::PSM_AVCTP, true, 2)?;
        self.is_listening = true;

        sdp::spawn_sdp_server(sdp_fd);
        let (knocks, events) = (self.knocks.0.clone(), self.avdtp.0.clone());
        let sound = self.plug.sound.clone();
        avdtp::spawn_avdtp(
            avdtp_fd,
            knocks.clone(),
            sound,
            self.latency_target_ms,
            events,
        );
        avrcp::spawn_avctp(avctp_fd, knocks, self.avrcp_handles.clone());
        info!("Bluetooth: listening for sound and remote control");
        Ok(())
    }

    /// Process a management event.
    async fn handle_mgmt_event(&mut self, mgmt: &mut mgmt::MgmtSocket, event: mgmt::MgmtEvent) {
        match event {
            mgmt::MgmtEvent::DeviceConnected { addr, name, .. } => {
                self.leaving.retain(|(a, _)| *a != addr); // so it had left
                self.arriving.retain(|(a, _)| *a != addr);
                let strangers = self.door.ask(|door| {
                    let is_stranger = |(a, _): &&(Address, _)| !door.is_paired(a);
                    self.arriving.iter().filter(is_stranger).count()
                });
                let verdict = self.door.ask(|d| d.judge(&addr, Instant::now()));
                match verdict {
                    // The key can come before this, and then only the name is news.
                    Verdict::Welcome if self.is_phone(&l2cap::bdaddr_to_string(&addr)) => {
                        self.arriving.push((addr, name));
                        self.phone_is_here(mgmt, addr).await;
                    }
                    // It still has to prove that it is the paired one.
                    Verdict::Welcome => self.arriving.push((addr, name)),
                    Verdict::MayPair if strangers < MOST_STRANGERS => {
                        self.arriving.push((addr, name));
                    }
                    _ => {
                        // Anyone nearby can cause this, so it doesn't belong in the log.
                        debug!("Bluetooth: {} has to go", l2cap::bdaddr_to_string(&addr));
                        self.send_away(mgmt, addr);
                    }
                }
            }
            mgmt::MgmtEvent::DeviceDisconnected { addr, .. } => {
                self.arriving.retain(|(a, _)| *a != addr);
                self.leaving.retain(|(a, _)| *a != addr);
                let was_refused = self.door.ask(|d| d.is_gone(&addr));
                if was_refused {
                    mgmt.restore_keys().await;
                }
                let addr_str = l2cap::bdaddr_to_string(&addr);
                if self.is_phone(&addr_str) {
                    info!("Bluetooth: DISCONNECTED: {}", addr_str);
                    self.broadcast_bt_event(encore_common::protocol::BtEvent::DeviceDisconnected {
                        addr: addr_str,
                    });
                    self.state = BtState::Discoverable;
                    self.cur_codec = None;
                    self.reached_out = false;
                    self.set_streaming(false);
                    // Advertise again now that we're free (unless a meshed
                    // non-coordinator, which stays hidden).
                    self.apply_door(mgmt).await;
                    self.report();
                }
            }
            mgmt::MgmtEvent::NewLinkKey {
                addr, store_hint, ..
            } => {
                let will_be_kept = store_hint != 0;
                let takes = |d: &Door| d.takes_key(&addr, will_be_kept, Instant::now());
                if !self.door.ask(|d| takes(d)) {
                    debug!("Bluetooth: {} may not pair", l2cap::bdaddr_to_string(&addr));
                    self.refuse(mgmt, addr).await;
                    return;
                }
                if let Err(e) = mgmt.store_key(&event).await {
                    warn!("Bluetooth: the new phone can't be saved: {e:#}");
                    self.problem = "The phone couldn't be paired, because the speaker can't save \
                        that. It may be out of space. If the phone lists the speaker, forget it \
                        there before you try again."
                        .into();
                    self.refuse(mgmt, addr).await;
                    self.report();
                    return;
                }
                self.problem.clear();
                self.refresh_paired(mgmt);
                self.phone_is_here(mgmt, addr).await;
            }
            mgmt::MgmtEvent::UserConfirmRequest {
                addr, addr_type, ..
            } => {
                let verdict = self.door.ask(|d| d.judge(&addr, Instant::now()));
                let is_open = self.door.ask(|d| d.is_open(Instant::now()));
                let yes = is_open && verdict != Verdict::SendAway;
                debug!(
                    "Bluetooth: pairing with {}: {yes}",
                    l2cap::bdaddr_to_string(&addr)
                );
                if let Err(e) = mgmt.confirm(&addr, addr_type, yes).await {
                    warn!("Bluetooth: confirm reply failed: {}", e);
                }
            }
            mgmt::MgmtEvent::DeviceFound {
                addr, rssi, name, ..
            } => {
                let addr_str = l2cap::bdaddr_to_string(&addr);
                let name_str = name.unwrap_or_else(|| "Unknown".to_string());
                debug!(
                    "Bluetooth: discovered {} ({}) rssi={}",
                    name_str, addr_str, rssi
                );
                // A scan doubles as a name probe for our *bonded* devices: only
                // cache the name (and refresh the list) when this is a device we're
                // paired with. The bonded check must short-circuit first — otherwise
                // remember_name persists a name for every passing phone, growing
                // /lsync/encore/bt_names without bound.
                if self.paired.iter().any(|p| p.addr == addr_str)
                    && self.remember_name(&addr_str, &name_str)
                {
                    self.refresh_paired(mgmt);
                    self.report();
                }
                self.broadcast_bt_event(encore_common::protocol::BtEvent::DiscoveryResult {
                    name: name_str,
                    addr: addr_str,
                    rssi: rssi as i16,
                });
            }
            mgmt::MgmtEvent::CmdComplete { opcode, status, .. } => {
                // Commit a pending advertised-name change only once the controller
                // confirms it; a rejected name never became the live name.
                if opcode == mgmt::MGMT_OP_SET_LOCAL_NAME {
                    if let Some(name) = self.pending_bt_name.take() {
                        if status == 0 {
                            self.applied_name = name;
                            self.report();
                        } else {
                            warn!(
                                "Bluetooth: SET_LOCAL_NAME rejected (status=0x{:02x})",
                                status
                            );
                        }
                    }
                } else if status != 0
                    && [mgmt::MGMT_OP_SET_PAIRABLE, mgmt::MGMT_OP_SET_DISCOVERABLE]
                        .contains(&opcode)
                {
                    // Keys and connections are checked all the same. It may just be busy.
                    self.door_is_stuck = true;
                    warn!("Bluetooth: the kernel refused to open or close (status=0x{status:02x})");
                } else if status != 0 {
                    debug!(
                        "Bluetooth: cmd 0x{:04x} completed with status=0x{:02x}",
                        opcode, status
                    );
                }
            }

            mgmt::MgmtEvent::Other { opcode } => {
                debug!("Bluetooth: unhandled mgmt event 0x{:04x}", opcode);
            }
        }
    }
}

// ── Phase 1 helpers: hardware infrastructure setup ──

/// Unblock Bluetooth rfkill if it's soft-blocked.
/// The Marvell bt8xxx driver registers an rfkill device that starts blocked.
/// rfkill sysfs: state=0 means blocked, state=1 means unblocked.
/// soft=0 means not soft-blocked, soft=1 means soft-blocked.
#[cfg(target_os = "linux")]
async fn unblock_bt_rfkill() {
    // still unsure if this is affective anymore
    let Ok(entries) = std::fs::read_dir("/sys/class/rfkill") else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let type_path = path.join("type");
        if let Ok(t) = std::fs::read_to_string(&type_path) {
            if t.trim() == "bluetooth" {
                // Read current state for logging
                let state_before = std::fs::read_to_string(path.join("state"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let soft_before = std::fs::read_to_string(path.join("soft"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                info!(
                    "Bluetooth: rfkill {} before: state={} soft={}",
                    path.display(),
                    state_before,
                    soft_before
                );

                // Clear soft block by writing "0" to the soft file
                let soft_path = path.join("soft");
                if std::fs::write(&soft_path, "0").is_err() {
                    // Fallback: write "1" to state (1 = unblock)
                    let _ = std::fs::write(path.join("state"), "1");
                }

                // Brief delay for rfkill state to settle
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

                // Verify
                let state_after = std::fs::read_to_string(path.join("state"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let soft_after = std::fs::read_to_string(path.join("soft"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                info!(
                    "Bluetooth: rfkill {} after: state={} soft={}",
                    path.display(),
                    state_after,
                    soft_after
                );

                if state_after == "1" {
                    info!("Bluetooth: rfkill unblocked successfully");
                } else {
                    warn!("Bluetooth: rfkill still blocked after unblock attempt");
                }
            }
        }
    }
}

/// Set the Bluetooth Class of Device via raw HCI command.
/// The management API SET_DEV_CLASS doesn't work on kernel 3.8.13,
/// so we send HCI Write_Class_of_Device (opcode 0x0C24) directly.
/// CoD 0x240428 = Audio/Video major class, Loudspeaker minor, Rendering+Audio service.
#[cfg(target_os = "linux")]
fn set_device_class_hci() {
    // Open raw HCI socket bound to hci0 (channel 0 = HCI_CHANNEL_RAW)
    let fd = unsafe { libc::socket(l2cap::AF_BLUETOOTH, libc::SOCK_RAW, l2cap::BTPROTO_HCI) };
    if fd < 0 {
        warn!("Bluetooth: failed to create HCI raw socket for CoD");
        return;
    }

    let addr = l2cap::SockaddrHci {
        hci_family: l2cap::AF_BLUETOOTH as u16,
        hci_dev: 0,     // hci0
        hci_channel: 0, // HCI_CHANNEL_RAW
    };

    let ret = unsafe {
        libc::bind(
            fd,
            &addr as *const l2cap::SockaddrHci as *const libc::sockaddr,
            std::mem::size_of::<l2cap::SockaddrHci>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        let e = std::io::Error::last_os_error();
        warn!("Bluetooth: failed to bind HCI raw socket: {}", e);
        unsafe { libc::close(fd) };
        return;
    }

    // HCI command: Write_Class_of_Device (OGF=0x03, OCF=0x0024, opcode=0x0C24)
    // CoD: 0x240428 → bytes [0x28, 0x04, 0x24] (little-endian)
    let cmd: [u8; 7] = [
        0x01, // HCI command packet type
        0x24, 0x0C, // Opcode 0x0C24 (little-endian)
        0x03, // Parameter length
        0x28, // CoD byte 0: minor=Loudspeaker(0x0A<<2=0x28)
        0x04, // CoD byte 1: major=Audio/Video(0x04)
        0x24, // CoD byte 2: service=Rendering(0x04)|Audio(0x20)=0x24
    ];

    let n = unsafe { libc::write(fd, cmd.as_ptr() as *const libc::c_void, cmd.len()) };

    if n == cmd.len() as isize {
        info!("Bluetooth: Class of Device set to 0x240428 (Audio/Loudspeaker)");
    } else if n < 0 {
        let e = std::io::Error::last_os_error();
        warn!("Bluetooth: Write_Class_of_Device failed: {}", e);
    } else {
        warn!(
            "Bluetooth: Write_Class_of_Device short write: {}/{}",
            n,
            cmd.len()
        );
    }

    unsafe { libc::close(fd) };
}

/// Bring hci0 UP via HCIDEVUP ioctl.
/// The bt8xxx vendor driver creates the HCI adapter but doesn't bring it up.
/// On this old kernel (3.8.13), the management API SET_POWERED doesn't
/// reliably call hci_dev_open(), so we do it explicitly.
#[cfg(target_os = "linux")]
async fn hci_dev_up() {
    use std::os::fd::FromRawFd;

    // HCIDEVUP ioctl number on ARM: _IOW('H', 201, int) = 0x400448C9
    const HCIDEVUP: libc::c_int = 0x400448C9u32 as libc::c_int;

    let fd = unsafe { libc::socket(l2cap::AF_BLUETOOTH, libc::SOCK_RAW, l2cap::BTPROTO_HCI) };
    if fd < 0 {
        warn!("Bluetooth: failed to create HCI control socket");
        return;
    }
    let _owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };

    // `ioctl`'s request arg is c_ulong on glibc (host/CI) and c_int on musl (device);
    // `as _` lets it infer per target, matching the pattern in vpn/mod.rs.
    let ret = unsafe { libc::ioctl(fd, HCIDEVUP as _, 0 as libc::c_int) };
    if ret < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EALREADY) {
            info!("Bluetooth: hci0 already UP");
        } else {
            warn!(
                "Bluetooth: HCIDEVUP failed: {} — adapter may need management API power-on",
                err
            );
        }
    } else {
        info!("Bluetooth: hci0 brought UP via ioctl");
    }

    // Give the adapter time to initialize
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
}

/// Ensure bt8xxx.ko is loaded. If not, derive BT MAC from WiFi MAC and insmod.
#[cfg(target_os = "linux")]
async fn ensure_bt_module_loaded() -> Result<()> {
    let modules = tokio::fs::read_to_string("/proc/modules")
        .await
        .unwrap_or_default();
    if modules.contains("bt8xxx") {
        info!("Bluetooth: bt8xxx already loaded");
        return Ok(());
    }

    let wifi_mac = tokio::fs::read_to_string(WIFI_MAC_PATH)
        .await
        .context("failed to read WiFi MAC")?;
    let wifi_mac = wifi_mac.trim();
    let bt_mac = derive_bt_mac(wifi_mac)?;

    info!("Bluetooth: loading bt8xxx.ko (bt_mac={})", bt_mac);

    // tokio would want a signal when it is done. Signals can freeze the speaker: see `mcu/i2c.rs`.
    let mut insmod = std::process::Command::new("insmod");
    insmod
        .arg(BT_MODULE_PATH)
        .arg(format!("bt_mac={}", bt_mac))
        .arg("fw_name=mrvl/sd8887_bt_a2_new.bin")
        .arg("bt_fw_serial=0");
    let output = tokio::task::spawn_blocking(move || insmod.output())
        .await?
        .context("failed to run insmod")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("insmod bt8xxx.ko failed: {}", stderr.trim());
    }

    info!("Bluetooth: bt8xxx loaded");
    Ok(())
}

/// Derive BT MAC by incrementing the last byte of the WiFi MAC.
#[cfg(target_os = "linux")]
fn derive_bt_mac(wifi_mac: &str) -> Result<String> {
    let parts: Vec<&str> = wifi_mac.split(':').collect();
    if parts.len() != 6 {
        anyhow::bail!("invalid WiFi MAC format: {}", wifi_mac);
    }

    let mut bytes = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        bytes[i] = u8::from_str_radix(part, 16).context("invalid MAC byte")?;
    }

    bytes[5] = bytes[5].wrapping_add(1);

    Ok(format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
    ))
}

/// Wait for hci0 to appear in sysfs.
#[cfg(target_os = "linux")]
async fn wait_for_hci() -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

    loop {
        if std::path::Path::new(HCI_SYSFS_PATH).exists() {
            info!("Bluetooth: hci0 found");
            return Ok(());
        }

        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("timeout waiting for hci0 at {}", HCI_SYSFS_PATH);
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::desk::tests::Room;
    use encore_common::protocol::{BtStatus, ServerMsg};

    /// What the pages hear, or `None` if this speaker has got stuck.
    fn status(name: &str, change: impl FnOnce(&mut BluetoothSubsystem)) -> Option<BtStatus> {
        let room = Room::new(name);
        let plug = room.desk.join(&CARD, crate::audio::mixer::MixerSlot::new());
        let settings = SettingsFile::at(std::env::temp_dir().join(format!("encore-{name}.toml")));
        let (_, cmd_rx) = mpsc::channel(1);
        let (_, mesh_rx) = mpsc::channel(1);
        let (ws_tx, mut pages) = tokio::sync::broadcast::channel(8);
        let mut bluetooth =
            BluetoothSubsystem::new(plug, settings, "Kitchen".into(), cmd_rx, mesh_rx, ws_tx);
        change(&mut bluetooth);
        let (done, is_done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            bluetooth.report();
            let _ = done.send(());
        });
        is_done.recv_timeout(Duration::from_secs(5)).ok()?;
        while let Ok(json) = pages.try_recv() {
            if let Ok(ServerMsg::BluetoothStatus(status)) = serde_json::from_str(&json) {
                return Some(status);
            }
        }
        panic!("the pages hear nothing");
    }

    #[test]
    fn the_status_is_told_whatever_the_door_does() {
        const PHONE: Address = [1; 6];
        let paired = |b: &mut BluetoothSubsystem| {
            b.state = BtState::Discoverable;
            b.door.ask(|d| d.set_paired(vec![PHONE], false));
        };
        let closed = status("bt-closed", paired).expect("closed");
        assert!(!closed.is_open && closed.waits_for == 0 && closed.name == "Kitchen");

        let new = status("bt-new", |b| b.door.ask(|d| d.set_paired(vec![], true)));
        let new = new.expect("new");
        assert!(new.is_open && new.waits_for == 0);

        let waiting = status("bt-waiting", |b| {
            paired(b);
            assert!(b.door.ask(|d| d.wait(None, Instant::now())));
        });
        let waiting = waiting.expect("waiting");
        assert!(waiting.is_open && (118..=120).contains(&waiting.waits_for));

        let connected = status("bt-connected", |b| {
            paired(b);
            b.state = BtState::Connected {
                name: "Phone".into(),
                address: "01:01:01:01:01:01".into(),
            };
        });
        let connected = connected.expect("connected");
        assert_eq!(connected.connected.unwrap().name, "Phone");
        assert!(!connected.is_open);
    }
}
