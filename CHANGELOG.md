# Changelog

All notable changes in this fork (`Coasterfreak212/Encore`) are documented in this file.

## Versioning Scheme

This fork uses `<upstream-version>-cf.<revision>` (SemVer):

- **`<upstream-version>`** matches the base `ScottNorton/Encore` release (currently `0.1.0`).
- **`-cf.<revision>`** increments with each feature or fix merged into this fork's `main` branch (`0.1.0-cf.1`, `0.1.0-cf.2`, ...).
- The version string in [`encore/Cargo.toml`](encore/Cargo.toml) propagates automatically to startup logs, `/api/status`, Home Assistant MQTT (`sw_version`), Music Assistant / Sendspin (`software_version`), and the WebUI (Dashboard, About, and Firmware Update panels).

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
