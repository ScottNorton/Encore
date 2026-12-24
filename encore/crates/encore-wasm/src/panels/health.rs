//! System health panel — subsystem status table.

use crate::dom;
use encore_common::protocol::{ClientMsg, SubsystemSnapshot, SubsystemState};

pub fn render(container: &web_sys::Element) {
    let table = dom::create_div();
    table.set_id("health-table");
    dom::append(container, &table);
    render_health_into(&table);
}

/// Show the latest snapshot of subsystem `name`, if the Health page is open.
///
/// Every subsystem reports about once a second, so its row is updated in place.
/// Rebuilding the table on each report would leak a click closure per Restart
/// button and take keyboard focus off the button.
pub fn refresh_health(name: &str) {
    let Some(table) = dom::get_el("health-table") else {
        return;
    };
    let updated = crate::state::with(|s| s.subsystems.get(name).is_some_and(update_row));
    if !updated {
        // First report from this subsystem: it has no row yet.
        render_health_into(&table);
    }
}

/// Update one row's badge and counters. Returns false if the row isn't there.
fn update_row(snap: &SubsystemSnapshot) -> bool {
    let part = |part: &str| dom::get_el(&row_id(&snap.name, part));
    let (Some(badge), Some(state), Some(detail)) = (part("badge"), part("state"), part("detail"))
    else {
        return false;
    };
    dom::set_class(&badge, &badge_class(&snap.state));
    dom::set_text(&state, &format!("{:?}", snap.state));
    dom::set_text(&detail, &detail_text(snap));
    true
}

fn row_id(name: &str, part: &str) -> String {
    format!("health-{name}-{part}")
}

fn badge_class(state: &SubsystemState) -> String {
    let state_class = match state {
        SubsystemState::Running => "badge-running",
        SubsystemState::Crashed => "badge-crashed",
        SubsystemState::Degraded => "badge-degraded",
        _ => "badge-stopped",
    };
    format!("badge {state_class}")
}

fn detail_text(snap: &SubsystemSnapshot) -> String {
    format!(
        "Restarts: {} | Msgs: {} | Up: {}s",
        snap.restart_count, snap.msg_count, snap.uptime_secs
    )
}

fn render_health_into(el: &web_sys::Element) {
    crate::state::with(|s| {
        dom::clear(el);

        if s.subsystems.is_empty() {
            let msg = dom::el(
                "div",
                "text-muted text-center",
                Some("No subsystem data yet"),
            );
            dom::append(el, &msg);
            return;
        }

        let mut names: Vec<&String> = s.subsystems.keys().collect();
        names.sort();

        for name in names {
            if let Some(snap) = s.subsystems.get(name.as_str()) {
                let row = dom::create_div();
                dom::set_class(&row, "flex justify-between items-center mb-8");
                dom::set_style(&row, "padding", "8px 0");
                dom::set_style(&row, "border-bottom", "1px solid var(--border)");

                let info = dom::create_div();
                let name_el = dom::el("div", "", Some(&snap.name));
                dom::set_style(&name_el, "font-weight", "600");
                dom::append(&info, &name_el);

                let badge = dom::el("span", &badge_class(&snap.state), None);
                badge.set_id(&row_id(&snap.name, "badge"));
                let dot = dom::el("span", "badge-dot", None);
                dom::append(&badge, &dot);
                let state_text = dom::el("span", "", Some(&format!("{:?}", snap.state)));
                state_text.set_id(&row_id(&snap.name, "state"));
                dom::append(&badge, &state_text);
                dom::append(&info, &badge);

                let detail = dom::el("div", "text-muted text-sm", Some(&detail_text(snap)));
                detail.set_id(&row_id(&snap.name, "detail"));
                dom::append(&info, &detail);
                dom::append(&row, &info);

                // Those without the button can only start again together with the speaker.
                if !snap.can_restart {
                    dom::append(el, &row);
                    continue;
                }
                let subsystem_name = snap.name.clone();
                let restart_btn = dom::el("button", "btn", Some("Restart"));
                dom::set_style(&restart_btn, "flex-shrink", "0");
                dom::on_click(&restart_btn, move || {
                    crate::ws::send_msg(&ClientMsg::RestartSubsystem(subsystem_name.clone()));
                });
                dom::append(&row, &restart_btn);
                dom::append(el, &row);
            }
        }
    });
}
