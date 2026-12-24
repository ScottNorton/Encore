//! Home Assistant MQTT bridge subsystem.
//!
//! Connects to an MQTT broker, publishes HA Discovery entities,
//! subscribes to control topics, and publishes device state.
//!
//! Nothing about what is playing goes to the broker: of the dashboard's messages, only
//! those in [`HEARD`] are read at all.

use crate::subsystem::{Subsystem, SubsystemContext};
use anyhow::{Context, Result};
use encore_common::protocol::{ClientMsg, LedAnimation, SubsystemState};
use encore_common::service::Order;
use rumqttc::{AsyncClient, Event, Incoming, MqttOptions, QoS};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, watch};
use tokio::time::interval;
use tracing::{debug, info, warn};

const DEFAULT_PORT: u16 = 1883;
const KEEPALIVE: Duration = Duration::from_secs(60);
const STATE_INTERVAL: Duration = Duration::from_secs(10);
/// Pause before trying to reach the broker again.
const RETRY_DELAY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 5000 });
const PREFIX: &str = "encore";
const DISCOVERY_PREFIX: &str = "homeassistant";

/// The only dashboard messages the bridge reads. Song details are in others, which must stay
/// out of this list.
const HEARD: [&str; 4] = [
    "GroupStatus",
    "LedStateChanged",
    "NetworkChanged",
    "VolumeChanged",
];

/// Whether the bridge reads this message. The type comes first in every one, so the others
/// are dropped without looking at what is in them.
fn is_heard(msg: &str) -> bool {
    let rest = msg.strip_prefix(r#"{"type":""#).unwrap_or_default();
    rest.split('"').next().is_some_and(|t| HEARD.contains(&t))
}

/// The topics and entity IDs of this speaker.
///
/// Without a speaker ID they are the ones Encore has always used, so nothing changes for a
/// Home Assistant that already knows the speaker. They are the same on every speaker, though.
/// With an ID (`speaker_id` in the config file), several speakers can share a broker.
#[derive(Default)]
struct Names {
    id: Option<String>,
}

impl Names {
    fn new(speaker_id: Option<&str>) -> Self {
        Self {
            id: speaker_id.map(slug).filter(|id| !id.is_empty()),
        }
    }

    fn topic(&self, rest: &str) -> String {
        match &self.id {
            Some(id) => format!("{PREFIX}/{id}/{rest}"),
            None => format!("{PREFIX}/{rest}"),
        }
    }

    /// The `-` can't be part of an ID, so no two speakers ever share one of these.
    fn unique_id(&self, entity: &str) -> String {
        match &self.id {
            Some(id) => format!("{PREFIX}-{id}_{entity}"),
            None => format!("{PREFIX}_{entity}"),
        }
    }

    fn discovery_topic(&self, kind: &str, entity: &str) -> String {
        format!(
            "{DISCOVERY_PREFIX}/{kind}/{}/config",
            self.unique_id(entity)
        )
    }

    /// Device block shared by all entities.
    fn device(&self) -> serde_json::Value {
        let (identifier, name) = match &self.id {
            Some(id) => (format!("{PREFIX}-{id}"), format!("Encore {id}")),
            None => (PREFIX.to_string(), "Encore".to_string()),
        };
        json!({
            "identifiers": [identifier],
            "name": name,
            "model": "Invoke",
            "manufacturer": "Harman Kardon",
            "sw_version": encore_common::VERSION
        })
    }
}

/// Lower case letters and digits, everything else as `_`.
fn slug(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    slug.trim_matches('_').to_string()
}

/// A color and brightness the way Home Assistant has them: two separate things. The LED ring
/// only knows their product.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Look {
    rgb: (u8, u8, u8),
    brightness: u8,
}

impl Look {
    const WHITE: Look = Look {
        rgb: (255, 255, 255),
        brightness: 255,
    };

    fn on_ring(self) -> (u8, u8, u8) {
        let dim = |c: u8| (c as f32 * self.brightness as f32 / 255.0).round() as u8;
        (dim(self.rgb.0), dim(self.rgb.1), dim(self.rgb.2))
    }

    /// The other way round. `None` for black, which is a light that is off.
    fn from_ring((r, g, b): (u8, u8, u8)) -> Option<Self> {
        let brightness = r.max(g).max(b);
        if brightness == 0 {
            return None;
        }
        let full = |c: u8| (c as f32 * 255.0 / brightness as f32).round() as u8;
        Some(Look {
            rgb: (full(r), full(g), full(b)),
            brightness,
        })
    }
}

/// What the speaker last said about itself. `None` is "not known yet" and isn't sent.
struct Shown {
    led: Option<LedAnimation>,
    /// The last plain color, for commands that leave out the color or the brightness.
    look: Look,
    /// Home Assistant chose the volume arc as the light's effect. Otherwise an arc is the
    /// ring's own short display of a new volume, after which it goes back to what it showed.
    arc_chosen: bool,
    volume: Option<u8>,
    group_volume: Option<u8>,
    wifi_signal: Option<i8>,
    group_enabled: bool,
    group_role: String,
    group_peers: usize,
}

impl Default for Shown {
    fn default() -> Self {
        Self {
            led: None,
            look: Look::WHITE,
            arc_chosen: false,
            volume: None,
            group_volume: None,
            wifi_signal: None,
            group_enabled: false,
            group_role: "standalone".to_string(),
            group_peers: 0,
        }
    }
}

impl Shown {
    /// Take in one of the messages in [`HEARD`]. Returns a command if the ring has to follow.
    fn hear(&mut self, msg: &str) -> Option<ClientMsg> {
        use encore_common::protocol::{NetworkState, ServerMsg};
        match serde_json::from_str::<ServerMsg>(msg).ok()? {
            ServerMsg::GroupStatus(status) => {
                self.group_enabled = status.enabled;
                self.group_role = status.role;
                self.group_peers = status.peers.len();
                self.group_volume = Some(status.volume);
            }
            ServerMsg::VolumeChanged { level, .. } => {
                let changed = self.volume.replace(level) != Some(level);
                if changed && self.arc_chosen {
                    return Some(ClientMsg::SetLed(LedAnimation::VolumeArc { level }));
                }
            }
            ServerMsg::LedStateChanged(led) => {
                let arc = matches!(led, LedAnimation::VolumeArc { .. });
                if arc && !self.arc_chosen {
                    return None;
                }
                self.arc_chosen = arc;
                if let LedAnimation::Solid { r, g, b } = led {
                    // Keep the exact color that was asked for if it is this one.
                    if self.look.on_ring() != (r, g, b) {
                        self.look = Look::from_ring((r, g, b)).unwrap_or(self.look);
                    }
                }
                self.led = Some(led);
            }
            ServerMsg::NetworkChanged(
                NetworkState::Connected { signal, .. }
                | NetworkState::ConnectedWithAp { signal, .. },
            ) if signal != 0 => self.wifi_signal = Some(signal), // 0 is "couldn't read it"
            _ => {}
        }
        None
    }

    /// The light in Home Assistant's JSON schema.
    fn light(&self) -> Option<String> {
        let (effect, color) = match self.led.as_ref()? {
            LedAnimation::Off => return Some(json!({ "state": "OFF" }).to_string()),
            LedAnimation::Solid { r, g, b } => ("None", Some((*r, *g, *b))),
            LedAnimation::Breathe { r, g, b, .. } => ("Breathing", Some((*r, *g, *b))),
            LedAnimation::Spin { r, g, b, .. } => ("Spinning", Some((*r, *g, *b))),
            LedAnimation::Pulse { r, g, b } => ("Pulse", Some((*r, *g, *b))),
            LedAnimation::VolumeArc { .. } => ("Volume Arc", None),
            // Encore's own animations have colors of their own and no name in the list.
            LedAnimation::BootSurge
            | LedAnimation::SafeMode
            | LedAnimation::Custom { .. }
            | LedAnimation::ClassicListening
            | LedAnimation::ClassicThinking
            | LedAnimation::ClassicSpeaking { .. }
            | LedAnimation::ClassicError => ("None", None),
        };
        let look = match color {
            Some(color) if color != self.look.on_ring() => match Look::from_ring(color) {
                Some(look) => look,
                None => return Some(json!({ "state": "OFF" }).to_string()),
            },
            _ => self.look,
        };
        let (r, g, b) = look.rgb;
        let light = json!({
            "state": "ON",
            "color_mode": "rgb",
            "color": { "r": r, "g": g, "b": b },
            "brightness": look.brightness,
            "effect": effect,
        });
        Some(light.to_string())
    }

    /// The values that are sent when they change, by topic.
    fn values(&self) -> [(&'static str, Option<String>); 4] {
        let text = |level: Option<u8>| level.map(|v| v.to_string());
        [
            ("light/ring/state", self.light()),
            ("number/volume/state", text(self.volume)),
            ("number/group_volume/state", text(self.group_volume)),
            (
                "sensor/wifi/state",
                self.wifi_signal.map(|dbm| dbm.to_string()),
            ),
        ]
    }

    /// What a light command asks the ring to show.
    fn light_command(&mut self, json: &serde_json::Value) -> LedAnimation {
        self.arc_chosen = false;
        if matches!(
            json.get("state").and_then(|v| v.as_str()),
            None | Some("OFF")
        ) {
            return LedAnimation::Off;
        }
        // Home Assistant sends only what is new, such as the brightness alone.
        let mut look = self.look;
        let byte = |v: &serde_json::Value| v.as_u64().map(|n| n.min(255) as u8);
        if let Some(color) = json.get("color") {
            let part = |name: &str| color.get(name).and_then(byte).unwrap_or(255);
            look.rgb = (part("r"), part("g"), part("b"));
        }
        if let Some(brightness) = json.get("brightness").and_then(byte) {
            look.brightness = brightness;
        }
        let (r, g, b) = look.on_ring();
        if (r, g, b) == (0, 0, 0) {
            return LedAnimation::Off; // not a look to come back to
        }
        self.look = look;
        match json.get("effect").and_then(|v| v.as_str()) {
            Some("Breathing") => LedAnimation::Breathe {
                r,
                g,
                b,
                period_ms: 2000,
            },
            Some("Spinning") => LedAnimation::Spin { r, g, b, speed: 3 },
            Some("Pulse") => LedAnimation::Pulse { r, g, b },
            Some("Volume Arc") => self.choose_arc(),
            // "None" is no effect: the plain color.
            _ => LedAnimation::Solid { r, g, b },
        }
    }

    fn choose_arc(&mut self) -> LedAnimation {
        self.arc_chosen = true;
        LedAnimation::VolumeArc {
            level: self.volume.unwrap_or(50),
        }
    }
}

/// HA MQTT bridge subsystem.
pub struct HomeAssistantSubsystem {
    mqtt_host: String,
    mqtt_port: u16,
    mqtt_user: Option<String>,
    mqtt_password: Option<String>,
    client_tx: Option<mpsc::Sender<ClientMsg>>,
    /// WebSocket broadcast subscriber for caching group status.
    ws_rx: Option<tokio::sync::broadcast::Receiver<String>>,
    /// How many connections there have been, also before the bridge had to start over.
    connections: u64,
    /// Optional acoustic-sense update receiver (published under `encore/<slug>/sense/*`).
    sense_rx: Option<Arc<tokio::sync::Mutex<mpsc::Receiver<crate::sense::SenseUpdate>>>>,
    /// Per-device topic slug for sense topics (config device name, sanitized).
    device_slug: String,
    names: Names,
    shown: Shown,
}

impl HomeAssistantSubsystem {
    pub fn new(
        host: String,
        port: Option<u16>,
        user: Option<String>,
        password: Option<String>,
        client_tx: Option<mpsc::Sender<ClientMsg>>,
    ) -> Self {
        Self {
            mqtt_host: host,
            mqtt_port: port.unwrap_or(DEFAULT_PORT),
            mqtt_user: user,
            mqtt_password: password,
            client_tx,
            ws_rx: None,
            connections: 0,
            sense_rx: None,
            device_slug: "invoke".to_string(),
            names: Names::default(),
            shown: Shown::default(),
        }
    }

    /// Set WebSocket broadcast receiver for caching group state.
    pub fn set_ws_rx(&mut self, rx: tokio::sync::broadcast::Receiver<String>) {
        self.ws_rx = Some(rx);
    }

    /// Give this speaker its own topics and entity IDs. Without one it keeps the shared names.
    pub fn set_speaker_id(&mut self, speaker_id: Option<&str>) {
        self.names = Names::new(speaker_id);
    }

    /// Provide the acoustic-sense update receiver and the device name used to
    /// build the per-device topic prefix (`encore/<slug>/sense/*`). The slug is
    /// the device name lowercased with non-alphanumeric chars replaced by `_`;
    /// an empty result falls back to `invoke`.
    pub fn set_sense_rx(
        &mut self,
        rx: mpsc::Receiver<crate::sense::SenseUpdate>,
        device_name: &str,
    ) {
        let slug = slug(device_name);
        self.device_slug = if slug.is_empty() {
            "invoke".to_string()
        } else {
            slug
        };
        self.sense_rx = Some(Arc::new(tokio::sync::Mutex::new(rx)));
    }

    fn handle_command(&mut self, topic: &str, payload: &[u8]) {
        let Some(ref tx) = self.client_tx else { return };
        let payload_str = String::from_utf8_lossy(payload);

        if topic.ends_with("/light/ring/set") {
            debug!("HA: LED command: {}", payload_str);
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&payload_str) {
                let anim = self.shown.light_command(&json);
                let _ = tx.try_send(ClientMsg::SetLed(anim));
            }
        } else if topic.ends_with("/number/volume/set") {
            if let Ok(level) = payload_str.trim().parse::<u8>() {
                debug!("HA: volume command: {}", level);
                let _ = tx.try_send(ClientMsg::SetMasterVolume(level));
            }
        } else if topic.ends_with("/select/effect/set") {
            debug!("HA: effect command: {}", payload_str);
            self.shown.arc_chosen = false;
            let anim = match payload_str.trim() {
                "None" => LedAnimation::Off,
                "Breathing" => LedAnimation::Breathe {
                    r: 0,
                    g: 120,
                    b: 255,
                    period_ms: 2000,
                },
                "Spinning" => LedAnimation::Spin {
                    r: 0,
                    g: 120,
                    b: 255,
                    speed: 3,
                },
                "Pulse" => LedAnimation::Pulse {
                    r: 0,
                    g: 120,
                    b: 255,
                },
                "Volume Arc" => self.shown.choose_arc(),
                _ => return,
            };
            let _ = tx.try_send(ClientMsg::SetLed(anim));
        } else if topic.ends_with("/switch/group/set") {
            let on = payload_str.trim().eq_ignore_ascii_case("ON");
            debug!("HA: group enabled = {}", on);
            let _ = tx.try_send(ClientMsg::SetGroupEnabled(on));
        } else if topic.ends_with("/number/group_volume/set") {
            if let Ok(level) = payload_str.trim().parse::<u8>() {
                debug!("HA: group volume = {}", level);
                let _ = tx.try_send(ClientMsg::SetGroupVolume(level));
            }
        } else if topic.ends_with("/media/command") {
            debug!("HA: media command: {}", payload_str);
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&payload_str) {
                let command = json.get("command").and_then(|v| v.as_str());
                let order = match command.unwrap_or("") {
                    "play" => Order::Play,
                    "pause" => Order::Pause,
                    "next" => Order::Next,
                    "previous" => Order::Previous,
                    _ => return,
                };
                let service = None; // whatever is in front
                let _ = tx.try_send(ClientMsg::Order { service, order });
            }
        }
    }
}

#[async_trait::async_trait]
impl Subsystem for HomeAssistantSubsystem {
    fn name(&self) -> &'static str {
        "homeassistant"
    }

    fn can_restart(&self) -> bool {
        true
    }

    async fn run(&mut self, mut ctx: SubsystemContext) -> Result<()> {
        ctx.health.set_state(SubsystemState::Running);

        let client_id = client_id();
        let mut opts = MqttOptions::new(&client_id, &self.mqtt_host, self.mqtt_port);
        opts.set_keep_alive(KEEPALIVE);

        if let (Some(user), Some(pass)) = (&self.mqtt_user, &self.mqtt_password) {
            opts.set_credentials(user, pass);
        }

        // Last will: mark device offline
        opts.set_last_will(rumqttc::LastWill::new(
            self.names.topic("status"),
            "offline",
            QoS::AtLeastOnce,
            true,
        ));

        let (client, eventloop) = AsyncClient::new(opts, 64);

        info!(
            "HA: connecting to MQTT broker {}:{}",
            self.mqtt_host, self.mqtt_port
        );

        // The connection has a task of its own, so nothing the bridge does can hold it up or
        // cut an attempt short. The task ends together with this function.
        let (link_tx, mut link) = watch::channel(Link {
            number: self.connections,
            ..Default::default()
        });
        let (command_tx, mut commands) = mpsc::channel(64);
        let mut connection = tokio::task::JoinSet::new();
        connection.spawn(keep_connected(eventloop, link_tx, command_tx));

        let mut ticker = interval(STATE_INTERVAL);
        // Both are needed again if the bridge has to start over.
        let next = self.ws_rx.as_ref().map(|rx| rx.resubscribe());
        let mut ws_rx = std::mem::replace(&mut self.ws_rx, next);
        let mut sense_rx = match &self.sense_rx {
            Some(rx) => Some(rx.clone().lock_owned().await),
            None => None,
        };
        let sense_base = match self.names.id {
            Some(_) => self.names.topic("sense"),
            None => format!("{}/{}/sense", PREFIX, self.device_slug),
        };

        // While there is no connection nothing is queued: the current values go out as soon as
        // there is one again.
        let mut connected = false;
        // What the broker has been told since the last connect, by topic.
        let mut sent: HashMap<&'static str, String> = HashMap::new();
        let mut last_sense: Option<(&'static str, u8)> = None;
        let mut load = Load::default();

        loop {
            tokio::select! {
                changed = link.changed() => {
                    changed.context("the MQTT connection task ended")?;
                    (connected, self.connections) = {
                        let link = link.borrow_and_update();
                        (link.up, link.number)
                    };
                    if connected {
                        info!("HA: MQTT connected");
                        // Every connection starts from nothing: the broker has forgotten the
                        // subscriptions, and after a restart maybe the rest too.
                        subscribe_commands(&client, &self.names).await;
                        client.publish(
                            self.names.topic("status"),
                            QoS::AtLeastOnce,
                            true,
                            "online",
                        ).await.ok();
                        publish_discovery(&client, &self.names).await;
                        sent.clear();
                        publish_changes(&client, &self.names, &self.shown, &mut sent).await;
                        publish_state(&client, &self.names, &self.shown, &load).await;
                        if let Some((state, level)) = last_sense {
                            publish_sense(&client, &sense_base, state, level).await;
                        }
                    }
                }
                Some((topic, payload)) = commands.recv() => {
                    self.handle_command(&topic, &payload);
                    ctx.health.inc_msg();
                }
                // Follow the speaker's state through the WebSocket broadcast
                ws_msg = async {
                    match ws_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match ws_msg {
                        Ok(msg) if is_heard(&msg) => {
                            if let Some(follow) = self.shown.hear(&msg) {
                                if let Some(tx) = &self.client_tx {
                                    let _ = tx.try_send(follow);
                                }
                            }
                            if connected {
                                publish_changes(&client, &self.names, &self.shown, &mut sent).await;
                            }
                        }
                        Ok(_) | Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => ws_rx = None,
                    }
                }
                // Acoustic-sense updates → MQTT (per-device prefix)
                Some(u) = async {
                    match sense_rx.as_mut() {
                        Some(r) => r.recv().await,
                        None => std::future::pending::<Option<crate::sense::SenseUpdate>>().await,
                    }
                } => {
                    match u {
                        crate::sense::SenseUpdate::State { state, level } => {
                            let s = match state {
                                crate::sense::SenseState::Quiet => "quiet",
                                crate::sense::SenseState::Activity => "activity",
                            };
                            last_sense = Some((s, level));
                            if connected {
                                publish_sense(&client, &sense_base, s, level).await;
                            }
                        }
                        crate::sense::SenseUpdate::Loud { level } => {
                            if connected {
                                let payload = serde_json::json!({ "event": "loud", "level": level }).to_string();
                                client.publish(format!("{sense_base}/event"), QoS::AtLeastOnce, false, payload).await.ok();
                            }
                        }
                    }
                    ctx.health.inc_msg();
                }
                _ = ticker.tick() => {
                    load.read();
                    if connected {
                        publish_state(&client, &self.names, &self.shown, &load).await;
                    }
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    ctx.health.beat(now);
                }
                _ = ctx.shutdown.recv() => {
                    // The connection closes without a goodbye, so the broker sends the last
                    // will: "offline".
                    info!("HA: shutdown");
                    break;
                }
            }
        }

        Ok(())
    }
}

/// The connection to the broker, as the bridge sees it.
#[derive(Clone, Copy, Default)]
struct Link {
    up: bool,
    /// Which connection this is, so that a quick reconnect is noticed too.
    number: u64,
}

/// Runs the connection: reports each connect and disconnect, passes on commands, and
/// reconnects for as long as the bridge runs.
async fn keep_connected(
    mut eventloop: rumqttc::EventLoop,
    link: watch::Sender<Link>,
    commands: mpsc::Sender<(String, Vec<u8>)>,
) {
    loop {
        match eventloop.poll().await {
            Ok(Event::Incoming(Incoming::ConnAck(_))) => link.send_modify(|l| {
                l.up = true;
                l.number += 1;
            }),
            Ok(Event::Incoming(Incoming::Publish(msg))) => {
                // The broker repeats stored messages after each subscribe. Such an old command
                // counts when the speaker starts, but a reconnect must not run it again.
                if msg.retain && link.borrow().number > 1 {
                    debug!("HA: ignored a stored command on {}", msg.topic);
                    continue;
                }
                // Never wait here. If the bridge is that far behind, the command is dropped.
                let _ = commands.try_send((msg.topic, msg.payload.to_vec()));
            }
            Ok(_) => {}
            Err(e) => {
                warn!("HA: MQTT error: {}", e);
                link.send_modify(|l| l.up = false);
                // rumqttc keeps what it couldn't send, without a limit. The next connect sends
                // every value anew, so drop it. A leftover collision would hold up all that.
                eventloop.pending.clear();
                eventloop.state.collision = None;
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
    }
}

/// A client ID that is this speaker's alone. A broker drops the older of two connections with
/// the same ID, so speakers that share one keep throwing each other out.
fn client_id() -> String {
    let mac = std::fs::read_to_string("/sys/class/net/wlan0/address").unwrap_or_default();
    let mac: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if mac.len() == 12 {
        format!("encore_{mac}")
    } else {
        format!("encore_{}", std::process::id())
    }
}

/// Publish HA MQTT Discovery messages for all entities.
async fn publish_discovery(client: &AsyncClient, names: &Names) {
    let device = names.device();
    let avail = names.topic("status");

    // Light: LED Ring
    let led_config = json!({
        "name": "LED Ring",
        "unique_id": names.unique_id("led_ring"),
        "command_topic": names.topic("light/ring/set"),
        "state_topic": names.topic("light/ring/state"),
        "schema": "json",
        "brightness": true,
        "supported_color_modes": ["rgb"],
        "effect": true,
        "effect_list": ["None", "Breathing", "Spinning", "Pulse", "Volume Arc"],
        "device": device,
        "availability_topic": avail,
    });
    publish_retained(
        client,
        &names.discovery_topic("light", "led_ring"),
        &led_config,
    )
    .await;

    // Number: Volume
    let vol_config = json!({
        "name": "Volume",
        "unique_id": names.unique_id("volume"),
        "command_topic": names.topic("number/volume/set"),
        "state_topic": names.topic("number/volume/state"),
        "min": 0,
        "max": 100,
        "step": 1,
        "icon": "mdi:volume-high",
        "device": device,
        "availability_topic": avail,
    });
    publish_retained(
        client,
        &names.discovery_topic("number", "volume"),
        &vol_config,
    )
    .await;

    // Sensor: CPU
    let cpu_config = json!({
        "name": "CPU Usage",
        "unique_id": names.unique_id("cpu"),
        "state_topic": names.topic("sensor/cpu/state"),
        "unit_of_measurement": "%",
        "icon": "mdi:cpu-32-bit",
        "device": device,
        "availability_topic": avail,
    });
    publish_retained(client, &names.discovery_topic("sensor", "cpu"), &cpu_config).await;

    // Sensor: Memory
    let mem_config = json!({
        "name": "Memory Usage",
        "unique_id": names.unique_id("memory"),
        "state_topic": names.topic("sensor/memory/state"),
        "unit_of_measurement": "%",
        "icon": "mdi:memory",
        "device": device,
        "availability_topic": avail,
    });
    publish_retained(
        client,
        &names.discovery_topic("sensor", "memory"),
        &mem_config,
    )
    .await;

    // Sensor: WiFi Signal
    let wifi_config = json!({
        "name": "WiFi Signal",
        "unique_id": names.unique_id("wifi_signal"),
        "state_topic": names.topic("sensor/wifi/state"),
        "unit_of_measurement": "dBm",
        "device_class": "signal_strength",
        "icon": "mdi:wifi",
        "device": device,
        "availability_topic": avail,
    });
    publish_retained(
        client,
        &names.discovery_topic("sensor", "wifi_signal"),
        &wifi_config,
    )
    .await;

    // Switch: Group Mode
    let group_switch_config = json!({
        "name": "Group Mode",
        "unique_id": names.unique_id("group"),
        "command_topic": names.topic("switch/group/set"),
        "state_topic": names.topic("switch/group/state"),
        "icon": "mdi:speaker-multiple",
        "device": device,
        "availability_topic": avail,
    });
    publish_retained(
        client,
        &names.discovery_topic("switch", "group"),
        &group_switch_config,
    )
    .await;

    // Sensor: Group Role
    let group_role_config = json!({
        "name": "Group Role",
        "unique_id": names.unique_id("group_role"),
        "state_topic": names.topic("sensor/group_role/state"),
        "icon": "mdi:account-group",
        "device": device,
        "availability_topic": avail,
    });
    publish_retained(
        client,
        &names.discovery_topic("sensor", "group_role"),
        &group_role_config,
    )
    .await;

    // Sensor: Group Peers
    let group_peers_config = json!({
        "name": "Group Peers",
        "unique_id": names.unique_id("group_peers"),
        "state_topic": names.topic("sensor/group_peers/state"),
        "icon": "mdi:lan-connect",
        "device": device,
        "availability_topic": avail,
    });
    publish_retained(
        client,
        &names.discovery_topic("sensor", "group_peers"),
        &group_peers_config,
    )
    .await;

    // Number: Group Volume
    let group_vol_config = json!({
        "name": "Group Volume",
        "unique_id": names.unique_id("group_volume"),
        "command_topic": names.topic("number/group_volume/set"),
        "state_topic": names.topic("number/group_volume/state"),
        "min": 0,
        "max": 100,
        "step": 1,
        "icon": "mdi:volume-high",
        "device": device,
        "availability_topic": avail,
    });
    publish_retained(
        client,
        &names.discovery_topic("number", "group_volume"),
        &group_vol_config,
    )
    .await;

    info!("HA: published discovery for 9 entities");
}

/// Subscribe to command topics.
async fn subscribe_commands(client: &AsyncClient, names: &Names) {
    let topics = [
        names.topic("light/ring/set"),
        names.topic("number/volume/set"),
        names.topic("select/effect/set"),
        names.topic("media/command"),
        names.topic("switch/group/set"),
        names.topic("number/group_volume/set"),
    ];

    for topic in &topics {
        client.subscribe(topic, QoS::AtMostOnce).await.ok();
    }

    debug!("HA: subscribed to {} command topics", topics.len());
}

/// Publish the values that aren't what the broker was last told. They are retained, so Home
/// Assistant has them right after a restart of its own.
async fn publish_changes(
    client: &AsyncClient,
    names: &Names,
    shown: &Shown,
    sent: &mut HashMap<&'static str, String>,
) {
    for (topic, value) in shown.values() {
        let Some(value) = value else { continue };
        if sent.get(topic) == Some(&value) {
            continue;
        }
        client
            .publish(names.topic(topic), QoS::AtLeastOnce, true, value.as_str())
            .await
            .ok();
        sent.insert(topic, value);
    }
}

async fn publish_sense(client: &AsyncClient, base: &str, state: &str, level: u8) {
    for (topic, value) in [("state", state.to_string()), ("level", level.to_string())] {
        client
            .publish(format!("{base}/{topic}"), QoS::AtLeastOnce, true, value)
            .await
            .ok();
    }
}

/// Publish the values that are sent regularly.
async fn publish_state(client: &AsyncClient, names: &Names, shown: &Shown, load: &Load) {
    let percent = |value: Option<u8>| value.map(|v| v.to_string());
    let group = if shown.group_enabled { "ON" } else { "OFF" };
    let values = [
        ("sensor/cpu/state", percent(load.cpu)),
        ("sensor/memory/state", percent(load.memory)),
        ("switch/group/state", Some(group.to_string())),
        ("sensor/group_role/state", Some(shown.group_role.clone())),
        (
            "sensor/group_peers/state",
            Some(shown.group_peers.to_string()),
        ),
    ];
    for (topic, value) in values {
        let Some(value) = value else { continue };
        client
            .publish(names.topic(topic), QoS::AtMostOnce, false, value)
            .await
            .ok();
    }
}

/// How busy the speaker is, in percent.
#[derive(Default)]
struct Load {
    /// Since the reading before the last one. `None` until there are two.
    cpu: Option<u8>,
    memory: Option<u8>,
    last_cpu: Option<CpuTimes>,
}

impl Load {
    fn read(&mut self) {
        let stat = std::fs::read_to_string("/proc/stat").unwrap_or_default();
        self.take_cpu(&stat);
        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        self.memory = memory_percent(&meminfo);
    }

    fn take_cpu(&mut self, stat: &str) {
        let now = cpu_times(stat);
        self.cpu = match (self.last_cpu, now) {
            (Some(before), Some(now)) => cpu_percent(before, now),
            _ => None,
        };
        self.last_cpu = now;
    }
}

/// Time the CPU has spent since the start, from `/proc/stat`.
#[derive(Clone, Copy)]
struct CpuTimes {
    busy: u64,
    idle: u64,
}

fn cpu_times(stat: &str) -> Option<CpuTimes> {
    let line = stat.lines().next()?.strip_prefix("cpu ")?;
    let v: Vec<u64> = line
        .split_whitespace()
        .take(7)
        .map(|n| n.parse().ok())
        .collect::<Option<_>>()?;
    let &[user, nice, system, idle, iowait, irq, softirq] = v.as_slice() else {
        return None;
    };
    Some(CpuTimes {
        busy: user + nice + system + irq + softirq,
        idle: idle + iowait,
    })
}

/// The load between two readings.
fn cpu_percent(before: CpuTimes, now: CpuTimes) -> Option<u8> {
    let busy = now.busy.saturating_sub(before.busy);
    let total = busy + now.idle.saturating_sub(before.idle);
    (total > 0).then(|| (busy * 100 / total) as u8)
}

/// Memory in use, from `/proc/meminfo`.
fn memory_percent(meminfo: &str) -> Option<u8> {
    let kb = |name: &str| {
        meminfo.lines().find_map(|line| {
            let rest = line.strip_prefix(name)?.strip_prefix(':')?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
    };
    let total = kb("MemTotal").filter(|total| *total > 0)?;
    // The Invoke's Linux 3.8 is too old to say what is available. Files in RAM disks count as
    // cache there, but can't be given back.
    let available = kb("MemAvailable").unwrap_or_else(|| {
        let v = |name| kb(name).unwrap_or(0);
        (v("MemFree") + v("Buffers") + v("Cached")).saturating_sub(v("Shmem"))
    });
    Some((total.saturating_sub(available) * 100 / total) as u8)
}

/// Publish a retained JSON message.
async fn publish_retained(client: &AsyncClient, topic: &str, value: &serde_json::Value) {
    let payload = serde_json::to_string(value).unwrap_or_default();
    client
        .publish(topic, QoS::AtLeastOnce, true, payload)
        .await
        .ok();
}

#[cfg(test)]
#[path = "homeassistant_tests.rs"]
mod tests;
