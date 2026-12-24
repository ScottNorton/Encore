//! REST API endpoints.
//!
//! Read-only system metrics from /proc. Config management via TOML.
//! These endpoints work independently of inter-subsystem channels.

use crate::plugin::desk::Refused;
use crate::plugin::Cover;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use encore_common::config::EncoreConfigFile;
use encore_common::protocol::{CpuCoreSnapshot, DiskUsage, NetInterfaceSnapshot};
use encore_common::service::Change;
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::{debug, info, warn};

const CONFIG_PATH: &str = "/lsync/encore/config.toml";
const OTA_NEXT_PATH: &str = "/lsync/encore/encore_next";
pub const MAX_UPDATE_SIZE: usize = 16 * 1024 * 1024; // 16 MB
const FIRMWARE_STAGING_PATH: &str = "/run/firmware_upload.squashfs";
const ROOTFS_MAX: usize = 84_824_064; // 84.8 MB — NAND partition limit

/// GET /api/setup — returns setup mode status.
/// Dashboard uses this to redirect to the setup wizard on first boot.
pub async fn setup_handler() -> Json<Value> {
    let needs_setup = !std::path::Path::new(CONFIG_PATH).exists();
    Json(json!({ "setup_required": needs_setup }))
}

/// POST /api/setup/complete — finalize first-boot setup.
/// Creates the config file with the device name.
pub async fn setup_complete_handler(
    State(state): State<Arc<super::AppState>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let device_name = body
        .get("device_name")
        .and_then(|v| v.as_str())
        .unwrap_or("Encore")
        .to_string();
    info!("Setup: completing (name={})", device_name);

    // The file may already have WiFi creds from SetWifi during setup.
    let saved = state.services.settings.replace(|cfg| {
        cfg.device.name = device_name;
    });
    match saved {
        Ok(_) => {
            info!("Setup: config saved to {}", CONFIG_PATH);
            (StatusCode::OK, Json(json!({ "status": "complete" })))
        }
        Err(e) => {
            warn!("Setup: config save failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("save failed: {}", e) })),
            )
        }
    }
}

/// GET /api/system — system metrics from procfs.
pub async fn system_handler() -> Json<Value> {
    debug!("API: /api/system");
    Json(json!({
        "uptime": read_uptime(),
        "cpu": read_cpu(),
        "memory": read_memory(),
        "load": read_loadavg(),
        "firmware": encore_common::VERSION,
    }))
}

/// Config keys that hold secrets. Never returned by GET /api/config, and
/// preserved from the on-disk config when a POST omits or blanks them.
const SECRET_KEYS: &[(&str, &str)] = &[
    ("network", "wifi_password"),
    ("network", "ap_password"),
    ("homeassistant", "mqtt_password"),
    ("vpn", "private_key"),
    ("vpn", "peer_preshared_key"),
];

/// Strip secret values from a parsed config before it leaves the device.
fn redact_secrets(val: &mut toml::Value) {
    for (section, key) in SECRET_KEYS {
        if let Some(table) = val.get_mut(*section).and_then(|v| v.as_table_mut()) {
            table.remove(*key);
        }
    }
}

/// Carry a stored secret forward when the incoming value is absent or blank.
fn keep_existing_secret(incoming: &mut Option<String>, existing: &Option<String>) {
    if incoming.as_deref().is_none_or(|s| s.is_empty()) {
        incoming.clone_from(existing);
    }
}

/// The config without its secrets. Only settings Encore knows are included: a table or
/// key it doesn't expect, such as a misspelled password field, would get past the
/// redaction.
fn readable_config(path: &std::path::Path) -> anyhow::Result<toml::Value> {
    let mut val = toml::Value::try_from(EncoreConfigFile::load(path)?)?;
    redact_secrets(&mut val);
    Ok(val)
}

/// GET /api/config — read config file, with secrets redacted.
///
/// The API has no auth, so the WiFi/AP/MQTT passwords and VPN keys must never
/// be readable here. The dashboard doesn't need them echoed (it edits config
/// over the WebSocket), and POST /api/config keeps the stored value when a
/// secret field comes back absent or blank.
pub async fn config_handler() -> Json<Value> {
    debug!("API: /api/config");
    match readable_config(std::path::Path::new(CONFIG_PATH)) {
        Ok(val) => Json(json!({ "config": val })),
        Err(e) => {
            warn!("API: config can't be read: {}", e);
            Json(json!({ "error": "config parse error (see log)" }))
        }
    }
}

/// POST /api/config — save config file.
///
/// GET /api/config redacts secrets, so a read-modify-write client posts them
/// back absent (or blanked). Absent/blank means "unchanged", not "clear" —
/// clearing a stored secret requires editing config.toml directly.
pub async fn config_save_handler(
    State(state): State<Arc<super::AppState>>,
    Json(mut config): Json<EncoreConfigFile>,
) -> (StatusCode, Json<Value>) {
    let host_names = config.network.allowed_hosts.clone();
    let saved = state.services.settings.replace(|existing| {
        // Leaving it out keeps it, as for the secrets below.
        config.keep_voice(existing.voice_section.as_ref());
        keep_existing_secret(
            &mut config.network.wifi_password,
            &existing.network.wifi_password,
        );
        keep_existing_secret(
            &mut config.network.ap_password,
            &existing.network.ap_password,
        );
        keep_existing_secret(
            &mut config.homeassistant.mqtt_password,
            &existing.homeassistant.mqtt_password,
        );
        keep_existing_secret(&mut config.vpn.private_key, &existing.vpn.private_key);
        keep_existing_secret(
            &mut config.vpn.peer_preshared_key,
            &existing.vpn.peer_preshared_key,
        );
        *existing = config;
    });
    match saved {
        Ok(_) => {
            crate::web::host::HOST_NAMES.set_extra(&host_names);
            info!("API: config saved to {}", CONFIG_PATH);
            // Refresh open dashboards: they save their whole copy of the config,
            // so an old one would undo this save.
            let refresh = encore_common::protocol::ClientMsg::RequestConfig;
            if let Err(e) = state.client_tx.try_send(refresh) {
                warn!("API: could not refresh open dashboards: {}", e);
            }
            (StatusCode::OK, Json(json!({ "status": "saved" })))
        }
        Err(e) => {
            warn!("API: config save failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("save failed: {}", e) })),
            )
        }
    }
}

/// GET /api/logs — return log history as JSON array of LogEntry.
pub async fn logs_handler() -> Json<Value> {
    let entries = crate::web::log_layer::log_history();
    Json(json!(entries))
}

/// GET /api/crashes — return crash log as JSON array.
pub async fn crashes_handler() -> Json<Value> {
    use crate::debugger::CRASH_LOG;
    let crashes = CRASH_LOG.crashes();
    Json(json!(crashes))
}

/// GET /api/crashes/:subsystem — return last crash for a specific subsystem.
pub async fn crashes_subsystem_handler(
    axum::extract::Path(subsystem): axum::extract::Path<String>,
) -> Json<Value> {
    use crate::debugger::CRASH_LOG;
    let crash = CRASH_LOG.last_crash(&subsystem);
    Json(json!(crash))
}

// ── procfs readers ──

pub fn read_uptime() -> f64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or(0.0)
}

pub fn read_cpu() -> Value {
    let stat = match std::fs::read_to_string("/proc/stat") {
        Ok(s) => s,
        Err(_) => return json!({}),
    };

    let mut cpus = Vec::new();
    for line in stat.lines() {
        if !line.starts_with("cpu") {
            break;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 8 {
            continue;
        }
        let vals: Vec<u64> = parts[1..8].iter().filter_map(|s| s.parse().ok()).collect();
        if vals.len() >= 7 {
            cpus.push(json!({
                "name": parts[0],
                "user": vals[0], "nice": vals[1], "system": vals[2],
                "idle": vals[3], "iowait": vals[4],
                "irq": vals[5], "softirq": vals[6],
            }));
        }
    }

    json!(cpus)
}

pub fn read_memory() -> Value {
    let meminfo = match std::fs::read_to_string("/proc/meminfo") {
        Ok(s) => s,
        Err(_) => return json!({}),
    };

    let mut mem = std::collections::HashMap::new();
    for line in meminfo.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            let key = parts[0].trim_end_matches(':');
            if let Ok(val) = parts[1].parse::<u64>() {
                mem.insert(key.to_string(), val);
            }
        }
    }

    json!({
        "total": mem.get("MemTotal").copied().unwrap_or(0),
        "free": mem.get("MemFree").copied().unwrap_or(0),
        "available": mem.get("MemAvailable").or(mem.get("MemFree")).copied().unwrap_or(0),
        "buffers": mem.get("Buffers").copied().unwrap_or(0),
        "cached": mem.get("Cached").copied().unwrap_or(0),
    })
}

pub fn read_loadavg() -> Value {
    match std::fs::read_to_string("/proc/loadavg") {
        Ok(s) => {
            let parts: Vec<&str> = s.split_whitespace().collect();
            if parts.len() >= 3 {
                let load: Vec<f64> = parts[..3].iter().filter_map(|s| s.parse().ok()).collect();
                json!(load)
            } else {
                json!([0.0, 0.0, 0.0])
            }
        }
        Err(_) => json!([0.0, 0.0, 0.0]),
    }
}

/// Compute CPU usage percent from /proc/stat deltas.
pub fn compute_cpu_percent() -> u8 {
    // Read /proc/stat twice with a small gap for delta
    // For 1Hz broadcasts, we use instantaneous jiffies and let the client diff.
    // Here we just return a snapshot ratio of non-idle vs total.
    let stat = match std::fs::read_to_string("/proc/stat") {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let line = match stat.lines().next() {
        Some(l) if l.starts_with("cpu ") => l,
        _ => return 0,
    };
    let vals: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(7)
        .filter_map(|s| s.parse().ok())
        .collect();
    if vals.len() < 4 {
        return 0;
    }
    let total: u64 = vals.iter().sum();
    let idle = vals[3];
    if total == 0 {
        return 0;
    }
    (((total - idle) * 100) / total) as u8
}

/// Read memory used in KB.
pub fn read_mem_used_kb() -> (u32, u32) {
    let meminfo = match std::fs::read_to_string("/proc/meminfo") {
        Ok(s) => s,
        Err(_) => return (0, 0),
    };

    let mut total: u32 = 0;
    let mut available: u32 = 0;
    for line in meminfo.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            let key = parts[0].trim_end_matches(':');
            if let Ok(val) = parts[1].parse::<u32>() {
                match key {
                    "MemTotal" => total = val,
                    "MemAvailable" => available = val,
                    "MemFree" if available == 0 => available = val,
                    _ => {}
                }
            }
        }
    }
    (total.saturating_sub(available), total)
}

/// Read per-core CPU jiffies from /proc/stat (cpu0, cpu1, ...).
/// Also reads current clock frequency per core from cpufreq sysfs.
pub fn read_cpu_cores() -> Vec<CpuCoreSnapshot> {
    let stat = match std::fs::read_to_string("/proc/stat") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let freqs = read_cpu_frequencies();
    let mut cores = Vec::new();
    let mut core_idx = 0usize;
    for line in stat.lines() {
        // Skip the aggregate "cpu " line, only parse "cpu0", "cpu1", etc.
        if !line.starts_with("cpu") {
            break;
        }
        let name = line.split_whitespace().next().unwrap_or("");
        if name == "cpu" {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 8 {
            continue;
        }
        let vals: Vec<u64> = parts[1..8].iter().filter_map(|s| s.parse().ok()).collect();
        if vals.len() >= 7 {
            cores.push(CpuCoreSnapshot {
                user: vals[0],
                nice: vals[1],
                system: vals[2],
                idle: vals[3],
                iowait: vals[4],
                irq: vals[5],
                softirq: vals[6],
                freq_khz: freqs.get(core_idx).copied().unwrap_or(0),
            });
            core_idx += 1;
        }
    }
    cores
}

/// Read current CPU frequency per core from sysfs (kHz).
fn read_cpu_frequencies() -> Vec<u32> {
    let mut freqs = Vec::new();
    for i in 0..8 {
        let path = format!("/sys/devices/system/cpu/cpu{}/cpufreq/scaling_cur_freq", i);
        match std::fs::read_to_string(&path) {
            Ok(s) => {
                if let Ok(khz) = s.trim().parse::<u32>() {
                    freqs.push(khz);
                } else {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    freqs
}

/// Read SoC die temperature in millidegrees C.
///
/// The Berlin SoC sensor (tsen-adc33) is exposed via hwmon in WHOLE degrees C: the
/// stock kernel builds with `CONFIG_THERMAL` off, so `/sys/class/thermal` does not
/// exist and the old `thermal_zone0` read always returned None (dashboard showed N/A).
/// Prefer the hwmon tsen path and scale to millidegrees; keep `thermal_zone0` as a
/// fallback for any kernel (e.g. a future 6.1 kexec) that does enable THERMAL.
pub fn read_temperature_mc() -> Option<i32> {
    if let Some(celsius) = read_tsen_celsius() {
        return Some(celsius * 1000);
    }
    std::fs::read_to_string("/sys/class/thermal/thermal_zone0/temp")
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Read the Berlin TSEN hwmon sensor in whole degrees Celsius, if present.
///
/// hwmon index is not fixed, so scan `/sys/class/hwmon/hwmon*` and look for
/// `tsen_temp` (both the `device/` and the bare layout the stock scripts use).
fn read_tsen_celsius() -> Option<i32> {
    let entries = std::fs::read_dir("/sys/class/hwmon").ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        for cand in [dir.join("device/tsen_temp"), dir.join("tsen_temp")] {
            if let Ok(s) = std::fs::read_to_string(&cand) {
                if let Ok(c) = s.trim().parse::<i32>() {
                    // ponytail: reject implausible reads (sensor glitch / wrong node);
                    // a real die temp is comfortably inside this range.
                    if (0..=150).contains(&c) {
                        return Some(c);
                    }
                }
            }
        }
    }
    None
}

/// Read disk usage via statvfs for actually-mounted filesystems.
/// Parses /proc/mounts to find real mount points, deduplicates by device.
pub fn read_disk_usage() -> Vec<DiskUsage> {
    let wanted = ["/", "/lsync", "/data"];
    let mut disks = Vec::new();

    #[cfg(unix)]
    {
        // Parse /proc/mounts to find which paths are real mount points
        let mounts_text = match std::fs::read_to_string("/proc/mounts") {
            Ok(s) => s,
            Err(_) => return disks,
        };

        // Collect (device, mount_point) for wanted paths that are actual mounts
        let mut seen_devices = std::collections::HashSet::new();
        for line in mounts_text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 {
                continue;
            }
            let device = parts[0];
            let mount_point = parts[1];
            if !wanted.contains(&mount_point) {
                continue;
            }
            // Skip rootfs pseudo-mount (duplicate of the real block device mount)
            if device == "rootfs" {
                continue;
            }
            // Deduplicate by device — don't report the same partition twice
            if !seen_devices.insert(device.to_string()) {
                continue;
            }

            use std::ffi::CString;
            let c_path = match CString::new(mount_point) {
                Ok(p) => p,
                Err(_) => continue,
            };
            unsafe {
                let mut stat: libc::statvfs = std::mem::zeroed();
                if libc::statvfs(c_path.as_ptr(), &mut stat) == 0 {
                    // f_frsize is u32 on 32-bit targets (ARM) and u64 on 64-bit
                    // hosts; normalize to u64. The cast is redundant when linting
                    // on a 64-bit host, hence the allow.
                    #[allow(clippy::unnecessary_cast)]
                    let block_size = stat.f_frsize as u64;
                    let total_kb = (stat.f_blocks * block_size) / 1024;
                    let free_kb = (stat.f_bfree * block_size) / 1024;
                    if total_kb > 0 {
                        disks.push(DiskUsage {
                            mount: mount_point.to_string(),
                            total_kb,
                            used_kb: total_kb.saturating_sub(free_kb),
                        });
                    }
                }
            }
        }
    }

    disks
}

/// Read network interface RX/TX bytes from /proc/net/dev.
pub fn read_net_interfaces() -> Vec<NetInterfaceSnapshot> {
    let dev = match std::fs::read_to_string("/proc/net/dev") {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let wanted = ["wlan0", "ap0", "eth0"];
    let mut interfaces = Vec::new();
    for line in dev.lines().skip(2) {
        let line = line.trim();
        let (name, rest) = match line.split_once(':') {
            Some((n, r)) => (n.trim(), r),
            None => continue,
        };
        if !wanted.contains(&name) {
            continue;
        }
        let vals: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect();
        if vals.len() >= 9 {
            interfaces.push(NetInterfaceSnapshot {
                name: name.to_string(),
                rx_bytes: vals[0],
                tx_bytes: vals[8],
            });
        }
    }
    interfaces
}

/// Read process count from /proc/loadavg (4th field: running/total).
pub fn read_process_count() -> u16 {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| {
            let parts: Vec<&str> = s.split_whitespace().collect();
            if parts.len() >= 4 {
                // Format: "1/123" — total is after the slash
                parts[3].split('/').nth(1)?.parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

/// Read detailed memory info: (total, free, buffers, cached) in KB.
pub fn read_detailed_memory() -> (u32, u32, u32, u32, u32) {
    let meminfo = match std::fs::read_to_string("/proc/meminfo") {
        Ok(s) => s,
        Err(_) => return (0, 0, 0, 0, 0),
    };

    let mut total: u32 = 0;
    let mut free: u32 = 0;
    let mut available: u32 = 0;
    let mut buffers: u32 = 0;
    let mut cached: u32 = 0;
    for line in meminfo.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            let key = parts[0].trim_end_matches(':');
            if let Ok(val) = parts[1].parse::<u32>() {
                match key {
                    "MemTotal" => total = val,
                    "MemFree" => free = val,
                    "MemAvailable" => available = val,
                    "Buffers" => buffers = val,
                    "Cached" => cached = val,
                    _ => {}
                }
            }
        }
    }
    if available == 0 {
        available = free;
    }
    (total, free, available, buffers, cached)
}

/// Read load averages as [f32; 3].
pub fn read_load_avg() -> [f32; 3] {
    match std::fs::read_to_string("/proc/loadavg") {
        Ok(s) => {
            let parts: Vec<&str> = s.split_whitespace().collect();
            if parts.len() >= 3 {
                let vals: Vec<f32> = parts[..3].iter().filter_map(|s| s.parse().ok()).collect();
                if vals.len() == 3 {
                    return [vals[0], vals[1], vals[2]];
                }
            }
            [0.0, 0.0, 0.0]
        }
        Err(_) => [0.0, 0.0, 0.0],
    }
}

/// GET /api/wifi/scan — trigger WiFi scan and return results.
/// Ensures wpa_supplicant is running, then uses wpa_cli to scan.
pub async fn wifi_scan_handler() -> impl axum::response::IntoResponse {
    use std::process::Command;

    // Ensure wpa_supplicant is running (blocking)
    let ensure_result = tokio::task::spawn_blocking(crate::network::wpa::ensure_running).await;
    if let Err(e) = ensure_result
        .as_ref()
        .map_err(|e| e.to_string())
        .and_then(|r| r.as_ref().map_err(|e| e.to_string()))
    {
        tracing::warn!("wifi_scan: failed to ensure wpa_supplicant: {}", e);
    }

    // Trigger scan
    let _ = Command::new("wpa_cli")
        .args(["-i", "wlan0", "-p", "/data/wifi", "scan"])
        .output();

    // Poll for results — wpa_supplicant scan is async, may take 1-6s depending
    // on how many channels the radio needs to probe. Poll every 500ms, return
    // as soon as we have results (or after 6s timeout).
    let mut networks: Vec<encore_common::protocol::WifiNetwork> = Vec::new();
    for _ in 0..12 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        if let Ok(out) = Command::new("wpa_cli")
            .args(["-i", "wlan0", "-p", "/data/wifi", "scan_results"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let results: Vec<encore_common::protocol::WifiNetwork> = text
                .lines()
                .skip(1)
                .filter_map(|line| {
                    let parts: Vec<&str> = line.split('\t').collect();
                    if parts.len() >= 5 {
                        Some(encore_common::protocol::WifiNetwork {
                            bssid: parts[0].to_string(),
                            signal_dbm: parts[2].parse().unwrap_or(-100),
                            security: parts[3].to_string(),
                            ssid: parts[4].to_string(),
                            frequency_mhz: parts[1].parse().unwrap_or(0),
                        })
                    } else {
                        None
                    }
                })
                .collect();
            if !results.is_empty() {
                networks = results;
                break;
            }
        }
    }

    axum::Json(networks)
}

/// POST /api/reboot — sync filesystems and reboot.
pub async fn reboot_handler() -> impl axum::response::IntoResponse {
    use std::process::Command;

    // Sync filesystems
    let _ = Command::new("sync").output();

    // Schedule reboot after 3s
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let _ = std::process::Command::new("reboot").output();
    });

    axum::Json(serde_json::json!({ "status": "rebooting", "delay_secs": 3 }))
}

/// POST /api/factory-reset — forget WiFi, reset Encore settings to defaults, reboot.
///
/// This is a settings reset, not the stock `/data` wipe: it removes Encore's config
/// (which holds the WiFi credentials and all settings) plus the generated
/// wpa_supplicant.conf, then reboots. The device comes back in setup/AP mode with
/// defaults. Recoverable, and deliberately NOT wired to the physical reset button so
/// it cannot be triggered by accident.
pub async fn factory_reset_handler(
    State(state): State<Arc<super::AppState>>,
) -> impl axum::response::IntoResponse {
    use encore_common::config::remove_private;
    use std::process::Command;

    // The next owner must not find someone's Spotify login. Asking first stops Soloist, which
    // would otherwise save it again.
    let _ = forget_spotify(&state).await;
    let _ = std::fs::remove_dir_all(crate::spotify::FOLDER);
    let _ = remove_private(crate::sendspin::KEY.as_ref());
    // The last owner's Home Assistant must not hear the next one.
    if let Err(e) = state.services.voice_key.forget() {
        warn!("Factory reset: could not delete the key of the voice assistant: {e}");
        let why = json!({ "error": "Could not delete the voice key, try again" });
        return IntoResponse::into_response((StatusCode::INTERNAL_SERVER_ERROR, Json(why)));
    }
    state.services.settings.erase();

    let _ = std::fs::remove_file("/data/wifi/wpa_supplicant.conf");
    // The old shared SSH password must not survive the reset. If it would, don't restart as if
    // all was well. Trying again does the rest.
    let closed = tokio::task::spawn_blocking(crate::ssh::on_factory_reset).await;
    if !matches!(closed, Ok(Ok(()))) {
        warn!("Factory reset: could not close SSH: {closed:?}");
        let why = json!({ "error": "Could not close SSH, try again" });
        return IntoResponse::into_response((StatusCode::INTERNAL_SERVER_ERROR, Json(why)));
    }
    // Someone may have been told to trust the certificates of this speaker, and the next owner could
    // make some with this key.
    let _ = std::fs::remove_dir_all(super::tls::TLS_DIR);
    // The logs name the Wi-Fi and the phones. They go last, because all of the above may log
    // something, and nothing is written after that.
    let erased = tokio::task::spawn_blocking(|| crate::crashlog::LOGBOOK.erase()).await;
    if !matches!(erased, Ok(Ok(()))) {
        let why = json!({ "error": "Could not delete the logs, try again" });
        return IntoResponse::into_response((StatusCode::INTERNAL_SERVER_ERROR, Json(why)));
    }
    // Nor may the last owner's phones connect any more. None that comes now is kept.
    for file in crate::bluetooth::FILES {
        let _ = remove_private(file.as_ref());
    }
    let _ = Command::new("sync").output();

    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let _ = std::process::Command::new("reboot").output();
    });

    IntoResponse::into_response(axum::Json(
        serde_json::json!({ "status": "resetting", "delay_secs": 3 }),
    ))
}

// ── Services ──

/// POST /api/services/{id} — change one setting of a service, such as its switch.
pub async fn service_change_handler(
    State(state): State<Arc<super::AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Result<Json<Change>, axum::extract::rejection::JsonRejection>,
) -> (StatusCode, Json<Value>) {
    let Ok(Json(change)) = body else {
        return refusal(StatusCode::BAD_REQUEST, "The request wasn't understood");
    };
    let desk = state.services.desk.clone();
    // Writing to flash takes a moment.
    let changed = tokio::task::spawn_blocking(move || desk.change(&id, change)).await;
    match changed {
        Ok(Ok(())) => answer(Ok(())),
        Ok(Err(refused @ Refused::Unknown)) => {
            refusal(StatusCode::BAD_REQUEST, &refused.to_string())
        }
        Ok(Err(refused @ Refused::NotSaved)) => answer(Err(refused.to_string())),
        Err(e) => answer(Err(e.to_string())),
    }
}

/// GET /api/services/{id}/cover — the cover of what plays, if the service holds it itself.
pub async fn service_cover_handler(
    State(state): State<Arc<super::AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    cover_response(state.services.desk.cover(&id).as_deref())
}

fn cover_response(cover: Option<&Cover>) -> Response {
    let Some(cover) = cover else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let headers = [
        (header::CONTENT_TYPE, cover.kind),
        (header::CACHE_CONTROL, "no-store"),
        // It comes from another device, so a browser may show it as a picture and nothing else.
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        ),
    ];
    (headers, cover.bytes.clone()).into_response()
}

// ── Spotify ──

/// What the dashboard sends to set Spotify up. Not `Debug`, because it contains the key.
#[derive(serde::Deserialize)]
pub struct SpotifySetupBody {
    key: String,
    /// The person has seen and accepted the terms for using Spotify on this speaker.
    #[serde(default)]
    agreed: bool,
}

/// How long the module may take to answer. It usually does at once.
const SPOTIFY_ANSWER: std::time::Duration = std::time::Duration::from_secs(10);

fn refusal(status: StatusCode, why: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": why })))
}

/// POST /api/spotify — store the owner's own Soloist key and start using it.
///
/// This doesn't go over the WebSocket like most settings, because the answer matters, and so that
/// the key can't end up in a message that is logged or sent on. Nothing ever returns it.
pub async fn spotify_setup_handler(
    State(state): State<Arc<super::AppState>>,
    body: Result<Json<SpotifySetupBody>, axum::extract::rejection::JsonRejection>,
) -> (StatusCode, Json<Value>) {
    // The reason for a rejection could quote the key, so it is left out.
    let Ok(Json(body)) = body else {
        return refusal(StatusCode::BAD_REQUEST, "The request wasn't understood");
    };
    if !body.agreed {
        return refusal(
            StatusCode::BAD_REQUEST,
            "Please agree to the terms for using Spotify first",
        );
    }
    let Some(key) = crate::spotify::login::Key::new(&body.key) else {
        return refusal(
            StatusCode::BAD_REQUEST,
            "That doesn't look like a key. Copy it again, without any spaces",
        );
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let request = crate::spotify::SetupRequest::UseKey(key, tx);
    answer(ask_spotify(&state, request, rx).await)
}

/// DELETE /api/spotify — remove Soloist, the key and the login from this speaker.
pub async fn spotify_forget_handler(
    State(state): State<Arc<super::AppState>>,
) -> (StatusCode, Json<Value>) {
    answer(forget_spotify(&state).await)
}

async fn forget_spotify(state: &super::AppState) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let request = crate::spotify::SetupRequest::Forget(tx);
    ask_spotify(state, request, rx).await
}

async fn ask_spotify(
    state: &super::AppState,
    request: crate::spotify::SetupRequest,
    answer: tokio::sync::oneshot::Receiver<Result<(), String>>,
) -> Result<(), String> {
    let busy = || "Spotify is busy on this speaker. Try again in a moment".to_string();
    let asked = async {
        state.services.spotify.send(request).await.ok()?;
        answer.await.ok()
    };
    match tokio::time::timeout(SPOTIFY_ANSWER, asked).await {
        Ok(Some(result)) => result,
        _ => Err(busy()),
    }
}

fn answer(result: Result<(), String>) -> (StatusCode, Json<Value>) {
    match result {
        Ok(()) => (StatusCode::OK, Json(json!({ "status": "ok" }))),
        Err(why) => refusal(StatusCode::INTERNAL_SERVER_ERROR, &why),
    }
}

// ── OTA update ──

/// Validate that `bytes` is a 32-bit little-endian ARM ELF executable.
///
/// The device runs armv7 (musl). Checking the full e_ident + e_type + e_machine
/// rejects truncated, wrong-architecture, or garbage uploads that a 4-byte magic
/// check would wave through (and which would then fail to exec on the device).
/// Pure function so it is unit-tested on the host.
fn validate_arm_elf(b: &[u8]) -> Result<(), &'static str> {
    // ELF32 header: magic[0..4], EI_CLASS[4], EI_DATA[5], e_type@16, e_machine@18.
    if b.len() < 20 {
        return Err("file too small to be an ELF binary");
    }
    if &b[0..4] != b"\x7fELF" {
        return Err("not an ELF binary (bad magic)");
    }
    if b[4] != 1 {
        return Err("not a 32-bit ELF (this device is armv7)");
    }
    if b[5] != 1 {
        return Err("not a little-endian ELF");
    }
    let e_type = u16::from_le_bytes([b[16], b[17]]);
    if e_type != 2 && e_type != 3 {
        // ET_EXEC (2) or ET_DYN (3, PIE) — anything else is not a program.
        return Err("ELF is not an executable");
    }
    let e_machine = u16::from_le_bytes([b[18], b[19]]);
    if e_machine != 40 {
        // EM_ARM = 40.
        return Err("ELF is not built for ARM");
    }
    Ok(())
}

/// POST /api/update — upload a new Encore binary, stage for next boot, reboot.
///
/// Accepts the raw binary as the request body. Stages to
/// /lsync/encore/encore_next (writable yaffs2 partition). The boot script
/// (mount_partition.sh) promotes it to /lsync/encore/encore on the next boot,
/// which the supervisor runs in preference to the rootfs-baked /usr/bin/encore.
pub async fn update_handler(body: Bytes) -> (StatusCode, Json<Value>) {
    let size = body.len();
    info!("OTA: received {} bytes", size);

    if size < 1024 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "file too small"})),
        );
    }
    if size > MAX_UPDATE_SIZE {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "file too large", "max": MAX_UPDATE_SIZE})),
        );
    }

    // Validate the full ELF header, not just the 4-byte magic. A flaky upload or
    // a wrong-arch file can pass a magic-only check and then crash on exec; the
    // supervisor would recover, but rejecting it here is cheaper and clearer.
    if let Err(reason) = validate_arm_elf(&body) {
        warn!("OTA: rejected upload: {}", reason);
        return (StatusCode::BAD_REQUEST, Json(json!({"error": reason})));
    }

    let light = crate::lights::Update::start();

    // Ensure staging directory exists on writable partition
    if let Err(e) = std::fs::create_dir_all("/lsync/encore") {
        warn!("OTA: failed to create staging dir: {}", e);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "staging dir creation failed"})),
        );
    }

    // Write to staging path on writable /lsync partition
    if let Err(e) = std::fs::write(OTA_NEXT_PATH, &body) {
        warn!("OTA: write failed: {}", e);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "write failed"})),
        );
    }

    // Set executable permissions
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        if let Err(e) = std::fs::set_permissions(OTA_NEXT_PATH, perms) {
            warn!("OTA: chmod failed: {}", e);
        }
    }

    light.done();
    info!(
        "OTA: staged {} bytes to {}, rebooting in 3s",
        size, OTA_NEXT_PATH
    );

    // Reboot after a delay so the response can be sent
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        info!("OTA: rebooting now");
        // sync filesystems before reboot
        unsafe { libc::sync() };
        unsafe { libc::reboot(libc::RB_AUTOBOOT) };
    });

    (
        StatusCode::OK,
        Json(
            json!({"status": "staged", "size": size, "message": "Update staged. Rebooting in 3 seconds..."}),
        ),
    )
}

// ── Rootfs flash ──

/// POST /api/firmware/flash — upload a SquashFS rootfs, flash to NAND, reboot.
///
/// Streams the body to /run/firmware_upload.squashfs (tmpfs) to avoid holding
/// 85 MB in RAM on a 512 MB device. Validates SquashFS magic, size-checks
/// against the NAND partition limit, then calls `flash_image rootfs <path>`.
pub async fn firmware_flash_handler(body: axum::body::Body) -> (StatusCode, Json<Value>) {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    info!("Firmware: starting rootfs upload");

    let mut stream = body.into_data_stream();

    // Create staging file on tmpfs (RAM-backed, no NAND wear)
    let file = match tokio::fs::File::create(FIRMWARE_STAGING_PATH).await {
        Ok(f) => f,
        Err(e) => {
            warn!("Firmware: failed to create staging file: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("staging file creation failed: {}", e)})),
            );
        }
    };
    let mut writer = tokio::io::BufWriter::new(file);

    let mut total: usize = 0;
    let mut magic_buf: Vec<u8> = Vec::with_capacity(4);
    let mut magic_checked = false;

    while let Some(chunk_result) = stream.next().await {
        let chunk = match chunk_result {
            Ok(c) => c,
            Err(e) => {
                warn!("Firmware: body read error: {}", e);
                let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": format!("upload read error: {}", e)})),
                );
            }
        };

        // Validate SquashFS magic from the first 4 bytes
        if !magic_checked {
            let needed = 4 - magic_buf.len();
            let take = chunk.len().min(needed);
            magic_buf.extend_from_slice(&chunk[..take]);
            if magic_buf.len() >= 4 {
                if &magic_buf[..4] != b"hsqs" {
                    let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": "not a valid SquashFS image (bad magic)"})),
                    );
                }
                magic_checked = true;
            }
        }

        total += chunk.len();
        if total > ROOTFS_MAX {
            let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "file too large", "max": ROOTFS_MAX})),
            );
        }

        if let Err(e) = writer.write_all(&chunk).await {
            warn!("Firmware: write error: {}", e);
            let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("disk write failed: {}", e)})),
            );
        }
    }

    if let Err(e) = writer.flush().await {
        warn!("Firmware: flush failed: {}", e);
        let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("flush failed: {}", e)})),
        );
    }
    drop(writer);

    if total < 1000 {
        let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "file too small"})),
        );
    }

    if !magic_checked {
        let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "file too small for magic check"})),
        );
    }

    info!(
        "Firmware: {} bytes written to staging, flashing rootfs",
        total
    );

    // keep: from here until the restart, pulling the plug breaks the speaker.
    let light = crate::lights::Update::start();

    // Flash to NAND via stock flash_image utility
    let output = tokio::task::spawn_blocking(|| {
        std::process::Command::new("flash_image")
            .args(["rootfs", FIRMWARE_STAGING_PATH])
            .output()
    })
    .await;

    match output {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = format!("{}{}", stdout, stderr);
            // Trust the exit status alone. flash_image on this NAND prints
            // "mtd: verification error" / "ECC error corrected" during normal
            // bad-block remapping and still exits 0 (rc=0 = success); a substring
            // match on "error" turned those benign diagnostics into a false
            // failure that deleted the staging file after the rootfs was already
            // written, prompting a needless re-flash and extra NAND wear.
            if !out.status.success() {
                warn!(
                    "Firmware: flash_image failed (exit {:?}): {}",
                    out.status.code(),
                    combined.trim()
                );
                let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("flash failed: {}", combined.trim())})),
                );
            }
            if !combined.trim().is_empty() {
                // Keep the diagnostics visible (bad-block/ECC remapping is normal).
                info!("Firmware: flash_image output: {}", combined.trim());
            }
            info!("Firmware: flash_image succeeded");
        }
        Ok(Err(e)) => {
            warn!("Firmware: flash_image not found: {}", e);
            let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("flash_image not available: {}", e)})),
            );
        }
        Err(e) => {
            warn!("Firmware: flash task panicked: {}", e);
            let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "flash task failed"})),
            );
        }
    }

    light.done();

    // Clean up staging file
    let _ = tokio::fs::remove_file(FIRMWARE_STAGING_PATH).await;

    // Reboot after delay so the HTTP response can be sent
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        info!("Firmware: rebooting now");
        unsafe { libc::sync() };
        unsafe { libc::reboot(libc::RB_AUTOBOOT) };
    });

    (
        StatusCode::OK,
        Json(json!({
            "status": "flashed",
            "size": total,
            "message": "Rootfs flashed to NAND. Rebooting in 3 seconds..."
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        cover_response, keep_existing_secret, readable_config, redact_secrets, validate_arm_elf,
    };
    use crate::plugin::Cover;

    #[test]
    fn a_cover_is_a_picture_and_nothing_else() {
        assert_eq!(cover_response(None).status(), 404);
        let cover = Cover::new(b"\xff\xd8\xff<script>".to_vec()).unwrap();
        let response = cover_response(Some(&cover));
        assert_eq!(response.status(), 200);
        for (name, value) in [
            ("content-type", "image/jpeg"),
            ("x-content-type-options", "nosniff"),
            ("content-security-policy", "default-src 'none'; sandbox"),
        ] {
            assert_eq!(response.headers()[name], value);
        }
    }

    #[test]
    fn readable_config_never_shows_a_password() {
        let path = std::env::temp_dir().join("encore_test_readable_config.toml");
        for (content, readable) in [
            (
                "[network]\nwifi_ssid = \"Home\"\nwifi_password = \"hunter2\"\n",
                true,
            ),
            (
                "[network]\nwifi_ssid = \"Home\"\nwifi_pasword = \"hunter2\"\n",
                true,
            ),
            ("[netwrok]\nwifi_password = \"hunter2\"\n", true),
            ("[[network]]\nwifi_password = \"hunter2\"\n", false),
            ("[network]\nwifi_password = \"hunter2\n", false),
        ] {
            std::fs::write(&path, content).unwrap();
            let result = readable_config(&path);
            assert_eq!(result.is_ok(), readable, "{content}");
            assert!(!format!("{result:?}").contains("hunter2"), "{content}");
            if let Ok(val) = result {
                let ssid = val["network"].get("wifi_ssid").and_then(|v| v.as_str());
                assert_eq!(ssid, content.contains("Home").then_some("Home"));
            }
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn redact_strips_every_secret_and_keeps_the_rest() {
        let mut val: toml::Value = toml::from_str(
            r#"
            [network]
            wifi_ssid = "MyNet"
            wifi_password = "psk-secret"
            ap_password = "ap-secret"
            [homeassistant]
            mqtt_host = "mqtt.local"
            mqtt_password = "mqtt-secret"
            [vpn]
            private_key = "vpn-secret"
            peer_public_key = "peer-pub"
            peer_preshared_key = "psk-secret"
            "#,
        )
        .unwrap();
        redact_secrets(&mut val);
        let text = toml::to_string(&val).unwrap();
        assert!(!text.contains("secret"), "secret leaked: {}", text);
        // Non-secret fields survive
        assert!(text.contains("MyNet"));
        assert!(text.contains("mqtt.local"));
        assert!(text.contains("peer-pub"));
    }

    #[test]
    fn keep_existing_secret_merges_absent_and_blank_but_not_set() {
        let existing = Some("stored".to_string());

        let mut absent: Option<String> = None;
        keep_existing_secret(&mut absent, &existing);
        assert_eq!(absent.as_deref(), Some("stored"));

        let mut blank = Some(String::new());
        keep_existing_secret(&mut blank, &existing);
        assert_eq!(blank.as_deref(), Some("stored"));

        let mut set = Some("new".to_string());
        keep_existing_secret(&mut set, &existing);
        assert_eq!(set.as_deref(), Some("new"));
    }

    fn arm_elf_header() -> Vec<u8> {
        let mut h = vec![0u8; 64];
        h[0..4].copy_from_slice(b"\x7fELF");
        h[4] = 1; // ELFCLASS32
        h[5] = 1; // ELFDATA2LSB (little-endian)
        h[6] = 1; // EV_CURRENT
        h[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        h[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        h
    }

    #[test]
    fn accepts_arm_elf_exec_and_pie() {
        assert!(validate_arm_elf(&arm_elf_header()).is_ok());
        let mut pie = arm_elf_header();
        pie[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN (PIE)
        assert!(validate_arm_elf(&pie).is_ok());
    }

    #[test]
    fn rejects_bad_magic_and_truncation() {
        assert!(validate_arm_elf(b"not an elf at all!!!!").is_err());
        assert!(validate_arm_elf(&[0u8; 8]).is_err()); // too small
        let mut h = arm_elf_header();
        h.truncate(10);
        assert!(validate_arm_elf(&h).is_err());
    }

    #[test]
    fn rejects_wrong_arch_class_and_endianness() {
        let mut x86 = arm_elf_header();
        x86[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        assert!(validate_arm_elf(&x86).is_err());

        let mut elf64 = arm_elf_header();
        elf64[4] = 2; // ELFCLASS64
        assert!(validate_arm_elf(&elf64).is_err());

        let mut be = arm_elf_header();
        be[5] = 2; // big-endian
        assert!(validate_arm_elf(&be).is_err());
    }
}
