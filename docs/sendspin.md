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
your LAN, add the following to `/lsync/encore/config.toml` and restart Encore (or use
the Web Dashboard once installed):

```toml
[sendspin]
enabled = true
port = 8928
unpaired_access = true
output_delay_ms = 0
```

Then:

1. Ensure your Invoke is on the same WiFi network/VLAN as your Music Assistant server.
2. Open Music Assistant — the Invoke appears automatically as a Sendspin player under
   its configured device name.
3. Select the Invoke in Music Assistant and start playing.

## Hardware & Subsystem Behavior

- **Volume & Mute:** Volume syncs bidirectionally between Music Assistant and the
  Invoke's physical volume ring. Sendspin mute is tracked independently of the volume
  level per the RC1 specification.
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

| Field             | Type | Default | Description |
|-------------------|------|---------|-------------|
| `enabled`         | bool | `false` | Enable the Sendspin listener and `_sendspin._tcp` mDNS service. |
| `port`            | u16  | `8928`  | TCP port for the `/sendspin` WebSocket listener. |
| `unpaired_access` | bool | `false` | Allow Music Assistant servers to connect without pairing (Sentinel PSK). |
| `output_delay_ms` | u16  | `0`     | Output sync delay offset in milliseconds (`0–5000`), persisted when adjusted from Music Assistant or the API. |

## Troubleshooting

- Check Sendspin logs on the speaker:
  ```sh
  grep -i sendspin /lsync/encore/encore.log | tail -n 50
  ```
- Confirm both `enabled = true` and `unpaired_access = true` are set in `[sendspin]`
  for unpaired Music Assistant servers.
- Ensure your Invoke and Music Assistant server are on the same LAN/VLAN so mDNS
  (`_sendspin._tcp.local.`) discovery can reach the speaker.
- If grouped speakers sound slightly out of phase with other brands of Sendspin players,
  adjust `output_delay_ms` in `/lsync/encore/config.toml` or Music Assistant's player
  settings.
