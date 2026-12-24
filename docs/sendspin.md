# Music Assistant (Sendspin)

Encore implements a native [Sendspin](https://www.sendspin-audio.com/) RC1 audio player
for [Music Assistant](https://www.music-assistant.io/) (Music Assistant 2.10+ and newer).
Once enabled, your Invoke is discovered automatically on the LAN and accepts
server-initiated encrypted WebSocket connections for synchronized multi-room audio.

## How It Works

- **Discovery:** Advertises `_sendspin._tcp.local.` via mDNS with TXT records
  `path=/sendspin` and `name=<device name>` (default TCP port `8928`).
- **Transport & Encryption:** Server-initiated incoming WebSocket listener at
  `ws://<device-ip>:8928/sendspin` (no outbound server URL connections). Connections use
  Sendspin RC1 end-to-end `Noise_KKpsk2_25519_ChaChaPoly_SHA256` encryption with a
  persistent Curve25519 device identity stored at `/lsync/encore/sendspin_key` (`0600`
  permissions). WebSocket upgrades carrying a browser `Origin` header are rejected
  (`403 Forbidden`), and WebSocket frames/messages are capped at 64 KiB.
- **Opt-In & Guest Access:** Both `enabled` and `unpaired_access` default to `false`.
  When `unpaired_access = true`, Music Assistant servers on your LAN can connect using
  the Sendspin Sentinel PSK without manual pairing. Turning `unpaired_access` off
  immediately disconnects active unpaired guest sessions.
- **Audio & Clock Sync:** Supports uncompressed PCM only (`48 kHz` and `44.1 kHz`,
  `16-bit` and `24-bit`, stereo and mono), validated strictly against the advertised
  format list and synchronized to the server clock with a 2D Kalman filter and smooth
  adaptive resampling (ASRC) for drift correction.
- **Roles:** Advertises `player@v1`, `controller@v1`, `metadata@v1`, and `artwork@v1`.
  Album artwork is received exclusively inside the encrypted `artwork@v1` binary channel
  (up to 512×512 JPEG/PNG, magic-byte validated, served in-memory at
  `/api/sendspin/artwork` with `X-Content-Type-Options: nosniff`). Encore does not fetch
  external `artwork_url` links.

## Setup

Sendspin is **off by default**. To enable it for an unpaired Music Assistant server on
your LAN:

1. Open **Settings › Integrations** (or **Settings › System › Advanced**) and enable
   both **Enabled** and **Allow Unpaired Access**, then click **Save** (or set both in
   `/lsync/encore/config.toml`).
2. Ensure your Invoke is on the same WiFi network/VLAN as your Music Assistant server.
3. Open Music Assistant — the Invoke appears automatically as a Sendspin player under
   its configured device name.
4. Select the Invoke in Music Assistant and start playing.

## Web Dashboard

Sendspin is integrated across the Encore web dashboard:

- **Stage (Source Tuner & Now-Playing Card):**
  - **Sendspin** appears on the Stage Source Tuner alongside Spotify, Bluetooth, and Voice.
    Active Music Assistant playback automatically focuses the Sendspin card and glides the
    tuner needle; when idle, Stage stays on Spotify unless you tap **Sendspin** on the
    Source Tuner (or Spotify is disabled).
  - Displays encrypted in-band album artwork (`artwork@v1`), track title, artist, album,
    live progress/seek bar, full transport controls (shuffle, previous, play/pause, next,
    repeat), volume slider, independent mute toggle, active PCM format badge, and clock
    sync status.
  - Includes a collapsible **Sendspin settings** drawer for live **Output sync delay**
    adjustment. Applying a sync delay keeps the dashboard's in-memory config in sync so
    subsequent saves do not overwrite it.
- **Mini Now-Playing Bar:** Displays the active Music Assistant track and play/pause
  control from any dashboard tab.
- **Settings › Integrations & Settings › System › Advanced:**
  - Toggle Sendspin on/off, toggle **Allow Unpaired Access**, change the **Listen Port**,
    or set **Output Sync Delay (ms)**.
  - Changes apply live without rebooting — disabling Sendspin closes active sessions,
    stops the listener, and withdraws the `_sendspin._tcp` mDNS advertisement immediately.
    Disabling **Allow Unpaired Access** immediately disconnects active unpaired guest
    sessions.

## Hardware & Subsystem Behavior

- **Volume & Mute:** Volume syncs bidirectionally between Music Assistant, the Invoke's
  physical volume ring, and the web dashboard. Sendspin mute is tracked independently of
  the volume level per the RC1 specification.
- **Top Touch Surface:** Short-tapping the top touch surface routes play/pause
  exclusively to whichever source is active (or last played when idle), never sending
  to both Sendspin and Spotify at once.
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
enabled = false
port = 8928
unpaired_access = false
output_delay_ms = 0
```

| Field             | Type | Default | Description |
|-------------------|------|---------|-------------|
| `enabled`         | bool | `false` | Enable the Sendspin listener and `_sendspin._tcp` mDNS service. |
| `port`            | u16  | `8928`  | TCP port for the `/sendspin` WebSocket listener. |
| `unpaired_access` | bool | `false` | Allow Music Assistant servers to connect without pairing (Sentinel PSK). |
| `output_delay_ms` | u16  | `0`     | Output sync delay offset in milliseconds (`0–5000`), persisted when adjusted from Music Assistant or the dashboard. |

## Troubleshooting

- Check Sendspin logs on the speaker:
  ```sh
  grep -i sendspin /lsync/encore/encore.log | tail -n 50
  ```
- Confirm both **Enabled** and **Allow Unpaired Access** are turned on in
  **Settings › Integrations** (or `[sendspin]` in `/lsync/encore/config.toml`) for
  unpaired Music Assistant servers.
- Confirm the `sendspin` subsystem shows `Running` in **Settings › System › Health**.
- Ensure your Invoke and Music Assistant server are on the same LAN/VLAN so mDNS
  (`_sendspin._tcp.local.`) discovery can reach the speaker.
- If grouped speakers sound slightly out of phase with other brands of Sendspin players,
  adjust **Output sync delay** in the Stage **Sendspin settings** drawer or in Music
  Assistant's player settings.
