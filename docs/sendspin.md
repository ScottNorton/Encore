# Music Assistant (Sendspin)

Encore implements a native [Sendspin](https://www.sendspin-audio.com/) RC1 audio player
for [Music Assistant](https://www.music-assistant.io/) (Music Assistant 2.10+ and newer).
Once your Invoke is on the same network as Music Assistant, it is discovered automatically
and streams synchronized multi-room audio over an encrypted WebSocket connection.

## How It Works

- **Discovery:** Encore advertises `_sendspin._tcp.local.` via mDNS with TXT records
  `path=/sendspin` and `name=<device name>` (default TCP port `8928`).
- **Transport & Encryption:** Server-initiated WebSocket listener at `ws://<device-ip>:8928/sendspin`.
  Connections use Sendspin RC1 end-to-end `Noise_KKpsk2_25519_ChaChaPoly_SHA256` encryption
  with a persistent Curve25519 device identity stored at `/lsync/encore/sendspin_key`.
  Upgrade requests carrying a browser `Origin` header are rejected (`403 Forbidden`).
- **Guest / Unpaired Access:** Enabled by default (`unpaired_access = true`) using the
  Sendspin Sentinel PSK so Music Assistant on your LAN can connect immediately without a
  manual pairing flow.
- **Audio & Clock Sync:** Supports uncompressed PCM at 48 kHz and 44.1 kHz (16-bit and
  24-bit, stereo and mono), synchronized to the Music Assistant server clock with a 2D
  Kalman filter and smooth adaptive resampling (ASRC) for drift correction.
- **Roles:** Advertises `player@v1`, `controller@v1`, and `metadata@v1`.

## Setup

Sendspin is enabled by default — no manual pairing or extra services are required:

1. Connect your Invoke to the same WiFi network as your Music Assistant server.
2. Open Music Assistant — the Invoke appears automatically as a Sendspin player under its
   configured device name.
3. Select the Invoke in Music Assistant and start playing.

## Web Dashboard

Sendspin is integrated across the Encore web dashboard:

- **Stage (Source Tuner & Now-Playing Card):**
  - **Sendspin** appears on the Stage Source Tuner alongside Spotify, Bluetooth, and Voice.
    Active Music Assistant playback automatically focuses the Sendspin card and glides the
    tuner needle; tapping **Sendspin** or **Spotify** when idle lets you switch between
    their Stage cards.
  - Displays album artwork (when supplied by Music Assistant), track title, artist, album,
    live progress/seek bar, full transport controls (shuffle, previous, play/pause, next,
    repeat), volume slider, independent mute toggle, active PCM format badge, and clock
    sync status.
  - Includes a collapsible **Sendspin settings** drawer for live **Output sync delay**
    adjustment (`0–500 ms`).
- **Mini Now-Playing Bar:** Displays the active Music Assistant track and play/pause
  control from any dashboard tab.
- **Settings › Integrations & Settings › System › Advanced:**
  - Toggle Sendspin on/off, toggle **Allow Unpaired Access**, change the **Listen Port**,
    or set **Output Sync Delay (ms)**.
  - Changes apply live without rebooting — disabling Sendspin closes active sessions,
    stops the listener, and withdraws the `_sendspin._tcp` mDNS advertisement immediately.

## Hardware & Subsystem Behavior

- **Volume & Mute:** Volume syncs bidirectionally between Music Assistant, the Invoke's
  physical volume ring, and the web dashboard. Sendspin mute is tracked independently of
  the volume level per the RC1 specification.
- **Top Touch Surface:** Short-tapping the top touch surface toggles play/pause on the
  active Sendspin group via `controller@v1`.
- **Voice Ducking:** Sendspin uses its own lock-free mixer slot and automatically ducks
  when Wyoming voice TTS plays.
- **Multi-Speaker Groups:** Music Assistant synchronizes multiple Sendspin players
  natively, so Sendspin playback does not trigger Encore's local group leader election.
  If the speaker is acting as a follower in an Encore local group, Sendspin reports
  `available: false` until follower mode ends.

## Configuration

See [`[sendspin]`](config-reference.md#sendspin) in `/lsync/encore/config.toml`:

```toml
[sendspin]
enabled = true
port = 8928
unpaired_access = true
output_delay_ms = 0
```

| Field             | Type | Default | Description |
|-------------------|------|---------|-------------|
| `enabled`         | bool | `true`  | Enable the Sendspin listener and `_sendspin._tcp` mDNS service. |
| `port`            | u16  | `8928`  | TCP port for the `/sendspin` WebSocket listener. |
| `unpaired_access` | bool | `true`  | Allow Music Assistant servers to connect without pairing (Sentinel PSK). |
| `output_delay_ms` | u16  | `0`     | Output sync delay offset in milliseconds (`0–5000`), persisted when adjusted from Music Assistant or the dashboard. |

## Troubleshooting

- Check Sendspin logs on the speaker:
  ```sh
  grep -i sendspin /lsync/encore/encore.log | tail -n 50
  ```
- Confirm Sendspin is enabled in **Settings › Integrations** (or **Settings › System › Health**,
  where the `sendspin` subsystem should show `Running`).
- Ensure your Invoke and Music Assistant server are on the same LAN/VLAN so mDNS
  (`_sendspin._tcp.local.`) discovery can reach the speaker.
- If grouped speakers sound slightly out of phase with other brands of Sendspin players,
  adjust **Output sync delay** in the Stage **Sendspin settings** drawer or in Music
  Assistant's player settings.
