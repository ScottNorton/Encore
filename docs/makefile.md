# Makefile Reference

The top-level `Makefile` orchestrates all builds. On Windows it routes Linux-only
tasks through WSL automatically; on Linux (native or CI) everything runs directly.

Run `make` with no arguments to see the target list.

## Build Targets

### Core

| Target | Environment | Dependencies | Output | Description |
|--------|-------------|-------------|--------|-------------|
| `make encore` | Any (Rust, Python) | `wasm` | `build/encore`, `build/usb_ssh` | WASM dashboard + ARM binary — the main firmware binary. The first run fetches five pinned Debian packages for [Spotify's player](spotify.md#the-libraries); `SKIP_SPOTIFY=1` builds without them, and without Spotify. `RELEASE=1` fails if [Spotify's logo](spotify.md#the-logo) can't be fetched |
| `make spotify-logos` | Any (Python) | — | `encore/web/branding/spotify-*.svg` | Fetches Spotify's logo for the dashboard. `make encore` and `make app-dist` do that by themselves |
| `make wasm` | Any (Rust) | — | `encore/web/pkg/` | WASM dashboard only (via `wasm-pack`) |
| `make firmware` | Linux/WSL | `encore` | `build/firmware/83_IMAGE`, `build/firmware/rootfs.squashfs` | Full flashable firmware image (extracts stock, merges overlay, packages SquashFS) |
| `make tls` | Any (openssl) | — | `build/tls/cert.pem`, `build/tls/key.pem` | Create the TLS fallback pair if it is not there yet. `make firmware` does this too; see [TLS fallback pair](build-guide.md#tls-fallback-pair) |

`make encore` depends on `make wasm` — the WASM dashboard is always built first
and embedded in the ARM binary at compile time via `rust-embed`.

`make firmware` depends on `make encore` — the ARM binary must exist before
packaging the rootfs.

### Desktop & Mobile App

| Target | Environment | Dependencies | Output | Description |
|--------|-------------|-------------|--------|-------------|
| `make app` | Any (Rust, Tauri) | `app-dist`, `app-icons` | `build/desktop/*.msi`, `*.exe`, `*.dmg`, `*.deb`, `*.AppImage` | Production desktop app build |
| `make app-dev` | Any (Rust, Tauri) | `app-dist`, `app-icons` | — | Launch desktop app in dev mode (hot reload) |
| `make app-android` | Windows (Android SDK) | `app-dist`, `app-icons` | `build/android/Encore.apk`, `*.aab` | Signed Android APK + AAB |
| `make app-android-dev` | Windows (Android SDK) | `app-dist`, `app-icons` | — | Launch on connected Android device |
| `make app-dist` | Any | `wasm`, `spotify-logos` | `build/app-dist/` | Assemble web dashboard + branding for Tauri |
| `make app-icons` | Any (Rust, Tauri) | — | `encore/crates/encore-app/icons/` | Generate platform icons from branding source |
| `make lint-app` | Any (Rust, Tauri) | — | — | Clippy on the desktop app, warnings denied (`make lint` skips it because Tauri needs system packages). Needs `build/app-dist/`, so run `make app-dist` first |

`make app` stops the Encore app's own WebView2 processes and clears its WebView2 cache (`%LOCALAPPDATA%/com.encore.speaker/`) before
building to prevent stale frontend content.

### Kernel & Kexec

| Target | Environment | Dependencies | Output | Description |
|--------|-------------|-------------|--------|-------------|
| `make kernel` | Linux/WSL | — | `firmware/kernel_test/linux-6.1.*/zImage-dtb` | Build Linux 6.1 kernel for kexec boot |
| `make kernel-vendor` | Linux/WSL | — | `vendor/kernel/arch/arm/boot/zImage` | Build stock vendor 3.8.13 kernel |
| `make kexec` | Linux/WSL | — | `tools/kexec-module/`, `tools/kexec-tools/` | Build kexec kernel module + userspace tools |

These targets need kernel and kexec sources that are not in this repository. See
[Kernel Porting](kernel-porting.md#key-files).

### Setup & Verification

| Target | Environment | Dependencies | Output | Description |
|--------|-------------|-------------|--------|-------------|
| `make download` | Linux/WSL | — | `firmware/83_IMAGE_stock` | Download the stock Harman firmware image (~69 MB) |
| `make verify` | Any | — | — | Fail if the repository tracks a private key, key or certificate file, vendor PDF, firmware image, oversized file, or shell script with CRLF line endings. `make verify VERIFY_ARGS=--history` also checks every commit |

### Tests

| Target | Environment | Description |
|--------|-------------|-------------|
| `make test` | Any (Rust) | Unit tests. A few only exist on Linux |
| `make lint` | Any (Rust) | rustfmt and clippy, warnings denied |
| `make test-spotify` | Linux, as root through `sudo` | Runs a stand-in for Spotify's player in the real sandbox, from the first key to the last song, and tries the firewall |
| `make test-spotify-arm` | Linux with QEMU | The same on emulated 32-bit ARM, with the libraries that ship in the binary |
| `make test-arm` | Linux with QEMU | The tests in which it matters that numbers have 32 bits on the speaker |
| `make test-ssh` | Linux, as root through `sudo` | Sets and removes an SSH password with real mounts, in a namespace of its own |
| `make test-sendspin` | Linux or macOS, with Python 3.12 | Two pretend speakers play in time with the library that Music Assistant is built on |

### Clean Targets

| Target | What it removes |
|--------|----------------|
| `make clean` | `build/`, Cargo artifacts, `encore/web/pkg/` |
| `make clean-kernel` | 6.1 kernel build artifacts |
| `make clean-kernel-vendor` | Vendor 3.8.13 kernel build artifacts |
| `make clean-kexec` | Kexec module build artifacts |
| `make clean-all` | All of the above |
| `make distclean` | Everything + WSL build directory (`~/hkinvoke-build`) |

## Dependency Graph

```
firmware ──► encore ──► wasm
app ──► app-dist ──► wasm
     │            └► spotify-logos
     └► app-icons
app-android ──► app-dist (as above)
            └► app-icons
```

## Build Outputs

All build outputs go to `build/` in the repo root:

```
build/
├── encore                  ARM binary (statically linked)
├── usb_ssh                 SSH over the USB cable, for the firmware image
├── firmware/
│   ├── 83_IMAGE            Full flashable image
│   └── rootfs.squashfs     OTA-flashable rootfs
├── desktop/
│   ├── *.msi               Windows installer
│   ├── *-setup.exe         Windows NSIS installer
│   ├── *.dmg               macOS disk image
│   ├── *.deb               Linux Debian package
│   └── *.AppImage          Linux AppImage
├── android/
│   ├── Encore.apk          Signed Android APK
│   └── *.aab               Android App Bundle
└── tls/
    ├── cert.pem            TLS fallback certificate
    └── key.pem             Its private key, never publish it
```

## Windows / WSL Routing

The Makefile auto-detects the OS:

- **Windows (Git Bash / MSYS2)**: Linux-only targets (`firmware`, `kernel`, `kexec`,
  `download`, `distclean`) are routed through `wsl.exe -d Ubuntu -u root`. The
  `check-wsl` target verifies WSL is available before proceeding.
- **Linux (native or CI)**: All commands run directly with `bash -lc`.
- **Rust targets** (`encore`, `wasm`, `app`, `verify`): Run natively on any OS —
  no WSL required.

The WSL path is resolved with `wslpath` and cached in `REPO_WSL`. If detection
fails, you can override it with the repo's WSL path, e.g.
`make REPO_WSL=/mnt/c/path/to/HKInvoke firmware`.

## CI Workflows

The GitHub Actions workflows use the same Makefile targets:

### CI (`ci.yml`)

Runs on pull requests to `main`, every Monday at 06:00 UTC, and on manual dispatch
(Actions tab → CI → Run workflow). A push or a merge into `main` does **not** start it. To check
`main` itself after a merge, start it by hand. Jobs:

| Job | What it runs | Purpose |
|-----|-------------|---------|
| **Test** | `make test-ssh`, `make test`, `make test-spotify`, `make test-sendspin`, then `make lint` | The SSH password with real mounts, unit tests (host-only), the sandbox for Spotify's player, playing with Music Assistant's library, rustfmt and clippy |
| **Spotify on 32-bit ARM** | `make test-spotify-arm`, then `make test-arm` | Proves that the libraries for Spotify's player work on the speaker's kind of processor, and that the sound does with its smaller numbers |
| **Desktop app** | `make lint-app`, with a placeholder `build/app-dist` | Proves the Tauri app still compiles, clippy-clean |
| **Build ARM binary** | `make encore` | Verify ARM binary compiles, upload as artifact |
| **Build firmware image** | Downloads stock image → `build_firmware.sh`, then `scripts/test/ssh_in_image.sh` | Proves the combined image builds, and logs in to its SSH server. Nothing is uploaded |
| **Verify** | `make verify VERIFY_ARGS=--history` | Credential leak + line ending checks |
| **Dependency audit** | `cargo audit` | Fails on known RUSTSEC vulnerabilities; reviewed exceptions are in `encore/.cargo/audit.toml` |

### Release (`release.yml`)

Triggered by pushing a `v*` tag. Three sequential jobs:

| Job | What it runs | Purpose |
|-----|-------------|---------|
| **Build** | Same as CI build job | Produces the Encore ARM binary |
| **Firmware** | Downloads stock image → `build_firmware.sh` | Verification gate only: proves the combined image builds end-to-end |
| **Release** | Collects the binary, generates a SHA256 checksum | Creates the GitHub release |

The only published release asset is the Encore ARM binary (`encore-<tag>-arm`, for OTA
binary updates). The firmware job intentionally does **not** upload `83_IMAGE` or
`rootfs.squashfs`: those contain stock Harman rootfs components and are not ours to
redistribute. Users run `make firmware` against their own stock image to produce a
flashable image.

The stock firmware image is cached between CI runs (keyed by SHA256 `b2e12178...`).
