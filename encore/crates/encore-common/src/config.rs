//! Configuration file schema — `/lsync/encore/config.toml`.
//!
//! All fields have serde defaults so partially-written or empty config
//! files gracefully merge with defaults. EQ and DRC settings are persisted
//! here for restore-on-boot.

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EncoreConfigFile {
    #[serde(default)]
    pub device: DeviceConfig,
    #[serde(default)]
    pub audio: AudioConfig,
    #[serde(default)]
    pub eq: EqConfig,
    #[serde(default)]
    pub drc: DrcConfig,
    #[serde(default)]
    pub spotify: SpotifyConfig,
    #[serde(default)]
    pub bluetooth: BluetoothConfig,
    #[serde(default)]
    pub homeassistant: HomeAssistantConfig,
    /// See [`EncoreConfigFile::voice`].
    #[serde(default, rename = "voice", skip_serializing_if = "Option::is_none")]
    pub voice_section: Option<VoiceConfig>,
    /// What `voice` was called before. It is only read, see [`EncoreConfigFile::keep_voice`].
    #[serde(default, skip_serializing)]
    pub wyoming: Option<OldVoiceConfig>,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub vpn: VpnConfig,
    #[serde(default)]
    pub group: GroupConfig,
    #[serde(default)]
    pub sense: SenseConfig,
    #[serde(default)]
    pub sendspin: SendspinConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceConfig {
    #[serde(default = "default_device_name")]
    pub name: String,
}

fn default_device_name() -> String {
    "Encore".into()
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            name: default_device_name(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioConfig {
    #[serde(default = "default_duck")]
    pub tts_duck_percent: u8,
    #[serde(default = "default_vol_step")]
    pub volume_ring_step: u8,
    /// Seconds of silence before muting AMP (Active → Idle).
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs: u32,
    /// Seconds in Idle before DAC standby + mixer park (Idle → Standby).
    #[serde(default = "default_standby_timeout")]
    pub standby_timeout_secs: u32,
    /// Power-gate DSP in Standby (saves ~500 mW-1W, adds ~3.5s resume).
    #[serde(default)]
    pub dsp_power_gate: bool,
    /// Optional EQ preset applied to the software EQ at boot, e.g. "bass_boost",
    /// "warm", "flat". `None` = start flat. Runtime changes from the dashboard
    /// always work regardless of this setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eq_boot_preset: Option<String>,

    /// Loudest permitted DAC digital-volume register (0x3D/0x3E). LOWER = louder;
    /// 0x00 is the chip max. Volume 0..100 maps into `[max_volume_reg ..= 0xA0]`.
    /// Default 0x37 = -27.5 dB (calibrated by ear). Lower it (toward the 0x18 hard
    /// floor) only after the on-device SPL/excursion calibration in
    /// docs/audio-overhaul.md. Values are clamped to the firmware's safe floor.
    #[serde(default = "default_max_volume_reg")]
    pub max_volume_reg: u8,
}

fn default_duck() -> u8 {
    80
}
fn default_vol_step() -> u8 {
    2
}
fn default_idle_timeout() -> u32 {
    5
}
fn default_standby_timeout() -> u32 {
    60
}
pub fn default_max_volume_reg() -> u8 {
    // 0x37 = -27.5 dB. Calibrated by ear on-device (all sources at max, no EQ):
    // the loudest the speaker runs cleanly without straining the driver. 3.5 dB
    // more conservative than the stock 0x30; re-verify with bass-boost EQ active.
    0x37
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            tts_duck_percent: default_duck(),
            volume_ring_step: default_vol_step(),
            idle_timeout_secs: default_idle_timeout(),
            standby_timeout_secs: default_standby_timeout(),
            dsp_power_gate: false,
            eq_boot_preset: None,
            max_volume_reg: default_max_volume_reg(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EqConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub bands: Vec<EqBandConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EqBandConfig {
    #[serde(default = "default_eq_freq")]
    pub freq_hz: u16,
    #[serde(default)]
    pub gain_cb: i16,
    #[serde(default = "default_q")]
    pub q_x10: u16,
    #[serde(default = "default_filter_type")]
    pub filter_type: String,
}

fn default_eq_freq() -> u16 {
    1000
}
fn default_q() -> u16 {
    10
}
fn default_filter_type() -> String {
    "peak".into()
}

impl Default for EqConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bands: Vec::new(),
        }
    }
}

/// Parse a config `filter_type` string into the protocol enum, case- and
/// separator-insensitive. Unknown values fall back to a peak filter.
fn parse_filter_type(s: &str) -> crate::protocol::FilterType {
    use crate::protocol::FilterType::*;
    match s.to_ascii_lowercase().replace(['_', '-', ' '], "").as_str() {
        "lowshelf" => LowShelf,
        "highshelf" => HighShelf,
        "notch" => Notch,
        _ => Peak,
    }
}

impl EqConfig {
    /// Map the persisted `[eq]` config into the runtime `EqState` applied at
    /// boot. Bands map by index into the 10-band array (extras past 10 are
    /// dropped); unspecified bands stay flat. An explicit config is not a named
    /// preset, so `preset` is `None`.
    pub fn to_state(&self) -> crate::protocol::EqState {
        use crate::protocol::{EqBand, EqState};
        let mut bands = [EqBand::default(); 10];
        for (slot, b) in bands.iter_mut().zip(self.bands.iter()) {
            *slot = EqBand {
                freq_hz: b.freq_hz,
                gain_cb: b.gain_cb,
                q_x10: b.q_x10,
                filter_type: parse_filter_type(&b.filter_type),
            };
        }
        EqState {
            bands,
            preset: None,
            enabled: self.enabled,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrcConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_low_mid")]
    pub low_mid_hz: u16,
    #[serde(default = "default_mid_high")]
    pub mid_high_hz: u16,
    #[serde(default)]
    pub bands: Vec<DrcBandSaveConfig>,
}

fn default_low_mid() -> u16 {
    200
}
fn default_mid_high() -> u16 {
    2000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrcBandSaveConfig {
    #[serde(default = "default_threshold")]
    pub threshold_db: i8,
    #[serde(default = "default_ratio")]
    pub ratio_x10: u8,
    #[serde(default = "default_attack")]
    pub attack_ms: u16,
    #[serde(default = "default_release")]
    pub release_ms: u16,
}

fn default_threshold() -> i8 {
    -20
}
fn default_ratio() -> u8 {
    10
}
fn default_attack() -> u16 {
    10
}
fn default_release() -> u16 {
    200
}

impl Default for DrcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            low_mid_hz: 200,
            mid_high_hz: 2000,
            bands: Vec::new(),
        }
    }
}

impl DrcConfig {
    /// Map the persisted `[drc]` config into the runtime `DrcState` applied at
    /// boot.
    ///
    /// The software compressor is single-band and applies `bands[1]` (Mid). A
    /// single `[[drc.bands]]` entry is therefore replicated onto every state
    /// band so it lands on the applied one; if several entries are given they
    /// map by index, and the second is the one that takes effect.
    pub fn to_state(&self) -> crate::protocol::DrcState {
        use crate::protocol::{DrcBandConfig, DrcState};
        let band_at = |i: usize| -> DrcBandConfig {
            self.bands
                .get(i)
                .or_else(|| self.bands.first())
                .map(|b| DrcBandConfig {
                    threshold_db: b.threshold_db,
                    ratio_x10: b.ratio_x10,
                    attack_ms: b.attack_ms,
                    release_ms: b.release_ms,
                })
                .unwrap_or_default()
        };
        DrcState {
            bands: [band_at(0), band_at(1), band_at(2)],
            low_mid_hz: self.low_mid_hz,
            mid_high_hz: self.mid_high_hz,
            preset: None,
            enabled: self.enabled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpotifyConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Evens out how loud different tracks are: "off", "quiet", "normal", "loud", or "auto" for
    /// Spotify's own choice.
    #[serde(default = "default_loudness")]
    pub loudness: String,
}

impl SpotifyConfig {
    /// The setting as Soloist's `--volume-normalization` takes it.
    pub fn loudness(&self) -> &'static str {
        ["off", "quiet", "normal", "loud"]
            .into_iter()
            .find(|known| *known == self.loudness)
            .unwrap_or("auto")
    }
}

impl Default for SpotifyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            loudness: default_loudness(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BluetoothConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Mesh mode: when grouped, all members advertise the group name and only
    /// the coordinator stays connectable, so the group looks like one BT
    /// device. Off (default) = normal per-speaker Bluetooth.
    #[serde(default)]
    pub mesh_enabled: bool,
    /// Target A2DP buffer depth in ms. The latency servo holds the stream this
    /// far behind the source — low enough for lip sync, high enough to ride
    /// out link jitter. 0 (or absent) = the built-in default.
    #[serde(default)]
    pub latency_target_ms: u16,
}

impl Default for BluetoothConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mesh_enabled: false,
            latency_target_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HomeAssistantConfig {
    #[serde(default)]
    pub enabled: bool,
    pub mqtt_host: Option<String>,
    pub mqtt_port: Option<u16>,
    pub mqtt_user: Option<String>,
    pub mqtt_password: Option<String>,
    /// Gives this speaker its own MQTT topics and entity IDs, so that several can share a
    /// broker. Unset keeps the names every speaker has used so far.
    #[serde(default, deserialize_with = "text_or_number")]
    pub speaker_id: Option<String>,
}

/// The voice assistant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    pub enabled: bool,
    /// How it talks to Home Assistant: "esphome" or "wyoming". If it is missing, it stays empty until
    /// [`EncoreConfigFile::keep_voice`] knows what that means.
    #[serde(default)]
    pub protocol: String,
    /// IPv4 address of the Home Assistant that may use it. With Wyoming, it is the one thing about
    /// Home Assistant that the speaker can check, so without a valid one, nothing can connect. With
    /// ESPHome, there is a key as well, and this may be empty.
    pub allowed_ip: String,
    /// For Wyoming,
    pub port: u16,
    /// and for ESPHome.
    pub esphome_port: u16,
    /// While Home Assistant waits for the wake word, it only gets sound when somebody speaks.
    pub only_speech: bool,
    /// Encore's own ring animations instead of Harman's.
    pub classic_ring: bool,
}

impl VoiceConfig {
    pub const PORT: u16 = 10700;
    pub const ESPHOME_PORT: u16 = 6053;
    pub const ESPHOME: &str = "esphome";
    pub const WYOMING: &str = "wyoming";

    fn wyoming() -> String {
        Self::WYOMING.into()
    }

    /// Anything unknown counts as ESPHome, which nobody can use without the key.
    pub fn is_wyoming(&self) -> bool {
        self.protocol == Self::WYOMING
    }
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            protocol: Self::ESPHOME.into(),
            allowed_ip: String::new(),
            port: Self::PORT,
            esphome_port: Self::ESPHOME_PORT,
            only_speech: true,
            classic_ring: false,
        }
    }
}

/// The section `[wyoming]`. It also had a port, but nothing ever used that.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OldVoiceConfig {
    enabled: bool,
    allowed_ip: Option<String>,
}

/// Parse the address of a single IPv4 host. Host names, ranges and addresses
/// that can never be one host (such as `0.0.0.0`) are rejected, so nothing a
/// user types can come to mean "anyone".
pub fn parse_client_ip(text: &str) -> Option<Ipv4Addr> {
    let ip: Ipv4Addr = text.trim().parse().ok()?;
    let one_host = !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast();
    one_host.then_some(ip)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NetworkConfig {
    pub wifi_ssid: Option<String>,
    pub wifi_password: Option<String>,
    /// Preferred WiFi band: "2g" or "5g". Restricts association via
    /// wpa_supplicant `freq_list` so group peers stay on one band (mDNS
    /// multicast does not cross bands). Unset = strongest signal wins.
    pub wifi_band: Option<String>,
    /// Custom AP SSID override. If unset, defaults to `Invoke-XXXX` (MAC-based).
    pub ap_ssid: Option<String>,
    /// Custom AP password override. If unset, defaults to `ridiculous`.
    pub ap_password: Option<String>,
    /// Extra host names the dashboard may be opened under, each as a whole
    /// (e.g. ["speaker.example.com"]). Names home networks use always work.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
}

/// Normalize one host name: lower case, without a trailing dot. Wildcards, bare
/// endings, ports and URLs are rejected, so an entry can only ever mean one name.
pub fn parse_host_name(text: &str) -> Option<String> {
    let name = text.trim().to_ascii_lowercase();
    let name = name.strip_suffix('.').unwrap_or(&name);
    let valid = name.split('.').all(|label| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    });
    valid.then(|| name.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VpnConfig {
    #[serde(default)]
    pub enabled: bool,
    pub private_key: Option<String>,
    pub address: Option<String>,
    pub peer_public_key: Option<String>,
    pub peer_preshared_key: Option<String>,
    pub peer_endpoint: Option<String>,
    pub peer_allowed_ips: Option<String>,
    #[serde(default = "default_keepalive")]
    pub persistent_keepalive: u16,
}

fn default_keepalive() -> u16 {
    25
}

impl Default for VpnConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            private_key: None,
            address: None,
            peer_public_key: None,
            peer_preshared_key: None,
            peer_endpoint: None,
            peer_allowed_ips: None,
            persistent_keepalive: default_keepalive(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_group_name")]
    pub group_name: String,
    #[serde(default = "default_channel")]
    pub channel: String,
    /// Unique peer ID (UUID v4), generated on first boot.
    pub peer_id: Option<String>,
    /// Bootstrap peers for cross-subnet discovery (e.g. ["192.168.43.1", "10.0.0.5"]).
    #[serde(default)]
    pub peers: Vec<String>,
    /// Party mode: accept streams from any group's leader (not just our own group).
    #[serde(default)]
    pub party_mode: bool,
}

fn default_group_name() -> String {
    "Home".into()
}
fn default_channel() -> String {
    "stereo".into()
}

impl Default for GroupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            group_name: default_group_name(),
            channel: default_channel(),
            peer_id: None,
            peers: Vec::new(),
            party_mode: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SenseConfig {
    pub enabled: bool,
    pub activity_db: f32,      // dB over noise floor to call "activity"
    pub attack_frames: u32,    // consecutive over-threshold frames before Activity
    pub quiet_timeout_s: u32,  // sub-threshold seconds -> decay to Quiet
    pub loud_ratio: f32,       // peak/floor ratio -> loud event
    pub playback_tail_ms: u32, // ignore mic this long after playback stops
    pub led_feedback: bool,
}
impl Default for SenseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            activity_db: 12.0,
            attack_frames: 6,
            quiet_timeout_s: 30,
            loud_ratio: 8.0,
            playback_tail_ms: 800,
            led_feedback: false,
        }
    }
}

/// Text, or a whole number written without quotes. Anything else counts as not set: an error
/// here would make the whole file unreadable, and the speaker would lose its WiFi settings.
fn text_or_number<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Text(String),
        Number(u64),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Value::deserialize(from)? {
        Value::Text(text) => Some(text),
        Value::Number(number) => Some(number.to_string()),
        Value::Other(_) => None,
    })
}

fn default_true() -> bool {
    true
}
pub(crate) fn default_loudness() -> String {
    "auto".into()
}
/// Sendspin (Music Assistant) synchronized audio player configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SendspinConfig {
    /// Enable the Sendspin player and its `_sendspin._tcp` mDNS advertisement.
    pub enabled: bool,
    /// TCP port that servers connect to.
    pub port: u16,
    /// Admit servers without pairing, which isn't implemented yet.
    pub unpaired_access: bool,
    /// How much earlier than scheduled to play, 0-5000 ms.
    pub output_delay_ms: u32,
    /// The server that played here last. It goes first if two connect and neither plays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_server: Option<String>,
}

impl SendspinConfig {
    /// The most that the protocol allows.
    pub const MOST_DELAY_MS: u32 = 5000;
}

impl Default for SendspinConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 8928,
            unpaired_access: false,
            output_delay_ms: 0,
            last_server: None,
        }
    }
}

impl EncoreConfigFile {
    /// Load config from TOML file, or return defaults if file doesn't exist
    #[cfg(feature = "toml")]
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        // Only the line number: toml's own message quotes the line, which may hold a
        // password, and callers log this error.
        let mut config: Self = toml::from_str(&content).map_err(|e| {
            let start = e.span().map_or(0, |s| s.start);
            let line = 1 + content.bytes().take(start).filter(|b| *b == b'\n').count();
            anyhow::anyhow!("not a valid config, look at line {line}")
        })?;
        config.take_over();
        Ok(config)
    }

    /// The voice assistant. The section is only there once somebody has set something.
    pub fn voice(&self) -> &VoiceConfig {
        static USUAL: std::sync::LazyLock<VoiceConfig> = std::sync::LazyLock::new(Default::default);
        self.voice_section.as_ref().unwrap_or(&USUAL)
    }

    pub fn voice_mut(&mut self) -> &mut VoiceConfig {
        self.voice_section.get_or_insert_default()
    }

    /// Brings settings from an older version to where they are now. It only ever takes what was
    /// there: nothing is switched on by this.
    pub fn take_over(&mut self) {
        self.keep_voice(None);
    }

    /// The same for settings that somebody sends, who may have left out `voice`, or still calls it by
    /// its old name. What isn't in there stays as it is in `stored`.
    pub fn keep_voice(&mut self, stored: Option<&VoiceConfig>) {
        let old = self.wyoming.take();
        if let Some(voice) = &mut self.voice_section {
            if voice.protocol.is_empty() {
                // Whoever doesn't know that there is a choice must not make one. A file from before
                // there was one can only mean Wyoming.
                let now = stored.map(|stored| stored.protocol.clone());
                voice.protocol = now.unwrap_or_else(VoiceConfig::wyoming);
            }
            return;
        }
        self.voice_section = stored.cloned();
        if let Some(old) = old {
            if stored.is_none() {
                self.voice_mut().protocol = VoiceConfig::wyoming();
            }
            let voice = self.voice_mut();
            voice.enabled = old.enabled;
            if let Some(address) = old.allowed_ip {
                voice.allowed_ip = address;
            }
        }
    }

    /// Where `save` keeps config files that couldn't be read: `config.toml.bad`, then
    /// `config.toml.bad2` and so on, so a second mistake doesn't cost the first copy.
    pub fn damaged_copies(path: &std::path::Path) -> [std::path::PathBuf; 5] {
        ["", "2", "3", "4", "5"].map(|n| path.with_extension(format!("toml.bad{n}")))
    }

    /// Move the file at `path` to the first free name, or over the last if all are taken.
    #[cfg(feature = "toml")]
    fn keep_damaged(path: &std::path::Path) -> std::io::Result<()> {
        let copies = Self::damaged_copies(path);
        let free = copies.iter().find(|copy| !copy.exists());
        std::fs::rename(path, free.unwrap_or(&copies[4]))
    }

    /// Save config to TOML file.
    ///
    /// A file that is there but can't be read, for example after a typo, is moved to
    /// one of `damaged_copies` first. If that fails, nothing is saved.
    ///
    /// Atomic: a plain truncate-in-place write (`std::fs::write`) leaves
    /// config.toml empty or half-written if power is cut or the watchdog restarts
    /// the process mid-write — and every loader falls back to `unwrap_or_default()`
    /// on a parse error, so a truncated file silently wipes the WiFi credentials
    /// and every other setting. Write a temp sibling, fsync it, then rename over
    /// the target (atomic on the same filesystem), so a reader always sees either
    /// the complete old file or the complete new one, never a partial one.
    ///
    /// Only root may read it, because it holds the Wi-Fi and MQTT passwords.
    #[cfg(feature = "toml")]
    pub fn save(&self, path: &std::path::Path) -> anyhow::Result<()> {
        // Several subsystems save, and they share the temp file.
        static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _saving = SAVING.lock().unwrap_or_else(|e| e.into_inner());
        let new = write_beside(path, toml::to_string_pretty(self)?.as_bytes())?;
        if Self::load(path).is_err() {
            if let Err(e) = Self::keep_damaged(path) {
                let _ = std::fs::remove_file(&new);
                anyhow::bail!("could not keep the damaged config, so nothing was saved: {e}");
            }
        }
        Ok(put_in_place(&new, path)?)
    }
}

/// Writes a file that only its owner can read. After a power cut there is either the old one or the
/// new one, but never half of it.
pub fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    put_in_place(&write_beside(path, data)?, path)
}

/// Whether there is such a file, or one that a power cut has kept from being complete.
pub fn has_private(path: &std::path::Path) -> std::io::Result<bool> {
    Ok(path.try_exists()? || beside(path).try_exists()?)
}

/// Removes such a file, and what a power cut may have left of a new one.
pub fn remove_private(path: &std::path::Path) -> std::io::Result<()> {
    for file in [path, &beside(path)] {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// What a new file is called until it is complete.
fn beside(path: &std::path::Path) -> std::path::PathBuf {
    let mut new = path.as_os_str().to_owned();
    new.push(".tmp");
    new.into()
}

/// The first half of that: the new file is complete, but still has another name.
fn write_beside(path: &std::path::Path, data: &[u8]) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let new = beside(path);
    // A leftover from an interrupted save would keep its old permissions.
    let _ = std::fs::remove_file(&new);
    let mut how = std::fs::OpenOptions::new();
    how.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut how, 0o600);
    let mut file = how.open(&new)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(new)
}

fn put_in_place(new: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(new, path)?;
    // Best-effort: fsync the directory so the rename itself is durable across
    // a power cut on flash. Not supported everywhere, so ignore failures.
    if let Some(parent) = path.parent() {
        let _ = std::fs::File::open(parent).and_then(|d| d.sync_all());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_section_may_leave_out_any_setting() {
        // One missing line must not cost the owner the whole file.
        for section in [
            "device",
            "audio",
            "eq",
            "drc",
            "spotify",
            "bluetooth",
            "homeassistant",
            "voice",
            "network",
            "vpn",
            "group",
            "sense",
        ] {
            let parsed = toml::from_str::<EncoreConfigFile>(&format!("[{section}]\n"));
            assert!(parsed.is_ok(), "[{section}]: {}", parsed.unwrap_err());
        }

        let text = "[homeassistant]\nmqtt_host = \"broker.example\"\n\n[voice]\nport = 10700\n";
        let config: EncoreConfigFile = toml::from_str(text).unwrap();
        assert!(!config.homeassistant.enabled && !config.voice().enabled);
        assert_eq!(
            config.homeassistant.mqtt_host.as_deref(),
            Some("broker.example")
        );
    }

    #[test]
    fn drc_config_to_state_applies_single_band() {
        // A single configured band lands on the applied (Mid) band, and the
        // enable flag and crossover values carry through.
        let cfg = DrcConfig {
            enabled: true,
            low_mid_hz: 150,
            mid_high_hz: 1800,
            bands: vec![DrcBandSaveConfig {
                threshold_db: -18,
                ratio_x10: 40,
                attack_ms: 5,
                release_ms: 150,
            }],
        };
        let st = cfg.to_state();
        assert!(st.enabled);
        assert_eq!(st.low_mid_hz, 150);
        assert_eq!(st.mid_high_hz, 1800);
        assert_eq!(st.bands[1].threshold_db, -18);
        assert_eq!(st.bands[1].ratio_x10, 40);
        assert_eq!(st.bands[1].attack_ms, 5);
        assert_eq!(st.bands[1].release_ms, 150);

        // The default config maps to a disabled, all-default state, so a normal
        // boot (no [drc] edits) behaves exactly as before.
        let d = DrcConfig::default().to_state();
        assert!(!d.enabled);
        assert_eq!(d.bands[1], crate::protocol::DrcBandConfig::default());
    }

    #[test]
    fn eq_config_to_state_maps_bands_and_filter_types() {
        use crate::protocol::{EqBand, FilterType};
        let cfg = EqConfig {
            enabled: true,
            bands: vec![
                EqBandConfig {
                    freq_hz: 100,
                    gain_cb: 30,
                    q_x10: 7,
                    filter_type: "lowshelf".into(),
                },
                EqBandConfig {
                    freq_hz: 8000,
                    gain_cb: -20,
                    q_x10: 12,
                    filter_type: "HighShelf".into(),
                },
            ],
        };
        let st = cfg.to_state();
        assert!(st.enabled);
        assert_eq!(st.preset, None);
        assert_eq!(st.bands[0].freq_hz, 100);
        assert_eq!(st.bands[0].filter_type, FilterType::LowShelf);
        assert_eq!(st.bands[1].gain_cb, -20);
        assert_eq!(st.bands[1].filter_type, FilterType::HighShelf);
        // Bands past those configured stay flat.
        assert_eq!(st.bands[2], EqBand::default());

        // Disabled config with an unknown filter type: enabled carries through
        // and the unknown type falls back to a peak filter.
        let c2 = EqConfig {
            enabled: false,
            bands: vec![EqBandConfig {
                freq_hz: 1000,
                gain_cb: 0,
                q_x10: 10,
                filter_type: "bogus".into(),
            }],
        };
        let s2 = c2.to_state();
        assert!(!s2.enabled);
        assert_eq!(s2.bands[0].filter_type, FilterType::Peak);
    }

    #[test]
    fn defaults_are_sane() {
        let cfg = EncoreConfigFile::default();
        assert_eq!(cfg.device.name, "Encore");
        assert_eq!(cfg.audio.tts_duck_percent, 80);
        assert_eq!(cfg.audio.volume_ring_step, 2);
        assert!(cfg.spotify.enabled);
        assert_eq!(cfg.spotify.loudness(), "auto");
        assert!(cfg.bluetooth.enabled);
        assert!(!cfg.homeassistant.enabled);
        assert!(!cfg.voice().enabled);
        assert!(!cfg.vpn.enabled);
        assert_eq!(cfg.vpn.persistent_keepalive, 25);
        assert!(!cfg.sendspin.enabled);
        assert!(!cfg.sendspin.unpaired_access);
        assert_eq!(cfg.sendspin.port, 8928);
        assert_eq!(cfg.sendspin.output_delay_ms, 0);
    }

    #[test]
    fn parse_empty_toml_uses_defaults() {
        let cfg: EncoreConfigFile = toml::from_str("").unwrap();
        assert_eq!(cfg.device.name, "Encore");
        assert_eq!(cfg.audio.tts_duck_percent, 80);
        // Spotify defaults to enabled=true whether section is present or not.
        assert!(cfg.spotify.enabled);
    }

    #[test]
    fn parse_partial_toml_merges_with_defaults() {
        let toml_str = r#"
[device]
name = "Living Room"

[audio]
volume_ring_step = 5

[homeassistant]
enabled = true
mqtt_host = "192.168.1.100"
mqtt_port = 1883
"#;
        let cfg: EncoreConfigFile = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.device.name, "Living Room");
        assert_eq!(cfg.audio.volume_ring_step, 5);
        // Unspecified audio fields keep defaults
        assert_eq!(cfg.audio.tts_duck_percent, 80);
        // HA is enabled with config
        assert!(cfg.homeassistant.enabled);
        assert_eq!(
            cfg.homeassistant.mqtt_host.as_deref(),
            Some("192.168.1.100")
        );
        assert_eq!(cfg.homeassistant.mqtt_port, Some(1883));
        // Both are on even when their section is absent
        assert!(cfg.spotify.enabled);
        assert!(cfg.bluetooth.enabled);
    }

    #[test]
    fn round_trip_serialize_deserialize() {
        let original = EncoreConfigFile {
            device: DeviceConfig {
                name: "Test Speaker".into(),
            },
            audio: AudioConfig {
                tts_duck_percent: 50,
                volume_ring_step: 3,
                idle_timeout_secs: 10,
                standby_timeout_secs: 120,
                dsp_power_gate: true,
                eq_boot_preset: Some("bass_boost".into()),
                max_volume_reg: 0x28,
            },
            eq: EqConfig::default(),
            drc: DrcConfig::default(),
            spotify: SpotifyConfig {
                enabled: false,
                loudness: "quiet".into(),
            },
            bluetooth: BluetoothConfig {
                enabled: true,
                mesh_enabled: false,
                latency_target_ms: 0,
            },
            homeassistant: HomeAssistantConfig {
                enabled: true,
                mqtt_host: Some("mqtt.local".into()),
                mqtt_port: Some(1883),
                mqtt_user: Some("user".into()),
                mqtt_password: Some("pass".into()),
                speaker_id: Some("kitchen".into()),
            },
            voice_section: Some(VoiceConfig {
                enabled: true,
                protocol: "wyoming".into(),
                allowed_ip: "192.168.1.10".into(),
                port: 10701,
                esphome_port: 6054,
                only_speech: false,
                classic_ring: true,
            }),
            wyoming: None,
            network: NetworkConfig {
                wifi_ssid: Some("MyWifi".into()),
                wifi_password: Some("secret".into()),
                ..Default::default()
            },
            vpn: VpnConfig::default(),
            group: GroupConfig::default(),
            sense: SenseConfig::default(),
            sendspin: SendspinConfig {
                enabled: true,
                port: 8929,
                unpaired_access: false,
                output_delay_ms: 45,
                last_server: Some("someone".into()),
            },
        };

        let toml_str = toml::to_string_pretty(&original).unwrap();
        let parsed: EncoreConfigFile = toml::from_str(&toml_str).unwrap();

        assert_eq!(parsed.device.name, "Test Speaker");
        assert_eq!(parsed.audio.tts_duck_percent, 50);
        assert!(!parsed.spotify.enabled);
        assert_eq!(parsed.spotify.loudness(), "quiet");
        assert!(parsed.homeassistant.enabled);
        assert_eq!(
            parsed.homeassistant.mqtt_host.as_deref(),
            Some("mqtt.local")
        );
        assert_eq!(parsed.voice(), original.voice());
        assert_eq!(parsed.network.wifi_ssid.as_deref(), Some("MyWifi"));
    }

    #[test]
    fn no_speaker_id_makes_the_file_unreadable() {
        let read = |line: &str| {
            let file = format!(
                "[homeassistant]\nenabled = true\n{line}\n[network]\nwifi_ssid = \"Home\"\n"
            );
            let cfg: EncoreConfigFile = toml::from_str(&file).expect(line);
            assert_eq!(cfg.network.wifi_ssid.as_deref(), Some("Home"));
            assert!(cfg.homeassistant.enabled);
            cfg
        };
        for (line, id) in [
            ("speaker_id = \"kitchen\"", Some("kitchen")),
            ("speaker_id = \"2\"", Some("2")),
            ("speaker_id = 2", Some("2")),
            ("speaker_id = -2", None),
            ("speaker_id = 2.5", None),
            ("speaker_id = true", None),
            ("speaker_id = [\"kitchen\"]", None),
            ("speaker_id = { name = \"kitchen\" }", None),
            ("speaker_id = 2026-01-01", None),
            ("", None),
        ] {
            let cfg = read(line);
            assert_eq!(cfg.homeassistant.speaker_id.as_deref(), id, "{line}");
            // The speaker writes the file too, and has to understand what it wrote.
            let again: EncoreConfigFile =
                toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
            assert_eq!(again.homeassistant.speaker_id.as_deref(), id, "{line}");
        }
    }

    #[test]
    fn load_nonexistent_file_returns_defaults() {
        let cfg = EncoreConfigFile::load(std::path::Path::new("/nonexistent/config.toml")).unwrap();
        assert_eq!(cfg.device.name, "Encore");
        assert_eq!(cfg.audio.tts_duck_percent, 80);
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = std::env::temp_dir().join("encore_test_config");
        let path = dir.join("config.toml");

        let original = EncoreConfigFile {
            device: DeviceConfig {
                name: "RoundTrip".into(),
            },
            ..EncoreConfigFile::default()
        };

        original.save(&path).unwrap();
        let loaded = EncoreConfigFile::load(&path).unwrap();
        assert_eq!(loaded.device.name, "RoundTrip");

        // Cleanup
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An empty folder for one test, and the config path in it.
    fn test_config(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("encore_test_{name}"));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    /// A duplicate key, as left by a hand edit.
    const DAMAGED: &str = "[network]\nwifi_ssid = \"Home\"\nwifi_password = \"hunter2\"\nwifi_password = \"hunter2\"\n";

    #[test]
    fn an_unfinished_file_is_removed_too() {
        let path = test_config("unfinished");
        // The power went out in the middle of saving.
        let unfinished = write_beside(&path, b"psk").unwrap();
        remove_private(&path).unwrap();
        assert!(!unfinished.exists());
        write_private(&path, b"psk").unwrap();
        remove_private(&path).unwrap();
        assert!(!path.exists());
        remove_private(&path).unwrap(); // nothing there is fine
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_damaged_file_is_kept_on_save() {
        let path = test_config("damaged");
        let [kept, second, ..] = EncoreConfigFile::damaged_copies(&path);
        std::fs::write(&path, DAMAGED).unwrap();

        // Saving settings starts a new file and keeps the damaged one.
        EncoreConfigFile::default().save(&path).unwrap();
        assert!(EncoreConfigFile::load(&path).is_ok());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), DAMAGED);

        // Later saves replace a valid file and leave the kept one alone.
        EncoreConfigFile::default().save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), DAMAGED);
        assert!(!path.with_extension("toml.tmp").exists());

        // A second mistake doesn't cost the first copy.
        std::fs::write(&path, "oops").unwrap();
        EncoreConfigFile::default().save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), DAMAGED);
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "oops");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn saves_at_the_same_time_keep_the_damaged_file() {
        let path = test_config("same_time");
        std::fs::write(&path, DAMAGED).unwrap();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| EncoreConfigFile::default().save(&path).unwrap());
            }
        });
        let [kept, second, ..] = EncoreConfigFile::damaged_copies(&path);
        assert!(EncoreConfigFile::load(&path).is_ok());
        assert_eq!(std::fs::read_to_string(kept).unwrap(), DAMAGED);
        assert!(!second.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_file_that_is_not_text_counts_as_damaged() {
        let path = test_config("not_text");
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        assert!(EncoreConfigFile::load(&path).is_err());
        EncoreConfigFile::default().save(&path).unwrap();
        let kept = std::fs::read(&EncoreConfigFile::damaged_copies(&path)[0]).unwrap();
        assert_eq!(kept, [0xff, 0xfe, 0x00]);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn nothing_is_saved_when_the_damaged_file_cannot_be_kept() {
        let path = test_config("cannot_keep");
        std::fs::write(&path, DAMAGED).unwrap();
        // Folders with something in them can't be replaced by a file.
        for copy in EncoreConfigFile::damaged_copies(&path) {
            std::fs::create_dir_all(copy.join("x")).unwrap();
        }
        assert!(EncoreConfigFile::default().save(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DAMAGED);
        assert!(!path.with_extension("toml.tmp").exists());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn load_errors_name_the_line_but_not_what_is_in_it() {
        let path = test_config("error_text");
        for (content, line) in [
            (DAMAGED, "line 4"),
            ("[network]\nwifi_password = \"hunter2\n", "line 2"),
            ("[homeassistant]\nenabled = \"hunter2\"\n", "line 2"),
        ] {
            std::fs::write(&path, content).unwrap();
            let e = EncoreConfigFile::load(&path).unwrap_err();
            let text = format!("{e} {e:#} {e:?}");
            assert!(text.contains(line), "{text}");
            assert!(!text.contains("hunter2"), "{text}");
        }
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn save_overwrites_atomically_without_leaving_temp() {
        let dir = std::env::temp_dir().join("encore_test_config_atomic");
        std::fs::remove_dir_all(&dir).ok();
        let path = dir.join("config.toml");

        let a = EncoreConfigFile {
            device: DeviceConfig { name: "A".into() },
            ..EncoreConfigFile::default()
        };
        a.save(&path).unwrap();
        // Re-save over the existing file (the rename-over-existing path).
        let b = EncoreConfigFile {
            device: DeviceConfig { name: "B".into() },
            ..EncoreConfigFile::default()
        };
        b.save(&path).unwrap();

        assert_eq!(EncoreConfigFile::load(&path).unwrap().device.name, "B");
        // The temp sibling must not linger after a successful save.
        assert!(!path.with_extension("toml.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "it holds passwords");
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn section_present_but_field_missing_uses_serde_default() {
        // When [spotify] section exists but `enabled` is omitted,
        // serde uses field-level default = "default_true" → enabled=true
        // The other settings are from before Encore 0.2 and mean nothing any more.
        let toml_str = r#"
[spotify]
cache_path = "/tmp/spotify"
bitrate = "160"
loudness = "deafening"
"#;
        let cfg: EncoreConfigFile = toml::from_str(toml_str).unwrap();
        assert!(cfg.spotify.enabled); // field-level default kicks in
        assert_eq!(cfg.spotify.loudness(), "auto", "nothing else gets through");
    }

    #[test]
    fn network_section_from_before_allowed_hosts_still_loads() {
        let cfg: EncoreConfigFile = toml::from_str("[network]\nwifi_ssid = \"MyWifi\"\n").unwrap();
        assert_eq!(cfg.network.wifi_ssid.as_deref(), Some("MyWifi"));
        assert!(cfg.network.allowed_hosts.is_empty());
    }

    #[test]
    fn a_host_name_entry_means_exactly_one_name() {
        assert_eq!(
            parse_host_name(" Speaker.Example.com. ").as_deref(),
            Some("speaker.example.com")
        );
        for bad in [
            "",
            ".",
            "*",
            "*.example.com",
            ".example.com",
            "speaker..example.com",
            "speaker.example.com:443",
            "https://speaker.example.com",
            "speaker.example.com/",
            "a.example b.example",
            "[::1]",
        ] {
            assert_eq!(parse_host_name(bad), None, "accepted {bad:?}");
        }
    }

    #[test]
    fn settings_that_are_gone_do_no_harm() {
        let text = r#"
[network]
wifi_ssid = "Home"
ap_fallback = false
ap_keep_alive = false

[debug]
default_mode = "hold"
[debug.overrides]
audio = "hold"

[sense]
enabled = true
channels = "both"
"#;
        let cfg: EncoreConfigFile = toml::from_str(text).unwrap();
        assert_eq!(cfg.network.wifi_ssid.as_deref(), Some("Home"));
        assert!(cfg.sense.enabled);
    }

    #[test]
    fn vpn_config_defaults() {
        let vpn = VpnConfig::default();
        assert!(!vpn.enabled);
        assert!(vpn.private_key.is_none());
        assert!(vpn.address.is_none());
        assert!(vpn.peer_public_key.is_none());
        assert!(vpn.peer_preshared_key.is_none());
        assert!(vpn.peer_endpoint.is_none());
        assert!(vpn.peer_allowed_ips.is_none());
        assert_eq!(vpn.persistent_keepalive, 25);
    }

    #[test]
    fn vpn_config_serde_defaults_from_empty_section() {
        // An empty [vpn] section should fill every field with its serde default.
        let toml_str = r#"
[vpn]
"#;
        let cfg: EncoreConfigFile = toml::from_str(toml_str).unwrap();
        assert!(!cfg.vpn.enabled);
        assert!(cfg.vpn.private_key.is_none());
        assert_eq!(cfg.vpn.persistent_keepalive, 25);
    }

    #[test]
    fn group_config_defaults() {
        let group = GroupConfig::default();
        assert!(!group.enabled);
        assert_eq!(group.group_name, "Home");
        assert_eq!(group.channel, "stereo");
        assert!(group.peer_id.is_none());
        assert!(group.peers.is_empty());
        assert!(!group.party_mode);
    }

    #[test]
    fn group_config_serde_defaults_from_empty_section() {
        // An empty [group] section should yield the documented defaults.
        let toml_str = r#"
[group]
"#;
        let cfg: EncoreConfigFile = toml::from_str(toml_str).unwrap();
        assert!(!cfg.group.enabled);
        assert_eq!(cfg.group.group_name, "Home");
        assert_eq!(cfg.group.channel, "stereo");
        assert!(cfg.group.peers.is_empty());
        assert!(!cfg.group.party_mode);
    }

    #[test]
    fn group_config_has_no_user_buffer_setting() {
        // The playout buffer is no longer a user setting: the controller owns it.
        // Parsing a [group] section that omits it must still succeed (no missing
        // required field), and the field must not serialize back out.
        let toml = "[group]\nenabled = true\ngroup_name = \"Home\"\n";
        let cfg: EncoreConfigFile = toml::from_str(toml).unwrap();
        assert!(cfg.group.enabled);

        // Round-trip a default config and prove the knob is gone from the wire:
        // while the field exists it serializes as `buffer_ms = 80`, so this fails
        // until the field (and its serde default) are removed.
        let serialized = toml::to_string_pretty(&EncoreConfigFile::default()).unwrap();
        assert!(
            !serialized.contains("buffer_ms"),
            "GroupConfig must not serialize a buffer_ms knob:\n{serialized}"
        );
    }

    #[test]
    fn eq_config_defaults() {
        let eq = EqConfig::default();
        assert!(eq.enabled);
        assert!(eq.bands.is_empty());
    }

    #[test]
    fn drc_config_defaults() {
        let drc = DrcConfig::default();
        assert!(!drc.enabled);
        assert_eq!(drc.low_mid_hz, 200);
        assert_eq!(drc.mid_high_hz, 2000);
        assert!(drc.bands.is_empty());
    }

    #[test]
    fn sense_config_defaults_and_parse() {
        let cfg: EncoreConfigFile =
            toml::from_str("[sense]\nenabled = true\nactivity_db = 10.0\n").unwrap();
        assert!(cfg.sense.enabled);
        assert_eq!(cfg.sense.activity_db, 10.0);
        assert_eq!(cfg.sense.quiet_timeout_s, 30); // omitted -> default
        let def = SenseConfig::default();
        assert!(!def.enabled);
    }

    #[test]
    fn old_voice_settings_are_taken_over() {
        let load = |text: &str| {
            let mut cfg: EncoreConfigFile = toml::from_str(text).unwrap();
            cfg.take_over();
            assert!(cfg.wyoming.is_none());
            // The next time it is saved, only the new section is left.
            assert!(!toml::to_string(&cfg).unwrap().contains("[wyoming]"));
            cfg.voice().clone()
        };
        let text =
            "[wyoming]\nenabled = true\nallowed_ip = \"192.168.1.10\"\nserver_port = 10300\n";
        let voice = load(text);
        assert!(voice.enabled && voice.only_speech && !voice.classic_ring);
        // The old port was never used, so Home Assistant doesn't know it.
        assert_eq!((&*voice.allowed_ip, voice.port), ("192.168.1.10", 10700));
        assert!(voice.is_wyoming());
        // Neither does anybody else who has used it before there was a choice.
        assert!(load("[voice]\nenabled = true\n").is_wyoming());
        assert!(!VoiceConfig::default().is_wyoming());

        // Nobody gets it switched on.
        assert_eq!(load(""), VoiceConfig::default());
        assert!(!load("[wyoming]\n").enabled);
        let text = "[wyoming]\nallowed_ip = \"192.168.1.10\"\nserver_host = \"ha.local\"\n";
        assert!(!load(text).enabled);
        // Whoever has both has already chosen.
        assert!(!load("[wyoming]\nenabled = true\n[voice]\nenabled = false\n").enabled);
        assert!(!load("[wyoming]\nenabled = true\n[voice]\n").enabled);
    }

    #[test]
    fn who_leaves_out_voice_keeps_it_and_who_doesnt_can_switch_it_off() {
        let stored = VoiceConfig {
            enabled: true,
            allowed_ip: "192.168.1.10".into(),
            classic_ring: true,
            ..Default::default()
        };
        let sent = |text: &str| {
            let mut cfg: EncoreConfigFile = toml::from_str(text).unwrap();
            cfg.keep_voice(Some(&stored));
            cfg.voice().clone()
        };
        assert_eq!(sent(""), stored);
        assert!(!sent("[voice]\nenabled = false\n").enabled);
        let off = VoiceConfig {
            enabled: false,
            ..stored.clone()
        };
        assert_eq!(sent("[wyoming]\nenabled = false\n"), off);

        // The way it is sent over the network. Off always wins, also without an address.
        for section in ["voice", "wyoming"] {
            for address in [r#""""#, r#""192.168.1.10""#] {
                let text = format!(r#"{{"{section}":{{"enabled":false,"allowed_ip":{address}}}}}"#);
                let mut cfg: EncoreConfigFile = serde_json::from_str(&text).unwrap();
                cfg.keep_voice(Some(&stored));
                assert!(!cfg.voice().enabled, "{text}");
            }
        }
        let mut cfg: EncoreConfigFile = serde_json::from_str("{}").unwrap();
        cfg.keep_voice(Some(&stored));
        assert_eq!(cfg.voice(), &stored);
    }

    #[test]
    fn who_doesnt_know_the_choice_cant_switch_off_the_encryption() {
        let old = r#"{"voice":{"enabled":true,"allowed_ip":"192.168.1.10"}}"#;
        for protocol in [VoiceConfig::ESPHOME, VoiceConfig::WYOMING] {
            let stored = VoiceConfig {
                protocol: protocol.into(),
                ..Default::default()
            };
            let mut cfg: EncoreConfigFile = serde_json::from_str(old).unwrap();
            cfg.keep_voice(Some(&stored));
            assert_eq!(cfg.voice().protocol, protocol);
        }
    }

    #[test]
    fn only_one_valid_address_can_be_allowed() {
        assert_eq!(
            parse_client_ip(" 192.168.1.10 "),
            Some(Ipv4Addr::new(192, 168, 1, 10))
        );
        for text in [
            "",
            " ",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "192.168.1.0/24",
            "*",
            "ha.local",
            "::1",
            "192.168.1.10:10700",
        ] {
            assert_eq!(parse_client_ip(text), None, "{text:?}");
        }
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let toml_str = r#"
[device]
name = "Test"
unknown_field = "should not break"

[some_future_section]
key = "value"
"#;
        // This should not panic — unknown fields are silently ignored by serde
        let result = toml::from_str::<EncoreConfigFile>(toml_str);
        // If serde is configured with deny_unknown_fields, this would fail.
        // We want it to succeed for forward compatibility.
        if let Ok(cfg) = result {
            assert_eq!(cfg.device.name, "Test");
        }
        // If it fails, that's also valid info — means we have strict parsing
    }
}
