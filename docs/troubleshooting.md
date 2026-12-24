# Troubleshooting

## Build Issues

### WSL `/tmp` too small

On some WSL2 setups `/tmp` is a small tmpfs. If you see out-of-space errors during `make firmware`:

```bash
# Expand to 512MB (must re-run after each WSL restart)
mount -o remount,size=512M /tmp

# Permanent fix — add to /etc/fstab in WSL:
# tmpfs /tmp tmpfs rw,nosuid,nodev,size=512M 0 0
```

### Is `mksquashfs -all-root` safe?

Yes. Older versions of this page warned against it, but the build script uses it on purpose. It makes root the owner of every file, so the image is the same no matter which user builds it. Images built this way start normally.

### Rootfs too large

The NAND rootfs partition supports up to 84.8MB (84,824,064 bytes). The stock partition header is 44.2MB but `package_rootfs.py` auto-expands it to the NAND max when needed. If the SquashFS exceeds 84.8MB:
- Remove more bloat from the stock rootfs
- Check if large files were accidentally included

### CRLF line endings break U-Boot

The `79_IMAGE` file and all `.sh` scripts must have LF (Unix) line endings. Windows CRLF causes U-Boot to fail parsing commands. The `.gitattributes` file enforces this, but verify after editing on Windows:
```bash
file uboot/79_IMAGE  # Should say "ASCII text", NOT "ASCII text, with CRLF line terminators"
```

### Windows encoding issues with 79_IMAGE

Always write/edit `79_IMAGE` from WSL or use an editor that saves with LF endings. If you edit it on Windows and it gets CRLF, convert it:
```bash
wsl.exe -d Ubuntu -- bash -c "sed -i 's/\r$//' /mnt/c/path/to/HKInvoke/uboot/79_IMAGE"
```

### `tftp2nand` fails when automated

The `tftp2nand` command in the 79_IMAGE script sometimes fails when executed automatically by U-Boot. **Always type it manually** at the `berlin>>` prompt:
```
tftp2nand -d <size> 0x7000000
```
Replace `<size>` with the exact byte count shown at the end of `make firmware` output.

## Device Issues

### No audio output

**Does the ring stay dark, too, since a restart or an update?** Then wait for five minutes. The speaker
starts once more by itself, and everything works again. If you don't want to wait, pull its plug for
ten seconds. Restarting it from the dashboard doesn't help: the chips for the sound and the lights don't
restart with it, and one of them can keep all others from answering. The first page of the dashboard
tells you if that's the case.

Before version 0.2.0, about one in sixty restarts ended like this. Since then, the speaker waits for
the right moment. When you update to 0.2.0, the old version still does the restart, so it can happen
one more time. [What goes on there](hardware.md#dont-cut-off-a-transfer)

If only the sound is missing:

1. Check amp mute state: The IO Expander at I2C 0x20 controls muting. Encore unmutes on startup.
2. Verify DSP firmware loaded: Check `/lsync/encore/encore.log` for DSP upload messages
3. Check ALSA: `aplay -l` should show the sound card; `amixer` shows volume controls

### WiFi won't connect

1. Check logs: `cat /tmp/auto_wifi_firewall.log`
2. Check Encore log: `cat /lsync/encore/encore.log | grep -i network`
3. Manual connect via wpa_cli:
   ```bash
   wpa_cli -i wlan0 status
   wpa_cli -i wlan0 scan
   wpa_cli -i wlan0 scan_results
   ```
4. Connect to the `Invoke-XXXX` AP and use the web UI to configure WiFi

### WiFi drops or reconnects frequently

The Invoke uses a Marvell 88W8887 single-radio combo chip. Common issues:

1. **Check signal quality**: SSH in and run:
   ```bash
   cat /proc/net/wireless          # wlan0 signal level in dBm
   wpa_cli -i wlan0 signal_poll    # detailed signal metrics
   ```
   Below -75 dBm is "Poor" — move the speaker closer to the router or add a WiFi extender.

2. **Power save causing latency**: The WiFi driver defaults to full power save mode. For testing, disable it:
   ```bash
   iwpriv wlan0 powermode 0    # disable power save (CAM = Continuously Aware Mode)
   iwpriv wlan0 deepsleep 0    # disable deep sleep
   ```
   If this fixes the drops, the issue is power management. These settings reset on reboot.

3. **AP band conflict**: The Invoke cannot operate its internal AP and STA (WiFi client) on different frequency bands. If your router is on 5 GHz and the AP is on 2.4 GHz, the driver kills the AP after ~35 seconds. Encore avoids this by switching its AP off once WiFi is connected.

4. **5 GHz DFS channels**: Some 5 GHz channels require Dynamic Frequency Selection (DFS) radar avoidance. The Invoke may have issues with DFS channels. Try switching your router to a non-DFS channel (36, 40, 44, 48, 149, 153, 157, 161, 165).

5. **Scanning for an unreachable saved network**: With the single radio, the AP (`p2p0`) and station (`wlan0`) share one channel. If a saved STA network is out of range, `wpa_supplicant` rescans every channel repeatedly looking for it, and each scan pulls the radio off the AP channel, dropping every AP client (SSH and the dashboard) for the scan window (often about once a minute). The station never associates, so this is not a signal or band-conflict problem. Confirm:
   ```bash
   wpa_cli -i wlan0 status          # wpa_state=SCANNING, no bssid
   wpa_cli -i wlan0 list_networks   # a saved network that is not in range
   ```
   Fix: bring the saved network into range, or remove it so the station stops scanning (`wpa_cli -i wlan0 remove_network <id>` then `save_config`).

### DNS not resolving after WiFi reconnect

Encore manages `/etc/resolv.conf` automatically — it writes the gateway IP from `/proc/net/route` plus Google DNS (8.8.8.8, 8.8.4.4) after every DHCP lease. Verify:
```bash
cat /etc/resolv.conf              # should list your gateway + 8.8.8.8
cat /proc/net/route               # check default gateway exists
ping -c1 8.8.8.8                  # raw IP connectivity (bypasses DNS)
ping -c1 google.com               # DNS resolution test
```

### DHCP fails or takes too long

Encore uses `dhcpcd` with a 15-second timeout and one automatic retry:
```bash
# Manual test:
dhcpcd wlan0 --noarp --timeout 15
# Check lease:
cat /var/run/dhcpcd-wlan0.pid     # should exist if lease active
ifconfig wlan0                    # check for assigned IP
```

Some routers need longer or respond slowly to DHCP from new clients. If consistently failing, check your router's DHCP pool isn't exhausted.

### Useful WiFi diagnostic commands

```bash
# Signal and link quality
cat /proc/net/wireless
wpa_cli -i wlan0 signal_poll

# Connection status
wpa_cli -i wlan0 status

# Driver info and capabilities
iwpriv wlan0

# DNS configuration
cat /etc/resolv.conf

# Network routes
cat /proc/net/route

# RPS (Receive Packet Steering) status
cat /sys/class/net/wlan0/queues/rx-0/rps_cpus    # should be "3" (both cores)

# WiFi scan (while connected)
wpa_cli -i wlan0 scan && sleep 3 && wpa_cli -i wlan0 scan_results
```

> **Do not `kill` the Encore process.** A dirty kill leaves WiFi, the DSP, Bluetooth, and
> the watchdog in undefined states and can require a USB reflash to recover. To restart,
> reboot the device (**Settings > System > Reboot** in the dashboard, or `reboot` over SSH).
> Bluetooth, Spotify, voice, Home Assistant, and the room sensor can also start again by themselves:
> press **Restart** on the Health page. The other parts only start together with the speaker.

### LED ring not responding

If there is no sound either, see [No audio output](#no-audio-output). Otherwise:

1. Check Encore log for MCU I2C errors: `grep -i mcu /lsync/encore/encore.log`
2. The MCU communicates over I2C at address 0x36
3. Reboot the device (**Settings > System > Reboot** in the dashboard, or `reboot` over SSH)

### Bluetooth sound has gaps, or is out of sync with a video

The speaker keeps a small reserve of sound, 100 ms by default, so that short trouble with the radio isn't
heard. If the reserve runs out, there is one gap, and the sound goes on once the reserve is there again.

- **Gaps:** raise `latency_target_ms` in [the configuration](config-reference.md#bluetooth), for example
  to `200`, and restart. The log counts the gaps in lines that begin with `BT A2DP`.
- **A video is ahead of its sound:** lower it, down to `40`.

The speaker plays aptX HD and aptX at 44.1 and 48 kHz, and SBC at 16, 32, 44.1 and 48 kHz. You don't have
to set anything on the phone for that. Version 0.1 played 48 kHz too slowly.

### A phone doesn't find the speaker over Bluetooth

New phones can only see the speaker for two minutes after somebody has pressed its Bluetooth button,
or **Pair a new phone** on the Bluetooth page. The light at the button blinks slowly meanwhile. Only a
speaker that no phone has ever been paired with is always visible. After you forget the last phone,
it takes the button, too.

- **The phone was paired before, but has forgotten the speaker.** Then it counts as a new one. Press
  the button and pair it again.
- **The speaker has forgotten the phone**, for example after a factory reset. Remove the speaker from
  the phone's list, press the button, and pair it again.
- **Another phone is connected.** Pressing the button sends it away for these two minutes.
- **The speaker is part of a group that shows up as one device.** Only one speaker of it takes new
  phones. It blinks, whichever button you have pressed. The Bluetooth page says which one it is, and
  Bluetooth has to be on there.

This is on purpose. A speaker has no screen to compare a number on, so without the button, anyone in
range could pair and play.

**Look through your paired devices once.** Before this rule, anyone in range could pair at any time,
and whoever did still can connect. The list is on the Bluetooth page. **Forget** every device that you
don't know.

### Spotify Connect not appearing

The Stage in the dashboard says how far Spotify is, and what to do if something is wrong.
[Spotify](spotify.md#when-it-doesnt-work) explains each message.

### The speaker doesn't show up in Music Assistant

It is off at first. Switch it on under **Settings > Services**. The Stage then says what is missing,
and [Music Assistant](sendspin.md#when-it-doesnt-work) explains it.

### Web dashboard not loading

1. Check Encore log: `cat /lsync/encore/encore.log`
2. The web server starts with Encore — if Encore is running, the dashboard should be available
3. Try the AP: connect to `Invoke-XXXX` WiFi and access `https://encore.local` or `http://192.168.43.1`

### "This speaker doesn't answer to the name you used"

The dashboard only opens under names that can't belong to a website on the internet, so
that no website can pass itself off as your speaker. Its IP address always works, and so do
`encore.local`, names without a dot, and names ending in `.local`, `.lan`, `.home`,
`.home.arpa`, `.internal` or `.fritz.box`.

If your router gives devices another ending, or you use a domain of your own, either:

- open the dashboard by the speaker's IP address, which your router's device list shows, or
- open **Settings > System > Advanced** in the dashboard, enter the full name, such as
  `speaker.example.com`, under **Extra Host Names**, and save. It works at once, without a
  reboot. Each entry allows exactly that name, and wildcards aren't accepted. The setting
  is `allowed_hosts` in [the configuration](config-reference.md#network).

Only add names whose DNS you or your router control. The speaker's certificate doesn't
cover them, so the browser keeps warning about it even with the CA installed.

### Can't SSH into device

- The user is `root`, and the password is the one you set in the dashboard. A speaker without
  one accepts nobody. See [SSH access](#ssh-access) for how to set or replace it.
- "REMOTE HOST IDENTIFICATION HAS CHANGED" is expected once, after the update that gives each
  speaker its own key and a restart. Forget the old key with `ssh-keygen -R encore.local` (and
  the same for the IP address, if you use it). If it comes up at any other time, find out why
  before you type the password.
- Use legacy SSH options (the device has an old dropbear):
  ```bash
  ssh -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedKeyTypes=+ssh-rsa root@encore.local
  ```
- If IP changed (DHCP), check your router's client list or connect via the AP
- **Nothing else works?** Plug a USB cable from the speaker into your computer. SSH always
  answers there, on port 2222 of `10.55.55.1` with the default password `ridiculous`. See
  [Reaching the device over USB](#reaching-the-device-over-usb) below.
- ADB is not a way in. The stock `init.rc` contains the service, but it is disabled and nothing
  starts it, and the USB port is used for the network link above.

### SSH access

Each speaker has its own root password, and a new speaker accepts nobody until you set one.

The dashboard shows the state under **Settings > System > About**:

| Password | Meaning |
|---|---|
| Default | The old password every speaker had, `ridiculous`, still works. Anyone on your network can log in and control the speaker completely. Set your own. |
| Own | Only the password you set works. |
| Closed | Nobody can log in over WiFi until you set a password. |

**Set or change it:** enter a password there or let the page suggest one, and click **Set**. Two
white lights then circle on the ring. Hold the Bluetooth button on the speaker for a few seconds
to confirm. The page says when to press and whether it worked. The new password counts from the
next login. **Close SSH** removes the password in the same way.

If the page asks you to restart before you log in, do so. The speaker then uses its own SSH key.
Until then it identifies itself with one that is public.

If the page says that someone else is changing the password, don't press the button. The
dashboard has no login, so anyone on your network can ask for a change, but only somebody at
the speaker can confirm it.

**Lost it?** Set a new one the same way. The old one can't be shown, because only a hash of it is
stored. `passwd` on the speaker doesn't work, because the system is read-only.

**Over a USB cable you always get in,** with user `root`, port 2222 and the default password
`ridiculous`:

```bash
ssh -p 2222 -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedKeyTypes=+ssh-rsa root@10.55.55.1
```

This works whatever is set for the WiFi, without Encore, and with a lost password. It only answers
on the cable, never over WiFi. Whoever can plug in a cable could flash the speaker anyway. To
switch Encore back on, for example, delete `/lsync/encore/disabled` there and restart. It is part of
the full firmware, and it needs the speaker's system to start. If that doesn't start either,
flash it again ([flashing.md](flashing.md)).

**Speakers that already ran an older Encore** keep accepting the password every speaker used to
have, `ridiculous`, until you set your own. The dashboard shows a warning until then. If you only
updated the Encore binary, install the full firmware (`rootfs.squashfs`) first. The part that
applies the password at boot is in there. Until then a factory reset leaves SSH as it is too, so
the old password keeps working. Going back to older firmware brings `ridiculous` back.

## HTTPS / TLS Setup

Encore generates a self-signed Certificate Authority (CA) on first boot. All TLS material is stored at `/lsync/encore/tls/`.

**How it works:**

- HTTPS is served on port 443 automatically with no configuration required.
- The CA is valid for 10 years. The server certificate is valid for 825 days and regenerates automatically when the device's IP address or hostname changes, or when its dates stop being right (see Certificate dates below).
- Because the CA is self-signed, browsers will show a certificate warning by default.
- If the speaker cannot make its own certificate (for example `/lsync` is not writable), it falls back to the spare pair installed at `/usr/share/encore/tls/`, and if that is missing or does not match it makes a throwaway certificate in memory. The log line starting with `TLS:` says which one was used. See [TLS fallback pair](build-guide.md#tls-fallback-pair) for what the spare pair is and where it comes from.

**Certificate dates:**

A speaker has no battery-backed clock. It starts at 1 January 1970 and only learns the real date from NTP once it is on the network, which is after the web server already needs its certificate. A certificate made with that 1970 clock is valid only from 1970 to 1972, so every browser reports it as expired, even after you install the CA. Older firmware made its certificates this way and never looked at the dates again.

The current firmware handles it in three ways:

- While the clock is unset, new certificates are dated from the time the firmware was built, which is the earliest the real date can be. They start in the past and last their full term.
- At startup it replaces any certificate that was made with an unset clock. If your speaker was affected, the first start after updating makes a new CA and a new server certificate, and the log says `TLS: the CA certificate was made while the clock was unset, replacing it.`
- Once NTP has set the clock, and then once a day, it checks the dates again. A server certificate that has expired, expires within 30 days, or is not valid yet is replaced, and the speaker starts using the new one without a restart. The CA is replaced the same way when it has expired or is within 90 days of expiring.

Replacing the server certificate needs nothing from you. If the CA is replaced, install `/ca.crt` again the same way as the first time, because the old CA does not vouch for the new server certificate.

One limit remains. A speaker that never gets onto a network cannot learn the date, so it keeps judging by the build date. If its firmware is more than about two years old, the certificate it makes can already be expired. Connecting the speaker to a network once, or updating its firmware, fixes that.

**Getting a green padlock (trusted HTTPS):**

1. Download the CA certificate from `http://encore.local/ca.crt` (or `http://<device-ip>/ca.crt`)
2. Install it in your browser or operating system trust store:
   - **Windows**: Double-click the `.crt` file, select "Install Certificate", choose "Local Machine" or "Current User", place in "Trusted Root Certification Authorities"
   - **macOS**: Double-click the `.crt` file, add to Keychain, then set trust to "Always Trust"
   - **Linux (Chrome/Chromium)**: Go to `chrome://settings/certificates`, import under "Authorities"
   - **Firefox**: Go to Settings > Privacy & Security > Certificates > View Certificates > Authorities > Import
   - **iOS**: Download the `.crt` file in Safari, install the profile in Settings, then enable full trust under Settings > General > About > Certificate Trust Settings
   - **Android**: Settings > Security > Install from storage (varies by manufacturer)
3. After installing the CA, `https://encore.local` will show a green padlock and PWA installation will be available.

**Note:** If you factory-reset the device, a new CA is generated on next boot and you will need to install the new certificate.

## Factory Reset

The writable `/lsync` partition survives all flash methods (USB boot, OTA, etc.).

The simplest way is **Settings > System > Reboot > Factory Reset** in the dashboard. It clears
the settings, the WiFi network, your Spotify login, the paired phones, the keys for Music
Assistant and the voice assistant, the address that may use it without a key, a mute from the button on the back, the HTTPS certificate and all logs, and the speaker comes back in
setup mode. Your SSH password stays. To remove it too, for example before giving the speaker away, use **Close SSH**
above **Factory Reset** first and confirm with the Bluetooth button. SSH is then closed until a new
password is set. A speaker still on the old shared password is closed by the reset.

You can also clear things by hand over SSH, as follows. Leave `/lsync/encore/ssh` alone:
without `root.hash` in it, the speaker accepts the old shared password again.

### Reset Encore Config Only

Removes Encore configuration, crash state, and logs. WiFi may still auto-connect from
previously saved wpa_supplicant networks.

```bash
ssh root@encore.local
rm -f /lsync/encore/config.toml /lsync/encore/config.toml.bad* /lsync/encore/config.toml.tmp /lsync/encore/disabled /lsync/encore/safe_mode /lsync/encore/encore.bad
rm -rf /lsync/encore/crashes /lsync/encore/encore.log* /lsync/encore/panic.log /lsync/data1/logs
reboot
```

### Full Factory Reset

Removes all Encore config AND clears saved WiFi networks. The device will boot into AP-only
mode and present the setup wizard when you connect to the `Invoke-XXXX` access point.

```bash
ssh root@encore.local

# Clear Encore config, and forget all paired phones
rm -f /lsync/encore/bt_* /lsync/encore/sendspin_key /lsync/encore/esphome_key /lsync/encore/wyoming_address /lsync/encore/microphones_muted /lsync/encore/config.toml /lsync/encore/config.toml.bad* /lsync/encore/config.toml.tmp /lsync/encore/disabled /lsync/encore/safe_mode /lsync/encore/encore.bad
rm -rf /lsync/encore/spotify /lsync/encore/tls /lsync/usbg_*.log /lsync/encore/crashes /lsync/encore/encore.log* /lsync/encore/panic.log /lsync/data1/logs

# Clear saved WiFi networks from wpa_supplicant
wpa_cli -i wlan0 list_networks | tail -n +2 | cut -f1 | while read id; do
    wpa_cli -i wlan0 remove_network "$id"
done
wpa_cli -i wlan0 save_config

reboot
```

After reboot, connect to the `Invoke-XXXX` WiFi network (password: `ridiculous`). The captive
portal should open automatically with the setup wizard. If it doesn't, navigate to
`http://192.168.43.1` in your browser.

### Re-enable Encore After Safe Mode

If Encore crashed and entered safe mode, clear the quarantine state:

```bash
rm -f /lsync/encore/encore.bad /lsync/encore/safe_mode /lsync/encore/disabled
reboot
```

## Recovery

### Reaching the device over USB

When WiFi or the access point is unavailable, you can still reach the device over USB. The
firmware brings up a USB network gadget (RNDIS) at boot, so the speaker appears as a USB
network adapter when you plug its USB Mini-B port into a computer. No WiFi is required.

1. Connect a USB cable from the speaker to your computer. On Windows the built-in RNDIS
   driver binds automatically (no install). The speaker runs a small DHCP server on the
   link, so your computer gets an address on its own (pool `10.55.55.10`-`10.55.55.50`).
   The link advertises no gateway and no DNS, so it does not disturb your normal internet
   (for example a phone tether).
2. The speaker is at `10.55.55.1`. Open the dashboard at `http://10.55.55.1/`, or SSH in with
   the password `ridiculous`:
   ```bash
   ssh -p 2222 -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedKeyTypes=+ssh-rsa root@10.55.55.1
   ```
   The same HTTP/WebSocket API and OTA upload that the apps use are available on this link.

The gadget starts automatically at boot and a monitor restarts it if the link drops, so it
works as a recovery channel even when the network is down. If a large transfer (such as an
OTA upload) seems slow, that is expected: the link MTU is fixed at 400 bytes to keep the
controller stable, which caps throughput (measured around 7 MB/s) but is fine for the
dashboard, SSH, and OTA.

See [usb-access.md](usb-access.md) for the full setup and the gadget build details.

### Device won't boot

The device can always be recovered via USB boot mode:

1. Connect the USB cable and unplug the power
2. Hold the reset button (pinhole on the back) and connect the power
3. Still holding reset, press mic-mute 4 times
4. Release reset when the light ring shows yellow
5. Flash the firmware with `uboot/run.bat`

See [flashing.md](flashing.md) for the full procedure.

### Persistent storage corrupted

If `/lsync` is corrupted and causing boot issues, flashing a fresh image does not help, because it leaves `/lsync` alone. There is no tested way to clear only this partition from U-Boot. Do not use the `nanderase 0 2048` command from the examples in Harman's package: it erases the whole chip, including the bootloader and the factory data that only your speaker has. The rootfs itself is read-only (SquashFS), so corruption only affects the writable yaffs2 partitions.

## Crash Diagnostics

Encore captures subsystem crashes in a persistent ring buffer at `/lsync/encore/crashes/`.
Each crash is stored as a timestamped JSON file with the subsystem name, the error message,
and the number of restarts. The last 16 crashes are retained.

### Viewing Crashes

**Via web dashboard**: open **Settings > System > Crash log**.

**Via REST API**:
```bash
# All crashes
curl -k https://encore.local/api/crashes

# Last crash for a specific subsystem
curl -k https://encore.local/api/crashes/bluetooth
```

**Via SSH**:
```bash
ls /lsync/encore/crashes/
cat /lsync/encore/crashes/*.json
```

### Debug Mode

You can choose per subsystem what happens after a crash:

| Mode | Behavior |
|------|----------|
| `production` | Default. A failed subsystem restarts: audio, network, web, watchdog, and services (which shares the speaker among the music services) always, the others up to three times. |
| `hold` | Failed subsystems freeze for dashboard inspection instead of restarting. |
| `trace` | Accepted, but has no function yet. |

Set it in the dashboard under **Settings > Network > Developer**, or with the WebSocket command
`SetDebugMode`. The choice lasts until the next restart. **Restart** on the Health page starts a held
subsystem again, if there is that button for it.

### Hardware Debug API

For hardware investigation, Encore exposes debug endpoints (GPIO and UART probing).
These are for development use only — GPIO operations can cause CPU core pegging
if used incorrectly.

| Endpoint | Method | Purpose |
|----------|--------|---------|
| `/api/debug/gpio/state` | GET | Read all GPIO pin states |
| `/api/debug/gpio/pin/{pin}` | GET | Read specific GPIO pin |
| `/api/debug/gpio/pin/{pin}/export` | POST | Export a GPIO pin |
| `/api/debug/gpio/pin/{pin}/unexport` | POST | Unexport a GPIO pin |
| `/api/debug/uart/probe` | POST | Probe MCU UART (ttyS1) |
| `/api/debug/uart/send` | POST | Send command via UART |
| `/api/debug/uart/status` | GET | UART connection status |
| `/api/debug/gpio/init` | POST | Initialize GPIO pins for DSP SPI |
| `/api/debug/gpio/deinit` | POST | Deinitialize GPIO pins |
| `/api/debug/uart/close` | POST | Close UART connection |

See [architecture.md](architecture.md) for the full REST API reference.

## Logs

Encore writes `/lsync/encore/encore.log` for the current boot. At startup the previous
run's log is rotated to `/lsync/encore/encore.log.prev` (rather than truncated), so the log
of a run that crashed or was rebooted by the watchdog survives into the next boot. The log is also
rotated when it reaches 16 MB, so the two files together never take more than 32 MB.

If a run dies from an uncaught panic, a one-line record with the file and line is appended
to `/lsync/encore/panic.log` and flushed to NAND immediately — this is the place to look
when a binary starts and then disappears, since it survives even a watchdog reboot.

| File | Purpose |
|------|---------|
| `/lsync/encore/encore.log` | Encore runtime log (current boot) |
| `/lsync/encore/encore.log.prev` | Previous log (rotated at startup or at 16 MB) |
| `/lsync/encore/panic.log` | Appended panic records (file:line), flushed to disk |
| `/tmp/supervisor.log` | Supervisor startup/crash log |
| `/tmp/auto_wifi_firewall.log` | WiFi connection |
| `/tmp/start_ap.log` | Access point |
| `/lsync/data1/logs/boot.log` | Boot log, if `S02bootlog` has run (see [architecture.md](architecture.md#boot-sequence)). The one before is `boot.prev.log` |
| `/lsync/data1/logs/dmesg.log` | Kernel messages at boot (`dmesg-30s.log` and `dmesg-120s.log` are taken later) |
| `/lsync/usbg_boot.log`, `/lsync/usbg_monitor.log` | USB network gadget |
