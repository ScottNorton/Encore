# Changelog

All notable changes in this fork (`Coasterfreak212/Encore`) are documented in this file.

## Versioning Scheme

This fork uses `<upstream-version>-cf.<revision>` (SemVer):

- **`<upstream-version>`** matches the base `ScottNorton/Encore` release (currently `0.1.0`).
- **`-cf.<revision>`** increments with each feature or fix merged into this fork's `main` branch (`0.1.0-cf.1`, `0.1.0-cf.2`, ...).
- The version string in [`encore/Cargo.toml`](encore/Cargo.toml) propagates automatically to startup logs, `/api/status`, Home Assistant MQTT (`sw_version`), Music Assistant / Sendspin (`software_version`), and the WebUI (Dashboard, About, and Firmware Update panels).

---
## `0.1.0-cf.17` — 2026-12-22

### Fixed
- **ESPHome wake-word & multi-turn follow-up arming:** Updated `VA_SUBSCRIBE_API_AUDIO` from `1` to `1 << 2` (`4`) to match `aioesphomeapi/model.py` (where `api.proto` lists `1`), and switched `va_subscribed` to trust `SubscribeVoiceAssistantRequest.subscribe` (matching upstream ESPHome C++). Previously, `4 & 1 == 0` left `va_subscribed` false, preventing HA-side wake word and follow-up turns from arming.
- **ESPHome Push-to-Talk transition race:** Dropped redundant stop packets before `start_stt_ptt` and added an explicit `ignore_stale_run_end` flag (set when PTT replaces an armed wake-word pipeline, cleared on `RunStart`) so a stale `RunEnd` from the cancelled wake-word run cannot send `VoiceAssistantAudio(end=true)` into the new PTT stream and trigger `stt-no-text-recognized`.

---

## `0.1.0-cf.16` — 2026-12-22

### Added
- **ESPHome Native API Voice Satellite** (`feat/esphome-voice-satellite`):
  - **Option B2 Assist Satellite:** Hand-rolled protobuf ESPHome Native API (`VOICE_ASSISTANT | API_AUDIO | TIMERS | ANNOUNCE | START_CONVERSATION`, `SPEAKER` bit off) with a scoped `media_player` (`VOLUME_SET | VOLUME_MUTE | PLAY_MEDIA | STOP | MEDIA_ANNOUNCE`, omitting `PLAY`/`PAUSE`/`NEXT`/`PREVIOUS` to coexist with Sendspin / Music Assistant). Supports HA-side wake word (openWakeWord), push-to-talk, `continue_conversation`, `ask_question`, `start_conversation`, announcements (with local two-note preannounce chime fallback for non-WAV `preannounce.mp3`), and timers.
  - **Mandatory Noise Encryption & Security:** `Noise_NNpsk0_25519_ChaChaPoly_SHA256` with an owner-only (`0600`) 32-byte PSK keystore at `/lsync/encore/esphome_key` (never in `config.toml`, never logged, never returned over `/ws` or `GET /api/config`, deleted on factory reset). Write-only `POST /api/esphome/key/generate` (display-once, `Cache-Control: no-store`) and `POST /api/esphome/key`, SSRF-safe HA-pinned HTTP/HTTPS WAV fetcher (`webpki-roots` TLS with hostname SNI for port 8123 / DuckDNS HTTPS, no DNS, no redirects, 16 MiB cap, chunked and `0xFFFFFFFF` streaming WAV support), and capture-thread hardware mic-mute silencing.
  - **Unified Voice Coordinator & Mutual Exclusion:** Single `VoiceSubsystem` toggling live between ESPHome (`_esphomelib._tcp`:`6053`, requires Noise PSK) and Wyoming (`_wyoming._tcp`:`10700`, requires `allowed_ip`). Voice is off by default, uses `local_vad = true` by default (UI/docs disclose continuous LAN mic streaming when disabled), uses neutral `"stock"` / `"classic"` LED styles (accepting legacy `"cortana"`), caps TTS buffering at 120 s, and uses separate `Listening` (20 s) and `Thinking` (60 s) watchdogs.

---

## `0.1.0-cf.15` — 2026-12-22

### Changed
- **Sendspin Review Fixes & Hardening** (`feat/sendspin`, `feat/sendspin-dashboard`):
  - **Encrypted `artwork@v1`:** Replaced the `/api/sendspin/artwork` outbound HTTP proxy with Sendspin's in-band encrypted `artwork@v1` binary channel (JPEG/PNG magic-byte validation, 512 KiB image cap, `X-Content-Type-Options: nosniff`, `Cache-Control: no-store`) and removed deprecated `artwork_url` from `MetadataState`.
  - **Strict PCM Format Validation:** Rejected stream formats outside `supported_pcm_formats()` in `on_stream_start` / `on_audio_chunk` and added a `.max(1)` guard on `skip_frames` in `tick()`.
  - **Opt-In Defaults & Guest Disconnect:** Defaulted `[sendspin]` `enabled` and `unpaired_access` to `false` (including dashboard fallbacks) and immediately disconnected active Sentinel-keyed guest sessions with `client/goodbye` (`pairing_required`) when `unpaired_access` is turned off.
  - **WebSocket & Key Hardening:** Capped incoming WebSocket frames/messages to 64 KiB (`MAX_WS_MESSAGE_BYTES`), saved/tightened `/lsync/encore/sendspin_key` to `0600` permissions on Unix, and broadcast redacted `ConfigLoaded` updates when persisting delay/enabled state.
  - **Active-Source Routing & Dashboard Sync:** Routed top Play/Pause exclusively to one music source (never both Sendspin and Spotify at once), kept Spotify on Stage when Sendspin is connected but idle, synced `state.config` when changing output sync delay from Stage or `SendspinStatus`, and refreshed `ast-ss-delay` when unfocused.

---

## `0.1.0-cf.14` — 2026-12-16

### Improved
- **Smooth Volume LED Arc** (`feat/smooth-volume-led-arc`):
  - Added 30 fps exponential glide (`display_volume`), sub-LED fractional anti-aliasing on the leading edge, and a smooth 330 ms fade-out when the volume overlay expires.

---

## `0.1.0-cf.13` — 2026-12-16

### Fixed
- **Sendspin Same-Origin Album Art Proxy** (`feat/sendspin`):
  - Added `GET /api/sendspin/artwork` in `web/api.rs` and rewrote plain `http://` Sendspin `artwork_url`s (e.g. Music Assistant's `/imageproxy/...`) to `/api/sendspin/artwork?v=<hash>`, eliminating HTTPS mixed-content blocks in both Firefox and Chrome.

---

## `0.1.0-cf.12` — 2026-12-16

### Fixed
- **Wyoming `START_CONVERSATION` Advertisement** (`feat/voice-assistant-cortana`):
  - Advertised `"supports_trigger": true` in the Wyoming satellite `info` response so Home Assistant enables `assist_satellite.ask_question`, `assist_satellite.start_conversation`, and LLM `continue_conversation` multi-turn follow-ups.

---

## `0.1.0-cf.11` — 2026-12-16

### Added
- **Wyoming Multi-Turn Follow-Up Listening** (`feat/voice-assistant-cortana`):
  - Handled Home Assistant `run-pipeline` requests with `start_stage: "asr"` (used by `continue_conversation` and `assist_satellite.ask_question`) by immediately entering `listening`, lighting `CortanaListening`, ducking music, arming the 20 s watchdog, and streaming mic audio (`audio-start`) without requiring a wake word, then re-arming the hands-free wake-word pipeline afterward.

---

## `0.1.0-cf.10` — 2026-12-16

### Added
- **Firmware Updater Target Version Display** (`feat/update-page-target-version`):
  - Scans selected `encore` ELF binaries in the browser before uploading and displays `Encore v<current> → v<target>` (or `Encore v<ver> (reinstall)`) in both the confirmation dialog and upload progress status.

### Fixed
- **Timer Alert Tap-to-Dismiss** (`feat/voice-assistant-cortana`):
  - Excluded `LedAnimation::CortanaError` (blinking timer alert) from the 5-second capacitive touch thermal guard so tapping the top dome immediately silences a ringing timer.

---

## `0.1.0-cf.9` — 2026-12-16

### Added
- **Voice Assistant Timer Audible Chime** (`feat/voice-assistant-cortana`):
  - Synthesizes a warm 3-note ascending chime (`C5 → E5 → G5`, 1.5 s loop) through the Wyoming mixer slot when `timer-finished` fires, ducking active music, stopping immediately on tap / PTT / TTS / `timer-cancelled`, and auto-stopping after 60 s if unattended.

### Fixed
- **Mute Red LED Thermal Cap** (`fix/mute-led-thermal-cap`):
  - Capped persistent looping `.bin` animations (such as `L_301_d_micoff` when the mic is muted) to **35% PWM** to prevent top-PCB heating from triggering phantom capacitive touches, with a dim red (`#400202`) fallback if `L_301_d_micoff` is not cached.
- **WebUI Health Panel & Logs Page** (`fix/webui-logs-and-health`):
  - Fixed the **Health** panel (`panels/health.rs` + `ws.rs`) so subsystem rows render immediately on mount and live-update whenever `SubsystemStatus` arrives over WebSocket.
  - Fixed the **Logs** page (`pages/logs.rs`) so it renders directly on mount, checks `resp.ok()`, only latches `HISTORY_LOADED` after a successful load (auto-retrying on transient failures), and adds a **Refresh** button next to **Clear**.

---

## `0.1.0-cf.8` — 2026-12-15

### Fixed (Backported from Upstream Community PRs)
- **Home Assistant MQTT Boot Config Loading** (`ScottNorton/Encore#22` by `@SoyG`):
  - `load_ha_config()` now reads the `[homeassistant]` section written by the WebUI (respecting `enabled = false`) with a legacy `[mqtt]` fallback, plus unit tests.
- **WebUI Firmware Update Drop-Zone & File Picker** (`ScottNorton/Encore#27` by `@sp45m`):
  - Fixed the file picker `change` listener attachment and added an app-wide drag-and-drop catch-all with uniform hit targets on the Firmware Update page.
- **Full-Image Wi-Fi Setup Script Permissions** (`ScottNorton/Encore#21` by `@SoyG`, `ScottNorton/Encore#26` by `@sp45m`):
  - Marked `wpa_supplicant_setup.sh` executable (`chmod 755`) in `build_firmware.sh` and invoked it via `/bin/sh` in `mount_partition.sh`.

---

## `0.1.0-cf.7` — 2026-12-15

### Fixed
- **Cortana LED Brightness Cap & Capacitive Touch Thermal Guard** (`feat/voice-assistant-cortana`):
  - Capped all 4 `Cortana*` LED ring animations (`CortanaListening`, `CortanaThinking`, `CortanaSpeaking`, `CortanaError`) to **45% PWM** to prevent top-PCB heating from triggering phantom capacitive touches on the Invoke dome.
  - Added a **5-second capacitive touch thermal guard** in the LED/MCU event loop that ignores `TouchShortPress` and `TouchLongPress` events while a Cortana animation is active and for 5 seconds after it ends.
- **Bluetooth `bt_connected` Flag Cleanup on AVDTP Disconnect** (`fix/bluetooth-avrcp-volume-metadata`):
  - Cleared `connected_flag` immediately on `AvdtpEvent::Disconnected` so hardware Play/Pause routing never gets stuck targeting a disconnected Bluetooth device.

---

## `0.1.0-cf.6` — 2026-12-15

### Fixed
- **Hardware Touch Debounce & Voice-Interrupt Tap Consumption** (`feat/voice-assistant-cortana`):
  - Added a 600 ms debounce on `ButtonAction::PlayPause` so a single capacitive touch on the Invoke top ring never fires rapid bursts of play/pause events.
  - Tapping to interrupt active Wyoming TTS or a timer alert now consumes the tap instead of also pausing/playing Sendspin or Bluetooth.
- **Wyoming Listening/Thinking Watchdog** (`feat/voice-assistant-cortana`):
  - Added a 20-second watchdog timeout on `listening` and `thinking` phases so a dropped Home Assistant pipeline automatically resets to `idle`, restores ducked music, clears the Cortana ring, and re-arms the wake-word pipeline.

---

## `0.1.0-cf.5` — 2026-12-15

### Added
- **Last-Source-Wins Music Source Arbitration** (`feat/music-source-arbitration`):
  - Starting playback on **Bluetooth**, **Spotify Connect**, or **Sendspin (Music Assistant)** now automatically pauses the other music sources so two sources never play over each other simultaneously.
  - **Wyoming Voice Assistant** remains unaffected and continues to duck whichever music source is active.

---

## `0.1.0-cf.4` — 2026-12-15

### Fixed
- **Exclusive Hardware Play/Pause Button Routing** (`fix/bluetooth-avrcp-volume-metadata`):
  - Tapping Play/Pause on the Invoke now routes exclusively to Sendspin when Sendspin is actively playing, else exclusively to Bluetooth when a Bluetooth source is connected, preventing Bluetooth pause taps from accidentally starting a paused Sendspin or Spotify queue.

---

## `0.1.0-cf.3` — 2026-12-15

### Added
- **Bluetooth AVRCP Volume Sync, Track Metadata, Hardware Play/Pause, & SBC-XQ** (`fix/bluetooth-avrcp-volume-metadata`):
  - Added the missing **AVRCP Controller** SDP record (`0x110E` / `0x110F`) alongside **AVRCP Target** (`0x110C`) and bumped AVRCP profile version to `1.6`.
  - Added a 1.5 s outbound AVCTP (PSM 23) fallback connector after `DeviceConnected` so volume sync and track metadata connect reliably even when the phone expects the sink to initiate AVRCP.
  - Wired the Invoke's hardware **Play/Pause** top-ring tap to toggle Bluetooth AVRCP `pause`/`play` when streaming Bluetooth.
  - Registered `EVENT_PLAYBACK_STATUS_CHANGED` to refresh track metadata and playback progress when playback starts after connection.
  - Raised advertised max SBC bitpool from `53` to `76` to enable **SBC-XQ** on supporting sources.

### Fixed
- **SDP Pattern Bounds & AVRCP Volume Sync Stability**:
  - Bounded `parse_pattern_uuids` in `encore-common/src/sdp.rs` to the declared Data Element Sequence length so trailing `ServiceSearchAttributeRequest` PDU bytes never pollute UUID searches.
  - Kept `avrcp_cur_vol` synced with local master volume and suppressed echoing `EVENT_VOLUME_CHANGED` back for the controller's own `SetAbsoluteVolume` (per AVRCP §6.13.3).
  - Used distinct AVCTP transaction labels (`6` / `7`) with a 20 ms press/release gap for passthrough commands.
  - Reset the aptX / aptX HD ADPCM decoder state after >400 ms pause/resume gaps (`AVDTP_SUSPEND` → `AVDTP_START`) to prevent audio corruption on resume.

---

## `0.1.0-cf.2` — 2026-12-14

### Added
- **Wyoming Voice Assistant & Cortana LED Ring** (`feat/voice-assistant-cortana`):
  - Full hands-free Home Assistant Assist satellite pipeline (`run-pipeline` with `start_stage: "wake"`, `end_stage: "tts"`, `restart_on_end: true`) compatible with `openWakeWord` and `microWakeWord`.
  - Automatic `_wyoming._tcp` mDNS discovery on port `10700` (live-updated when toggled in Settings).
  - Four procedural 13-LED Cortana-style ring animations (`CortanaListening`, `CortanaThinking`, voice-reactive `CortanaSpeaking { level }`, and `CortanaError`) with safe fallback to stock `.bin` animations and live preview buttons on the Lights page.
  - Automatic music ducking during listening and speaking, mic-mute red LED preservation, Push-to-Talk via hardware button or WebUI, and instant TTS interruption on button tap or Push-to-Talk.
  - Optional pure-Rust **Local VAD Gate** (RMS energy detector with 500 ms pre-roll ring buffer and 1.5 s hangover) to reduce LAN traffic when silent.
  - Live Wyoming status bar, Cortana LED toggle, Local VAD toggle, Listen Port, and Push-to-Talk button in Settings → Integrations.
  - Documentation in [`docs/voice-assistant.md`](docs/voice-assistant.md) and [`README.md`](README.md).

### Fixed
- **Wyoming TTS / `assist_satellite.announce` Reliability**:
  - Moved `read_event` into a dedicated background reader task so `tokio::select!` never cancels mid-frame reads during binary PCM payloads (`read error: read header`).
  - Added an unbounded TTS playback queue paced into `MixerSlot` with 512-sample mixer period tail padding so long TTS responses and announcements never truncate or hang before sending `played`.

---

## `0.1.0-cf.1` — 2026-12-14

Base: `ScottNorton/Encore@6b710a8` (`0.1.0`)

### Added
- **Sendspin (Music Assistant) Audio Player** (`feat/sendspin`):
  - Native Sendspin v1.0 RC1 client with mDNS discovery (`_sendspin-server._tcp.local.` / `_sendspin._tcp.local.`), Noise_XX encrypted WebSocket transport, Kalman clock sync, configurable static sync delay, and dedicated `MixerSlot` playback.
  - Stage Source Tuner station, Sendspin now-playing card with Ovation Bloom audio-reactive visualizer ring, track metadata/artwork, progress/seek bar, full transport controls, volume/mute, mini-bar, and live enable/disable in Settings → Integrations and System → Advanced.
  - Documentation in [`docs/sendspin.md`](docs/sendspin.md), [`README.md`](README.md), [`docs/architecture.md`](docs/architecture.md), [`docs/config-reference.md`](docs/config-reference.md), and [`docs/troubleshooting.md`](docs/troubleshooting.md).
- **Stage Monochrome SVG Source Icons** (`feat/stage-source-icons`):
  - Replaced Unicode text glyphs on the Stage Source Tuner with monochrome `currentColor` SVG icons for Spotify, Sendspin, Bluetooth, and Voice Assistant with faded idle and glowing active states.

### Fixed
- **Bluetooth A2DP Sample Rate, SBC Framing, and aptX HD Negotiation** (`fix/bluetooth-a2dp-pitch-codecs`):
  - Preserved negotiated A2DP sample rates (48 / 44.1 / 32 / 16 kHz) from `SET_CONFIGURATION` and `RECONFIGURE` instead of hardcoding 44.1 kHz (fixing the low-pitch / slow-playback issue on 48 kHz streams).
  - Fixed SBC media payload header frame-count parsing (low nibble per A2DP v1.3.2 §4.3.4) and full RTP header parsing (CSRC, extension, padding).
  - Fixed aptX HD capability advertisement to the spec-required 11 bytes (4 trailing zero RFA bytes, `LOSC = 13`).
  - Hardened standard aptX RTP auto-detection against false positives on raw codewords, added per-frame SBC sample-rate retargeting, preferred 48 kHz in sink-initiated AVDTP, and surfaced `Codec · Rate` (e.g. `aptX HD · 48 kHz`) in the WebUI.
