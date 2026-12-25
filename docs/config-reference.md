# Configuration Reference

Encore stores its configuration at `/lsync/encore/config.toml` on the device. This
file persists across reboots and firmware updates.

You can edit the config in three ways:

1. **Web dashboard** -- most settings are editable from the Settings panel
2. **SSH** -- `vi /lsync/encore/config.toml` (see [SSH access](troubleshooting.md#ssh-access))
3. **REST API** -- `GET` and `POST /api/config`, see [architecture.md](architecture.md#rest-api)

The file uses [TOML](https://toml.io/) syntax. Every field has a built-in default, so
you only need to include the settings you want to change. An empty file (or no file at
all) is valid and will use all defaults.

If the file has a mistake in it, such as the same setting twice, the speaker starts with
the default settings and leaves the file as it is. It may not join your Wi-Fi then, but its
setup Wi-Fi `Invoke-XXXX` is there. The log says which line to look at. Fix the file and
reboot to get your settings back.

Saving settings before that, for example by choosing a Wi-Fi network, starts a new file.
The damaged one is then kept next to it as `config.toml.bad`, so you can copy your settings
over. If there is one already, the next is called `config.toml.bad2`, and so on up to 5.
They still have your passwords in them, so delete them when you are done. A factory reset
deletes them too. Switching a service on or off isn't worth a new file, so that is refused until
the old one is fixed.

> A section that is missing has the same defaults as an empty one. Spotify, Bluetooth and the
> equalizer, which is flat, are on by default. Everything else that has an `enabled` is off.
> Spotify plays once you have [set it up](spotify.md).

---

## Complete Example

This file shows every section with its default values:

```toml
[device]
name = "Encore"

[audio]
tts_duck_percent = 80
volume_ring_step = 2
idle_timeout_secs = 5
standby_timeout_secs = 60
dsp_power_gate = false
max_volume_reg = 55
# eq_boot_preset = "warm"

[eq]
enabled = true
bands = []

[drc]
enabled = false
low_mid_hz = 200
mid_high_hz = 2000
bands = []

[spotify]
enabled = true
loudness = "auto"

[sendspin]
enabled = false
port = 8928
unpaired_access = false
output_delay_ms = 0

[bluetooth]
enabled = true
mesh_enabled = false
latency_target_ms = 0

[homeassistant]
enabled = false
# mqtt_host = "192.168.1.100"
# mqtt_port = 1883
# mqtt_user = "user"
# mqtt_password = "password"

[voice]
enabled = false
protocol = "esphome"         # or "wyoming"
allowed_ip = ""              # your Home Assistant, such as "192.168.1.10"; Wyoming needs it
port = 10700                 # for Wyoming
esphome_port = 6053
only_speech = true
classic_ring = false

[network]
# wifi_ssid = "MyNetwork"
# wifi_password = "secret"
# ap_ssid = "Invoke-XXXX"     # override auto-generated AP SSID
# ap_password = "ridiculous"   # override default AP password
# allowed_hosts = ["speaker.example.com"]   # extra names for the dashboard

[vpn]
enabled = false
persistent_keepalive = 25
# private_key = "base64..."
# address = "10.0.0.2/24"
# peer_public_key = "base64..."
# peer_preshared_key = "base64..."
# peer_endpoint = "vpn.example.com:51820"
# peer_allowed_ips = "0.0.0.0/0"

[group]
enabled = false
group_name = "Home"
channel = "stereo"
party_mode = false
peers = []
# peer_id is auto-generated on first boot

[sense]
enabled = false
activity_db = 12.0
attack_frames = 6
quiet_timeout_s = 30
loud_ratio = 8.0
playback_tail_ms = 800
led_feedback = false
```

---

## Sections

### `[device]`

General device identity.

| Field  | Type   | Default    | Description |
|--------|--------|------------|-------------|
| `name` | string | `"Encore"` | Display name shown in Spotify Connect, Music Assistant, Bluetooth pairing, and the web dashboard. The speaker's address on your network comes from it too: `Living Room` is `living-room.local`, and the default is `encore.local`. |

Spotify and Music Assistant take a new name once the music has stopped. The address changes at once
if you save the name under **Settings > System > Advanced**, and the name for Bluetooth if you save it
on the Bluetooth page. Everything else, and an edit to the file, needs a restart.

---

### `[audio]`

Volume levels and mixing behavior. All volumes are 0-100 (percent). There is one volume for
everything that plays. It isn't a setting: the speaker starts at 30, and the ring, the dashboard and
the apps change it. Older settings such as `master_volume` and `spotify_volume` are ignored.

| Field              | Type | Default | Description |
|--------------------|------|---------|-------------|
| `tts_duck_percent` | u8   | `80`    | How much to duck music volume during TTS playback (percent of current volume). |
| `volume_ring_step` | u8   | `2`     | Volume change per MCU volume ring tick. |
| `idle_timeout_secs` | u32 | `5`     | Seconds of silence before the speaker counts as idle (Active to Idle). Nothing is switched off yet. |
| `standby_timeout_secs` | u32 | `60` | Seconds in Idle before Standby. This only switches something off if `dsp_power_gate` is on. |
| `dsp_power_gate` | bool | `false` | In Standby, mute the DAC and cut the power of the DSP. The next sound then has to wait until the DSP has its firmware again, about 3.5 seconds. |
| `max_volume_reg` | u8 | `55` | How loud 100% is, as a register value of the DAC. **Lower is louder.** Values below `24` count as `24`. Going below the default can strain the speaker. |
| `eq_boot_preset` | string or null | *unset* | Sound preset at startup: `"flat"`, `"bass_boost"`, `"vocal_clarity"`, `"warm"`, or `"late_night"`. |

A new `volume_ring_step` from the dashboard takes effect at once, everything else after a restart.

---

### `[eq]`

Software parametric equalizer.

| Field     | Type            | Default | Description |
|-----------|-----------------|---------|-------------|
| `enabled` | bool            | `true`  | Enable/disable the EQ processing chain. |
| `bands`   | array of tables | `[]`    | EQ band definitions (see below). Empty = flat response. |

Each entry in `[[eq.bands]]`:

| Field         | Type   | Default   | Description |
|---------------|--------|-----------|-------------|
| `freq_hz`     | u16    | `1000`    | Center frequency in Hz. |
| `gain_cb`     | i16    | `0`       | Gain in centibels (1/10 dB). +30 = +3.0 dB, -50 = -5.0 dB. |
| `q_x10`       | u16    | `10`      | Q factor times 10. `10` = Q of 1.0, `14` = Q of 1.4. |
| `filter_type` | string | `"peak"` | Filter type: `"peak"`, `"lowshelf"`, `"highshelf"`, `"notch"`. |

Example with three bands:

```toml
[eq]
enabled = true

[[eq.bands]]
freq_hz = 80
gain_cb = 30
q_x10 = 7
filter_type = "lowshelf"

[[eq.bands]]
freq_hz = 2500
gain_cb = -20
q_x10 = 14
filter_type = "peak"

[[eq.bands]]
freq_hz = 10000
gain_cb = 15
q_x10 = 10
filter_type = "highshelf"
```

The `[eq]` block is applied at boot. If you set `[[eq.bands]]` here (or set
`enabled = false`), they take precedence over the `[audio]` `eq_boot_preset`
convenience. Dashboard EQ changes apply immediately but are runtime-only: they
are not written back to this file, so edit `[eq]` here to make a custom EQ
persist across reboots.

---

### `[drc]`

Single-band dynamic range compressor. The dashboard exposes one set of
threshold/ratio/attack/release controls.

| Field        | Type            | Default | Description |
|--------------|-----------------|---------|-------------|
| `enabled`    | bool            | `false` | Enable/disable DRC processing. |
| `bands`      | array of tables | `[]`    | Compressor settings. Provide one entry; it is applied as the single-band compressor (see below). |
| `low_mid_hz` | u16             | `200`   | Reserved. Persisted but not used by the single-band engine. |
| `mid_high_hz`| u16             | `2000`  | Reserved. Persisted but not used by the single-band engine. |

The compressor is single-band: only the middle band's settings reach the audio
path. The `low_mid_hz`/`mid_high_hz` crossover frequencies and any low/high band
entries are kept for wire and config compatibility and as scaffolding for a
possible future multiband engine, but they have no audible effect today.

Provide one entry in `[[drc.bands]]` (the single-band compressor). If you give
several, the engine applies the second:

| Field          | Type | Default | Description |
|----------------|------|---------|-------------|
| `threshold_db` | i8   | `-20`   | Compression threshold in dB (negative = below 0 dBFS). |
| `ratio_x10`    | u8   | `10`    | Compression ratio times 10. `10` = 1.0:1 (no compression), `40` = 4.0:1. |
| `attack_ms`    | u16  | `10`    | Attack time in milliseconds. |
| `release_ms`   | u16  | `200`   | Release time in milliseconds. |

The `[drc]` block is applied at boot, so edits here take effect on startup.
Dashboard DRC changes apply immediately but are runtime-only: they are not
written back to this file, so set `[drc]` here to make a compressor persist
across reboots.

---

### `[spotify]`

Spotify Connect through Spotify's own player. See [Spotify](spotify.md) for how to set it up.

| Field                      | Type           | Default   | Description |
|----------------------------|----------------|-----------|-------------|
| `enabled`                  | bool           | `true`    | Load and run Spotify's player once a key has been entered. |
| `loudness`                 | string         | `"auto"`  | Evens out quiet and loud songs: `"off"`, `"quiet"`, `"normal"`, `"loud"`, or `"auto"` for what Spotify suggests. |

Switching it on or off takes effect at once, a different loudness once the music has stopped. The key isn't in this file:
the dashboard hands it over, and it is kept with the login in `/lsync/encore/spotify/`. Settings
of earlier versions, such as `bitrate`, are ignored. Quality is set in the Spotify app.

---

### `[sendspin]`

The player for Music Assistant. See [Music Assistant](sendspin.md) for how to set it up.

| Field             | Type   | Default | Description |
|-------------------|--------|---------|-------------|
| `enabled`         | bool   | `false` | Announce the speaker to Music Assistant and let it play here. |
| `port`            | u16    | `8928`  | Where Music Assistant connects to. |
| `unpaired_access` | bool   | `false` | Allow it without pairing. Nothing plays without this, because pairing isn't there yet. |
| `output_delay_ms` | u32    | `0`     | How much earlier to play than asked for, up to `5000`. The dashboard and Music Assistant change it, too. |
| `last_server`     | string | none    | Which server has played here last. Encore sets it by itself. |

Everything takes effect at once, a different port or name of the speaker once the music has stopped.

---

### `[bluetooth]`

Bluetooth A2DP sink (aptX HD, aptX, SBC). Uses raw kernel sockets.

| Field               | Type | Default | Description |
|---------------------|------|---------|-------------|
| `enabled`           | bool | `true`  | Enable Bluetooth A2DP sink. Takes effect after a restart. |
| `mesh_enabled`      | bool | `false` | Speakers in a [group](groups.md) appear as a single Bluetooth device. Takes effect immediately. |
| `latency_target_ms` | u16  | `0`     | The reserve: how far the sound is behind the phone, in milliseconds, from 40 to 400. `0` = 100. This much is kept waiting to ride out small delays of the radio. If it runs out, the speaker pauses until it is there again. After a dropout, it can be up to 250 more for a while. If you hear gaps, try more. If videos are out of sync, try less. Takes effect after a restart. |

New phones only find the speaker for two minutes after you ask for it. See
[Bluetooth](troubleshooting.md#a-phone-doesnt-find-the-speaker-over-bluetooth). An older setting,
`discoverable`, never had an effect and is ignored.

---

### `[homeassistant]`

Home Assistant integration via MQTT. See [home-assistant.md](home-assistant.md) for
setup instructions.

| Field           | Type           | Default  | Description |
|-----------------|----------------|----------|-------------|
| `enabled`       | bool           | `false`  | Enable the MQTT bridge to Home Assistant. |
| `mqtt_host`     | string or null | *unset*  | MQTT broker hostname or IP address. |
| `mqtt_port`     | u16 or null    | *unset*  | MQTT broker port (typically `1883`). |
| `mqtt_user`     | string or null | *unset*  | MQTT username for authentication. |
| `mqtt_password` | string or null | *unset*  | MQTT password for authentication. |
| `speaker_id`    | string or null | *unset*  | Own topics and entities for this speaker, needed when several share a broker. See [home-assistant.md](home-assistant.md#more-than-one-speaker). |

Home Assistant changes currently require a reboot.

---

### `[voice]`

The [voice assistant](voice-assistant.md). This section used to be called `[wyoming]`. Encore
still reads that one, and writes this one the next time it saves something. An older version of Encore
doesn't know the new one, so if you go back, set up voice there again.

| Field          | Type   | Default | Description |
|----------------|--------|---------|-------------|
| `enabled`      | bool   | `false` | The switch on the Services page. |
| `protocol`     | string | `"esphome"` | How it talks to Home Assistant: `"esphome"` or `"wyoming"`. If the section is there without this line, it is `"wyoming"`, because that was the only one at first. |
| `allowed_ip`   | string | `""`    | IPv4 address of your Home Assistant, the only one that may connect. Host names are not accepted. With ESPHome, it may be empty. |
| `port`         | u16    | `10700` | Where Home Assistant connects with Wyoming, |
| `esphome_port` | u16    | `6053`  | and with ESPHome. |
| `only_speech`  | bool   | `true`  | While Home Assistant waits for the wake word, it only gets sound when somebody speaks. |
| `classic_ring` | bool   | `false` | Encore's own ring animations instead of Harman's. |

Only one of the ports is open, and only while `enabled` is `true`. Wyoming needs a valid address in
`allowed_ip`, and ESPHome needs a key. This file isn't enough for either: somebody has to [confirm the
address, or a new key,](voice-assistant.md#setting-it-up) with the button on the speaker. If there is something in `allowed_ip` that isn't a valid
address, the port stays closed as well. Changes in the
dashboard take effect at once, edits to the file after a restart.

---

### `[network]`

WiFi client and access point configuration.

| Field           | Type           | Default | Description |
|-----------------|----------------|---------|-------------|
| `wifi_ssid`     | string or null | *unset* | WiFi network name to connect to. |
| `wifi_password` | string or null | *unset* | WiFi network password (WPA2). |
| `ap_ssid`       | string or null | *auto*  | Override the AP SSID, with 1 to 32 bytes. Defaults to `Invoke-XXXX` (last 4 hex of WiFi MAC). |
| `ap_password`   | string or null | `"ridiculous"` | Override the AP password, with 8 to 63 characters. If it doesn't fit, the default counts, and the log says so. |
| `allowed_hosts` | array of strings | `[]`  | Extra host names the dashboard may be opened under, each a full name such as `"speaker.example.com"`. IP addresses, `.local` and the usual home network names always work. Changes saved from the dashboard or the API take effect immediately. See [troubleshooting](troubleshooting.md#this-speaker-doesnt-answer-to-the-name-you-used). |

When `wifi_ssid` is unset, the device stays in AP mode (SSID `Invoke-XXXX` where XXXX
is derived from the WiFi MAC, password `ridiculous`). When WiFi credentials are set, the device connects to WiFi on boot. Once
connected, it switches its own AP off and brings it back if the WiFi connection is lost.

Some network changes currently require a reboot.

---

### `[vpn]`

WireGuard VPN via userspace boringtun (TUN interface). **It can't start on a speaker yet:** it
insists on a firewall rule (NAT) that the stock kernel doesn't support.

| Field                  | Type           | Default | Description |
|------------------------|----------------|---------|-------------|
| `enabled`              | bool           | `false` | Enable the WireGuard tunnel. |
| `private_key`          | string or null | *unset* | WireGuard private key (base64). Generate with `wg genkey`. |
| `address`              | string or null | *unset* | Tunnel interface address in CIDR notation (e.g. `"10.0.0.2/24"`). |
| `peer_public_key`      | string or null | *unset* | Peer's public key (base64). |
| `peer_preshared_key`   | string or null | *unset* | Optional pre-shared key for additional security (base64). |
| `peer_endpoint`        | string or null | *unset* | Peer endpoint as `"host:port"` (e.g. `"vpn.example.com:51820"`). |
| `peer_allowed_ips`     | string or null | *unset* | Allowed IPs for the tunnel (e.g. `"0.0.0.0/0"` for full tunnel, `"10.0.0.0/24"` for split). |
| `persistent_keepalive` | u16            | `25`    | Keepalive interval in seconds. `0` = disabled. |

VPN changes currently require a reboot.

---

### `[group]`

Multi-speaker synchronization. Groups Encore devices on the local network for
synchronized audio playback.

| Field        | Type           | Default     | Description |
|--------------|----------------|-------------|-------------|
| `enabled`    | bool           | `false`     | Enable multi-speaker group sync. |
| `group_name` | string         | `"Home"`    | Name of the speaker group. All devices with the same group name sync together. |
| `channel`    | string         | `"stereo"` | Channel assignment: `"stereo"`, `"left"`, or `"right"`. |
| `peer_id`    | string or null | *unset*     | Unique peer identifier (UUID v4). Auto-generated on first boot -- do not edit manually. |
| `peers`      | string[]       | `[]`        | IP addresses of other speakers, without a port, for networks where mDNS doesn't reach. |
| `party_mode` | bool           | `false`     | Accept audio streams from any group name, not just the configured one. |

Changes in this file take effect after a reboot. On the dashboard's Groups page, group mode,
party mode, the name, and the channel change at once and are saved. Addresses that you add to `peers`
there are saved, too, but only used after a restart.

---

### `[sense]`

Uses the microphone level to tell whether the room is quiet, active, or loud. The result goes to
Home Assistant over MQTT, so `[homeassistant]` must be set up too. Only the level is sent, no sound.

| Field              | Type   | Default  | Description |
|--------------------|--------|----------|-------------|
| `enabled`          | bool   | `false`  | Turn the feature on. |
| `activity_db`      | f32    | `12.0`   | How far above the background noise counts as activity, in dB. |
| `attack_frames`    | u32    | `6`      | How many loud readings in a row it takes. |
| `quiet_timeout_s`  | u32    | `30`     | Seconds of quiet before the room counts as quiet again. |
| `loud_ratio`       | f32    | `8.0`    | How sharp a sound must be to count as a loud event. Higher means fewer events. |
| `playback_tail_ms` | u32    | `800`    | How long the microphone is ignored after playback stops, in milliseconds. |
| `led_feedback`     | bool   | `false`  | Show activity on the LED ring. |

The topics are listed in [home-assistant.md](home-assistant.md#mqtt-topics). Changes take effect
after a reboot.

---

## Related Documentation

- [architecture.md](architecture.md) -- subsystem overview, boot process, and system design
- [home-assistant.md](home-assistant.md) -- MQTT broker setup and Home Assistant integration guide
- [build-guide.md](build-guide.md) -- building firmware and deploying to the device
- [troubleshooting.md](troubleshooting.md) -- common issues and recovery procedures
