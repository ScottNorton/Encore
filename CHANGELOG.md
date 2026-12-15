# Changelog

All notable changes in this fork (`Coasterfreak212/Encore`) are documented in this file.

## Versioning Scheme

This fork uses `<upstream-version>-cf.<revision>` (SemVer):

- **`<upstream-version>`** matches the base `ScottNorton/Encore` release (currently `0.1.0`).
- **`-cf.<revision>`** increments with each feature or fix merged into this fork's `main` branch (`0.1.0-cf.1`, `0.1.0-cf.2`, ...).
- The version string in [`encore/Cargo.toml`](encore/Cargo.toml) propagates automatically to startup logs, `/api/status`, Home Assistant MQTT (`sw_version`), Music Assistant / Sendspin (`software_version`), and the WebUI (Dashboard, About, and Firmware Update panels).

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
