# Group Troubleshooting Report — 2026-12-30

Field report from two Harman Kardon Invoke speakers (`Encore-Upstairs`,
`Encore-LivingRoom`) on a Netgear router with Smart Connect, running Encore
`7ea98f7` (PR #82) plus the `wifi_band` fix in commit `459b095`.

## Symptoms

- Speakers in the same group name (`Whole-Home-Audio`) reported
  "no peers discovered" even though both dashboards were up.
- After discovery, the follower dropped to `standalone` and the clock offset
  froze at ±231 s.
- Upstairs dropped Wi-Fi for ~30 s at a time; living room skipped a lot,
  upstairs skipped a little.

## Root causes (each proven by test)

1. **Accidental AP mode.** A long-press of the mic-mute button (Bluetooth
   button's neighbor) sent `Button: WiFi setup requested` →
   `EnterApMode`. Encore entered `ApOnly` state; the AP watchdog restarted
   `p2p0` every ~5 s (hostapd failed 2/2, fell back to open-network uaputl,
   TX packets 0, TX errors 76), churning the single radio. Proven by log
   sequence `Button: WiFi setup requested` → `Network: entering AP mode
   (command)` → AP restart loop, and by `AP: stopping` /
   `Network: AP off after WiFi connect` once the STA reconnected.
   Fix: dashboard Network page → connect to the saved SSID (scan is
   unreliable during the churn).

2. **Band split under Smart Connect.** The router steers each speaker to
   its nearest band: upstairs associated on 2422 MHz (2.4 GHz), living room
   on 5500 MHz (5 GHz). mDNS multicast does not cross bands, so peers never
   discovered each other. Proven by `/api/wifi/scan` on each speaker and by
   forcing upstairs to 5 GHz (`wpa_cli set_network 0 freq_list …` +
   `select_network`): discovery appeared immediately (follower, buffer 100%,
   loss 0%). Permanent fix: `wifi_band = "5g"` in `[network]` of
   `config.toml` (commit `459b095`) restricts association via
   `wpa_supplicant freq_list`.

3. **Stale `freq_list` workaround.** The manual SSH `freq_list` is wiped when
   Encore re-adds the network, so it only survived until the next reconnect —
   the config-file setting is required.

## Non-causes (tested, disproven)

- Weak signal: −37 to −41 dBm both speakers.
- Power-save / deep sleep: `ps_mode=0`, `deep_sleep=0`.
- DFS channel: 2422 MHz / 20 MHz, 2.4 GHz.
- Reboots: uptime kept climbing during drops (Wi-Fi drops, not reboots).

## Result

Both speakers on 5 GHz with `wifi_band = "5g"`: discovery, election
(upstairs leader, living room follower), buffer health 100%, packet loss 0%,
music plays in group with no audible skipping.

## Follow-ups

- Dashboard: expose `wifi_band` (2.4 / 5 / auto) in the Network page so it
  can be set without editing `config.toml`.
- Consider warning when peers exist on a different band than ours.
