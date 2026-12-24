//! Bluetooth page — connection status, paired devices, scanner.

use crate::dom;
use encore_common::protocol::{
    BtAction, BtConnectedDevice, BtEvent, BtStatus, ClientMsg, PeerInfo,
};
use wasm_bindgen::JsCast;

/// Friendly label for a group role string.
fn role_label(role: &str) -> String {
    match role {
        "leader" => "Leader",
        "follower" => "Follower",
        "coordinator" => "Coordinator",
        "standalone" | "" => "Solo",
        other => other,
    }
    .to_string()
}

/// Current text in the "Visible as" name input.
fn name_input_value() -> String {
    dom::get_el("bt-name-input")
        .and_then(|el| el.dyn_ref::<web_sys::HtmlInputElement>().map(|i| i.value()))
        .unwrap_or_default()
}

pub fn render(container: &web_sys::Element) {
    // Pull current status immediately so the page doesn't flash an empty
    // "No device / No paired devices" state while waiting for the next tick.
    crate::ws::send_msg(&ClientMsg::BluetoothControl(BtAction::RequestStatus));

    // Connection status card
    let conn_card = dom::create_div();
    dom::set_class(&conn_card, "card");

    let conn_title = dom::el("div", "card-title", Some("Connection"));
    dom::append(&conn_card, &conn_title);

    let conn_status = dom::create_div();
    conn_status.set_id("bt-conn-status");
    dom::set_class(&conn_status, "text-muted");
    dom::set_text(&conn_status, "No device connected");
    dom::append(&conn_card, &conn_status);

    dom::append(container, &conn_card);

    // Group activity — so the user can see how playback is spread across speakers.
    let group_card = dom::create_div();
    dom::set_class(&group_card, "card");
    let group_title = dom::el("div", "card-title", Some("Group"));
    dom::append(&group_card, &group_title);
    let group_body = dom::create_div();
    group_body.set_id("bt-group");
    dom::append(&group_card, &group_body);
    dom::append(container, &group_card);

    // "Visible as" — the Bluetooth name phones see when pairing.
    let name_card = dom::create_div();
    dom::set_class(&name_card, "card");
    let name_title = dom::el("div", "card-title", Some("Visible As"));
    dom::append(&name_card, &name_title);
    let name_hint = dom::el(
        "div",
        "text-muted text-sm mb-12",
        Some("The name this speaker shows on phones when pairing."),
    );
    name_hint.set_id("bt-name-hint");
    dom::append(&name_card, &name_hint);
    let name_row = dom::create_div();
    dom::set_class(&name_row, "flex justify-between items-center");
    dom::set_style(&name_row, "gap", "8px");
    let name_input = dom::create_el("input");
    name_input.set_id("bt-name-input");
    dom::set_attr(&name_input, "type", "text");
    dom::set_attr(&name_input, "maxlength", "32");
    dom::set_class(&name_input, "input");
    dom::set_style(&name_input, "flex", "1");
    dom::append(&name_row, &name_input);
    let name_save = dom::el("button", "btn", Some("Save"));
    name_save.set_id("bt-name-save");
    dom::on_click(&name_save, || {
        let name = name_input_value();
        let name = name.trim().to_string();
        if !name.is_empty() {
            crate::ws::send_msg(&ClientMsg::BluetoothControl(BtAction::SetName { name }));
        }
    });
    dom::append(&name_row, &name_save);
    dom::append(&name_card, &name_row);
    dom::append(container, &name_card);

    // Paired devices card
    let paired_card = dom::create_div();
    dom::set_class(&paired_card, "card");
    let paired_title = dom::el("div", "card-title", Some("Paired Devices"));
    dom::append(&paired_card, &paired_title);
    let pair_btn = dom::el("button", "btn btn-primary w-full", Some(PAIR));
    pair_btn.set_id("bt-pair");
    dom::on_click(&pair_btn, || {
        crate::ws::send_msg(&ClientMsg::BluetoothControl(BtAction::TogglePairing));
    });
    dom::append(&paired_card, &pair_btn);
    let pair_hint = dom::el("p", "text-muted text-sm mb-12", None);
    pair_hint.set_id("bt-pair-hint");
    dom::append(&paired_card, &pair_hint);
    let paired_list = dom::create_div();
    paired_list.set_id("bt-paired");
    dom::append(&paired_card, &paired_list);
    dom::append(container, &paired_card);

    // Discovered devices card
    let scan_card = dom::create_div();
    dom::set_class(&scan_card, "card");

    let scan_header = dom::create_div();
    dom::set_class(&scan_header, "flex justify-between items-center mb-12");
    let scan_title = dom::el("span", "card-title", Some("Nearby Devices"));
    dom::set_style(&scan_title, "margin-bottom", "0");
    dom::append(&scan_header, &scan_title);

    let scan_btn = dom::el("button", "btn", Some("Scan"));
    scan_btn.set_id("bt-scan-btn");
    dom::on_click(&scan_btn, || {
        crate::ws::send_msg(&ClientMsg::BluetoothControl(BtAction::StartDiscovery));
        if let Some(btn) = dom::get_el("bt-scan-btn") {
            dom::set_text(&btn, "Scanning...");
            dom::set_attr(&btn, "disabled", "true");
        }
        // Re-enable after 10 seconds
        crate::dom::set_timeout(
            || {
                if let Some(btn) = dom::get_el("bt-scan-btn") {
                    dom::set_text(&btn, "Scan");
                    let _ = btn.remove_attribute("disabled");
                }
            },
            10_000,
        );
    });
    dom::append(&scan_header, &scan_btn);
    dom::append(&scan_card, &scan_header);

    let device_list = dom::create_div();
    device_list.set_id("bt-devices");
    dom::append(&scan_card, &device_list);

    dom::append(container, &scan_card);

    update();
}

/// The "Visible as" field.
fn update_name() {
    crate::state::with(|s| {
        // Reflect the current "Visible as" name unless the user is editing it
        // (focused), so an external rename shows up without clobbering typing.
        // When meshed, `name` is the shared group name — make the field read-only
        // so a user can't unknowingly rename only this speaker.
        let meshed = s.bt_status.as_ref().is_some_and(|st| st.meshed);
        if let Some(el) = dom::get_el("bt-name-input") {
            if let Some(input) = el.dyn_ref::<web_sys::HtmlInputElement>() {
                let focused = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.active_element())
                    .is_some_and(|a| a.id() == "bt-name-input");
                if !focused {
                    let name = s
                        .bt_status
                        .as_ref()
                        .map(|st| st.name.clone())
                        .unwrap_or_default();
                    if !name.is_empty() && input.value() != name {
                        input.set_value(&name);
                    }
                }
            }
        }
        dom::enable("bt-name-input", !meshed);
        dom::enable("bt-name-save", !meshed);
        if let Some(hint) = dom::get_el("bt-name-hint") {
            dom::set_text(
                &hint,
                if meshed {
                    "Showing the name of the group. To rename this speaker, turn off \u{201c}Appear as one with the group\u{201d} on the Services page."
                } else {
                    "The name this speaker shows on phones when pairing."
                },
            );
        }
    });
}

const PAIR: &str = "Pair a new phone";

/// What the button says, and what the line below it does.
///
/// `takes_phones` is the speaker of the group that takes new ones, if it isn't this one.
fn pairing_text(status: &BtStatus, takes_phones: Option<&str>) -> (String, String) {
    let (button, hint) = pairing_state(status, takes_phones);
    let problem = &status.problem;
    let hint = [problem.as_str(), hint.as_str()].join(" ");
    (button, hint.trim_start().into())
}

fn pairing_state(status: &BtStatus, takes_phones: Option<&str>) -> (String, String) {
    if status.pairs_elsewhere {
        let other = takes_phones.unwrap_or("another speaker");
        let hint = format!(
            "This group shows up as one device, and new phones pair with {other}. This button makes \
             it wait for one. Bluetooth has to be on there."
        );
        return (PAIR.into(), hint);
    }
    let name = &status.name;
    let find = format!("Choose \u{201c}{name}\u{201d} in the Bluetooth settings of the phone now.");
    if status.waits_for > 0 {
        let button = format!("Stop waiting ({} s)", status.waits_for);
        return (button, find);
    }
    let hint = if status.is_open {
        format!("No phone has been paired yet, so any phone nearby can do that. {find}")
    } else {
        "New phones can only see this speaker for two minutes after this, or after a press on its \
         Bluetooth button. A phone that has forgotten the speaker is a new one, too. All others \
         connect as always."
            .into()
    };
    (PAIR.into(), hint)
}

/// The lists are built again each time, so this only runs for messages that change them.
pub fn update() {
    update_name();
    crate::state::with(|s| {
        if let Some(status) = &s.bt_status {
            let coordinator = s.group_status.as_ref().and_then(|g| {
                let is_it = |p: &&PeerInfo| p.peer_id == g.coordinator_id && !p.name.is_empty();
                g.peers.iter().find(is_it).map(|p| p.name.as_str())
            });
            let (button, hint) = pairing_text(status, coordinator);
            for (id, text) in [("bt-pair", button), ("bt-pair-hint", hint)] {
                if let Some(el) = dom::get_el(id) {
                    dom::set_text(&el, &text);
                }
            }
        }
    });
    crate::state::with(|s| {
        // ── Group activity: show how playback is spread across speakers ──
        if let Some(el) = dom::get_el("bt-group") {
            dom::clear(&el);
            let grouped = s
                .group_status
                .as_ref()
                .filter(|g| g.enabled && !g.peers.is_empty());
            match grouped {
                Some(g) => {
                    let total = g.peers.len() + 1; // other peers + this speaker
                    let name = if g.group_name.is_empty() {
                        "Group"
                    } else {
                        &g.group_name
                    };
                    let head = dom::el(
                        "div",
                        "",
                        Some(&format!(
                            "{} · {} speaker{}",
                            name,
                            total,
                            if total == 1 { "" } else { "s" }
                        )),
                    );
                    dom::set_style(&head, "font-weight", "600");
                    dom::append(&el, &head);
                    let sub = dom::el(
                        "div",
                        "text-muted text-sm mb-8",
                        Some(&format!("This speaker: {}", role_label(&g.role))),
                    );
                    dom::append(&el, &sub);

                    // If Bluetooth is streaming, note it's playing to the group.
                    let playing = s.bt_status.as_ref().map(|st| st.playing).unwrap_or(false);
                    if playing {
                        let codec = s
                            .bt_status
                            .as_ref()
                            .and_then(|st| st.connected.as_ref())
                            .map(|d| d.codec.clone())
                            .unwrap_or_default();
                        let txt = if codec.is_empty() {
                            "\u{25B6} Streaming Bluetooth across the group".to_string()
                        } else {
                            format!("\u{25B6} Streaming Bluetooth ({}) across the group", codec)
                        };
                        let np = dom::el("div", "text-sm mb-8", Some(&txt));
                        dom::append(&el, &np);
                    }

                    for p in &g.peers {
                        let row = dom::create_div();
                        dom::set_class(&row, "flex justify-between items-center mb-8");
                        let has_name = !p.name.is_empty();
                        let nm = dom::el(
                            "div",
                            "",
                            Some(if has_name {
                                p.name.as_str()
                            } else {
                                "Unknown device"
                            }),
                        );
                        dom::append(&row, &nm);
                        let role_txt = if p.connected {
                            role_label(&p.role)
                        } else {
                            format!("{} · offline", role_label(&p.role))
                        };
                        let status = if has_name {
                            role_txt
                        } else {
                            format!("{} · {}", p.address, role_txt)
                        };
                        let st = dom::el("div", "text-muted text-sm", Some(&status));
                        dom::append(&row, &st);
                        dom::append(&el, &row);
                    }
                }
                None => {
                    let solo = dom::el(
                        "div",
                        "text-muted",
                        Some("Solo — not in a speaker group. Group speakers on the Groups page."),
                    );
                    dom::append(&el, &solo);
                }
            }
        }

        // ── Connection status: prefer live BtStatus (codec + playing state);
        // fall back to the event log before the first status arrives. ──
        let connected: Option<BtConnectedDevice> = s
            .bt_status
            .as_ref()
            .and_then(|st| st.connected.clone())
            .or_else(|| {
                let mut name = None;
                let mut addr = None;
                for event in &s.bt_devices {
                    match event {
                        BtEvent::DeviceConnected { name: n, addr: a } => {
                            name = Some(n.clone());
                            addr = Some(a.clone());
                        }
                        BtEvent::DeviceDisconnected { addr: a } => {
                            if addr.as_deref() == Some(a.as_str()) {
                                name = None;
                                addr = None;
                            }
                        }
                        _ => {}
                    }
                }
                match (name, addr) {
                    (Some(n), Some(a)) => Some(BtConnectedDevice {
                        name: n,
                        addr: a,
                        codec: String::new(),
                    }),
                    _ => None,
                }
            });
        let playing = s.bt_status.as_ref().map(|st| st.playing).unwrap_or(false);
        let reconnecting = s.bt_status.as_ref().and_then(|st| st.reconnecting.clone());

        if let Some(el) = dom::get_el("bt-conn-status") {
            dom::clear(&el);
            if let Some(dev) = &connected {
                let row = dom::create_div();
                dom::set_class(&row, "flex justify-between items-center");

                let info = dom::create_div();
                let name_el = dom::el("div", "", Some(&dev.name));
                dom::set_style(&name_el, "font-weight", "600");
                dom::append(&info, &name_el);
                // The servo-held stream buffer: how far playback trails the
                // source. Visible only while streaming (0 when idle/paused).
                let latency_ms = s.bt_status.as_ref().map(|st| st.latency_ms).unwrap_or(0);
                let detail = if dev.codec.is_empty() {
                    "Connected".to_string()
                } else {
                    let mut d = format!(
                        "{} · {}",
                        dev.codec,
                        if playing { "Playing" } else { "Paused" }
                    );
                    if playing && latency_ms > 0 {
                        d.push_str(&format!(" · {latency_ms} ms buffer"));
                    }
                    d
                };
                let detail_el = dom::el("div", "text-muted text-sm", Some(&detail));
                dom::append(&info, &detail_el);
                dom::append(&row, &info);

                let addr_clone = dev.addr.clone();
                let dc_btn = dom::el("button", "btn btn-danger", Some("Disconnect"));
                dom::on_click(&dc_btn, move || {
                    crate::ws::send_msg(&ClientMsg::BluetoothControl(BtAction::Disconnect {
                        addr: addr_clone.clone(),
                    }));
                });
                dom::append(&row, &dc_btn);
                dom::append(&el, &row);
            } else if let Some(name) = &reconnecting {
                // Boot-time paging window: tell the user it's actively trying,
                // so the ~15s of silence doesn't read as a fault.
                dom::set_text(&el, &format!("Reconnecting to {name}\u{2026}"));
            } else {
                // Not connected: the paired list below carries the per-device
                // Reconnect buttons, so don't duplicate one here.
                dom::set_text(&el, "No device connected");
            }
        }

        // ── Paired devices: per-device reconnect / forget ──
        if let Some(list_el) = dom::get_el("bt-paired") {
            dom::clear(&list_el);
            let paired = s
                .bt_status
                .as_ref()
                .map(|st| st.paired.clone())
                .unwrap_or_default();
            let connected_addr = connected.as_ref().map(|d| d.addr.clone());

            if paired.is_empty() {
                let empty = dom::el("div", "text-muted text-center", Some("No paired devices."));
                dom::append(&list_el, &empty);
            } else {
                for dev in &paired {
                    // Prefer the speaker-persisted name, then a name seen in this
                    // session's event log, else fall back to the address.
                    let mut name = dev.name.clone();
                    if name.is_empty() {
                        for ev in &s.bt_devices {
                            if let BtEvent::DeviceConnected { name: n, addr: a } = ev {
                                if *a == dev.addr && !n.is_empty() {
                                    name = n.clone();
                                }
                            }
                        }
                    }
                    let has_name = !name.is_empty();
                    if !has_name {
                        name = "Unknown device".to_string();
                    }
                    let is_connected = connected_addr.as_deref() == Some(dev.addr.as_str());

                    let row = dom::create_div();
                    dom::set_class(&row, "flex justify-between items-center mb-8");
                    dom::set_style(&row, "padding", "8px 0");
                    dom::set_style(&row, "border-bottom", "1px solid var(--border)");

                    let info = dom::create_div();
                    let name_el = dom::el("div", "", Some(&name));
                    dom::set_style(&name_el, "font-weight", "500");
                    dom::append(&info, &name_el);
                    // Always show the address as the muted subtitle (the title is
                    // the name, or "Unknown device" when we have none).
                    let status = if is_connected { "Connected" } else { "Paired" };
                    let detail_text = format!("{} \u{00B7} {}", dev.addr, status);
                    let detail = dom::el("div", "text-muted text-sm", Some(&detail_text));
                    dom::append(&info, &detail);
                    dom::append(&row, &info);

                    let btns = dom::create_div();
                    dom::set_class(&btns, "flex");
                    dom::set_style(&btns, "gap", "8px");
                    if !is_connected {
                        let addr_c = dev.addr.clone();
                        let rc = dom::el("button", "btn", Some("Reconnect"));
                        dom::on_click(&rc, move || {
                            crate::ws::send_msg(&ClientMsg::BluetoothControl(BtAction::Connect {
                                addr: addr_c.clone(),
                            }));
                        });
                        dom::append(&btns, &rc);
                    }
                    let addr_f = dev.addr.clone();
                    let fg = dom::el("button", "btn btn-danger", Some("Forget"));
                    dom::on_click(&fg, move || {
                        crate::ws::send_msg(&ClientMsg::BluetoothControl(BtAction::Forget {
                            addr: addr_f.clone(),
                        }));
                    });
                    dom::append(&btns, &fg);
                    dom::append(&row, &btns);
                    dom::append(&list_el, &row);
                }
            }
        }

        // Update discovered devices list
        if let Some(list_el) = dom::get_el("bt-devices") {
            dom::clear(&list_el);
            let mut discoveries: Vec<(&str, &str, i16)> = Vec::new();
            for event in &s.bt_devices {
                if let BtEvent::DiscoveryResult { name, addr, rssi } = event {
                    // Deduplicate by addr, keep latest
                    discoveries.retain(|(_, a, _)| *a != addr.as_str());
                    discoveries.push((name, addr, *rssi));
                }
            }

            if discoveries.is_empty() {
                let empty = dom::el(
                    "div",
                    "text-muted text-center",
                    Some("No devices found. Tap Scan to search."),
                );
                dom::append(&list_el, &empty);
            } else {
                for (name, addr, rssi) in &discoveries {
                    let row = dom::create_div();
                    dom::set_class(&row, "flex justify-between items-center mb-8");
                    dom::set_style(&row, "padding", "8px 0");
                    dom::set_style(&row, "border-bottom", "1px solid var(--border)");

                    let info = dom::create_div();
                    let name_el = dom::el(
                        "div",
                        "",
                        Some(if name.is_empty() { "Unknown" } else { name }),
                    );
                    dom::set_style(&name_el, "font-weight", "500");
                    let detail = dom::el(
                        "div",
                        "text-muted text-sm",
                        Some(&format!("{} ({}dBm)", addr, rssi)),
                    );
                    dom::append(&info, &name_el);
                    dom::append(&info, &detail);
                    dom::append(&row, &info);

                    let addr_str = addr.to_string();
                    let pair_btn = dom::el("button", "btn", Some("Pair"));
                    dom::on_click(&pair_btn, move || {
                        crate::ws::send_msg(&ClientMsg::BluetoothControl(BtAction::Pair {
                            addr: addr_str.clone(),
                        }));
                    });
                    dom::append(&row, &pair_btn);
                    dom::append(&list_el, &row);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_says_when_new_phones_can_come() {
        let status = |is_open, waits_for| BtStatus {
            connected: None,
            playing: false,
            paired: vec![],
            name: "Kitchen".into(),
            reconnecting: None,
            meshed: false,
            latency_ms: 0,
            is_open,
            waits_for,
            pairs_elsewhere: false,
            problem: String::new(),
        };
        let (button, hint) = pairing_text(&status(false, 0), None);
        assert!(button == PAIR && hint.contains("forgotten"));
        let (button, hint) = pairing_text(&status(true, 90), None);
        assert!(button.contains("90") && hint.contains("Kitchen"));
        let (button, hint) = pairing_text(&status(true, 0), None);
        assert!(button == PAIR && hint.contains("any phone nearby"));
        let mut member = status(false, 0);
        member.pairs_elsewhere = true;
        let (button, hint) = pairing_text(&member, Some("Kitchen"));
        assert!(button == PAIR && hint.contains("pair with Kitchen"));
        assert!(pairing_text(&member, None).1.contains("another speaker"));
        let mut full = status(false, 0);
        full.problem = "It is full.".into();
        let (_, hint) = pairing_text(&full, None);
        assert!(hint.starts_with("It is full. New phones"));
    }
}
