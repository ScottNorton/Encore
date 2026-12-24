//! The Services page: everything that can play here, each with its switch and its settings, and
//! below that voice and Home Assistant.
//!
//! All of it is drawn from what the speaker says about its services, so a new one shows up here by
//! itself. A change goes to the speaker, and what the page shows is what comes back.

use super::assistant;
use crate::components::{logo, section_header, toast};
use crate::dom;
use crate::press::{confirm_with_button, message_line, say, Wish};
use crate::services::{self, change};
use encore_common::config::parse_client_ip;
use encore_common::service::{Change, Control, Service, Setting, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::RangeInclusive;
use wasm_bindgen::JsCast;

/// Where the cards are.
const MUSIC: &str = "services";
const ASSISTANTS: &str = "assistants";

thread_local! {
    /// What the cards were drawn from.
    static DRAWN: RefCell<HashMap<String, Vec<Service>>> = RefCell::default();
    /// The service that someone wants to see on this page.
    static WANTED: RefCell<String> = const { RefCell::new(String::new()) };
    /// How often each number has been set.
    static SET: RefCell<HashMap<String, u32>> = RefCell::default();
}

/// Leads to the settings of a service.
pub fn open(id: &str) {
    WANTED.set(id.to_string());
    dom::go_to("settings/services");
}

pub fn render(container: &web_sys::Element) {
    DRAWN.take();
    for (title, id) in [("Music", MUSIC), ("Voice and home", ASSISTANTS)] {
        dom::append(container, &section_header(title));
        let cards = dom::el("div", "", None);
        cards.set_id(id);
        dom::append(container, &cards);
    }
    assistant::render(container);
    update();
    if let Some(card) = dom::get_el(&card_id(&WANTED.take())) {
        card.scroll_into_view();
    }
}

fn card_id(service: &str) -> String {
    format!("service-{service}")
}

pub fn update() {
    let (Some(music), Some(assistants)) = (dom::get_el(MUSIC), dom::get_el(ASSISTANTS)) else {
        return;
    };
    crate::state::with(|s| match s.services.list() {
        Some(list) => {
            let (talk, play): (Vec<_>, Vec<_>) = list.iter().cloned().partition(|s| s.is_assistant);
            draw(&music, play);
            draw(&assistants, talk);
            for service in list {
                let playing = s.services.playing(&service.id);
                let mut status = services::status(playing);
                // It isn't on the Stage, so this is the only place that says what to do next.
                if service.is_assistant && !playing.prompt.text.is_empty() {
                    status = format!("{status}. {}", playing.prompt.text);
                }
                dom::set_text_of(&format!("service-status-{}", service.id), &status);
            }
        }
        None => {
            let absence = s.services.absence();
            dom::clear(&music);
            let card = dom::el("div", "card", None);
            let title = dom::el("div", "service-name", Some(&absence.title));
            dom::append(&card, &title);
            let text = dom::el("p", "text-muted", Some(&absence.text));
            dom::append(&card, &text);
            dom::append(&music, &card);
        }
    });
}

/// Draws what is different. The rest stays, and with it whatever someone is just doing there.
fn draw(cards: &web_sys::Element, list: Vec<Service>) {
    let old = DRAWN.with_borrow_mut(|drawn| drawn.insert(cards.id(), list.clone()));
    let old = old.unwrap_or_default();
    let same = old.len() == list.len() && old.iter().zip(&list).all(|(a, b)| a.id == b.id);
    if !same {
        dom::clear(cards);
    }
    for (i, service) in list.iter().enumerate() {
        if !same {
            let card = dom::el("div", "card service", None);
            card.set_id(&card_id(&service.id));
            dom::append(cards, &card);
        } else if old[i] == *service {
            continue;
        }
        if let Some(card) = dom::get_el(&card_id(&service.id)) {
            let focus = dom::document().active_element().map(|e| e.id());
            dom::clear(&card);
            fill(&card, service);
            // Whoever has just used a switch with the keyboard is still there.
            let again = focus
                .filter(|id| !id.is_empty())
                .and_then(|id| dom::get_el(&id));
            if let Some(el) = again.and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok()) {
                el.focus().ok();
            }
        }
    }
}

fn fill(card: &web_sys::Element, service: &Service) {
    let head = dom::el("div", "service-head", None);
    dom::append(&head, &logo(service, false));
    let id = format!("service-switch-{}", service.id);
    let power = switch(&id, &service.name, service.on, &service.id, Change::POWER);
    dom::append(&head, &power);
    dom::append(card, &head);
    dom::append(card, &dom::el("p", "text-muted", Some(&service.about)));
    let status = dom::el("p", "service-status", None);
    status.set_id(&format!("service-status-{}", service.id));
    dom::append(card, &status);

    if service.needs_restart {
        let note = dom::el("p", "service-restart", None);
        let text = "This takes effect once the speaker has been restarted. ";
        dom::append(&note, &dom::el("span", "", Some(text)));
        let link = dom::el("a", "", Some("Restart it"));
        dom::set_attr(&link, "href", "#settings/system/reboot");
        dom::append(&note, &link);
        dom::append(card, &note);
    }
    if service.on {
        for setting in &service.settings {
            dom::append(card, &row(setting, &service.id));
        }
    }
    fill_foot(card, service);
}

/// The way to the page of a service, and the version of what does the work.
fn fill_foot(card: &web_sys::Element, service: &Service) {
    let page = services::page(service);
    if page.is_none() && service.version.is_empty() {
        return;
    }
    let foot = dom::el("div", "service-foot", None);
    if let Some((place, text)) = page {
        let button = dom::el("button", "btn", Some(text));
        dom::on_click(&button, move || dom::go_to(place));
        dom::append(&foot, &button);
    }
    let version = dom::el("span", "text-muted text-sm", Some(&service.version));
    dom::append(&foot, &version);
    dom::append(card, &foot);
}

/// One setting: what it is, what it does, and something to change it with.
fn row(setting: &Setting, service: &str) -> web_sys::Element {
    let row = dom::el("div", "service-setting", None);
    let words = dom::el("div", "", None);
    dom::append(&words, &dom::el("div", "", Some(&setting.name)));
    let hint = dom::el("div", "text-muted text-sm", Some(&setting.hint));
    dom::append(&words, &hint);
    dom::append(&row, &words);
    let id = format!("service-{service}-{}", setting.key);
    dom::append(
        &row,
        &match &setting.control {
            Control::Switch { on } => switch(&id, &setting.name, *on, service, &setting.key),
            Control::Choice { value, options } => {
                let choice = dom::el("select", "input", None);
                choice.set_id(&id);
                dom::set_attr(&choice, "aria-label", &setting.name);
                for option in options {
                    let el = dom::el("option", "", Some(&option.name));
                    dom::set_attr(&el, "value", &option.value);
                    if option.value == *value {
                        dom::set_attr(&el, "selected", "");
                    }
                    dom::append(&choice, &el);
                }
                let (service, key) = (service.to_string(), setting.key.clone());
                dom::on_change(&choice, move |value| {
                    send(&service, &key, Value::Choice(value));
                });
                choice
            }
            Control::Number {
                value,
                min,
                max,
                step,
                unit,
            } => {
                let limits = (*min..=*max, *step);
                number(&id, setting, service, *value, limits, unit)
            }
            Control::Address { value } => {
                let field = dom::el("input", "input", None);
                field.set_id(&id);
                for (name, value) in [
                    ("type", "text"),
                    ("inputmode", "decimal"),
                    ("autocomplete", "off"),
                    ("placeholder", "192.168.1.10"),
                    ("value", value),
                    ("aria-label", &setting.name),
                ] {
                    dom::set_attr(&field, name, value);
                }
                let (service, key) = (service.to_string(), setting.key.clone());
                let (id, old) = (id.clone(), value.clone());
                dom::on_change(&field, move |text| {
                    let text = text.trim();
                    if text.is_empty() || parse_client_ip(text).is_some() {
                        send(&service, &key, Value::Choice(text.to_string()));
                    } else {
                        toast::error("Not saved. This has to be an address such as 192.168.1.10");
                        dom::set_value(&id, &old);
                    }
                });
                field
            }
            Control::Key => key(),
            Control::Confirm { address } => confirm(address),
            Control::Unknown => {
                let text = "Update this app to change it";
                dom::el("span", "text-muted text-sm", Some(text))
            }
        },
    );
    row
}

/// Asks the speaker for a new key, and shows it. It isn't kept anywhere, so once this page is closed,
/// nobody can see it any more.
fn key() -> web_sys::Element {
    at_the_speaker(
        "Make a new key",
        || Wish {
            api: "/api/voice/key",
            path: "",
            body: serde_json::json!({}),
            why: "to make a new key".into(),
        },
        "Enter this in Home Assistant now. It won't be shown again.",
    )
}

/// Asks the speaker to let this address listen. What is confirmed is what is shown here, whatever
/// somebody else does with the settings in the meantime.
fn confirm(address: &str) -> web_sys::Element {
    let what = format!("Let {address} listen");
    let why = format!("to let {address} listen");
    let address = address.to_string();
    at_the_speaker(
        &what,
        move || Wish {
            api: "/api/voice/address",
            path: "",
            body: serde_json::json!({ "address": address }),
            why: why.clone(),
        },
        "Confirmed.",
    )
}

/// A button for something that somebody has to confirm at the speaker.
fn at_the_speaker(
    what: &str,
    wish: impl Fn() -> Wish + 'static,
    done: &'static str,
) -> web_sys::Element {
    let all = dom::el("div", "service-key", None);
    let button = dom::el("button", "btn", Some(what));
    let line = message_line();
    let shown = dom::el("code", "", None);
    for el in [&button, &line, &shown] {
        dom::append(&all, el);
    }
    let buttons = [button.clone()];
    dom::on_click(&button, move || {
        let (line, shown, buttons) = (line.clone(), shown.clone(), buttons.clone());
        dom::set_text(&shown, "");
        let wish = wish();
        wasm_bindgen_futures::spawn_local(async move {
            confirm_with_button(wish, &line, &buttons, |key| {
                say(&line, "var(--green)", done);
                dom::set_text(&shown, &key.unwrap_or_default());
            })
            .await;
        });
    });
    all
}

/// A number between two buttons.
fn number(
    id: &str,
    setting: &Setting,
    service: &str,
    value: u32,
    (range, step): (RangeInclusive<u32>, u32),
    unit: &str,
) -> web_sys::Element {
    let all = dom::el("div", "service-number", None);
    let field = dom::el("input", "input", None);
    field.set_id(id);
    for (name, value) in [
        ("type", "number"),
        ("inputmode", "numeric"),
        ("min", &range.start().to_string()),
        ("max", &range.end().to_string()),
        ("value", &value.to_string()),
        ("aria-label", &format!("{} in {unit}", setting.name)),
    ] {
        dom::set_attr(&field, name, value);
    }
    let place = (id.to_string(), service.to_string(), setting.key.clone());
    let (typed_into, limits) = (place.clone(), range.clone());
    dom::on_change(&field, move |text| match text.trim().parse::<u32>() {
        Ok(n) => set_number(&typed_into, n.clamp(*limits.start(), *limits.end())),
        Err(_) => dom::set_value(&typed_into.0, &value.to_string()),
    });
    let button = |sign: &str, what: &str, up: bool| {
        let button = dom::el("button", "btn", Some(sign));
        button.set_id(&format!("{id}-{what}"));
        dom::set_attr(&button, "aria-label", &format!("{}, {what}", setting.name));
        let (place, limits) = (place.clone(), range.clone());
        dom::on_click(&button, move || {
            let now = dom::value(&place.0).and_then(|text| text.parse().ok());
            set_number(&place, stepped(now.unwrap_or(value), up, step, &limits));
        });
        button
    };
    let unit = dom::el("span", "text-muted text-sm", Some(unit));
    let (less, more) = (button("\u{2212}", "less", false), button("+", "more", true));
    for el in [&less, &field, &unit, &more] {
        dom::append(&all, el);
    }
    all
}

/// One step up or down, onto a whole step.
fn stepped(from: u32, up: bool, step: u32, range: &RangeInclusive<u32>) -> u32 {
    let step = step.max(1);
    let next = if up {
        (from / step).saturating_add(1).saturating_mul(step)
    } else {
        from.div_ceil(step).saturating_sub(1) * step
    };
    next.clamp(*range.start(), *range.end())
}

/// Someone who sets a number by ear presses a few times in a row, and every change is written to
/// the speaker's flash. So only the last one goes there.
fn set_number((id, service, key): &(String, String, String), n: u32) {
    dom::set_value(id, &n.to_string());
    let turn = SET.with_borrow_mut(|set| {
        let times = set.entry(id.clone()).or_default();
        *times = times.wrapping_add(1);
        *times
    });
    let (id, service, key) = (id.clone(), service.clone(), key.clone());
    dom::set_timeout(
        move || {
            if SET.with_borrow(|set| set.get(&id) == Some(&turn)) {
                send(&service, &key, Value::Number(n));
            }
        },
        500,
    );
}

fn switch(id: &str, label: &str, on: bool, service: &str, key: &str) -> web_sys::Element {
    let el = dom::el("button", "switch", None);
    el.set_id(id);
    dom::set_attr(&el, "role", "switch");
    dom::set_attr(&el, "aria-label", label);
    dom::set_attr(&el, "aria-checked", if on { "true" } else { "false" });
    let (service, key) = (service.to_string(), key.to_string());
    dom::on_click(&el, move || send(&service, &key, Value::Switch(!on)));
    el
}

fn send(service: &str, key: &str, value: Value) {
    let (service, key) = (service.to_string(), key.to_string());
    wasm_bindgen_futures::spawn_local(async move {
        let is_power = key == Change::POWER;
        if !change(&service, Change { key, value }).await {
            // Draw it as it was, because a choice already shows the new value.
            DRAWN.with_borrow_mut(|drawn| {
                let all = drawn.values_mut().flatten();
                all.filter(|s| s.id == service).for_each(|s| s.name.clear());
            });
            update();
        } else if !is_power {
            toast::success("Saved.");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_end_at_the_limits() {
        let step = |from, up| stepped(from, up, 5, &(0..=5000));
        assert_eq!((step(0, true), step(5, true), step(7, true)), (5, 10, 10));
        assert_eq!((step(10, false), step(7, false), step(3, false)), (5, 5, 0));
        assert_eq!(
            (step(0, false), step(5000, true), step(4998, true)),
            (0, 5000, 5000)
        );
        assert_eq!(stepped(u32::MAX, true, 0, &(0..=9)), 9);
    }
}
