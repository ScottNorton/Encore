//! The tuner: a backlit dial with one station for each service, and one for the assistant.
//!
//! It shows whose turn it is, and leads to the others. Tapping a service only changes what the
//! Stage shows, not what plays. The small symbol above each station tells whether the service
//! plays, waits, or is switched off.
//!
//! The dial is built from ordinary elements, not a canvas: a panel with a tick texture, and a
//! needle that glides because its `left` has a transition in the stylesheet.

use super::icons;
use crate::dom;
use crate::services::Services;
use std::cell::RefCell;

#[derive(Debug, Clone, PartialEq)]
struct Station {
    /// Empty for the assistant, which isn't a service.
    id: String,
    name: String,
    /// The symbol above it, and the same in words.
    icon: &'static str,
    hint: &'static str,
}

fn stations(services: &Services) -> Vec<Station> {
    let list = services.list().unwrap_or_default().iter();
    let list = list.filter(|service| !service.is_assistant).map(|service| {
        let (icon, hint) = match (service.on, services.playing(&service.id).is_playing) {
            (_, true) => (icons::PLAYS, ", playing"),
            (true, _) => (icons::NOTE, ""),
            (false, _) => (icons::OFF, ", off"),
        };
        Station {
            id: service.id.clone(),
            name: service.name.clone(),
            icon,
            hint,
        }
    });
    let voice = Station {
        id: String::new(),
        name: "Voice".into(),
        icon: icons::VOICE,
        hint: " settings",
    };
    list.chain([voice]).collect()
}

/// The middle of a station, in percent of the width of the dial.
fn middle(index: usize, count: usize) -> f64 {
    (index as f64 + 0.5) / count as f64 * 100.0
}

thread_local! {
    /// The stations that are on the dial, by id and name.
    static DRAWN: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

pub fn render(container: &web_sys::Element) {
    DRAWN.take();
    let tuner = dom::el("div", "tuner", None);
    let symbols = dom::el("div", "tuner-icons", None);
    symbols.set_id("tuner-icons");
    dom::set_attr(&symbols, "aria-hidden", "true");
    dom::append(&tuner, &symbols);

    let bar = dom::el("div", "tuner-bar", None);
    let ticks = dom::el("div", "tuner-ticks", None);
    dom::set_attr(&ticks, "aria-hidden", "true");
    dom::append(&bar, &ticks);
    let needle = dom::el("div", "tuner-needle", None);
    needle.set_id("tuner-needle");
    dom::set_attr(&needle, "aria-hidden", "true");
    dom::append(&bar, &needle);
    let names = dom::el("div", "tuner-stations", None);
    names.set_id("tuner-stations");
    dom::set_attr(&names, "role", "group");
    dom::set_attr(&names, "aria-label", "What the Stage shows");
    dom::append(&bar, &names);
    dom::append(&tuner, &bar);
    dom::append(container, &tuner);
}

/// Builds the stations. They keep their places, so this is only needed when others come along.
fn draw(all: &[Station]) {
    let (Some(symbols), Some(names)) = (dom::get_el("tuner-icons"), dom::get_el("tuner-stations"))
    else {
        return;
    };
    let new: Vec<_> = (all.iter())
        .map(|s| (s.id.clone(), s.name.clone()))
        .collect();
    if DRAWN.with_borrow(|d| *d == new) {
        return;
    }
    dom::clear(&symbols);
    dom::clear(&names);
    for (i, (id, name)) in new.iter().cloned().enumerate() {
        let symbol = dom::el("span", "", None);
        symbol.set_id(&format!("tuner-icon-{i}"));
        dom::append(&symbols, &symbol);
        let button = dom::el("button", "", Some(&name));
        button.set_id(&format!("tuner-station-{i}"));
        dom::on_click(&button, move || match id.as_str() {
            "" => crate::pages::services::open("voice"),
            id => crate::pages::home::show_service(id),
        });
        dom::append(&names, &button);
    }
    DRAWN.set(new);
}

pub fn update() {
    let (all, shown) = crate::state::with(|s| {
        let shown = s.services.shown().map(|s| s.id.clone());
        (stations(&s.services), shown.unwrap_or_default())
    });
    draw(&all);
    let active = all.iter().position(|s| s.id == shown).unwrap_or(0);
    if let Some(needle) = dom::get_el("tuner-needle") {
        let left = format!("{:.4}%", middle(active, all.len()));
        dom::set_style(&needle, "left", &left);
    }
    for (i, station) in all.iter().enumerate() {
        show_station(i, station, i == active);
    }
}

fn show_station(i: usize, station: &Station, active: bool) {
    let symbol = format!("tuner-icon-{i}");
    icons::set(&symbol, station.icon);
    let state = if active { " active" } else { "" };
    if let Some(el) = dom::get_el(&symbol) {
        dom::set_class(&el, &format!("tuner-icon{state}"));
    }
    if let Some(el) = dom::get_el(&format!("tuner-station-{i}")) {
        dom::set_class(&el, &format!("tuner-station{state}"));
        let label = format!("{}{}", station.name, station.hint);
        dom::set_attr(&el, "aria-label", &label);
        if !station.id.is_empty() {
            dom::set_attr(&el, "aria-pressed", if active { "true" } else { "false" });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_common::service::{Playing, Service};

    #[test]
    fn stations_are_the_services_of_the_speaker_and_the_assistant() {
        let mut all = Services::default();
        let service = |(id, on): (&str, bool)| Service {
            id: id.into(),
            name: id.to_uppercase(),
            on,
            ..Default::default()
        };
        let list = [("b", true), ("a", false), ("c", true)];
        all.set_list(list.map(service).into());
        let playing = Playing {
            is_playing: true,
            ..Default::default()
        };
        all.set_playing("c".into(), playing, 0.0);
        let all = stations(&all);
        let names: Vec<_> = all.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["B", "A", "C", "Voice"]);
        let hints: Vec<_> = all.iter().map(|s| s.hint).collect();
        assert_eq!(hints, ["", ", off", ", playing", " settings"]);
    }

    #[test]
    fn the_needle_points_at_the_middle_of_a_station() {
        assert_eq!(middle(0, 1), 50.0);
        assert_eq!(middle(1, 3), 50.0);
        assert_eq!((middle(0, 4), middle(3, 4)), (12.5, 87.5));
    }
}
