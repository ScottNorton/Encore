//! The bridge against a small MQTT broker that runs inside the test.

use super::*;
use crate::subsystem::SubsystemHealth;
use encore_common::protocol::{GroupStatus, LogEntry, NetworkState, ServerMsg};
use encore_common::service::{Playing, Prompt, Track};
use rumqttc::mqttbytes::v4::{read, ConnAck, ConnectReturnCode, Packet, PubAck, Publish};
use rumqttc::mqttbytes::Error as MqttError;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::time::timeout;

const COMMANDS: [&str; 6] = [
    "encore/light/ring/set",
    "encore/number/volume/set",
    "encore/select/effect/set",
    "encore/media/command",
    "encore/switch/group/set",
    "encore/number/group_volume/set",
];

/// A running bridge and the broker it talks to.
struct Room {
    broker: TcpListener,
    ws: broadcast::Sender<String>,
    commands: mpsc::Receiver<ClientMsg>,
    _shutdown: broadcast::Sender<()>,
    bridge: tokio::task::JoinHandle<Result<()>>,
}

impl Room {
    async fn new(speaker_id: Option<&str>) -> Self {
        let broker = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = broker.local_addr().unwrap().port();
        let (ws, ws_rx) = broadcast::channel(1024);
        let (client_tx, commands) = mpsc::channel(32);
        let mut ha = HomeAssistantSubsystem::new(
            "127.0.0.1".into(),
            Some(port),
            None,
            None,
            Some(client_tx),
        );
        ha.set_ws_rx(ws_rx);
        ha.set_speaker_id(speaker_id);
        let (shutdown_tx, shutdown) = broadcast::channel(1);
        let ctx = SubsystemContext {
            name: "homeassistant",
            shutdown,
            health: Arc::new(SubsystemHealth::new()),
        };
        Room {
            broker,
            ws,
            commands,
            _shutdown: shutdown_tx,
            bridge: tokio::spawn(async move { ha.run(ctx).await }),
        }
    }

    fn say(&self, msg: ServerMsg) {
        self.ws.send(serde_json::to_string(&msg).unwrap()).unwrap();
    }

    fn say_volume(&self, level: u8) {
        self.say(volume(level));
    }

    async fn connection(&self) -> Connection {
        let wait = timeout(Duration::from_secs(10), self.broker.accept());
        let (stream, _) = wait.await.expect("the bridge never connected").unwrap();
        let mut connection = Connection {
            stream,
            buffer: Default::default(),
            topics: Vec::new(),
            published: Vec::new(),
        };
        assert!(matches!(connection.packet().await, Packet::Connect(_)));
        let mut hello = Default::default();
        ConnAck::new(ConnectReturnCode::Success, false)
            .write(&mut hello)
            .unwrap();
        connection.stream.write_all(&hello).await.unwrap();
        connection
    }

    async fn command(&mut self) -> ClientMsg {
        let wait = timeout(Duration::from_secs(10), self.commands.recv());
        wait.await.expect("no command arrived").unwrap()
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.bridge.abort();
    }
}

/// The broker's end of one connection.
struct Connection {
    stream: TcpStream,
    buffer: bytes::BytesMut,
    topics: Vec<String>,
    published: Vec<(String, String)>,
}

impl Connection {
    async fn packet(&mut self) -> Packet {
        loop {
            match read(&mut self.buffer, 100_000) {
                Ok(packet) => return packet,
                Err(MqttError::InsufficientBytes(_)) => {}
                Err(e) => panic!("bad packet: {e}"),
            }
            let wait = self.stream.read_buf(&mut self.buffer);
            let n = timeout(Duration::from_secs(10), wait).await;
            assert_ne!(n.expect("nothing arrived").unwrap(), 0, "closed");
        }
    }

    /// Notes everything the bridge sends until a topic has this value.
    async fn until(&mut self, topic: &str, value: &str) {
        while self.last(topic) != Some(value) {
            match self.packet().await {
                Packet::Publish(p) => {
                    if p.pkid != 0 {
                        let mut ack = Default::default();
                        PubAck::new(p.pkid).write(&mut ack).unwrap();
                        self.stream.write_all(&ack).await.unwrap();
                    }
                    let payload = String::from_utf8(p.payload.to_vec()).unwrap();
                    self.published.push((p.topic, payload));
                }
                Packet::Subscribe(s) => {
                    self.topics.extend(s.filters.into_iter().map(|f| f.path));
                }
                _ => {}
            }
        }
    }

    fn last(&self, topic: &str) -> Option<&str> {
        let mut sent = self.published.iter().rev();
        sent.find(|(t, _)| t == topic).map(|(_, v)| v.as_str())
    }

    async fn send(&mut self, topic: &str, payload: &str, retain: bool) {
        let mut publish = Publish::new(topic, QoS::AtMostOnce, payload);
        publish.retain = retain;
        let mut packet = Default::default();
        publish.write(&mut packet).unwrap();
        self.stream.write_all(&packet).await.unwrap();
    }
}

fn wifi(signal: i8) -> ServerMsg {
    ServerMsg::NetworkChanged(NetworkState::Connected {
        ssid: "secret-network".into(),
        ip: "192.0.2.7".into(),
        signal,
        hostname: "encore.local".into(),
        frequency_mhz: 5180,
    })
}

fn group(volume: u8) -> ServerMsg {
    ServerMsg::GroupStatus(GroupStatus {
        enabled: true,
        group_name: "Home".into(),
        role: "leader".into(),
        peers: Vec::new(),
        channel: "stereo".into(),
        party_mode: false,
        volume,
        coordinator_id: String::new(),
        zone_name: String::new(),
    })
}

#[tokio::test]
async fn commands_work_again_after_the_broker_restarts() {
    let mut room = Room::new(None).await;
    for round in 0..3u8 {
        let mut broker = room.connection().await;
        room.say_volume(40 + round);
        let level = (40 + round).to_string();
        broker.until("encore/number/volume/state", &level).await;
        assert_eq!(broker.topics, COMMANDS, "connection {round}");
        assert_eq!(broker.last("encore/status"), Some("online"));
        assert!(broker
            .last("homeassistant/light/encore_led_ring/config")
            .is_some());

        broker.send("encore/number/volume/set", "25", false).await;
        let command = room.command().await;
        assert!(matches!(command, ClientMsg::SetMasterVolume(25)));
    }
}

#[tokio::test]
async fn an_outage_with_many_changes_does_not_block_the_bridge() {
    let room = Room::new(None).await;
    let mut broker = room.connection().await;
    room.say_volume(1);
    broker.until("encore/number/volume/state", "1").await;
    drop(broker);
    // More than the client's queue holds.
    for i in 0..300u32 {
        room.say_volume((i % 90) as u8);
        tokio::task::yield_now().await;
    }
    room.say_volume(99);
    let mut broker = room.connection().await;
    broker.until("encore/number/volume/state", "99").await;
}

#[tokio::test]
async fn nothing_piles_up_while_the_broker_drops_every_connection() {
    let mut room = Room::new(None).await;
    for _ in 0..30 {
        // Hang up as soon as the bridge has started to send. The rest is left over.
        room.connection().await.packet().await;
    }
    let mut broker = room.connection().await;
    room.say_volume(42);
    broker.until("encore/number/volume/state", "42").await;
    // At most what one more connect had queued, not that of all thirty.
    let online = broker
        .published
        .iter()
        .filter(|(t, _)| t == "encore/status");
    let online = online.count();
    assert!((1..=3).contains(&online), "announced {online} times");
    broker.send("encore/number/volume/set", "25", false).await;
    let command = room.command().await;
    assert!(matches!(command, ClientMsg::SetMasterVolume(25)));
}

#[tokio::test]
async fn a_stored_command_is_not_run_again_after_a_reconnect() {
    let mut room = Room::new(None).await;
    let mut broker = room.connection().await;
    broker.send("encore/number/volume/set", "80", true).await;
    assert!(matches!(
        room.command().await,
        ClientMsg::SetMasterVolume(80)
    ));
    drop(broker);

    let mut broker = room.connection().await;
    broker.send("encore/number/volume/set", "80", true).await;
    broker.send("encore/number/volume/set", "20", false).await;
    assert!(matches!(
        room.command().await,
        ClientMsg::SetMasterVolume(20)
    ));
}

#[tokio::test]
async fn the_player_controls_whatever_is_in_front() {
    let mut room = Room::new(None).await;
    let mut broker = room.connection().await;
    for command in ["play", "dance", "pause", "next", "previous"] {
        let payload = json!({ "command": command }).to_string();
        broker.send("encore/media/command", &payload, false).await;
    }
    // Nobody knows how to dance.
    for expected in [Order::Play, Order::Pause, Order::Next, Order::Previous] {
        let ClientMsg::Order { service, order } = room.command().await else {
            panic!("another command");
        };
        assert_eq!((service, order), (None, expected));
    }
}

#[tokio::test]
async fn values_are_sent_when_they_change_and_after_each_connect() {
    let room = Room::new(None).await;
    let mut broker = room.connection().await;
    let red = LedAnimation::Solid { r: 255, g: 0, b: 0 };
    room.say(ServerMsg::LedStateChanged(red));
    room.say(wifi(0)); // couldn't be read
    room.say(wifi(-61));
    room.say(group(35));
    room.say(group(35));
    room.say_volume(50);
    broker.until("encore/number/volume/state", "50").await;
    broker.until("encore/number/group_volume/state", "35").await;
    broker.until("encore/sensor/wifi/state", "-61").await;
    let light = broker.last("encore/light/ring/state").unwrap();
    let light: serde_json::Value = serde_json::from_str(light).unwrap();
    assert_eq!(light["color"], json!({ "r": 255, "g": 0, "b": 0 }));
    let times = |topic| broker.published.iter().filter(|(t, _)| t == topic).count();
    assert_eq!(times("encore/number/group_volume/state"), 1, "no change");
    assert_eq!(times("encore/sensor/wifi/state"), 1, "0 is no signal");
    drop(broker);

    // Nothing has changed, but the next connection gets it all the same.
    let mut broker = room.connection().await;
    broker.until("encore/sensor/wifi/state", "-61").await;
    assert!(broker.last("encore/light/ring/state").is_some());
    assert_eq!(broker.last("encore/number/volume/state"), Some("50"));
    assert_eq!(broker.last("encore/number/group_volume/state"), Some("35"));
}

#[tokio::test]
async fn song_details_never_reach_the_broker() {
    let room = Room::new(None).await;
    let mut broker = room.connection().await;
    let track = Track {
        title: "SONG \"GroupStatus\" \"VolumeChanged\"".into(),
        artist: "SONG artist".into(),
        album: "SONG album".into(),
        duration_ms: 1000,
        cover: "https://SONG.example/cover".into(),
        link: "https://SONG.example/track".into(),
        is_explicit: false,
    };
    room.say_volume(10);
    room.say(group(20));
    for service in ["spotify", "bluetooth"] {
        room.say(ServerMsg::Playing {
            service: service.into(),
            playing: Box::new(Playing {
                is_playing: true,
                track: Some(track.clone()),
                note: "SONG".into(),
                prompt: Prompt::new("SONG", "SONG listener", &[]),
                ..Default::default()
            }),
        });
    }
    room.say(ServerMsg::LogEntries(vec![LogEntry {
        timestamp_ms: 0,
        level: "INFO".into(),
        target: "spotify".into(),
        message: "now playing SONG".into(),
    }]));
    room.say(wifi(-50));
    broker.until("encore/sensor/wifi/state", "-50").await;
    // Whatever is sent regularly goes out after a connect as well.
    let first = std::mem::take(&mut broker.published);
    drop(broker);
    let mut again = room.connection().await;
    again.until("encore/sensor/group_peers/state", "0").await;

    for (topic, payload) in first.iter().chain(&again.published) {
        for private in ["SONG", "secret-network", "192.0.2.7"] {
            assert!(!payload.contains(private), "{topic}: {payload}");
        }
    }
    // Not even a topic for them, so a new one has to be added here on purpose.
    let mut topics: Vec<&str> = again.published.iter().map(|(t, _)| t.as_str()).collect();
    topics.retain(|t| !t.starts_with("homeassistant/"));
    topics.sort();
    topics.dedup();
    topics.retain(|t| !["encore/sensor/cpu/state", "encore/sensor/memory/state"].contains(t));
    assert_eq!(
        topics,
        [
            "encore/number/group_volume/state",
            "encore/number/volume/state",
            "encore/sensor/group_peers/state",
            "encore/sensor/group_role/state",
            "encore/sensor/wifi/state",
            "encore/status",
            "encore/switch/group/state",
        ]
    );
}

#[tokio::test]
async fn existing_names_stay_and_a_speaker_id_changes_all_of_them() {
    let entities = |broker: &Connection| -> Vec<(String, serde_json::Value)> {
        let sent = broker.published.iter();
        sent.filter(|(topic, _)| topic.starts_with("homeassistant/"))
            .map(|(topic, json)| (topic.clone(), serde_json::from_str(json).unwrap()))
            .collect()
    };
    let room = Room::new(None).await;
    let mut broker = room.connection().await;
    room.say_volume(5);
    broker.until("encore/number/volume/state", "5").await;
    let old = entities(&broker);
    let topics: Vec<&str> = old.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(
        topics,
        [
            "homeassistant/light/encore_led_ring/config",
            "homeassistant/number/encore_volume/config",
            "homeassistant/sensor/encore_cpu/config",
            "homeassistant/sensor/encore_memory/config",
            "homeassistant/sensor/encore_wifi_signal/config",
            "homeassistant/switch/encore_group/config",
            "homeassistant/sensor/encore_group_role/config",
            "homeassistant/sensor/encore_group_peers/config",
            "homeassistant/number/encore_group_volume/config",
        ]
    );
    for (topic, entity) in &old {
        let id = topic.split('/').nth(2).unwrap();
        assert_eq!(entity["unique_id"], id);
        assert_eq!(entity["device"]["identifiers"], json!(["encore"]));
        assert_eq!(entity["device"]["name"], "Encore");
        assert_eq!(entity["availability_topic"], "encore/status");
    }

    // "group" would clash with an entity of the first speaker if the names were just joined.
    let mut room = Room::new(Some(" Group ")).await;
    let mut broker = room.connection().await;
    room.say_volume(6);
    broker.until("encore/group/number/volume/state", "6").await;
    let new = entities(&broker);
    assert_eq!(new.len(), old.len());
    for ((old_topic, old), (new_topic, new)) in old.iter().zip(&new) {
        assert_ne!(old_topic, new_topic);
        assert_ne!(old["unique_id"], new["unique_id"]);
        assert_eq!(new["device"]["identifiers"], json!(["encore-group"]));
        assert_eq!(new["availability_topic"], "encore/group/status");
        assert_ne!(old["state_topic"], new["state_topic"]);
    }
    let mut ids: Vec<_> = old.iter().chain(&new).map(|(t, _)| t).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), old.len() + new.len());
    assert!(broker.topics.iter().all(|t| t.starts_with("encore/group/")));
    broker
        .send("encore/group/switch/group/set", "ON", false)
        .await;
    assert!(matches!(
        room.command().await,
        ClientMsg::SetGroupEnabled(true)
    ));
}

#[test]
fn an_empty_speaker_id_is_none() {
    for id in ["", "  ", "--", "/#+"] {
        assert_eq!(Names::new(Some(id)).topic("status"), "encore/status");
    }
    // Nothing a topic gives a meaning to gets through.
    assert_eq!(
        Names::new(Some("Küche/#+1")).topic("status"),
        "encore/k_che___1/status"
    );
}

const OLD_KERNEL: &str = "MemTotal:         400000 kB
MemFree:          100000 kB
Buffers:           20000 kB
Cached:           120000 kB
SwapCached:            0 kB
Active:            90000 kB
Shmem:             40000 kB
";

#[test]
fn memory_on_the_invokes_old_kernel() {
    // 100 + 20 + 120 - 40 = 200 MB can be used.
    assert_eq!(memory_percent(OLD_KERNEL), Some(50));
}

#[test]
fn memory_where_the_kernel_says_what_is_available() {
    let new = format!("{OLD_KERNEL}MemAvailable:     300000 kB\n");
    assert_eq!(memory_percent(&new), Some(25));
    assert_eq!(memory_percent(""), None);
}

#[test]
fn cpu_is_the_load_between_two_readings() {
    let mut load = Load::default();
    // Busy since the start, idle now.
    load.take_cpu("cpu  9000 0 0 1000 0 0 0 0 0 0\ncpu0 1 2 3");
    assert_eq!(load.cpu, None, "one reading says nothing");
    load.take_cpu("cpu  9010 0 0 1080 10 0 0 0 0 0\n");
    assert_eq!(load.cpu, Some(10));
    load.take_cpu("cpu  9010 50 20 1080 10 20 10 0 0 0\n");
    assert_eq!(load.cpu, Some(100));
    load.take_cpu("nonsense");
    assert_eq!(load.cpu, None);
}

/// Sends a light command the way the bridge does and lets the ring confirm it.
fn ask(shown: &mut Shown, command: serde_json::Value) -> LedAnimation {
    let led = shown.light_command(&command);
    hear(shown, ServerMsg::LedStateChanged(led.clone()));
    led
}

fn hear(shown: &mut Shown, msg: ServerMsg) -> Option<ClientMsg> {
    shown.hear(&serde_json::to_string(&msg).unwrap())
}

fn volume(level: u8) -> ServerMsg {
    ServerMsg::VolumeChanged { level }
}

fn light(shown: &Shown) -> serde_json::Value {
    serde_json::from_str(&shown.light().unwrap()).unwrap()
}

#[test]
fn light_reports_exactly_what_was_asked_for() {
    let mut shown = Shown::default();
    assert_eq!(shown.light(), None, "not known yet");
    let color = json!({ "r": 201, "g": 33, "b": 7 });
    ask(
        &mut shown,
        json!({ "state": "ON", "color": color, "brightness": 3, "effect": "Pulse" }),
    );
    assert_eq!(
        light(&shown),
        json!({
            "state": "ON", "color_mode": "rgb", "color": color,
            "brightness": 3, "effect": "Pulse"
        })
    );
    // Only the brightness: the color stays.
    ask(&mut shown, json!({ "state": "ON", "brightness": 255 }));
    assert_eq!(light(&shown)["color"], color);
    assert_eq!(light(&shown)["effect"], "None");
    ask(&mut shown, json!({ "state": "OFF" }));
    assert_eq!(light(&shown), json!({ "state": "OFF" }));
    ask(&mut shown, json!({ "state": "ON" }));
    assert_eq!(light(&shown)["color"], color);
}

#[test]
fn black_is_off_and_not_remembered() {
    let mut shown = Shown::default();
    let black = json!({ "r": 0, "g": 0, "b": 0 });
    let led = ask(&mut shown, json!({ "state": "ON", "color": black }));
    assert!(matches!(led, LedAnimation::Off));
    let led = ask(&mut shown, json!({ "state": "ON" }));
    assert!(matches!(led, LedAnimation::Solid { r: 255, .. }));
    let black = LedAnimation::Solid { r: 0, g: 0, b: 0 };
    hear(&mut shown, ServerMsg::LedStateChanged(black));
    assert_eq!(light(&shown), json!({ "state": "OFF" }));
}

#[test]
fn effect_none_keeps_the_color_and_stops_moving() {
    let mut shown = Shown::default();
    let green = json!({ "r": 0, "g": 255, "b": 0 });
    ask(
        &mut shown,
        json!({ "state": "ON", "color": green, "effect": "Breathing" }),
    );
    let led = ask(&mut shown, json!({ "state": "ON", "effect": "None" }));
    assert!(matches!(led, LedAnimation::Solid { r: 0, g: 255, b: 0 }));
}

#[test]
fn effect_volume_arc_shows_the_volume_and_follows_it() {
    let mut shown = Shown::default();
    assert!(hear(&mut shown, volume(30)).is_none());
    let led = ask(&mut shown, json!({ "state": "ON", "effect": "Volume Arc" }));
    assert!(matches!(led, LedAnimation::VolumeArc { level: 30 }));
    assert_eq!(light(&shown)["effect"], "Volume Arc");
    let follow = hear(&mut shown, volume(45));
    assert!(matches!(
        follow,
        Some(ClientMsg::SetLed(LedAnimation::VolumeArc { level: 45 }))
    ));
    assert!(hear(&mut shown, volume(45)).is_none(), "nothing new");
    ask(&mut shown, json!({ "state": "OFF" }));
    assert!(hear(&mut shown, volume(50)).is_none(), "no longer chosen");
}

#[test]
fn the_rings_own_volume_display_is_not_the_light() {
    let mut shown = Shown::default();
    hear(&mut shown, ServerMsg::LedStateChanged(LedAnimation::Off));
    hear(&mut shown, volume(60));
    let arc = LedAnimation::VolumeArc { level: 60 };
    hear(&mut shown, ServerMsg::LedStateChanged(arc));
    assert_eq!(light(&shown), json!({ "state": "OFF" }));
}
