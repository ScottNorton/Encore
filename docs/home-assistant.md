# Home Assistant Integration

> **Experimental:** this integration is an early proof of concept, like much of Encore.
> An earlier version was tested with a real Home Assistant and a single speaker. The current
> one has only been tested with a stand-in for the MQTT broker. The group entities (group
> switch, role and peer sensors, group volume) and the Wyoming voice satellite have never been
> tested with a real Home Assistant. Bug reports and testing feedback are welcome.

The Encore integrates with Home Assistant via MQTT auto-discovery and the Wyoming voice protocol.

## Prerequisites

- MQTT broker running (Mosquitto add-on or external)
- MQTT integration configured in Home Assistant
- Encore on the same network as your HA instance

## Setup

1. Open the Encore web dashboard (`https://encore.local` or `https://<device-ip>`)
2. Go to **Settings > Services**
3. Under **Home Assistant (MQTT)**, turn on **Enabled** and enter the address of your MQTT broker, plus the user name and password if it needs them
4. Click **Save**, then restart the speaker (**Settings > System > Reboot**)

## Auto-Discovered Entities

Encore's MQTT bridge registers entities via MQTT Discovery. These appear automatically in Home Assistant:

| Entity | Type | Description |
|--------|------|-------------|
| `light.encore_led_ring` | Light | RGB LED ring with color + effects |
| `number.encore_volume` | Number | Volume 0-100 |
| `sensor.encore_cpu_usage` | Sensor | CPU usage percentage |
| `sensor.encore_memory_usage` | Sensor | Memory usage percentage |
| `sensor.encore_wifi_signal` | Sensor | WiFi signal strength (dBm) |
| `switch.encore_group_mode` | Switch | Toggle group mode on/off |
| `sensor.encore_group_role` | Sensor | Shows leader/follower/standalone state |
| `sensor.encore_group_peers` | Sensor | Connected peer count |
| `number.encore_group_volume` | Number | Volume control for group audio |

The light, both volume controls, and the WiFi signal are sent whenever they change, so Home Assistant
also shows what somebody does at the speaker or in the dashboard. The other values are sent every 10
seconds.

Home Assistant makes up the entity names from the names Encore sends, so yours may look different. If
you have more than one speaker, read [More Than One Speaker](#more-than-one-speaker) first.

## Template Media Player

The speaker does not appear as a media player. It doesn't report over MQTT what it is playing, and it can't play a URL or a text-to-speech message sent that way. What works is sending play, pause, next, and previous to whatever plays, for example Spotify. Commands that arrive within ten seconds after somebody spoke to the assistant are [ignored by Spotify](spotify.md#good-to-know). See [ha-config-example.yaml](ha-config-example.yaml) for:

- Scripts for the playback commands and the LED color
- Example automations (doorbell light, night light, high CPU alert)

Copy the relevant sections into your HA `configuration.yaml`.

## Wyoming Voice Satellite

The Encore can run a Wyoming protocol satellite on port 10700, enabling voice assistant pipelines through Home Assistant. It is off by default, and only the Home Assistant address you enter can connect.

### Setup

1. In the Encore dashboard, go to **Settings > Services** and find **Wyoming Voice Satellite**
2. Enter your **Home Assistant IP Address**, turn on **Enabled**, and save
3. In Home Assistant, go to Settings → Devices & Services
4. Add integration: **Wyoming Protocol**
5. Host: your device IP
6. Port: 10700

Give Home Assistant a fixed IP address in your router, because voice stops working if it changes. If Home Assistant can't connect, the speaker's Logs page shows the address that was refused.

The address check is not a password. The dashboard has no login, so anyone who can open it can change this setting. While voice is on, Home Assistant receives microphone audio continuously. Muting the mic replaces that audio with silence.

### Features

- Wake word detection (if configured in HA pipeline)
- Speech-to-text via HA pipeline
- Text-to-speech playback through the speaker
- LED ring: the error animation if something goes wrong. The rings for listening, thinking and speaking
  need light files that Harman's last firmware no longer has, so an image built from it stays dark there
  (see the [MCU reference](mcu-reference.md#animation-files))

## More Than One Speaker

All speakers use the same topics and entity IDs by default, so two of them on one broker get in each other's way. Give each additional speaker an ID of its own: add this line to the `[homeassistant]` section of its `/lsync/encore/config.toml`, then restart it.

```toml
speaker_id = "kitchen"
```

Use letters and digits, and a different ID for each speaker. This speaker then appears in Home Assistant as a device of its own, "Encore kitchen", with topics that start with `encore/kitchen/` instead of `encore/`. The `sense` topics move too, from `encore/<device name>/sense/` to `encore/<id>/sense/`, and the old values stay on the broker until somebody deletes them.

Speakers without a `speaker_id` keep the names they have always had. Leave it unset on the speaker your automations already use. Setting it there creates new entities, and the old ones stay behind as unavailable until you delete them.

## MQTT Topics

For advanced use or custom automations. With a `speaker_id`, the topics start with `encore/<id>/`:

| Topic | Direction | Description |
|-------|-----------|-------------|
| `encore/status` | → HA | Online/offline availability |
| `encore/light/ring/set` | ← HA | LED ring control (JSON: state, color, brightness, effect) |
| `encore/light/ring/state` | → HA | What the LED ring shows (JSON) |
| `encore/number/volume/set` | ← HA | Volume control (integer 0-100) |
| `encore/number/volume/state` | → HA | Volume (0-100) |
| `encore/select/effect/set` | ← HA | LED effect selection |
| `encore/media/command` | ← HA | Playback commands (JSON: play, pause, next, previous), for whatever plays or played last. In a group, it doesn't matter which speaker is connected |
| `encore/sensor/cpu/state` | → HA | CPU usage percentage |
| `encore/sensor/memory/state` | → HA | Memory usage percentage |
| `encore/sensor/wifi/state` | → HA | WiFi signal in dBm |
| `encore/switch/group/set` | ← HA | Group mode on/off control |
| `encore/switch/group/state` | → HA | Group mode state |
| `encore/sensor/group_role/state` | → HA | Leader/follower/standalone role |
| `encore/sensor/group_peers/state` | → HA | Connected peer count |
| `encore/number/group_volume/set` | ← HA | Volume of this speaker and the others in its group (0-100) |
| `encore/number/group_volume/state` | → HA | Volume, for the group control |
| `encore/<name>/sense/state` | → HA | `quiet` or `activity`, if [`[sense]`](config-reference.md#sense) is on. `<name>` is the device name in lower case, with `_` for other characters |
| `encore/<name>/sense/level` | → HA | Sound level that goes with the state |
| `encore/<name>/sense/event` | → HA | Loud sound (JSON: event, level) |

## Example Automations

See [ha-config-example.yaml](ha-config-example.yaml) for ready-to-use automations:

- **Doorbell alert**: Turn the LED ring blue for five seconds
- **Night light**: LED ring on motion after sunset
- **High CPU alert**: Notification on sustained high usage
