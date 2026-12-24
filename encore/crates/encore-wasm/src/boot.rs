//! Boot sequence — try connecting to known or default speaker host.
//!
//! Called from `lib.rs` instead of `app::init()`. Runs an async boot
//! sequence that updates the loading screen, then hands off to
//! `app::init_after_boot()`.

use crate::dom::{self, sleep};
use encore_common::app_link::LinkError;

/// Entry point — called from lib.rs start().
pub fn run() {
    let _state = crate::state::init();

    wasm_bindgen_futures::spawn_local(async {
        boot_sequence().await;
    });
}

/// Update the loading screen status text and fling the ring.
fn set_status(text: &str) {
    if let Some(el) = dom::get_el("loading-status") {
        dom::set_text(&el, text);
    }
    fling_ring();
}

/// Briefly speed up the loading ring rotation for visual feedback.
fn fling_ring() {
    let doc = dom::document();
    if let Ok(Some(ring)) = doc.query_selector(".ring") {
        dom::add_class(&ring, "fling");
        dom::set_timeout(
            move || {
                if let Ok(Some(ring)) = dom::document().query_selector(".ring") {
                    dom::remove_class(&ring, "fling");
                }
            },
            800,
        );
    }
}

/// Wait for both ConfigLoaded and SystemStatus, with a timeout.
async fn wait_for_data_gate(timeout_ms: i32) -> bool {
    let step_ms = 100;
    let mut elapsed = 0;
    loop {
        let (config, system) =
            crate::state::with(|s| (s.boot_config_received, s.boot_system_received));
        if config && system {
            return true;
        }
        if elapsed >= timeout_ms {
            return false;
        }
        sleep(step_ms).await;
        elapsed += step_ms;
    }
}

/// The main boot sequence.
async fn boot_sequence() {
    // Small delay to let the loading screen render and be visible
    sleep(300).await;

    if let Some(scene) = crate::demo::requested() {
        crate::demo::run(&scene);
        return;
    }

    let is_standalone = dom::is_standalone();

    if is_standalone {
        boot_standalone().await;
    } else {
        boot_device_served().await;
    }
}

/// Boot flow for standalone mode (Tauri or external browser).
///
/// 1. Try saved host from localStorage (previous successful connection)
/// 2. mDNS discovery via Tauri backend (finds any Encore on the network)
/// 3. Fall through to the connect page
///
/// The app only connects by itself to speakers it has been connected to before. A new one,
/// or one whose certificate has changed, waits on the connect page for the owner.
async fn boot_standalone() {
    // 1. Try saved host
    if let Some(host) = dom::get_local("encore_speaker_host") {
        set_status("Connecting...");
        match try_connect(&host, 8000).await {
            Ok(()) => return enter().await,
            Err(e) if e.needs_owner() => {
                crate::state::with_mut(|s| s.refused = Some((host, e)));
            }
            Err(_) => {}
        }
        dom::remove_local("encore_speaker_host");
    }

    // 2. mDNS discovery (Tauri only)
    if dom::has_tauri() {
        set_status("Searching...");
        let speakers = dom::tauri_discover_speakers().await;
        // Anybody on the network can announce speakers, so this must not take forever.
        let give_up = js_sys::Date::now() + 15_000.0;
        for (_name, host) in &speakers {
            if js_sys::Date::now() > give_up {
                break;
            }
            set_status("Connecting...");
            if try_connect(host, 5000).await.is_ok() {
                dom::set_local("encore_speaker_host", host);
                let refused = crate::state::with_mut(|s| s.refused.take());
                enter().await;
                if let Some((old, _)) = refused {
                    crate::components::toast::error(&format!(
                        "The app does not trust what answers at {old}. It is using a speaker you know at {host}."
                    ));
                }
                return;
            }
        }
        crate::state::with_mut(|s| s.found_speakers = speakers);
    }

    // 3. No speaker to connect to without asking — show connect page
    crate::app::init_after_boot("connect");
}

/// Connected: wait for the first data, then show the dashboard.
async fn enter() {
    set_status("Syncing...");
    wait_for_data_gate(5000).await;
    crate::app::init_after_boot("home");
}

/// Try connecting to a host the owner has not just picked.
async fn try_connect(host: &str, timeout_ms: i32) -> Result<(), LinkError> {
    crate::state::with_mut(|s| s.speaker_host = Some(host.to_string()));
    crate::ws::connect();
    let result = crate::ws::connected_within(timeout_ms).await;
    if result.is_err() {
        crate::ws::disconnect();
        crate::state::with_mut(|s| s.speaker_host = None);
    }
    result
}

/// Boot flow for device-served mode (dashboard loaded from speaker itself).
async fn boot_device_served() {
    set_status("Connecting...");
    crate::ws::connect();

    if crate::ws::connected_within(3000).await.is_ok() {
        set_status("Syncing...");
        wait_for_data_gate(5000).await;
    }

    // Proceed to dashboard regardless (WS auto-reconnects)
    crate::app::init_after_boot("home");
}
