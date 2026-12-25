<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="branding/readme-banner-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="branding/readme-banner-light.png">
    <img alt="Encore" src="branding/readme-banner-dark.png" width="720">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/ScottNorton/Encore/actions/workflows/ci.yml"><img src="https://github.com/ScottNorton/Encore/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/ScottNorton/Encore/actions/workflows/release.yml"><img src="https://github.com/ScottNorton/Encore/actions/workflows/release.yml/badge.svg" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-blue.svg" alt="License: GPL-3.0"></a>
  <a href="https://github.com/sponsors/ScottNorton"><img src="https://img.shields.io/github/sponsors/ScottNorton" alt="GitHub Sponsors"></a>
</p>

<p align="center"><b>Community firmware for the Harman Kardon Invoke smart speaker.</b></p>

The Invoke was a Cortana speaker sold by Harman Kardon starting in 2017. Microsoft retired
Cortana in January 2021 and a final OTA update reduced the speaker to basic Bluetooth. The
hardware underneath is still good: three drivers, a 7-microphone array, a SHARC DSP, and a
dual-core ARM SoC.

Encore replaces the stock software with a single open-source Rust binary. It adds Spotify
Connect, Bluetooth with aptX HD, Music Assistant, multi-room playback, Home Assistant
integration, and a web dashboard served from the speaker itself. All of it runs on the speaker;
there is no companion cloud service.

> By flashing this firmware you accept the risks and terms described in [LEGAL.md](LEGAL.md),
> which also covers trademarks, reverse engineering disclosures, and your rights as a device owner.

## Project Status

**Encore is a working hobby project, not a finished product.** It is developed and tested on
one developer's hardware, and most features are first working implementations rather than
hardened subsystems. Treat every feature below as "works for the developer" until more
people have flashed it and reported back. What this project can promise is documentation: the
hardware, protocols, and boot chain are written up in enough detail that you can learn how
the device works and pick up where the current work stops.

| Area | Status |
|------|--------|
| Spotify Connect, Bluetooth A2DP, web dashboard, LED ring, OTA updates | Working on real hardware. The new rule for pairing phones and the fixes for Bluetooth at 48 kHz still need a try with real phones |
| Multi-speaker groups, desktop/Android app | Implemented, lightly tested |
| WireGuard VPN | Written, but it **can't start on a speaker yet**: it insists on a firewall rule that the stock kernel doesn't support |
| Music Assistant | Implemented. The [first report](https://github.com/ScottNorton/Encore/discussions/80) from a real Music Assistant says that it works |
| Home Assistant (MQTT) | Proof of concept: an earlier version was tested against a live Home Assistant instance with a single speaker, the current one only against a stand-in for the broker. Group entities untested |
| Voice assistant | Implemented. The [first report](https://github.com/ScottNorton/Encore/discussions/80) from a real Home Assistant says that it works |
| Wake word detection | Up to Home Assistant. Encore has no detector of its own |
| Linux 6.1 kernel via kexec | Research in progress, documented in [docs/kernel-porting.md](docs/kernel-porting.md) |

Bug reports from other hardware are among the most useful contributions this project can get.

## How this started

I had an Invoke sitting around and wanted to make something of it. The way in came from
[coggy9](https://github.com/coggy9)'s [HKHacking](https://github.com/coggy9/HKHacking)
research, which showed the device could be opened up in the first place.

The first version was only ever meant for me: a personal voice assistant, my own little
Jarvis, running on hardware I already had. The further I got, the more it looked like
something other people could use too, so I changed course and built it to be shared. That
is why the whole thing is in here, the dashboard and the docs and the reverse engineering
notes, not just the pieces I needed for myself.

It is still mostly first-pass work (see [Project Status](#project-status)), but the point
now is to be a foundation other people can learn from and build on.

## Features

### Spotify Connect

Open Spotify on any device, pick the speaker, and play, in up to lossless quality. Encore uses
[Soloist](https://developer.spotify.com/personal/documentation/soloist), Spotify's own player
for devices like this. You need Premium and a free key from Spotify, and the dashboard walks you
through it in about two minutes.

The speaker loads the player into RAM at every start and runs it there, locked away from
everything else. Nothing but your login is written to the flash, so it doesn't wear out. See
[Spotify](docs/spotify.md).

### Bluetooth A2DP

Stream from any Bluetooth device. Encore supports aptX HD, aptX, and SBC. The Bluetooth stack
talks to the kernel directly over raw HCI/L2CAP sockets, with no BlueZ daemon on the device.

The first phone can pair right away. After that, **press the Bluetooth button** on the speaker, or
**Pair a new phone** on the Bluetooth page, and new phones can find the speaker for two minutes. At
all other times they can't see it or connect to it. Paired phones connect whenever you like.

### Music Assistant

The speaker shows up in [Music Assistant](https://www.music-assistant.io/) by itself and plays in
time with other speakers there, over [Sendspin](https://www.sendspin-audio.com/). It is off until
you switch it on. See [Music Assistant](docs/sendspin.md).

### Web Dashboard

A single-page app compiled to WebAssembly, embedded in the firmware binary, and served from
the speaker. Setup wizard, network configuration, Bluetooth pairing, EQ, LED animation editor,
switches for the music services, speaker grouping, logs, and OTA updates all live here. It also installs as
a PWA on a phone or desktop, and it comes in dark and light themes or follows your device.

<p align="center">
  <img src="docs/screenshots/stage-dark.png" width="49%" alt="The Stage view in a desktop browser, dark theme">
  <img src="docs/screenshots/stage-light.png" width="49%" alt="The Stage view in a desktop browser, light theme">
</p>
<p align="center">
  <img src="docs/screenshots/stage-phone-dark.png" width="24%" alt="Stage on a phone, dark theme">
  <img src="docs/screenshots/sound-phone-dark.png" width="24%" alt="Sound on a phone, dark theme">
  <img src="docs/screenshots/lights-phone-dark.png" width="24%" alt="Lights on a phone, dark theme">
  <img src="docs/screenshots/services-phone-dark.png" width="24%" alt="Services on a phone, dark theme">
</p>
<p align="center">
  <img src="docs/screenshots/stage-phone-light.png" width="24%" alt="Stage on a phone, light theme">
  <img src="docs/screenshots/sound-phone-light.png" width="24%" alt="Sound on a phone, light theme">
  <img src="docs/screenshots/lights-phone-light.png" width="24%" alt="Lights on a phone, light theme">
  <img src="docs/screenshots/services-phone-light.png" width="24%" alt="Services on a phone, light theme">
</p>

<sub>Captured from the dashboard's demo mode: add <code>?demo</code> to its URL and it fills in
sample playback and system data, so it runs in a browser without a speaker.</sub>

### Desktop & Mobile App

The same dashboard packaged as a standalone app via [Tauri v2](https://v2.tauri.app/), with
mDNS speaker discovery. Windows and Android builds are tested; macOS, Linux, and iOS are
supported by Tauri but untested here. See [docs/app.md](docs/app.md).

### Multi-Speaker Groups

Multiple Invokes can play in sync: mDNS discovery, leader election, clock synchronization,
and a jitter buffer with drift correction. Speakers can be assigned stereo, left, or right
channels to form pairs. See [docs/groups.md](docs/groups.md).

### Home Assistant (experimental)

> Proof-of-concept stage: an earlier version was tested against a live Home Assistant instance
> with a single speaker. The group-related entities have not been tested. Feedback is welcome.

MQTT integration with auto-discovery. The speaker shows up as a light (the LED ring), a volume
control, a switch for group mode, and sensors in Home Assistant. See [docs/home-assistant.md](docs/home-assistant.md).

### Voice Assistant (experimental)

> The [first report](https://github.com/ScottNorton/Encore/discussions/80) from a real Home Assistant says that it works. More are welcome.

Talk to Home Assistant with the wake word you choose there, or with the button on top. It also reads
out announcements, rings when a timer is over, and can ask you something back. The connection is
encrypted. The microphones are off unless you switch this on, and
the ring always shows when Home Assistant can hear you. See [docs/voice-assistant.md](docs/voice-assistant.md).

### LED Ring

Control of 13 RGB LEDs (12 ring + 1 center) at 30 fps through the MCU. Built-in animations, a
custom frame-sequence editor in the dashboard, and Home Assistant access for notification effects.

The two other lights work as they did in the original firmware:

| Light | Shows | Means |
|-------|-------|-------|
| Front | White | Connected and ready |
| Front | Amber | Starting, or no connection to your WiFi |
| Front | Amber, blinking fast | The speaker's own WiFi is waiting for you to set it up |
| Front | White, blinking fast | An update is being installed. Don't unplug the speaker |
| Bluetooth button | On | A phone is connected |
| Bluetooth button | Blinks slowly | Waiting for a new phone, for two minutes. Press the button to start, and again to stop |

### Network

First boot brings up a setup AP (`Invoke-XXXX`, unique per device). A captive portal opens
the dashboard, you enter WiFi credentials, and the speaker joins your network and announces
itself as `encore.local` via mDNS, or under the name you give it. A USB RNDIS gadget exposes
the speaker at `10.55.55.1` over a USB cable, independent of WiFi, for setup and recovery (see
[docs/usb-access.md](docs/usb-access.md)). Remote access with WireGuard
([boringtun](https://github.com/cloudflare/boringtun)) is written, but can't start on a speaker
yet.

### Recovery

The design goal is that a bad rootfs or a crashing build should never leave the device
unrecoverable, and so far that has held:

- A hardware watchdog reboots the device if Encore hangs.
- A supervisor script quarantines a binary that crashes at boot and falls back to the
  known-good copy on the rootfs.
- If both crash, the device enters safe mode: the watchdog stays fed, the AP stays up,
  and SSH remains available for recovery.
- No update path writes the bootloader or kernel partitions, so USB boot recovery is
  always available.

The bootloader itself is the one thing with no safety net. Nothing in this project touches
it; you shouldn't either.

## Architecture

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="branding/logo-mark-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="branding/logo-mark-light.png">
    <img alt="Encore logo" src="branding/logo-mark-dark.png" width="128">
  </picture>
</p>

Encore is one statically linked ARM binary (musl) that manages a set of async subsystems
on the Invoke's dual-core Cortex-A7. Measured on the developer's device, idle usage sits
around 40 MB of RAM and a few percent CPU. Spotify's player is a program of its own and comes
on top of that while Spotify is set up.

| Subsystem | Purpose | Always restarts |
|-----------|---------|:---:|
| MCU | I2C hardware control: touch ring, DAC, IO expander, DSP firmware upload | |
| Audio | Direct ALSA PCM (48 kHz, 32-bit stereo), lock-free mixer, capture path, resampler | Yes |
| Network | WiFi (wpa_supplicant), access point, firewall, mDNS | Yes |
| Web | HTTPS server, REST API, WebSocket, embedded WASM dashboard | Yes |
| Watchdog | SoC hardware watchdog, 10 s pet interval (the MCU has no watchdog of its own) | Yes |
| Services | The socket that Spotify, Bluetooth, and Music Assistant plug into: whose turn it is, and who gets the button | Yes |
| Spotify | Spotify Connect through Spotify's own player, run from RAM in a sandbox | |
| Bluetooth | A2DP sink: aptX HD, aptX, SBC over raw kernel sockets | |
| Sendspin | Player for Music Assistant, in time with other speakers | |
| Voice | Voice assistant for Home Assistant, over ESPHome's encrypted API (TCP port 6053) or the Wyoming protocol (10700) | |
| Home Assistant | MQTT bridge with auto-discovery | |
| VPN | WireGuard tunnel via boringtun | |
| LED | Ring animations at 30 fps, the two other lights, buttons and volume ring | |
| Group | Multi-speaker synchronized playback | |
| Sense | Optional: reports to Home Assistant whether the room is quiet, active, or loud | |

Every subsystem is started again after a crash. Those marked here always are, the others up to three
times. After that, the Health page has a **Restart** button for most of them. The audio mixer is
lock-free (ring buffers, no mutexes on the real-time path). Music gets quieter while the voice
assistant speaks, and Spotify pauses.

```
encore/                   Rust workspace
  crates/
    encore-firmware/      On-device binary (ARM musl)
    encore-common/        Shared types: config schema, WebSocket protocol
    encore-pulse/         The sound library that Spotify's player finds, leading to Encore
    encore-audio-link/    What that library and Encore say to each other
    encore-wasm/          WASM dashboard, served from the device or wrapped by the app
    encore-app/           Desktop/mobile app, Tauri v2 wrapper
    encore-link/          The app's encrypted connection to a speaker
  web/                    PWA shell: HTML, manifest, service worker, icons
rootfs/                   Filesystem overlay merged onto the stock rootfs at build
tools/                    C source for boot helpers (i2c_mute)
scripts/                  Build, deployment, and reverse engineering tools
docs/                     Guides and hardware research
uboot/                    USB-boot files go here (user-supplied, see flashing guide)
```

## Hardware

> Components identified on the developer's device. Other units may vary by revision.

| | |
|---|---|
| **SoC** | Marvell BG2CDP (88DE3006), dual-core Cortex-A7 @ 1.3 GHz, 512 MB RAM, 512 MB NAND |
| **Audio Output** | 3 drivers, TI PCM5121 DAC, TI TPA3116 Class-D amplifier |
| **Audio Input** | 7 MEMS microphones with DSP beamforming |
| **DSP** | Analog Devices ADSP-21489 SHARC @ 450 MHz, firmware uploaded over SPI at every boot |
| **Wireless** | Marvell 88W8887: dual-band WiFi (STA+AP) and Bluetooth 4.1 + BLE |
| **Controls** | Volume ring (infinite rotation), touch surface (tap/hold), mic mute, Bluetooth and reset buttons |
| **LEDs** | 13 RGB (12 ring + 1 center), front light in amber and white, light at the Bluetooth button |
| **MCU** | TI MSP430FR5739 (FRAM), I2C slave for LEDs, buttons, and touch input |
| **Kernel** | Linux 3.8.13, RSA-signature-verified on NAND. Replaceable at runtime via the [kexec module](docs/kexec-method.md) (research in progress) |

See [docs/hardware.md](docs/hardware.md) for the full peripheral map, I2C bus layout, GPIO
assignments, and audio signal path.

## Getting Started

### What You Need

- A Harman Kardon Invoke (any revision)
- A computer with Linux or [WSL2](https://learn.microsoft.com/en-us/windows/wsl/install) (Ubuntu) for firmware packaging
- A USB-A to USB Mini-B cable (first flash only)
- [Rust](https://rustup.rs/) with `cargo-zigbuild` and `wasm-pack`, and Python 3

### Build

```bash
make download      # fetch the stock firmware image (required base, ~69 MB)
make encore        # WASM dashboard + ARM binary
make firmware      # full flashable image (Linux/WSL); also creates a TLS key pair in build/tls/
make app           # optional: desktop app installer
```

See [docs/build-guide.md](docs/build-guide.md) for prerequisites and details.

### Flash

The first flash uses USB boot mode and the USB-boot files from Harman's final OTA package,
which is not distributed in this repo. The [flashing guide](docs/flashing.md) explains where
to get it and how to set up the `uboot/` directory. After the first flash, updates are over
the air:

1. In the dashboard, open **Settings > System > Firmware update**
2. Upload `rootfs.squashfs` for a full system update, or just the Encore binary for a quicker one
3. The speaker flashes itself and reboots

Coming from version 0.1? Read [what to do after the update](docs/flashing.md#updating-from-01-to-02):
Spotify needs a new setup, for example.

### First Boot

1. Connect to the `Invoke-XXXX` WiFi network (password: `ridiculous`)
2. The captive portal opens the setup wizard (or browse to `http://192.168.43.1`)
3. Enter your WiFi credentials
4. The speaker joins your network and appears at `http://encore.local`

Alternatively, connect a USB cable from your computer to the speaker's USB Mini-B port. The
speaker comes up as a USB network adapter at `10.55.55.1` with the dashboard at
`http://10.55.55.1/` and SSH at `root@10.55.55.1` (port 2222, password `ridiculous`). This needs no WiFi and comes up at boot,
so it also works as a recovery path when WiFi or the access point is down. See
[docs/usb-access.md](docs/usb-access.md).

Over the WiFi, root SSH stays closed until you set a password for the speaker, during setup or later in the
dashboard under **Settings > System > About**. The speaker asks you to confirm it with a long
press of its Bluetooth button. See [SSH access](docs/troubleshooting.md#ssh-access).

If your speaker already ran an older Encore, it keeps accepting the password every speaker
used to have, `ridiculous`, until you set your own. Please do: anyone on your network can log
in with the old one.

### Going Back to Stock

Flash the stock `83_IMAGE` from Harman's OTA2 package using the same USB boot procedure in
the [flashing guide](docs/flashing.md). The kernel and bootloader are never modified, so a
stock rootfs flash returns the device to its factory state.

## Documentation

Guides for using and building Encore:

| Guide | |
|-------|-|
| [Build Guide](docs/build-guide.md) | Toolchain setup, end-to-end build |
| [Flashing](docs/flashing.md) | USB boot, OTA updates, updating from 0.1, recovery |
| [USB Access](docs/usb-access.md) | Reach the speaker over USB at `10.55.55.1` (dashboard, SSH, recovery) |
| [Configuration](docs/config-reference.md) | Complete config.toml reference |
| [Spotify](docs/spotify.md) | Setup, what to do when it doesn't work, how it works |
| [Music Assistant](docs/sendspin.md) | The same for Music Assistant |
| [Home Assistant](docs/home-assistant.md) | MQTT setup, entities, example automations |
| [Adding a service](docs/plugins.md) | How music services plug in, and how to add one |
| [Groups](docs/groups.md) | Multi-speaker playback setup |
| [Desktop & Mobile App](docs/app.md) | App usage and builds |
| [Troubleshooting](docs/troubleshooting.md) | Common issues, crash diagnostics, recovery |

Hardware research and reverse engineering references, for anyone who wants to understand or
extend the platform:

| Reference | |
|-----------|-|
| [Architecture](docs/architecture.md) | Boot sequence, subsystem lifecycle, init system |
| [Hardware](docs/hardware.md) | SoC peripherals, buses, audio signal path, partitions |
| [MCU Reference](docs/mcu-reference.md) | MSP430 I2C protocol, LED frame format, firmware update protocol |
| [DSP Reference](docs/dsp-reference.md) | SHARC architecture, SPI boot protocol, firmware analysis |
| [DSP Tools](docs/dsp-tools.md) | Custom SHARC assembler/disassembler, firmware workflow |
| [Kernel Porting](docs/kernel-porting.md) | Boot security analysis, Linux 6.1 porting status |
| [Kexec Method](docs/kexec-method.md) | Runtime kernel replacement, research log |
| [Porting Status](docs/encore-porting-status.md) | Stock component cross-reference audit |
| [Feature Gaps](docs/feature-and-hardware-gaps.md) | What the original firmware does that Encore doesn't |

## Credits

Built on [Tokio](https://tokio.rs/) and [Axum](https://github.com/tokio-rs/axum),
[boringtun](https://github.com/cloudflare/boringtun),
[wasm-pack](https://rustwasm.github.io/wasm-pack/), and [Zig](https://ziglang.org/) for
cross-compilation.

Thanks to [librespot](https://github.com/librespot-org/librespot), which brought Spotify to the
Invoke in the first place and carried it until Spotify opened a way of its own.

Thanks to [coggy9](https://github.com/coggy9)'s
[HKHacking](https://github.com/coggy9/HKHacking) repo and community for the early
groundwork, and to Harman for publishing the GPL kernel source, which made serious firmware
work on this device possible.

Thanks to everyone who has sent in fixes and features:

- [SoyG](https://github.com/SoyG): Bluetooth sound over SBC, aptX, and aptX HD, Wi-Fi at boot, and
  Home Assistant settings that survive a restart
- [Coasterfreak212](https://github.com/Coasterfreak212): the player for Music Assistant, live
  Health and Logs pages, the version check before an update, and the smooth volume ring
- [sp45m](https://github.com/sp45m): the firmware update page, and Wi-Fi at boot in images built
  on Linux
- [Saied Tahaghoghi](https://github.com/saiedtahaghoghi): found and fixed the Home Assistant
  settings bug independently
- [mikefarinha](https://github.com/mikefarinha): the
  [report](https://github.com/ScottNorton/Encore/issues/29) that led to the right speed and steady
  sound over Bluetooth

## Contributing

Contributions are welcome: code, documentation, testing on other hardware revisions, and
hardware discoveries. See [CONTRIBUTING.md](CONTRIBUTING.md). Areas where help matters most:

- **Audio sources**: AirPlay, DLNA, Chromecast Audio
- **Wake word**: a detector that runs on the speaker itself (openWakeWord or similar)
- **DSP**: custom audio processing on the ADSP-21489 (the toolchain for it is in this repo)
- **Testing**: Home Assistant and Wyoming end-to-end validation, other hardware revisions

## Legal

This is an independent community project. It is not affiliated with, endorsed by, or
associated with Harman International, Samsung, Microsoft, or Spotify. No proprietary firmware
is distributed in this repository; the build process requires the user's own copy of the stock
firmware image. See [LEGAL.md](LEGAL.md) for trademark notices, reverse engineering
disclosures, and third-party attribution.

## License

Copyright (C) 2026 Scott Norton and contributors.

Encore's code is free software: you can redistribute it and modify it under the terms of the
[GNU General Public License](LICENSE) as published by the Free Software Foundation, either
version 3 of the License, or (at your option) any later version. It is distributed in the hope
that it will be useful, but without any warranty. The documentation in `docs/` is licensed
under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/).

The stock firmware itself (the kernel image, the bootloader, and the vendor's userland) is not
in this repository, and neither are Spotify's player and logo. A few pieces from other projects are, each under its own license: the
Bluetooth codecs, the dashboard font, the USB gadget kernel modules, some Marvell WLAN
configuration files, and the Gradle wrapper for the Android app. [LEGAL.md](LEGAL.md) lists them and says where their source is.
