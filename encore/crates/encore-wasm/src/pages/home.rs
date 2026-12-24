//! The Stage: what plays, on whichever service, and the things people need most often.

use super::player;
use crate::dom;
use crate::graphics::tuner;
use encore_common::protocol::{ClientMsg, LedAnimation};

const STUCK: &str = "stage-stuck";

pub fn render(container: &web_sys::Element) {
    render_stuck(container);
    crate::ssh::warning(container);

    // One centered column, whose width the stylesheet limits.
    let stage = dom::el("div", "stage", None);
    dom::append(container, &stage);

    let source = dom::el("div", "stage-tuner", None);
    source.set_id("stage-tuner");
    dom::append(
        &source,
        &crate::components::section_header::section_header("Source"),
    );
    tuner::render(&source);
    dom::append(&stage, &source);

    player::render(&stage);
    render_status_quick(&stage);
    update();
}

/// What to do if there is neither sound nor light. It comes before everything else.
fn render_stuck(container: &web_sys::Element) {
    let notice = dom::el("div", "card", None);
    notice.set_id(STUCK);
    dom::set_attr(&notice, "role", "alert");
    dom::set_style(&notice, "border-left", "4px solid var(--warning)");
    dom::set_style(&notice, "background", "var(--warning-soft)");
    dom::set_style(&notice, "margin-bottom", "16px");
    let title = dom::el("div", "card-title", Some("No sound and no lights"));
    let text =
        "The chips for both don't answer. The speaker notices that by itself: it starts once \
                more within five minutes, and then everything works again. If you don't want to \
                wait, pull its plug for ten seconds. Restarting it here doesn't help.";
    let text = dom::el("div", "", Some(text));
    dom::set_style(&text, "line-height", "1.5");
    for part in [title, text] {
        dom::append(&notice, &part);
    }
    dom::append(container, &notice);
}

/// Shows a service although another one is in front.
pub fn show_service(id: &str) {
    crate::state::with_mut(|s| s.services.pick(id));
    update();
    crate::app::mini_update();
}

/// The next time, the Stage shows whatever is in front again.
pub fn leave() {
    crate::state::with_mut(|s| s.services.put_back());
}

pub fn update() {
    dom::show(STUCK, crate::state::with(|s| s.chips_stuck));
    dom::show(
        "stage-tuner",
        crate::state::with(|s| s.services.list().is_some()),
    );
    tuner::update();
    player::update();
    refresh_glance();
    show_master_chip(crate::state::with(|s| s.master_volume));
}

/// Changes the volume of the speaker, and shows it at once.
pub fn set_volume(level: u8) {
    crate::state::with_mut(|s| s.master_volume = Some(level));
    crate::ws::send_msg(&ClientMsg::SetMasterVolume(level));
    player::show_volume(Some(level));
    show_master_chip(Some(level));
}

fn show_master_chip(level: Option<u8>) {
    dom::enable("stage-master-chip", level.is_some());
    dom::set_text_of("stage-master-chip", &master_chip_label(level));
    if let Some(chip) = dom::get_el("stage-master-chip") {
        match level {
            Some(level) => {
                dom::set_attr(&chip, "aria-valuenow", &level.to_string());
                dom::set_attr(&chip, "aria-valuetext", &format!("{level}%"));
            }
            None => dom::set_attr(&chip, "aria-valuetext", "not known yet"),
        }
    }
}

fn render_status_quick(container: &web_sys::Element) {
    let card = dom::el("div", "card stage-strip", None);

    // Glance chips (online/grouped/CPU+temp) live here; refresh_glance fills them.
    let glance = dom::el("div", "home-glance", None);
    let chips = dom::el("div", "home-glance-chips", None);
    chips.set_id("home-glance-chips");
    dom::append(&glance, &chips);
    let status_link = dom::el("button", "home-glance-link", Some("Status \u{203a}"));
    dom::on_click(&status_link, || dom::go_to("settings/system/status"));
    dom::append(&glance, &status_link);
    dom::append(&card, &glance);

    // Master quick-chip: the everyday "make it louder" without leaving Stage.
    // Canonical master control still lives on Sound; this is the quick affordance.
    let chip = dom::el("button", "stage-master-chip", None);
    chip.set_id("stage-master-chip");
    dom::set_attr(&chip, "role", "slider");
    dom::set_attr(&chip, "aria-label", "Master volume");
    dom::set_attr(&chip, "aria-valuemin", "0");
    dom::set_attr(&chip, "aria-valuemax", "100");
    dom::on_click(&chip, || {
        if let Some(level) = crate::state::with(|s| s.master_volume) {
            set_volume(next_step(level));
        }
    });
    // Arrow-key fine control on the chip (keyboard parity with a slider).
    dom::on_keydown(&chip, |e| {
        let delta: i8 = match e.key().as_str() {
            "ArrowUp" | "ArrowRight" => 5,
            "ArrowDown" | "ArrowLeft" => -5,
            _ => return,
        };
        e.prevent_default();
        if let Some(level) = crate::state::with(|s| s.master_volume) {
            set_volume(level.saturating_add_signed(delta).min(100));
        }
    });
    dom::append(&card, &chip);

    // Light scenes — one-tap LED ring presets (preserved exactly).
    let scenes_label = dom::el("div", "stat-label mb-8", Some("Lights"));
    dom::append(&card, &scenes_label);
    let row = dom::el("div", "flex gap-8", None);
    for (name, anim) in [
        (
            "Warm",
            LedAnimation::Solid {
                r: 255,
                g: 150,
                b: 60,
            },
        ),
        (
            "Cool",
            LedAnimation::Solid {
                r: 120,
                g: 180,
                b: 255,
            },
        ),
        (
            "Bright",
            LedAnimation::Solid {
                r: 255,
                g: 255,
                b: 255,
            },
        ),
        ("Off", LedAnimation::Off),
    ] {
        let btn = dom::el("button", "btn btn-sm", Some(name));
        dom::set_style(&btn, "flex", "1");
        dom::on_click(&btn, move || {
            crate::ws::send_msg(&ClientMsg::SetLed(anim.clone()));
            crate::components::toast::success(&format!("Lights: {}", name));
        });
        dom::append(&row, &btn);
    }
    dom::append(&card, &row);

    dom::append(container, &card);
}

fn refresh_glance() {
    let Some(chips) = dom::get_el("home-glance-chips") else {
        return;
    };
    dom::clear(&chips);
    let (connected, cpu, temp, grouped) = crate::state::with(|s| {
        let cpu = s
            .cpu_history
            .back()
            .copied()
            .or_else(|| s.system.as_ref().map(|sys| sys.cpu_percent));
        let temp = s
            .system
            .as_ref()
            .and_then(|sys| sys.temperature_mc)
            .map(|mc| format!("{:.0}\u{00B0}C", mc as f64 / 1000.0));
        (s.connected, cpu, temp, s.group_status.is_some())
    });
    add_chip(&chips, if connected { "Online" } else { "Offline" });
    add_chip(&chips, if grouped { "Grouped" } else { "Solo" });
    // One chip for both CPU figures — a bare "77°C" on its own read as an
    // unlabeled mystery; pairing it with load names it as a CPU temperature.
    match (cpu, temp) {
        (Some(c), Some(t)) => add_chip(&chips, &format!("CPU {}% \u{00B7} {}", c, t)),
        (Some(c), None) => add_chip(&chips, &format!("CPU {}%", c)),
        (None, Some(t)) => add_chip(&chips, &format!("CPU {}", t)),
        (None, None) => {}
    }
}

fn add_chip(parent: &web_sys::Element, text: &str) {
    let chip = dom::el("span", "home-chip", Some(text));
    dom::append(parent, &chip);
}

/// What the chip says. `None` while the speaker hasn't said how loud it is.
fn master_chip_label(level: Option<u8>) -> String {
    match level {
        None => "Master \u{2013}".to_string(),
        Some(0) => "Master muted".to_string(),
        Some(level) => format!("Master {level}%"),
    }
}

/// Where a tap on the chip leads: up in tens, and from the top back to silence.
fn next_step(level: u8) -> u8 {
    if level >= 100 {
        0
    } else {
        (level / 10 + 1) * 10
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_chip_label_formats() {
        assert_eq!(master_chip_label(Some(0)), "Master muted");
        assert_eq!(master_chip_label(Some(30)), "Master 30%");
        assert_eq!(master_chip_label(Some(100)), "Master 100%");
        assert_eq!(master_chip_label(None), "Master \u{2013}");
    }

    #[test]
    fn taps_go_around_in_tens() {
        assert_eq!([0, 34, 90, 100].map(next_step), [10, 40, 100, 0]);
    }
}
