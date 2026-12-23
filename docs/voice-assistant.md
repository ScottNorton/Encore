# Voice Satellite (ESPHome & Wyoming)

Encore turns the Harman Kardon Invoke into a Home Assistant Assist voice satellite with automatic music ducking, timers, announcements, and optional voice-reactive LED ring animations. Two mutually exclusive protocols are supported (both **off by default**):

- **ESPHome Native API (`_esphomelib._tcp`, recommended):** Full Home Assistant Assist Satellite support including `ask_question`, `start_conversation`, `continue_conversation`, announcements, timers, and early streaming TTS — protected by mandatory `Noise_NNpsk0_25519_ChaChaPoly_SHA256` encryption.
- **Wyoming Protocol (`_wyoming._tcp`, legacy/opt-in):** Simple TCP satellite protocol requiring an explicit **Allowed Home Assistant IP** before the listen port opens.

Only one protocol listens or advertises over mDNS at a time.

---

## ESPHome Voice Satellite (Recommended)

### How It Works
Encore runs an ESPHome Native API server (default TCP port `6053`) with mandatory Noise encryption and advertises `_esphomelib._tcp` over mDNS. It exposes:

- **Assist Satellite features (`0x3D`):** `VOICE_ASSISTANT | API_AUDIO | TIMERS | ANNOUNCE | START_CONVERSATION` (`SPEAKER` is intentionally off so Home Assistant serves native 48 kHz mono S16_LE PCM WAV and supports early LLM-to-TTS streaming).
- **Scoped `media_player` entity:** Named after the speaker alone, exposing `VOLUME_SET | VOLUME_MUTE | PLAY_MEDIA | STOP | MEDIA_ANNOUNCE` while intentionally omitting `PLAY`/`PAUSE`/`NEXT`/`PREVIOUS` so area-wide music commands do not collide with Sendspin or Music Assistant.
- **Preannounce fallback:** If you disable the HA `media_player` entity and Home Assistant sends a non-WAV `preannounce.mp3`, Encore plays a built-in two-note chime locally.
- **HA-side wake word + Push-to-Talk:** Home Assistant runs wake-word detection (e.g., `openWakeWord`) over API audio, keeping on-device wake words pluggable in the future. Long-press the top button or click **Push to Talk** in the dashboard to trigger listening directly.

### Setup Guide
1. Open the Encore WebUI (**Settings → Integrations → Voice Satellite**).
2. Select **ESPHome**.
3. Under **Noise Encryption Key**, click **Generate New Key** (or paste your own base64 32-byte key). The generated key is displayed **once** in a selectable field and stored owner-only (`0600`) at `/lsync/encore/esphome_key` — never in `config.toml`, logs, or WebSocket broadcasts.
4. Copy the key, toggle **Enabled** on, optionally set **Allowed Home Assistant IP** for extra defense-in-depth, and click **Save**.
5. In Home Assistant (**Settings → Devices & Services**), your Invoke appears automatically under **ESPHome** (or add it manually with the speaker IP and port `6053`).
6. When prompted for the encryption key, paste the base64 key from step 3.
7. Open the discovered device and choose your preferred Assist pipeline (with `openWakeWord`, Whisper / HA Cloud, Piper / HA Cloud).

### Security & Networking Notes
- **Port stays closed when off or unkeyed:** Encore never binds TCP `6053` unless voice is enabled with ESPHome selected and a valid non-zero 32-byte key exists.
- **SSRF-safe TTS & announcement fetching:** Incoming HTTP/HTTPS WAV URLs are pinned directly to the authenticated Home Assistant peer IP (no DNS lookups, no redirects, loopback/link-local/mismatched IPs blocked, 16 MiB cap).
- **Port 8123 / DuckDNS HTTPS:** When Home Assistant serves TTS over `https://your-host.duckdns.org:8123/...`, Encore connects directly to the authenticated HA LAN peer IP while validating TLS against `webpki-roots` using the URL hostname as SNI. If your certificate is self-signed or your router intercepts port `8123` differently, use Home Assistant's **Internal URL** over HTTP on your LAN.
- **Factory reset** deletes `/lsync/encore/esphome_key`.

---

## Wyoming Voice Satellite (Legacy / Opt-in)

1. Open **Settings → Integrations → Voice Satellite** and select **Wyoming**.
2. Set **Allowed Home Assistant IP** to your Home Assistant server's IPv4 address (required — port `10700` stays closed until this is set).
3. Toggle **Enabled** on and click **Save**.
4. In Home Assistant (**Settings → Devices & Services**), add the discovered **Wyoming Protocol** device (via `_wyoming._tcp`) or enter the speaker IP and port `10700`.

---

## Controls & Interactions

| Action | Behavior |
|---|---|
| **Say your wake word** | Ducks music, starts listening, runs your Assist pipeline, and speaks the response. |
| **Push to Talk** (top long-press or WebUI button) | Immediately starts an ASR-only turn without waiting for the wake word, then re-arms hands-free wake word afterward. |
| **Follow-up / `ask_question` / `start_conversation` / `continue_conversation`** *(ESPHome)* | Automatically re-opens the microphone with `USE_VAD` after TTS/announcement playback completes so you can reply naturally. |
| **Tap any button while speaking** | Immediately stops TTS/announcement playback, reports completion to Home Assistant, restores ducked music, and re-arms wake word. |
| **Tap any button during a timer alert** | Dismisses the looping timer chime and returns to idle. |

---

## LED Ring Styles

Encore supports two LED styles selectable in **Settings → Integrations**:

- **`"stock"` (default):** Uses the Invoke's stock `.bin` animations with automatic fallback to procedural ring animations if a file is missing.
- **`"classic"`** (also accepts legacy `"cortana"`): Voice-reactive cyan/sky-blue ring animations (`Listening`, `Thinking`, envelope-scaled `Speaking`, and `Error`) with matching live previews on the **Lights** page.

---

## Configuration

Settings can be changed live under **Settings → Integrations** (no reboot required) or edited in `/lsync/encore/config.toml`:

```toml
[voice]
enabled = false         # Off by default; never binds 6053/10700 when false
protocol = "esphome"    # "esphome" (recommended) or "wyoming"
esphome_port = 6053     # TCP listen port for ESPHome Native API
# allowed_ip = "192.168.1.50"  # Optional for ESPHome; required for Wyoming
led_style = "stock"     # "stock" or "classic" (legacy "cortana" accepted)
local_vad = true        # Gate quiet audio locally with 500 ms pre-roll & 1.5 s hangover

[wyoming]
server_port = 10700     # TCP listen port when protocol = "wyoming"
```

---

## Nuances & Known Limitations

- **Local VAD Gate (`local_vad`):** Defaults to `true`, silencing LAN mic streaming while the room is quiet (with a 500 ms pre-roll ring buffer and 1.5 s hangover). Setting `local_vad = false` **streams microphone audio continuously over your LAN** whenever Home Assistant is connected and armed for wake-word detection.
- **No voice barge-in during TTS:** Home Assistant pauses wake-word detection while TTS plays; tap any button on the Invoke (or click **Push to Talk**) to interrupt immediately.
- **Hardware mic mute:** Pressing the physical mic-mute button silences capture samples directly in the ALSA capture thread before any consumer (ESPHome, Wyoming, wake word, or mic test) sees them.
- **TTS queue cap & watchdogs:** Incoming audio queues are capped at 120 seconds (48 kHz stereo `i32`). Separate watchdogs reset stuck pipelines after 20 s (`Listening`) or 60 s (`Thinking`).
- **Sendspin / Music Assistant coexistence:** Encore's ESPHome `media_player` omits `PLAY`/`PAUSE`/`NEXT`/`PREVIOUS`, keeping music transport routed to Sendspin / Music Assistant.
