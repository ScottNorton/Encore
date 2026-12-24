# Contributing

Contributions of all kinds are welcome: code, documentation, hardware research, testing
on other hardware revisions, and bug reports.

## Getting Started

Before diving in, read these:

- [Architecture](docs/architecture.md) — boot sequence, subsystem lifecycle, hardware overview
- [Build Guide](docs/build-guide.md) — full setup instructions for building Encore and firmware images
- [Hardware Reference](docs/hardware.md) — SoC peripherals, I2C bus, audio path
- [Flashing Guide](docs/flashing.md) — how to get firmware onto the device

Most contributors only need Rust — `make encore` builds from any OS without WSL.
See the [Build Guide](docs/build-guide.md) for prerequisites and instructions.

## How to Contribute

1. Fork the repository
2. Create a feature branch from `main`
3. Make your changes
4. Run tests: `make test`
5. Run verification: `make verify`
6. Submit a pull request with a clear description of the change

### Commit Messages

Plain English, imperative mood:

```
Add AirPlay audio source
Prevent DAC pop on boot when volume > 80%
Add teardown photos for hardware revision 2
```

### Code Style

- **Rust**: `rustfmt` defaults, `clippy` clean
- **Shell scripts**: POSIX-compatible (device runs BusyBox ash), **LF line
  endings only** — Windows CRLF will break scripts on device
- **C**: minimal use (`i2c_mute` boot helper), cross-compiled with `zig cc`

## Things You Should Never Do

These rules exist because they've each soft-bricked a device at least once: the
firmware failed to start properly and the speaker had to be recovered. No speaker
has ever been permanently bricked.

- **Never use `mksquashfs -all-root`** — destroys file ownership, breaks boot
- **Never update MCU firmware unless you fully understand the protocol** — a
  bad I2C flash soft-bricks the touch ring, LED ring, and button subsystem
  until the MCU is reflashed over Spy-Bi-Wire/JTAG. See
  [MCU Reference](docs/mcu-reference.md) for the full protocol

## Areas Where Help Is Valuable

- **Audio sources**: AirPlay, DLNA, Chromecast Audio protocols. [Adding a service](docs/plugins.md)
  shows how they plug in
- **DSP audio processing**: the ADSP-21489 SHARC has significant untapped
  capability for EQ, room correction, and custom audio effects
- **Multi-room audio**: synchronized playback across multiple Invoke speakers
- **Voice**: wake word engines, alternative STT/TTS integrations
- **Hardware research**: undocumented peripherals, UART interfaces, DSP internals
- **Documentation**: setup guides, teardown walkthroughs, translations
- **Testing**: different hardware revisions, network configurations, edge cases

## Bug Reports

When filing a bug report, include:

- What you were doing when the issue occurred
- Device log output (`/lsync/encore/encore.log` or the web dashboard Logs tab)
- Your network setup (WiFi, AP mode, USB RNDIS). USB RNDIS is a reliable
  WiFi-independent channel: plug a cable into the speaker's USB port and it
  comes up as a network adapter at 10.55.55.1, giving you SSH and the web
  dashboard without WiFi.
- Build information (commit hash, `make encore` output)

## Questions?

Open an issue on the repository.
