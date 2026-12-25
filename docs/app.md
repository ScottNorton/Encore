# Desktop & Mobile App

The Encore app is a standalone [Tauri v2](https://v2.tauri.app/) wrapper around the same
WASM dashboard that runs on the speaker itself. Instead of opening a browser and navigating
to your speaker's IP, the app gives you a native window with speaker discovery, remembered
connections, and custom window controls -- no browser required.

When connected, the experience is identical to the browser dashboard. The app simply loads
the WASM frontend and points it at your speaker over the local network.

## Platforms

| Platform | WebView | Minimum Version | Installer |
|----------|---------|-----------------|-----------|
| Windows | WebView2 (Edge) | Windows 10+ | MSI + NSIS |
| Android | Android WebView | API 24+ (7.0) | APK |

macOS (WKWebView), Linux (WebKitGTK), and iOS (WKWebView) are supported by Tauri v2 but
have not been tested with Encore. The build system produces installers for the host platform
only -- cross-compilation requires each platform's native toolchain.

## Using the App

On launch, the app shows a **Connect** screen:

1. Enter your speaker's IP address (e.g., `192.168.1.42`) or hostname (`encore.local`
   if mDNS works on your network).
2. Tap **Connect**. The app remembers the speaker and reconnects automatically on next
   launch. If the speaker has a new address by then, the app looks for it on your network.
3. In the Tauri app (not browser), you can also tap **Scan Network** to discover speakers
   via mDNS. Discovered speakers appear as clickable items. The app never connects to a
   speaker by itself that you haven't connected to before.

Once connected, you get the full dashboard -- the same pages, settings, setup wizard,
and real-time WebSocket telemetry as the browser version.

On desktop, the standard title bar is replaced with custom window controls (minimize,
maximize, close) drawn by the WASM layer. The default window size is 420x800, sized
for a phone-like layout but freely resizable.

## TLS Certificates

The app always talks to the speaker over HTTPS, on every network. The speaker makes its own
certificate authority (CA) on first boot, and the app remembers it when you first connect, as
SSH does with a host key. There is nothing to install. From then on the app accepts nobody
else at that address.

If something else answers there later, the app sends it nothing and tells you:

- **"This speaker's certificate has changed"** is normal after a factory reset, or if you
  connected a different speaker. Choose **Trust new certificate**. If nothing like that
  happened, cancel: another device on your network may be posing as your speaker. On a
  speaker's own Wi-Fi (`192.168.43.1`) a different speaker is normal too, because they all
  use that address.
- **"You have not used this speaker with the app before"** appears for every speaker after
  the first, and for one that has a new address since its reset. Choose **Use this speaker**.
  If you expected a speaker you already use and haven't reset it, cancel.
- **"Another of your speakers answers at this address now"** happens when your router hands
  out new addresses, or when you set a speaker up again after a reset. Choose **Use this
  speaker**.

A factory reset gives the speaker a new certificate, so that a former owner can't pose as it.
Updates, a new name and a new address keep the old one. Once you trust a new certificate at
your speaker's own address, the app forgets the old one everywhere. The first connection is the one the app can't check, so
make it on a network you trust.

For a trusted green padlock in the browser, see the
[HTTPS / TLS Setup](troubleshooting.md#https--tls-setup) section in troubleshooting.

## Building from Source

### Prerequisites

- **Rust nightly** -- version pinned in `encore/rust-toolchain.toml` (installed automatically by rustup)
- **wasm-pack** -- `cargo install --locked wasm-pack`
- **Tauri CLI v2** -- `cargo install --locked tauri-cli@^2`

### Desktop

```bash
make app           # Build WASM + desktop installer
make app-dev       # Dev mode with hot reload
```

Build output goes to `build/desktop/` (MSI and NSIS installer on Windows, DMG on macOS,
deb/AppImage on Linux).

### Android

Additional prerequisites:

- Android SDK + NDK (install via Android Studio or `sdkmanager`)
- Follow the [Tauri v2 Android prerequisites](https://v2.tauri.app/start/prerequisites/#android)

```bash
make app-android       # Build WASM + signed APK
make app-android-dev   # Dev mode on connected device
```

Build output goes to `build/android/Encore.apk`. The Makefile generates a debug keystore
on first build and handles zipalign + apksigner automatically.

### Notes

- WASM must be built before the app, but all `make app*` targets depend on `make wasm`
  and handle this automatically.
- The app crate lives at `encore/crates/encore-app/`. Tauri configuration is in
  `encore/crates/encore-app/tauri.conf.json`.
- The webview doesn't trust the speaker's certificate, so in the app the dashboard never
  connects to the speaker itself. `encore/crates/encore-link/` makes the connections and holds
  the rules about certificates, and `encore-wasm/src/link.rs` is the dashboard's side of
  it. Send new requests through that module; a plain `fetch` only works in a browser.
- The WASM dashboard is assembled into `build/app-dist/` (web assets + branding) which
  Tauri bundles as the frontend.
