//! The Services page: everything that can play here, each with its switch and its settings, and
//! below that voice and Home Assistant.
//!
//! All of it is drawn from what the speaker says about its services, so a new one shows up here by
//! itself. A change goes to the speaker, and what the page shows is what comes back.

use super::assistant;
use crate::components::{logo, section_header, toast};
use crate::dom;
use crate::services::{self, change};
use encore_common::service::{Change, Control, Service, Setting, Value};
use std::cell::RefCell;
use wasm_bindgen::JsCast;

thread_local! {
    /// What the cards were drawn from.
    static DRAWN: RefCell<Vec<Service>> = const { RefCell::new(Vec::new()) };
    /// The service that someone wants to see on this page.
    static WANTED: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Leads to the settings of a service.
pub fn open(id: &str) {
    WANTED.set(id.to_string());
    dom::go_to("settings/services");
}

pub fn render(container: &web_sys::Element) {
    DRAWN.take();
    dom::append(container, &section_header("Music"));
    let cards = dom::el("div", "", None);
    cards.set_id("services");
    dom::append(container, &cards);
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
    let Some(cards) = dom::get_el("services") else {
        return;
    };
    crate::state::with(|s| match s.services.list() {
        Some(list) => {
            draw(&cards, list);
            for service in list {
                let status = services::status(s.services.playing(&service.id));
                dom::set_text_of(&format!("service-status-{}", service.id), &status);
            }
        }
        None => {
            let absence = s.services.absence();
            dom::clear(&cards);
            let card = dom::el("div", "card", None);
            let title = dom::el("div", "service-name", Some(&absence.title));
            dom::append(&card, &title);
            let text = dom::el("p", "text-muted", Some(&absence.text));
            dom::append(&card, &text);
            dom::append(&cards, &card);
        }
    });
}

/// Draws what is different. The rest stays, and with it whatever someone is just doing there.
fn draw(cards: &web_sys::Element, list: &[Service]) {
    let old = DRAWN.replace(list.to_vec());
    let same = old.len() == list.len() && old.iter().zip(list).all(|(a, b)| a.id == b.id);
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
            Control::Unknown => {
                let text = "Update this app to change it";
                dom::el("span", "text-muted text-sm", Some(text))
            }
        },
    );
    row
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
            DRAWN.take();
            update();
        } else if !is_power {
            toast::success("Saved.");
        }
    });
}
