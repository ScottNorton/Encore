# Architecture

## Overview

Flashing a constructed "83 image" via U-boot replaces all vendor services with **Encore** — a single statically-linked Rust binary that manages the device.

Stock vendor components (kernel, bootloader, init, WiFi drivers) are preserved, for now.

## Boot Sequence

```
Power on
  → Bootloader (Marvell, NAND partition 0)
  → Kernel 3.8.13 (encrypted, NAND partition 2)
  → init.rc (Android-style init, stock)
    → /sbin/mount_partition.sh  — OUR MAIN ENTRY POINT
      → i2c_mute                  (mute the amplifier)
      → mount /factory_setting and /lsync (persistent storage)
      → ssh_access.sh             (this speaker's own SSH password and host key)
      → wpa_supplicant_setup.sh & (backgrounded — loads the WiFi driver)
      → auto_wifi_firewall.sh &   (backgrounded — waits for WiFi, sets DNS, runs S01firewall)
      → usb_gadget.sh &           (backgrounded — USB RNDIS gadget: usb0 at 10.55.55.1)
      → usb_ssh &                 (backgrounded — SSH over the USB cable, port 2222)
      → put a staged update in place
      → encore_supervisor.sh &    (backgrounded — watchdog + crash monitor + Encore launch)
    → Dropbear (SSH, port 22)
    → startup.sh (stock — launches servicemanager, LibreEnv, LibreManager, yani_service)
    → run-podium.sh (our no-op stub — satisfies init.rc service entry)
```

The image also contains `S00audiomute` and `S02bootlog` in `/etc/init.d/`. `init.rc` doesn't start
them, and neither does any script in this repository, so they may never run.

### Why Keep Stock Services?

`servicemanager` is critical — it provides the binder IPC that `wpa_supplicant` and `dhcpcd` use. Removing it breaks WiFi. Other stock services (`LibreEnv`, `LibreManager`, `yani_service`) are harmless behind the firewall and may have undocumented dependencies.

`run-podium.sh` is replaced with a no-op (`exec sleep 999999`) to satisfy init.rc's service entry without actually starting the Harman service orchestrator.

## Encore Subsystems

Encore is a single binary that handles all device functionality. Each subsystem implements an async `Subsystem` trait and runs in a task of its own (`manager.rs`). One that crashes is started again after a second. A vital one is started again each time, up to 255 times. The others are given up after three crashes and shown as `Degraded` on the Health page, until somebody presses **Restart** there. Bluetooth, the music services, voice, Home Assistant, and the room sensor have that button. A music service also tries again when its switch is used.

| Subsystem | Purpose | Vital |
|-----------|---------|-------|
| `mcu/` | I2C hardware: MCU (0x36), IO Expander (0x20), DAC (0x4C), DSP SPI upload. Drivers that `audio/` and `led.rs` use, not a task of its own | – |
| `audio/` | Direct ALSA PCM (48kHz S32_LE), lock-free mixer, resampler | yes |
| `network/` | wpa_supplicant control, firewall, AP mode, mDNS (`encore.local`), DNS management, RPS | yes |
| `web/` | Axum HTTPS server, REST API, WebSocket, embedded WASM dashboard | yes |
| `watchdog.rs` | SoC `/dev/watchdog` (10s pet) — MCU has no watchdog | yes |
| `plugin/` | The socket every music service plugs into: whose turn it is, orders, what the dashboard shows ([details](plugins.md)). `services` on the Health page | yes |
| `spotify/` | Plugin: downloads Spotify's player into RAM, runs it in a sandbox, plays its sound ([details](spotify.md)) | no |
| `sendspin/` | Plugin: lets Music Assistant play here, in time with other speakers ([details](sendspin.md)) | no |
| `bluetooth/` | A2DP sink (aptX HD + aptX + SBC), raw kernel sockets (no BlueZ). Uses the same socket | no |
| `wyoming/` | Wyoming voice satellite (TCP port 10700) | no |
| `homeassistant.rs` | MQTT bridge via rumqttc | no |
| `vpn/` | WireGuard via boringtun (userspace TUN) | no |
| `led.rs`, `lights.rs` | LED ring (13 LEDs, 30fps), the front light and the one at the Bluetooth button, buttons and volume ring | no |
| `ssh/` | This speaker's own SSH password and host key ([below](#ssh-access)). Runs once at the start and when asked | – |
| `group/` | Multi-speaker sync: mDNS discovery, leader/follower, clock sync, jitter buffer | no |
| `wakeword/` | Wake word framework (pluggable detector trait, stub currently). A plain task, not a subsystem | – |
| `sense.rs` | Optional: watches the microphone level and reports quiet, activity, and loud sounds over MQTT | no |

### Hardware Constraints

The Marvell 88W8887 wireless module (inside a Libre Wireless LS9AD combo module) is a **single-radio chip** shared between WiFi station (STA) mode and the access point (AP). This creates a fundamental constraint:

- **Band conflict**: If the WiFi STA connects on 5 GHz, the 2.4 GHz AP dies after approximately 35 seconds. The radio cannot simultaneously operate on two different frequency bands.
- **Auto band matching**: Encore, and the recovery script `start_ap.sh`, detect which band the STA is connected on and start the AP on the same frequency range. If WiFi is on 5 GHz, the AP also uses 5 GHz (same channel range), avoiding the cross-band conflict.
- **When the AP is up**: Encore runs it when there is no WiFi connection (first boot, no saved network, or the connection is lost), on 2.4 GHz so every client can join. Once the speaker is on your WiFi, Encore switches the AP off. `start_ap.sh` brings it up in safe mode, when Encore isn't running.
- **Practical impact**: Clients that only support 2.4 GHz cannot reach an AP that runs next to a 5 GHz WiFi connection.

### USB Network Gadget

Alongside WiFi and the AP, the device brings up a USB RNDIS network gadget at boot. `mount_partition.sh` backgrounds `rootfs/sbin/usb_gadget.sh`, which creates the `usb0` interface at 10.55.55.1 and runs a small DHCP server on that link (pool 10.55.55.10-50). Plugging a USB cable from the speaker's USB Mini-B port into a computer makes the speaker appear as a USB network adapter; on Windows it binds the built-in RNDIS driver automatically. The gadget advertises no gateway and no DNS, so plugging in does not disturb the computer's existing internet connection.

Because it does not depend on the WiFi radio and comes up automatically, the gadget gives WiFi-independent access to SSH (`root@10.55.55.1`, port 2222) and the dashboard (`http://10.55.55.1/`), and doubles as a recovery channel when WiFi or the AP is unavailable. `usb_gadget.sh` spawns `usb_gadget_monitor.sh`, which restarts the gadget if the link drops.

This relies on patched `g_ether`/RNDIS kernel modules (baked into the rootfs at `/usr/lib/usbgadget/`). The Marvell `mv_udc` controller stalls multi-packet bulk transfers, so the gadget MTU is fixed at 400 bytes to keep every frame in a single USB packet. This caps throughput (measured around 7 MB/s, enough for the dashboard, SSH, and OTA uploads) but keeps the link reliable.

### Crash Recovery

The supervisor (`encore_supervisor.sh`) manages Encore's lifecycle:

1. Opens `/dev/watchdog` immediately (prevents reboot from prior crash)
2. 5-second safety delay (SSH window for emergency disable)
3. Releases watchdog to Encore (magic close)
4. Runs the primary binary: `/lsync/encore/encore` (installed by an OTA update) if there is one, otherwise the rootfs binary `/usr/bin/encore`
5. If primary crashes fast (<5 min) → quarantine it, try fallback (rootfs binary)
6. If fallback also crashes fast → **safe mode** (supervisor pets watchdog, device stays alive for AP SSH recovery)
7. If Encore runs 5+ minutes → stable run, auto-restart on exit

A staged update (`/lsync/encore/encore_next`) is put in place by `mount_partition.sh` at the next boot, before the supervisor starts. If it crashes fast, step 5 takes it out again.

Safe mode keeps the device accessible via SSH so you can upload a new binary or investigate logs.
The AP is kept active for remote access.

## Persistent Storage

| Mount Point | Filesystem | Purpose |
|-------------|-----------|---------|
| `/factory_setting` | yaffs2 | Factory calibration data (read-only in practice) |
| `/lsync` | yaffs2 | User data: config, logs, WiFi credentials, Encore binary |
| `/data` | link to `/lsync/data1` | Saved WiFi networks (`/data/wifi`) and boot logs |
| `/tmp`, `/run` | tmpfs | Script logs, uploads of the full firmware |
| `/run/encore-spotify` | tmpfs | Spotify's player with its libraries, data and cache |

Configuration: `/lsync/encore/config.toml` (TOML format, read by Encore at startup). The dashboard and the parts that change settings all save it through one place (`plugin/settings.rs`).

## Firewall

The firewall (`S01firewall` + Encore's `network/firewall.rs`) implements:
- **Outbound**: ACCEPT — needed for Spotify CDN, MQTT broker, NTP. Only new connections to other devices at home on ports 22, 80, 443, 2222, 8928 and 10700 are rejected, and to the group ports 48200 and 48201 unless they come from Encore's own ports. That keeps [Spotify's player](spotify.md#locked-in) away from other speakers. It counts for every program, so `ssh` or `wget` on the speaker can't reach other devices at home on these ports either, and an MQTT broker can't be on one of them
- **Inbound**: DROP by default, ACCEPT from LAN ranges (192.168.x.x, 10.x.x.x, 172.16-31.x.x, 169.254.x.x) and for replies to connections the speaker opened
- **DHCP and mDNS**: Always allowed (Spotify Connect discovery)

`iptables` is part of the stock rootfs, and the rules have been checked on a real speaker. The stock kernel has no `conntrack` module, so Encore uses the older `state` module to let replies in. If one of the LAN rules can't be set, Encore leaves inbound traffic open instead of locking you out, and writes a warning to the log.

The firewall only keeps out connections from outside your network. Every device on your own network can reach the dashboard.

## REST API

The web subsystem exposes a REST API on HTTPS port 443. Port 80 serves the same
routes only to peers on the AP subnet (192.168.43.0/24) or the USB RNDIS link
(10.55.55.0/24), where a self-signed cert would strand the browser; every other
client gets `/ca.crt` plus a 308 redirect to HTTPS, so the API never runs in
cleartext on the LAN. The API has no authentication, so browser requests from
origins other than the device itself, the desktop app, or localhost are
rejected, and CORS is limited to that same allowlist.

Both servers also check the `Host` header of every request and only answer to names
that can belong to the speaker: IP addresses, `localhost`, `tauri.localhost`, names
without a dot, names ending in `.local`, `.lan`, `.home`, `.home.arpa`, `.internal` or
`.fritz.box`, and the names in the `allowed_hosts` setting. Anything else gets a 403 that says to use
the IP address. On the setup Wi-Fi, where every name leads to the speaker, pages opened
under another name are redirected to `http://192.168.43.1/` instead. See
[troubleshooting.md](troubleshooting.md#this-speaker-doesnt-answer-to-the-name-you-used)
for networks with an unusual name.

| Endpoint | Method | Purpose |
|----------|--------|---------|
| `/api/system` | GET | System metrics (uptime, CPU, memory, firmware version) |
| `/api/config` | GET | Read config file (passwords and VPN keys are redacted) |
| `/api/config` | POST | Save config file (absent or blank secrets keep their stored value) |
| `/api/logs` | GET | Log history as JSON array |
| `/api/ssh` | GET | Who can log in over SSH, and whether a change is waiting for the button |
| `/api/ssh/password` | POST | Ask to set the root password (made after a long press of the Bluetooth button) |
| `/api/ssh/close` | POST | Ask to remove the password and close SSH (same button press) |
| `/api/ssh/progress`, `/api/ssh/cancel` | POST | Follow or cancel a request, by the id it returned |
| `/api/crashes` | GET | All crash reports |
| `/api/crashes/{subsystem}` | GET | Last crash for a subsystem |
| `/api/wifi/scan` | GET | Trigger WiFi scan |
| `/api/update` | POST | Upload Encore binary (staged to `/lsync/encore/encore_next`) |
| `/api/firmware/flash` | POST | Upload SquashFS rootfs and flash to NAND |
| `/api/reboot` | POST | Sync filesystems and reboot |
| `/api/factory-reset` | POST | Delete the settings and the saved WiFi network, then reboot into setup mode |
| `/api/setup` | GET | Check setup mode status |
| `/api/setup/complete` | POST | Finalize first-boot setup |
| `/api/services/{id}` | POST | Change a setting of a service, or switch it on or off. See [plugins.md](plugins.md) |
| `/api/services/{id}/cover` | GET | The cover of what a service plays, if the service got the picture itself |
| `/api/spotify` | POST, DELETE | Set Spotify up with a key, or remove it. See [spotify.md](spotify.md) |
| `/ca.crt` | GET | Download TLS CA certificate |
| `/ws` | GET | WebSocket upgrade for real-time telemetry |

Debug endpoints are available under `/api/debug/` — see [troubleshooting.md](troubleshooting.md).

### SSH access

The rootfs is read-only and the same on every speaker, so a speaker's own SSH password hash and host key live in `/lsync/encore/ssh/` (root only). `ssh_access.sh` mounts them over `/etc/shadow` and `/etc/rsa_host_key` at boot, before init starts Dropbear. Dropbear reads the shadow file at every login, so a change from the dashboard counts immediately; the host key counts from the next restart.

| `/lsync/encore/ssh/root.hash` | Who can log in |
|---|---|
| a SHA-512 crypt hash | whoever knows this speaker's password |
| `closed` | nobody (new speakers, and after removing the password) |
| damaged | nobody |
| missing, on a speaker that already ran Encore | whoever knows the old shared password |

Over the USB cable, `usb_ssh` (`encore-firmware/src/bin/usb_ssh.rs`) answers on port 2222, always with the default password and without needing Encore. Its socket is bound to the `usb0` device, because Linux would also answer for 10.55.55.1 when a packet comes in over WiFi. It starts Dropbear for each connection in a mount namespace with its own `/etc/shadow`, so port 22 isn't affected. The shell itself runs in the normal namespace again.

The API has no login, so a request alone changes nothing. It waits up to 60 seconds for a long press of the Bluetooth button, which only the loop in `led.rs` reports, straight from the button controller. One request can wait at a time, others are refused, and there is a 10-second pause after each. While one waits, the `/api/debug/` tools are off, because they can talk to that controller, and once they have changed something, requests are refused until the next restart.

## WebSocket Protocol

The WebSocket at `/ws` carries bidirectional messages:

- **ServerMsg** (firmware → dashboard): system status, subsystem health, audio levels,
  spectrum/waveform data, music services and what they play, Bluetooth events, LED state, crash reports,
  EQ/DRC state, DSP info, group sync status, boot mode, WiFi connect results,
  time sync status, network info with signal quality
- **ClientMsg** (dashboard → firmware): volume control, orders for whatever plays, Bluetooth
  management, LED animations, WiFi config, EQ/DRC parameters, DAC register access, DSP messages,
  speaker group settings, group channel assignment, debug mode, subsystem restart

Messages use JSON encoding. See `encore-common/src/protocol.rs` for the complete
type definitions.

## WASM Dashboard

The web dashboard is a single-page WASM application (`encore-wasm` crate) embedded in the Encore binary via `rust-embed`. It provides:

- 5 pages: Stage, Sound, Lights, Groups, Settings. Setup is a separate full-screen mode (hides the navigation) shown on first boot.
- Settings holds Network, Devices (Bluetooth), Services (the music services, voice, and Home Assistant), and System. System holds Status, Health, Logs, Crash log, Firmware update, Reboot, About, Appearance, and Advanced (the full configuration editor).
- Canvas 2D graphics: LED ring visualization, VU meter, EQ curve, sparkline, knob
- Real-time telemetry via WebSocket (`/ws`)
- PWA with offline support

## Wake Word Framework

Encore includes a pluggable wake word detection framework in `wakeword/`. It runs continuously on microphone input and is meant to start a voice session when a wake word is detected. It isn't finished: see [what is missing](#implementing-a-custom-engine).

### WakeWordDetector Trait

The detection engine is abstracted behind a `WakeWordDetector` trait that accepts 16 kHz mono S16 (signed 16-bit) audio samples and returns an optional detection result.

The current implementation uses a **stub detector** that always returns `None` -- it never triggers. This allows the framework to compile and run without pulling in a real inference engine.

### Voice Session State Machine

When a wake word is detected, Encore transitions through three states:

```
Idle  -->  Active  -->  Responding  -->  Idle
       detect      STT complete      TTS complete
```

- **Idle**: Microphone audio flows to the wake word detector. LED ring is in its normal state.
- **Active**: Wake word detected here or by Home Assistant. Encore asks for the listening animation (`L_101_c_listening`, which Harman's last firmware [doesn't have](mcu-reference.md#animation-files)).
- **Responding**: The answer from Home Assistant plays through the speaker. Once playback completes, the session returns to Idle. Active and Responding both end after 30 seconds without news.

### Implementing a Custom Engine

To add a real wake word engine:

1. Implement the `WakeWordDetector` trait in a new module under `wakeword/`.
2. The `feed` method receives a slice of `i16` samples (16 kHz, mono) and returns `Option<Detection>`: the name of the wake word, and how many samples ago it started. `reset` clears the engine's state after a session.
3. Put the new detector in place of `StubDetector` in `main.rs`.
4. Connect a detection to the voice pipeline. So far it only changes the state above and the LED ring: nothing receives the `VoiceEvent`s yet, and the Wyoming satellite isn't told.
5. The engine should be lightweight enough to run continuously on a single Cortex-A7 core alongside all other subsystems.

### Potential Engines

- **openWakeWord (ONNX)**: Pre-trained ONNX models for common wake words. Could be integrated via the `ort` (ONNX Runtime) crate. Models are small (~2 MB) and run efficiently on ARM.
- **Porcupine**: Picovoice's wake word engine has ARM support but requires a license key.
- **Custom trained**: Record samples on the Invoke's own microphone array and train a small model for best accuracy with the specific hardware acoustics.

## Multi-Speaker Group Sync

The `group/` subsystem enables synchronized audio playback across multiple Encore speakers on the same network. Speakers discover each other via mDNS, elect a leader, and stream audio from leader to followers with clock-synchronized playback.

### Discovery

Speakers advertise and browse for `_encore-group._tcp.local.` mDNS services. TXT records carry the peer ID, group name, and channel assignment. The mDNS responder parses response packets for PTR, SRV, TXT, and A/AAAA records, with DNS name compression (0xC0 pointer) support. Active PTR queries are sent every 30 seconds. Speakers filter out their own advertisements.

For cross-subnet discovery (where mDNS doesn't reach), static bootstrap peers can be listed in `config.toml` under `[group] peers = ["192.168.2.50", ...]` (IP addresses only, no port). These are reconnected automatically using a gossip protocol that propagates peer lists.

### Leader Election

When audio starts playing on a speaker, it triggers a leader election. A speaker that is playing something always beats one that isn't. Between speakers that are both playing, the one with the lowest network latency to its peers wins. Uptime and stability bonuses prevent unnecessary failover. Elections have a cooldown period to avoid rapid re-elections. Every music service triggers elections, except for Music Assistant, which keeps its speakers together by itself. The assistant's voice does not.

### Audio Streaming

The leader captures audio from the mixer and sends it as `AudioChunk` packets (144 stereo frames, 3 ms per chunk, 48kHz S32_LE) to all followers via UDP port 48201. Control messages use TCP port 48200. Followers use a jitter buffer with channel routing (stereo, left-only, or right-only). On packet loss the follower fills the gap with exact-length silence so the beat never slips, and chunks are de-duplicated and stale ones rejected. The clocks are matched over UDP, and also through the time counter of the WiFi access point when both speakers can read it. If playback drifts by more than a few milliseconds, the follower drops or repeats single frames to catch up. A relay tree is present in the wire protocol but inactive in v1: the leader does not currently compute or send relay assignments.

### Limitations

- **No WiFi Direct / P2P**: The Marvell 88W8887 is a single-radio chip. WiFi Direct requires simultaneous STA + P2P group owner operation on the same radio, which this hardware does not support. All group communication uses the existing WiFi network infrastructure.
- **Same-subnet only for auto-discovery**: mDNS is link-local. Cross-subnet groups require manual bootstrap peer configuration.
- **Single-radio band constraint**: If speakers are on different WiFi bands (2.4 GHz vs 5 GHz), they cannot discover each other via mDNS. All grouped speakers should be on the same WiFi network and band.

See [config-reference.md](config-reference.md) for the full configuration schema.
