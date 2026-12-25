//! Access Point lifecycle management.
//!
//! Monitors and manages the AP on the p2p0 interface. Default SSID is
//! `Invoke-XXXX` where XXXX is the last 4 hex digits of the WiFi MAC.
//! Primary: hostapd (WPA2). Fallback: Marvell uAP firmware mode (open).
//!
//! The Marvell mlan driver has two critical limitations:
//! 1. Once hostapd is killed, nl80211 can't reinitialize (entropy + state).
//! 2. Single-radio chip can't run AP on 2.4GHz while STA is on 5GHz —
//!    the driver kills hostapd after ~35s when bands differ.
//!
//! When hostapd fails to restart, `uaputl.exe` can start the AP in
//! firmware mode. WPA2 is not supported via uaputl on p2p0, so the
//! fallback AP runs as an open network.

use anyhow::Result;
use encore_common::config::{EncoreConfigFile, NetworkConfig};
use std::ops::RangeInclusive;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use tracing::{info, warn};

const AP_SCRIPT: &str = "/sbin/start_ap.sh";
const AP_IFACE: &str = "p2p0";
const AP_IP: &str = "192.168.43.1";
const LEASE_FILE: &str = "/tmp/dnsmasq-ap.leases";
const UAPUTL: &str = "uaputl.exe";
const DNSMASQ_CONF: &str = "/tmp/dnsmasq-ap.conf";
const DNSMASQ_PID: &str = "/tmp/dnsmasq-ap.pid";

/// Track hostapd restart failures. After MAX_HOSTAPD_RETRIES, use uaputl.
static HOSTAPD_FAILURES: AtomicU8 = AtomicU8::new(0);
const MAX_HOSTAPD_RETRIES: u8 = 2;

/// Whether we're running in uaputl mode (only set after hostapd exhausts retries).
/// When false, is_ap_running() skips the uaputl check (which can hang the driver).
static USING_UAPUTL: AtomicBool = AtomicBool::new(false);

/// Guard against concurrent AP restarts. The monitor loop skips AP health
/// checks while this is true, preventing races with startup or resets.
static AP_RESTARTING: AtomicBool = AtomicBool::new(false);

/// Check if an AP restart is in progress. Used by the monitor loop to
/// skip AP health checks and avoid spawning duplicate restarts.
pub fn is_restarting() -> bool {
    AP_RESTARTING.load(Ordering::Relaxed)
}

/// Set the restarting flag directly. Used by the TX-error reset path
/// which needs to hold the flag across stop + reset + start.
pub fn set_restarting(v: bool) {
    AP_RESTARTING.store(v, Ordering::SeqCst);
}

/// RAII guard that holds AP_RESTARTING. While held, every lock-aware AP-up path
/// (ensure_ap, start_ap_on_band) CAS-bails ("restart already in progress") and
/// the monitor loop's AP-health gate (`!is_restarting()`) skips its restart — so
/// the holder owns the radio. Released on Drop, including panic unwind.
pub struct ApLock {
    _private: (),
}

impl Drop for ApLock {
    fn drop(&mut self) {
        AP_RESTARTING.store(false, Ordering::SeqCst);
    }
}

/// Acquire AP_RESTARTING with a bounded blocking wait, returning a guard that
/// releases it on Drop. The WiFi connect path uses this to keep the AP down for
/// the whole association window without any other actor re-upping it.
///
/// Blocks (polling) until the CAS succeeds or `timeout` elapses. ensure_ap holds
/// the lock across its full hostapd→uaputl sequence (~9s worst case), so a 12s
/// budget waits out an in-flight bring-up. On timeout we proceed anyway (and the
/// returned guard still clears the flag on Drop) — a stuck flag must never block
/// association forever, and clearing it on Drop self-heals a previously-stranded
/// flag.
pub fn acquire_restart_lock(timeout: std::time::Duration) -> ApLock {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if AP_RESTARTING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return ApLock { _private: () };
        }
        if std::time::Instant::now() >= deadline {
            warn!(
                "AP: restart lock contended for {:?}, proceeding (radio may be contested)",
                timeout
            );
            return ApLock { _private: () };
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Start AP without acquiring the restart lock. Caller must hold it.
pub fn ensure_ap_unlocked() -> Result<()> {
    if is_ap_running() {
        return Ok(());
    }
    ensure_ap_inner()
}

/// Check if the AP is currently running.
/// Checks hostapd first (primary). Only checks uaputl if we're in uaputl mode
/// (uaputl.exe can hang the Marvell driver during interface resets).
pub fn is_ap_running() -> bool {
    // Primary: hostapd alive AND p2p0 has IP
    let hostapd_alive = Command::new("pgrep")
        .arg("hostapd")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    // Require the BSS to actually be beaconing (carrier up), not just hostapd
    // alive + IP set. A hostapd whose BSS failed to start (e.g. a DFS channel)
    // stays alive with the IP configured but never raises carrier.
    if hostapd_alive && interface_has_ip(AP_IFACE, AP_IP) && interface_is_running(AP_IFACE) {
        return true;
    }

    // Only check uaputl if we've actually entered uaputl mode.
    // Calling uaputl.exe on a freshly-reset interface can hang indefinitely.
    if USING_UAPUTL.load(Ordering::Relaxed) {
        return is_uaputl_bss_started() && interface_has_ip(AP_IFACE, AP_IP);
    }

    false
}

/// Check if the Marvell uAP BSS is started via uaputl.
fn is_uaputl_bss_started() -> bool {
    Command::new(UAPUTL)
        .args(["-i", AP_IFACE, "sys_cfg_bss_status"])
        .output()
        .map(|out| {
            let text = String::from_utf8_lossy(&out.stdout);
            text.contains("started")
        })
        .unwrap_or(false)
}

/// Wait for AP to come up (boot script is starting it).
/// Returns true if AP is running within the timeout.
pub fn wait_for_ap(timeout_secs: u32) -> bool {
    for i in 0..timeout_secs * 2 {
        if is_ap_running() {
            if i > 0 {
                info!("AP: ready after {}ms", i * 500);
            } else {
                info!("AP: already running");
            }
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    warn!("AP: not running after {}s timeout", timeout_secs);
    false
}

/// Ensure AP is running. Tries hostapd first, falls back to uaputl.
/// Uses AP_RESTARTING flag to prevent concurrent restarts.
pub fn ensure_ap() -> Result<()> {
    if is_ap_running() {
        return Ok(());
    }

    // Acquire restart lock — if another thread is already restarting, bail out.
    if AP_RESTARTING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        info!("AP: restart already in progress, skipping");
        return Ok(());
    }

    // Re-check after acquiring lock (may have come up while we waited)
    if is_ap_running() {
        AP_RESTARTING.store(false, Ordering::SeqCst);
        return Ok(());
    }

    let result = ensure_ap_inner();
    AP_RESTARTING.store(false, Ordering::SeqCst);
    result
}

/// Inner AP startup logic. Caller must hold AP_RESTARTING lock.
fn ensure_ap_inner() -> Result<()> {
    let failures = HOSTAPD_FAILURES.load(Ordering::Relaxed);
    if failures < MAX_HOSTAPD_RETRIES {
        // Start hostapd directly — do NOT delegate to start_ap.sh because
        // it exits early when Encore is running (we ARE Encore).
        info!("AP: starting hostapd (attempt {})", failures + 1);

        let (ap_ssid, ap_pass) = read_ap_credentials();
        let config = format!(
            "interface={iface}\n\
             driver=nl80211\n\
             ssid={ssid}\n\
             hw_mode=g\n\
             channel=6\n\
             ieee80211n=1\n\
             ctrl_interface=/data/wifi\n\
             ignore_broadcast_ssid=0\n\
             wpa=2\n\
             wpa_passphrase={pass}\n\
             wpa_key_mgmt=WPA-PSK\n\
             wpa_pairwise=CCMP\n\
             rsn_pairwise=CCMP\n",
            iface = AP_IFACE,
            ssid = ap_ssid,
            pass = ap_pass,
        );

        std::fs::create_dir_all("/data/wifi").ok();
        let _ = std::fs::write("/data/wifi/hostapd_ap.conf", &config);

        let _ = Command::new("killall").arg("hostapd").output();
        std::thread::sleep(std::time::Duration::from_millis(500));

        let _ = Command::new("/bin/hostapd")
            .args(["-B", "/data/wifi/hostapd_ap.conf"])
            .status();

        // Set the AP IP up-front so the poll can break the instant the BSS beacons
        // and is_ap_running reflects the AP as soon as it is up.
        let _ = Command::new("ifconfig")
            .args([AP_IFACE, AP_IP, "netmask", "255.255.255.0", "up"])
            .status();

        // Poll for the BSS to actually beacon (carrier up). Concurrent AP+STA
        // bring-up beacons slower than AP-only — allow ~15s.
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            if interface_has_ip(AP_IFACE, AP_IP) && interface_is_running(AP_IFACE) {
                break;
            }
        }

        ensure_dnsmasq();

        if is_ap_running() {
            info!("AP: started successfully via hostapd");
            HOSTAPD_FAILURES.store(0, Ordering::Relaxed);
            super::AP_FREQ_MHZ.store(2437, std::sync::atomic::Ordering::Relaxed);
            return Ok(());
        }

        let new_failures = HOSTAPD_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
        warn!(
            "AP: hostapd failed ({}/{})",
            new_failures, MAX_HOSTAPD_RETRIES
        );
    }

    // Fallback: Marvell uAP firmware mode
    ensure_ap_uaputl()
}

/// Start AP via Marvell uAP firmware mode (uaputl.exe).
/// This bypasses hostapd entirely and uses the WiFi firmware's built-in AP.
/// Limitation: WPA2 not supported on p2p0 via uaputl — runs as open network.
fn ensure_ap_uaputl() -> Result<()> {
    info!("AP: starting via uaputl (firmware mode, open network)");

    // Reset the uAP to clean state
    let _ = Command::new(UAPUTL)
        .args(["-i", AP_IFACE, "sys_reset"])
        .output();
    std::thread::sleep(std::time::Duration::from_secs(1));

    // Stop BSS if it auto-started after reset
    let _ = Command::new(UAPUTL)
        .args(["-i", AP_IFACE, "bss_stop"])
        .output();
    std::thread::sleep(std::time::Duration::from_millis(500));

    // Configure SSID (use same default as hostapd path)
    let ssid = default_ap_ssid();
    let _ = Command::new(UAPUTL)
        .args(["-i", AP_IFACE, "sys_cfg_ssid", &ssid])
        .output();

    // Start BSS (auto channel/rates from firmware)
    let start_out = Command::new(UAPUTL)
        .args(["-i", AP_IFACE, "bss_start"])
        .output();

    if let Ok(out) = &start_out {
        let text = String::from_utf8_lossy(&out.stdout);
        if text.contains("successful") || text.contains("already started") {
            info!("AP: uaputl BSS started");
        } else {
            warn!("AP: uaputl bss_start: {}", text.trim());
        }
    }

    std::thread::sleep(std::time::Duration::from_secs(2));

    // Set IP
    let _ = Command::new("ifconfig")
        .args([AP_IFACE, AP_IP, "netmask", "255.255.255.0", "up"])
        .status();

    // Ensure dnsmasq is running for DHCP
    ensure_dnsmasq();

    if interface_has_ip(AP_IFACE, AP_IP) {
        warn!("AP: running in uaputl mode (OPEN network — no WPA2)");
        USING_UAPUTL.store(true, Ordering::Relaxed);
        // uaputl uses firmware default (2.4GHz auto channel)
        super::AP_FREQ_MHZ.store(2437, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    } else {
        warn!("AP: uaputl fallback also failed");
        Ok(())
    }
}

/// Ensure dnsmasq is running for AP DHCP.
fn ensure_dnsmasq() {
    // Check if dnsmasq is already running via pidfile
    if let Ok(pid_str) = std::fs::read_to_string(DNSMASQ_PID) {
        let pid = pid_str.trim();
        if !pid.is_empty()
            && Command::new("kill")
                .args(["-0", pid])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        {
            return; // dnsmasq already running
        }
    }

    // Write dnsmasq config if missing
    if !std::path::Path::new(DNSMASQ_CONF).exists() {
        let conf = format!(
            "interface={iface}\n\
             bind-interfaces\n\
             listen-address={ip}\n\
             except-interface=lo\n\
             dhcp-range=192.168.43.100,192.168.43.155,255.255.255.0,12h\n\
             dhcp-option=option:router,{ip}\n\
             dhcp-authoritative\n\
             no-resolv\n\
             no-poll\n\
             no-hosts\n\
             no-negcache\n\
             user=root\n\
             pid-file={pid}\n\
             dhcp-leasefile={lease}\n\
             address=/#/{ip}\n\
             dhcp-option=6,{ip}\n\
             dhcp-option=114,http://{ip}/\n",
            iface = AP_IFACE,
            ip = AP_IP,
            pid = DNSMASQ_PID,
            lease = LEASE_FILE,
        );
        let _ = std::fs::write(DNSMASQ_CONF, conf);
    }

    info!("AP: starting dnsmasq");
    // /bin/dnsmasq does NOT daemonize on this device (it runs in the foreground),
    // so a plain .status() blocks forever in waitpid — which parked the network
    // monitor that awaits the AP reconcile. Start it detached (background + own
    // session) so it survives and the call returns immediately.
    let _ = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "/bin/dnsmasq -C {} </dev/null >/dev/null 2>&1 &",
            DNSMASQ_CONF
        ))
        .status();
}

/// Start AP on the same band as the given STA frequency.
/// Writes a custom hostapd config with the appropriate hw_mode and channel,
/// then starts hostapd.
pub fn start_ap_on_band(sta_freq_mhz: u32) -> Result<()> {
    // Bounded-wait for any in-flight AP op, then proceed. Using the RAII lock
    // (not a raw CAS that silently bails) means this is an explicit "bring the AP
    // up on this band" request that always runs, and the guard clears the flag on
    // return — so a flag left stuck by a previously-abandoned restart self-heals
    // after the timeout instead of wedging every future bring-up.
    let _lock = acquire_restart_lock(std::time::Duration::from_secs(12));
    start_ap_on_band_inner(sta_freq_mhz)
}

fn start_ap_on_band_inner(sta_freq_mhz: u32) -> Result<()> {
    let (hw_mode, channel) = super::wpa::freq_to_ap_channel(sta_freq_mhz);
    info!(
        "AP: starting on band hw_mode={} channel={} (STA freq={}MHz)",
        hw_mode, channel, sta_freq_mhz
    );

    // Read AP credentials from config.toml or use defaults
    let (ap_ssid, ap_pass) = read_ap_credentials();

    let ieee80211ac = if hw_mode == "a" {
        "ieee80211ac=1\n"
    } else {
        ""
    };

    let config = format!(
        "interface={iface}\n\
         driver=nl80211\n\
         ssid={ssid}\n\
         hw_mode={hw_mode}\n\
         channel={channel}\n\
         ieee80211n=1\n\
         {ieee80211ac}\
         ctrl_interface=/data/wifi\n\
         ignore_broadcast_ssid=0\n\
         wpa=2\n\
         wpa_passphrase={pass}\n\
         wpa_key_mgmt=WPA-PSK\n\
         wpa_pairwise=CCMP\n\
         rsn_pairwise=CCMP\n",
        iface = AP_IFACE,
        ssid = ap_ssid,
        hw_mode = hw_mode,
        channel = channel,
        ieee80211ac = ieee80211ac,
        pass = ap_pass,
    );

    std::fs::create_dir_all("/data/wifi").ok();
    std::fs::write("/data/wifi/hostapd_ap.conf", &config)
        .map_err(|e| anyhow::anyhow!("failed to write hostapd config: {}", e))?;

    // Kill existing hostapd
    let _ = Command::new("killall").arg("hostapd").output();
    std::thread::sleep(std::time::Duration::from_millis(500));

    // Start hostapd in daemon mode
    let status = Command::new("/bin/hostapd")
        .args(["-B", "/data/wifi/hostapd_ap.conf"])
        .status()
        .map_err(|e| anyhow::anyhow!("failed to start hostapd: {}", e))?;

    if !status.success() {
        warn!("AP: hostapd exited with {}", status);
    }

    // Set the AP IP up-front (release_radio brought p2p0 down, clearing it). Doing
    // it before the poll means the poll can break the instant the BSS beacons, and
    // is_ap_running (which checks the IP) reflects the AP as soon as it is up.
    let _ = Command::new("ifconfig")
        .args([AP_IFACE, AP_IP, "netmask", "255.255.255.0", "up"])
        .status();

    // Poll for the BSS to actually beacon (carrier up). Concurrent AP+STA bring-up
    // beacons noticeably slower than AP-only, so allow up to ~15s.
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if interface_has_ip(AP_IFACE, AP_IP) && interface_is_running(AP_IFACE) {
            break;
        }
    }

    ensure_dnsmasq();

    if interface_has_ip(AP_IFACE, AP_IP) && interface_is_running(AP_IFACE) {
        info!("AP: started on hw_mode={} ch{}", hw_mode, channel);
        HOSTAPD_FAILURES.store(0, Ordering::Relaxed);
        // Cache AP frequency for NetworkState reporting
        let freq_mhz = channel_to_freq(hw_mode, channel);
        super::AP_FREQ_MHZ.store(freq_mhz, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    } else {
        warn!("AP: failed to start on hw_mode={} ch{}", hw_mode, channel);
        Err(anyhow::anyhow!(
            "AP failed to start on hw_mode={} ch{}",
            hw_mode,
            channel
        ))
    }
}

/// Generate default AP SSID from WiFi MAC address.
/// Returns `Invoke-XXXX` where XXXX is the last 4 hex digits of the MAC.
pub fn default_ap_ssid() -> String {
    let mac = std::fs::read_to_string("/sys/class/net/wlan0/address")
        .or_else(|_| std::fs::read_to_string("/sys/class/net/p2p0/address"))
        .unwrap_or_default();
    let mac = mac.trim();
    // MAC format: "aa:bb:cc:dd:ee:ff" — take last 4 hex chars (ee:ff → eeff)
    let suffix: String = mac
        .chars()
        .rev()
        .take(5)
        .filter(|c| *c != ':')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if suffix.len() == 4 {
        format!("Invoke-{}", suffix.to_ascii_uppercase())
    } else {
        "Invoke".to_string()
    }
}

/// The password of the speaker's own WiFi, unless there is another one in the settings.
pub const USUAL_PASSWORD: &str = "ridiculous";

/// Read AP SSID and password from `/lsync/encore/config.toml`, with defaults.
fn read_ap_credentials() -> (String, String) {
    let path = std::path::Path::new(super::CONFIG_PATH);
    let config = EncoreConfigFile::load(path).unwrap_or_default().network;
    let (ssid, password) = credentials(&config);
    // Never what it says: everyone at home can read the log.
    let is_ignored = |own: &Option<String>, used: &str| {
        own.as_deref()
            .is_some_and(|own| !own.is_empty() && own != used)
    };
    if is_ignored(&config.ap_ssid, &ssid) {
        warn!("AP: ap_ssid can't be used, it has to be 1 to 32 bytes in one line");
    }
    if is_ignored(&config.ap_password, &password) {
        warn!("AP: ap_password can't be used, it has to be 8 to 63 bytes in one line. The usual one counts");
    }
    (ssid, password)
}

/// The name and password of the speaker's own WiFi.
///
/// keep: what hostapd can't use counts as not set. It reads both from a file, where a line break would
/// add a setting of somebody else's. And with a password that is too short it doesn't start, and then the
/// speaker opens a network without any.
pub fn credentials(config: &NetworkConfig) -> (String, String) {
    let own = |text: &Option<String>, bytes: RangeInclusive<usize>| {
        let fits = |t: &String| bytes.contains(&t.len()) && !t.contains(char::is_control);
        text.clone().filter(fits)
    };
    (
        own(&config.ap_ssid, 1..=32).unwrap_or_else(default_ap_ssid),
        own(&config.ap_password, 8..=63).unwrap_or_else(|| USUAL_PASSWORD.into()),
    )
}

/// Stop AP by killing hostapd and AP's dnsmasq (via pidfile, not killall).
/// Also stops uaputl BSS if running in firmware mode.
pub fn stop_ap() -> Result<()> {
    info!("AP: stopping");
    let _ = Command::new("killall").arg("hostapd").output();
    // Also stop uaputl BSS
    let _ = Command::new(UAPUTL)
        .args(["-i", AP_IFACE, "bss_stop"])
        .output();
    // Kill AP's dnsmasq via its pidfile.
    if let Ok(pid) = std::fs::read_to_string(DNSMASQ_PID) {
        let pid = pid.trim();
        if !pid.is_empty() {
            let _ = Command::new("kill").arg(pid).output();
        }
    }
    Ok(())
}

/// Count connected AP clients from the DHCP lease file.
pub fn client_count() -> u8 {
    std::fs::read_to_string(LEASE_FILE)
        .map(|content| content.lines().filter(|l| !l.trim().is_empty()).count() as u8)
        .unwrap_or(0)
}

/// Convert hostapd hw_mode + channel to frequency in MHz.
fn channel_to_freq(hw_mode: &str, channel: u8) -> u32 {
    if hw_mode == "a" {
        5000 + (channel as u32) * 5
    } else if channel <= 13 {
        2407 + (channel as u32) * 5
    } else {
        2484
    }
}

/// Parse TX error/packet counts and determine if AP is unhealthy.
/// Unhealthy = TX errors > 0 AND TX packets == 0 (interface broken).
fn parse_tx_health(errors: u64, packets: u64) -> bool {
    errors > 0 && packets == 0
}

/// Check if p2p0 has TX errors with no successful packets (broken interface).
pub fn has_tx_errors() -> bool {
    let tx_errors = std::fs::read_to_string("/sys/class/net/p2p0/statistics/tx_errors")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let tx_packets = std::fs::read_to_string("/sys/class/net/p2p0/statistics/tx_packets")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    parse_tx_health(tx_errors, tx_packets)
}

/// Free the single radio for the STA: stop the AP daemons AND bring the AP
/// interface down. Killing hostapd / `uaputl bss_stop` alone does not reliably
/// release the channel on the Marvell firmware uAP — the interface must go down.
/// `ensure_ap()` brings it back up afterward (ensure_ap_inner re-ups p2p0 with
/// an explicit ifconfig even if hostapd doesn't).
pub fn release_radio() {
    info!("AP: releasing radio for STA (stop AP + p2p0 down)");
    let _ = stop_ap();
    let _ = Command::new("ifconfig").args([AP_IFACE, "down"]).status();
}

/// Reset p2p0 interface (down/up cycle) to clear stale driver state.
pub fn reset_interface() {
    info!("AP: resetting p2p0 interface to clear TX errors");
    let _ = Command::new("ifconfig").args([AP_IFACE, "down"]).status();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let _ = Command::new("ifconfig").args([AP_IFACE, "up"]).status();
    std::thread::sleep(std::time::Duration::from_secs(1));
}

/// True if the interface's netif carrier is up — for a uAP this means the BSS is
/// actually beaconing, not merely that hostapd is alive. A hostapd that started
/// but whose BSS never came up (e.g. a DFS channel) leaves carrier down.
///
/// We read `carrier` (not the IFF_RUNNING flag bit): the Marvell driver does NOT
/// set IFF_RUNNING on the uAP interface in concurrent AP+STA mode — only in
/// AP-only mode — so the flag is a false negative when an STA is also up. The
/// netif carrier (and operstate) reflect a live beaconing BSS in both modes.
/// `carrier` reads as "1" when up; a down interface returns an error → not up.
fn interface_is_running(iface: &str) -> bool {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/carrier"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

/// Check if a network interface has a specific IP address.
fn interface_has_ip(iface: &str, expected_ip: &str) -> bool {
    Command::new("ifconfig")
        .arg(iface)
        .output()
        .map(|out| {
            let text = String::from_utf8_lossy(&out.stdout);
            text.contains(expected_ip)
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_hostapd_cant_use_counts_as_not_set() {
        let with = |ssid: &str, password: &str| {
            credentials(&NetworkConfig {
                ap_ssid: Some(ssid.into()),
                ap_password: Some(password.into()),
                ..Default::default()
            })
        };
        let (long, longer) = ("x".repeat(32), "y".repeat(63));
        for (ssid, password) in [
            ("Küche 2", "zwölf # = \"8\""),
            (&*long, &*longer),
            ("x", "8 bytes!"),
        ] {
            assert_eq!(
                with(ssid, password),
                (ssid.to_string(), password.to_string())
            );
        }
        let usual = credentials(&NetworkConfig::default());
        assert_eq!(usual, (default_ap_ssid(), USUAL_PASSWORD.to_string()));
        let (too_long, far_too_long) = ("x".repeat(33), "y".repeat(64));
        for (ssid, password) in [
            ("", ""),
            (&*too_long, "7 bytes"),
            ("Invoke\nwpa=0", "password\nwpa=0"),
            ("Invoke\r", &*far_too_long),
            ("Invoke\0", "password\n"),
        ] {
            assert_eq!(with(ssid, password), usual, "{ssid:?}");
        }
    }

    #[test]
    fn tx_health_no_errors() {
        assert!(!parse_tx_health(0, 100));
    }

    #[test]
    fn tx_health_errors_with_no_packets_is_broken() {
        assert!(parse_tx_health(10, 0));
    }

    #[test]
    fn tx_health_errors_with_packets_is_ok() {
        // Some TX errors but packets are flowing — not broken
        assert!(!parse_tx_health(2, 500));
    }

    #[test]
    fn tx_health_zero_everything_is_ok() {
        // Fresh interface, no traffic yet — not broken
        assert!(!parse_tx_health(0, 0));
    }

    #[test]
    fn channel_to_freq_2g() {
        assert_eq!(channel_to_freq("g", 1), 2412);
        assert_eq!(channel_to_freq("g", 6), 2437);
        assert_eq!(channel_to_freq("g", 11), 2462);
    }

    #[test]
    fn channel_to_freq_5g() {
        assert_eq!(channel_to_freq("a", 36), 5180);
        assert_eq!(channel_to_freq("a", 149), 5745);
    }
}
