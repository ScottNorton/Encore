//! Connect page — manual connection and network scan.
//!
//! Shown when running as a standalone app (Tauri or external browser)
//! and no speaker host has been configured yet.

use crate::components::modal::Modal;
use crate::dom::{self, sleep};
use encore_common::app_link::LinkError;
use serde_json::json;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

/// Where a speaker is on its own Wi-Fi and over USB. All of them.
const SHARED_ADDRESSES: [&str; 2] = ["192.168.43.1", "10.55.55.1"];

pub fn render(container: &web_sys::Element) {
    let wrap = dom::create_div();
    dom::set_class(&wrap, "connect-page");

    // Spacer for the unified hero logo (fixed-position, lands here visually)
    let spacer = dom::create_div();
    dom::set_class(&spacer, "connect-logo-spacer");
    dom::append(&wrap, &spacer);

    let subtitle = dom::el(
        "div",
        "connect-subtitle",
        Some("Enter the IP or hostname of your Invoke"),
    );
    dom::append(&wrap, &subtitle);

    // Input row
    let input_row = dom::create_div();
    dom::set_class(&input_row, "connect-input-row");

    let input = dom::create_el("input");
    input.set_id("connect-host-input");
    dom::set_class(&input, "text-field connect-input");
    dom::set_attr(&input, "type", "text");
    dom::set_attr(&input, "placeholder", "192.168.43.1");
    dom::set_attr(&input, "autocomplete", "off");
    dom::set_attr(&input, "autocapitalize", "off");
    dom::set_attr(&input, "spellcheck", "false");

    // Pre-fill saved host if any
    if let Some(saved) = dom::get_local("encore_speaker_host") {
        dom::set_attr(&input, "value", &saved);
    }

    // Connect on Enter key
    {
        let cb = Closure::wrap(Box::new(|e: web_sys::KeyboardEvent| {
            if e.key() == "Enter" {
                do_connect_from_input();
            }
        }) as Box<dyn FnMut(_)>);
        input
            .add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref())
            .ok();
        cb.forget();
    }
    dom::append(&input_row, &input);

    let connect_btn = dom::el("button", "btn btn-primary", Some("Connect"));
    connect_btn.set_id("connect-btn");
    dom::on_click(&connect_btn, do_connect_from_input);
    dom::append(&input_row, &connect_btn);

    dom::append(&wrap, &input_row);

    // Status message area
    let status = dom::create_div();
    status.set_id("connect-status");
    dom::set_class(&status, "connect-status");
    dom::append(&wrap, &status);

    // Network scan section
    let discovery = dom::create_div();
    dom::set_class(&discovery, "connect-discovery");

    let divider = dom::el("div", "connect-divider", Some("or"));
    dom::append(&discovery, &divider);

    let scan_btn = dom::el("button", "btn connect-scan-btn", Some("Scan Network"));
    scan_btn.set_id("connect-scan-btn");
    dom::on_click(&scan_btn, scan_for_speakers);
    dom::append(&discovery, &scan_btn);

    let results = dom::create_div();
    results.set_id("connect-results");
    dom::set_class(&results, "connect-results");
    dom::append(&discovery, &results);

    dom::append(&wrap, &discovery);
    dom::append(container, &wrap);

    // These stay until the owner connects, because the page may be drawn more than once.
    let (found, refused) = crate::state::with(|s| (s.found_speakers.clone(), s.refused.clone()));
    if !found.is_empty() {
        show_discovered_speakers(found);
    }
    if let Some((host, error)) = refused {
        explain(&host, &error);
    }
}

/// Gives up the speaker that was in use and takes its owner to this page, which explains why.
pub fn leave_speaker(host: String, error: LinkError) {
    crate::ws::disconnect();
    dom::remove_local("encore_speaker_host");
    let is_here = crate::state::with_mut(|s| {
        s.speaker_host = None;
        s.refused = Some((host.clone(), error.clone()));
        s.active_page == "connect"
    });
    if is_here {
        explain(&host, &error);
    } else {
        dom::window().location().set_hash("connect").ok();
    }
}

pub fn update() {
    // Static page — no live updates needed
}

/// Read the input field and connect.
fn do_connect_from_input() {
    if let Some(el) = dom::get_el("connect-host-input") {
        if let Some(input) = el.dyn_ref::<web_sys::HtmlInputElement>() {
            let host = input.value().trim().to_string();
            if host.is_empty() {
                show_status("Enter an IP address or hostname", true);
                return;
            }
            connect_to_speaker(&host);
        }
    }
}

/// Connect to a speaker by host/IP — verifies connection before navigating.
pub fn connect_to_speaker(host: &str) {
    // Strip protocol prefix if user included it
    let host = host
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string();

    // Save to localStorage and state
    dom::set_local("encore_speaker_host", &host);
    crate::state::with_mut(|s| {
        s.speaker_host = Some(host.clone());
        s.found_speakers.clear();
        s.refused = None;
    });

    // Reset boot flags for fresh data gate
    crate::state::with_mut(|s| {
        s.boot_config_received = false;
        s.boot_system_received = false;
        s.connected = false;
        // It may be another speaker.
        s.services = Default::default();
        s.master_volume = None;
    });

    // Transition logo to connecting state and hide connect form
    crate::brand::set_state(crate::brand::LogoState::Connecting);
    set_connect_form_visible(false);

    // Kick off async connection + verification
    wasm_bindgen_futures::spawn_local(async move {
        verify_connection(host).await;
    });
}

/// Async connection verification — waits for WS + data gate.
async fn verify_connection(host: String) {
    set_logo_status("Connecting...");
    crate::ws::connect_to_chosen();

    if let Err(error) = crate::ws::connected_within(8000).await {
        connection_failed(&host, &error);
        return;
    }

    // Connected — wait for data
    set_logo_status("Syncing...");

    let mut elapsed = 0;
    loop {
        let (config, system) =
            crate::state::with(|s| (s.boot_config_received, s.boot_system_received));
        if config && system {
            break;
        }
        if elapsed >= 5000 {
            break;
        }
        sleep(100).await;
        elapsed += 100;
    }

    // Success — restore content visibility and navigate to dashboard
    set_connect_form_visible(true);
    set_logo_status("");
    if let Some(nav) = dom::get_el("tab-nav-wrap") {
        dom::set_style(&nav, "display", "");
    }
    crate::brand::set_state(crate::brand::LogoState::Header);
    crate::app::check_setup_status();
    dom::window().location().set_hash("home").ok();
}

/// Revert to connect screen after a failed connection attempt.
fn connection_failed(host: &str, error: &LinkError) {
    dom::remove_local("encore_speaker_host");
    crate::state::with_mut(|s| s.speaker_host = None);
    crate::ws::disconnect();

    set_logo_status("");
    crate::brand::set_state(crate::brand::LogoState::Hero);
    set_connect_form_visible(true);

    explain(host, error);
}

/// Says why there is no connection to this speaker, and what the owner can do about it.
fn explain(host: &str, error: &LinkError) {
    if let Some(el) = dom::get_el("connect-host-input") {
        if let Some(input) = el.dyn_ref::<web_sys::HtmlInputElement>() {
            input.set_value(host);
        }
    }
    // Nothing is reconnecting any more. It waits for the owner.
    if let Some(bar) = dom::get_el("reconnect-bar") {
        dom::set_style(&bar, "display", "none");
    }
    show_status(&error.to_string(), true);

    let (found, label) = match error {
        LinkError::Changed {
            found,
            known: false,
            ..
        } => (found, "Trust new certificate"),
        LinkError::Changed { found, .. } | LinkError::NewSpeaker { fingerprint: found } => {
            (found, "Use this speaker")
        }
        _ => return,
    };
    if dom::get_el("modal-backdrop").is_some() {
        return; // It is being asked already.
    }
    // With spaces it wraps on a phone.
    let shown = found.replace(':', " ");
    let shared = if SHARED_ADDRESSES.contains(&host) {
        " Every speaker uses this address on its own Wi-Fi or over USB, so a different \
         speaker is normal here."
    } else {
        ""
    };
    let message = format!("{error}{shared} Its certificate: {shown}");
    let (host, found) = (host.to_string(), found.clone());
    Modal::confirm(
        &message,
        label,
        move || wasm_bindgen_futures::spawn_local(accept(host.clone(), found.clone())),
        || {},
    );
}

/// Accepts the certificate the owner has just seen, and no other.
async fn accept(host: String, fingerprint: String) {
    let args = json!({ "host": host, "fingerprint": fingerprint });
    match crate::link::invoke("speaker_accept", &crate::link::to_js(&args)).await {
        Ok(_) => connect_to_speaker(&host),
        Err(error) => explain(&host, &error),
    }
}

/// Show/hide the connect form content during connection verification.
fn set_connect_form_visible(visible: bool) {
    if let Some(content) = dom::get_el("content") {
        let style = if visible { "1" } else { "0" };
        let events = if visible { "auto" } else { "none" };
        dom::set_style(&content, "opacity", style);
        dom::set_style(&content, "pointer-events", events);
    }
}

/// Set status text below the logo (for connecting/syncing states).
fn set_logo_status(text: &str) {
    if let Some(el) = dom::get_el("logo-status") {
        dom::set_text(&el, text);
    }
}

/// Show a status message on the connect page.
fn show_status(msg: &str, is_error: bool) {
    if let Some(el) = dom::get_el("connect-status") {
        dom::set_text(&el, msg);
        if is_error {
            dom::set_class(&el, "connect-status error");
        } else {
            dom::set_class(&el, "connect-status");
        }
    }
}

/// Scan for speakers using mDNS (Tauri) or WebSocket probe (browser fallback).
fn scan_for_speakers() {
    if let Some(btn) = dom::get_el("connect-scan-btn") {
        dom::set_text(&btn, "Scanning...");
        dom::set_attr(&btn, "disabled", "true");
    }

    wasm_bindgen_futures::spawn_local(async {
        let speakers = if dom::has_tauri() {
            dom::tauri_discover_speakers().await
        } else {
            // Browser fallback: probe AP default via WebSocket
            let mut found = Vec::new();
            if let Ok(ws) = web_sys::WebSocket::new("wss://192.168.43.1/ws") {
                sleep(4000).await;
                if ws.ready_state() == web_sys::WebSocket::OPEN {
                    found.push(("Encore".to_string(), "192.168.43.1".to_string()));
                }
                ws.close().ok();
            }
            found
        };

        show_discovered_speakers(speakers);
        if let Some(btn) = dom::get_el("connect-scan-btn") {
            dom::set_text(&btn, "Scan Again");
            let _ = btn.remove_attribute("disabled");
        }
    });
}

/// Display discovered speakers as clickable items.
fn show_discovered_speakers(speakers: Vec<(String, String)>) {
    let Some(results) = dom::get_el("connect-results") else {
        return;
    };
    dom::clear(&results);

    if speakers.is_empty() {
        let msg = dom::el(
            "div",
            "text-muted",
            Some("No speakers found. Make sure you're on the same network."),
        );
        dom::append(&results, &msg);
        return;
    }

    for (name, host) in speakers {
        let item = dom::create_div();
        dom::set_class(&item, "connect-result-item");

        let label = if name.is_empty() {
            host.clone()
        } else {
            format!("{} ({})", name, host)
        };
        let name_el = dom::el("span", "connect-result-name", Some(&label));
        dom::append(&item, &name_el);

        let btn = dom::el("button", "btn btn-small", Some("Connect"));
        let h = host.clone();
        dom::on_click(&btn, move || {
            connect_to_speaker(&h);
        });
        dom::append(&item, &btn);

        dom::append(&results, &item);
    }
}
