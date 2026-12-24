//! What plays, and the controls for it, for whichever service is on the Stage.
//!
//! There is one picture for everything, the ring with its rays. While music plays it shows the
//! cover and how far the song has got. Before that the same ring shows how far something is that
//! takes a while, and the lines below it say what happens or what to do, with a button if there is
//! something to press.
//!
//! The controls only send orders. What the page shows always comes from the speaker, so it is right
//! no matter who changed it: this page, an app, the ring on the speaker.
//!
//! Some services have rules for showing their content. Spotify's are the strictest, see
//! <https://developer.spotify.com/documentation/design>, so everything here follows them: covers
//! stay whole, square and uncovered; the logo and a link to the service go with them; and controls
//! that aren't allowed right now don't look as if they worked.

mod controls;

pub use controls::{render_volume, show_volume};

use crate::components::logo;
use crate::dom;
use crate::graphics::ovation;
use crate::services::{self, View};
use encore_common::service::{Button, Change, Order, Press, Prompt, Service, Track};
use std::cell::{Cell, RefCell};

const UPDATE_PAGE: &str = "settings/system/update";

/// What a button does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Do {
    Turn(bool),
    Order(Order),
    Open(&'static str),
    OpenSettings,
}

impl Do {
    fn go(self) {
        match self {
            Do::Order(order) => services::order_shown(order),
            Do::Open(place) => dom::go_to(place),
            Do::OpenSettings => open_settings(),
            Do::Turn(on) => {
                if let Some(id) = shown() {
                    wasm_bindgen_futures::spawn_local(async move {
                        services::change(&id, Change::power(on)).await;
                    });
                }
            }
        }
    }
}

fn shown() -> Option<String> {
    crate::state::with(|s| s.services.shown().map(|s| s.id.clone()))
}

fn open_settings() {
    crate::pages::services::open(&shown().unwrap_or_default());
}

/// `None` if this dashboard doesn't know how to do it. The button is left out then.
fn meaning(press: Press, service: &Service) -> Option<Do> {
    Some(match press {
        Press::TurnOn => Do::Turn(true),
        Press::TurnOff => Do::Turn(false),
        Press::Retry => Do::Order(Order::Retry),
        Press::OpenPage => {
            services::page(service).map_or(Do::OpenSettings, |(place, _)| Do::Open(place))
        }
        Press::Unknown => return None,
    })
}

type Drawn = Vec<(String, Do)>;

fn buttons(prompt: &Prompt, service: &Service) -> Drawn {
    let draw = |b: &Button| Some((b.text.clone(), meaning(b.press, service)?));
    prompt.buttons.iter().filter_map(draw).collect()
}

thread_local! {
    static TIMER: Cell<Option<i32>> = const { Cell::new(None) };
    static COVER: RefCell<String> = const { RefCell::new(String::new()) };
    static BUTTONS: RefCell<Drawn> = const { RefCell::new(Vec::new()) };
    /// Whose logo is there.
    static CREDIT: RefCell<Option<Service>> = const { RefCell::new(None) };
}

pub fn render(container: &web_sys::Element) {
    COVER.with_borrow_mut(String::clear);
    BUTTONS.with_borrow_mut(Vec::clear);
    CREDIT.take();

    let player = dom::el("div", "player", None);
    player.set_id("player");
    // In the page before it is filled, or the ring couldn't be painted yet.
    dom::append(container, &player);
    ovation::render(&player, controls::seek_to_part);
    render_words(&player);
    controls::render(&player);
    render_credit(&player);
}

fn render_words(player: &web_sys::Element) {
    // Announced when it changes, unlike the time.
    let words = dom::el("div", "player-words text-center", None);
    dom::set_attr(&words, "aria-live", "polite");
    let title = dom::link("player-title", "", "");
    title.set_id("player-title");
    dom::append(&words, &title);
    let line = dom::el("div", "player-artist-line", None);
    let explicit = dom::el("span", "player-explicit", Some("E"));
    explicit.set_id("player-explicit");
    dom::set_attr(&explicit, "title", "Explicit");
    dom::set_attr(&explicit, "aria-label", "Explicit");
    dom::append(&line, &explicit);
    let artist = dom::el("div", "player-artist", None);
    artist.set_id("player-artist");
    dom::append(&line, &artist);
    dom::append(&words, &line);
    let album = dom::el("div", "player-album", None);
    album.set_id("player-album");
    dom::append(&words, &album);
    dom::append(player, &words);

    let buttons = dom::el("div", "player-prompt-buttons", None);
    buttons.set_id("player-prompt-buttons");
    dom::append(player, &buttons);
}

fn render_credit(player: &web_sys::Element) {
    let credit = dom::el("div", "player-credit", None);
    credit.set_id("player-credit");
    let whose = dom::el("span", "", None);
    whose.set_id("player-service");
    dom::append(&credit, &whose);
    let note = dom::el("span", "player-note", None);
    note.set_id("player-note");
    dom::append(&credit, &note);
    let open = dom::link("player-open", "", "");
    open.set_id("player-open");
    dom::append(&credit, &open);
    dom::append(player, &credit);

    let settings = dom::el("button", "player-settings", None);
    settings.set_id("player-settings");
    dom::on_click(&settings, open_settings);
    dom::append(player, &settings);
}

pub fn update() {
    if dom::get_el("player").is_none() {
        return;
    }
    let is_playing = crate::state::with(|s| {
        controls::show_volume(s.master_volume);
        match s.services.view_shown(dom::time_of_day()) {
            Some(view) => {
                show_service(&view);
                view.playing.is_playing && view.playing.track.is_some()
            }
            None => {
                show_absence(&s.services);
                false
            }
        }
    });
    keep_time(is_playing);
}

fn show_service(view: &View) {
    let (service, playing) = (view.service, view.playing);
    match &playing.track {
        Some(track) => {
            show_track(track);
            show_buttons(Vec::new());
        }
        None => {
            show_prompt(&playing.prompt, service);
            show_buttons(buttons(&playing.prompt, service));
        }
    }
    dom::show(
        "player-controls",
        playing.track.is_some() || playing.can.play,
    );
    controls::show(playing);
    show_position(view);
    show_credit(service, playing.track.as_ref(), &playing.note);
}

/// Without a list of services there is nothing to control.
fn show_absence(all: &services::Services) {
    let absence = all.absence();
    show_words(&absence.title, &absence.text, "", false, "");
    show_cover("", "", "");
    ovation::set_ring(0.0);
    let update = ("Look for an update".to_string(), Do::Open(UPDATE_PAGE));
    show_buttons(all.greeted.then_some(update).into_iter().collect());
    for id in ["player-controls", "player-credit", "player-settings"] {
        dom::show(id, false);
    }
}

fn show_track(track: &Track) {
    let link = &track.link;
    let explicit = track.is_explicit;
    show_words(&track.title, &track.artist, &track.album, explicit, link);
    let what = match track.album.as_str() {
        "" => &track.title,
        album => album,
    };
    show_cover(&track.cover, what, link);
}

fn show_prompt(prompt: &Prompt, service: &Service) {
    // A service that has only just started may not have said anything yet.
    let (title, text) = match prompt.title.as_str() {
        "" => (&service.name, &service.about),
        _ => (&prompt.title, &prompt.text),
    };
    show_words(title, text, "", false, "");
    show_cover("", "", "");
}

fn show_words(title: &str, artist: &str, album: &str, explicit: bool, link: &str) {
    dom::set_text_of("player-title", title);
    dom::set_text_of("player-artist", artist);
    dom::set_text_of("player-album", album);
    dom::show("player-explicit", explicit);
    if let Some(el) = dom::get_el("player-title") {
        dom::set_link(&el, link);
    }
}

/// Where a cover is.
#[derive(Debug, PartialEq)]
enum Cover {
    /// Anybody can load it: from the web, or it comes along in the message itself.
    Anywhere,
    OnSpeaker,
}

/// `None` if there is none, or something that is no picture.
fn cover(address: &str) -> Option<Cover> {
    if address.starts_with("/api/services/") {
        return Some(Cover::OnSpeaker);
    }
    let usable = address.starts_with("https://") || address.starts_with("data:image/");
    usable.then_some(Cover::Anywhere)
}

/// Shows a cover in `img`. False if there is none.
pub fn set_picture(img: &web_sys::Element, address: &str) -> bool {
    let cover = cover(address);
    // Says what `img` is meant to show, for a picture that arrives late.
    dom::set_attr(img, "data-cover", address);
    if cover == Some(Cover::Anywhere) {
        dom::set_attr(img, "src", address);
        return true;
    }
    let _ = img.remove_attribute("src");
    if cover.is_none() {
        return false;
    }
    let (img, address) = (img.clone(), address.to_string());
    wasm_bindgen_futures::spawn_local(async move {
        let picture = crate::link::picture(&address).await;
        if img.get_attribute("data-cover").as_ref() == Some(&address) {
            if let Some(picture) = picture {
                dom::set_attr(&img, "src", &picture);
            }
        }
    });
    true
}

fn show_cover(address: &str, what: &str, link: &str) {
    if let Some(el) = dom::get_el("ovation-art") {
        dom::set_link(&el, link);
    }
    // Setting the same address again would load the picture again.
    if COVER.with_borrow(|c| c == address) {
        return;
    }
    COVER.set(address.to_string());
    let is_shown = dom::get_el("ovation-art-img").is_some_and(|img| {
        dom::set_attr(&img, "alt", &format!("Cover of {what}"));
        set_picture(&img, address)
    });
    dom::show("ovation-art", is_shown);
}

fn show_buttons(buttons: Drawn) {
    if BUTTONS.with_borrow(|b| *b == buttons) {
        return;
    }
    let Some(row) = dom::get_el("player-prompt-buttons") else {
        return;
    };
    dom::clear(&row);
    for (i, (text, what)) in buttons.iter().enumerate() {
        let class = if i == 0 {
            "btn btn-primary"
        } else {
            "btn player-quiet-btn"
        };
        let b = dom::el("button", class, Some(text));
        let what = *what;
        dom::on_click(&b, move || what.go());
        dom::append(&row, &b);
    }
    BUTTONS.set(buttons);
}

fn show_credit(service: &Service, track: Option<&Track>, note: &str) {
    dom::show("player-credit", true);
    dom::show("player-settings", true);
    let new = CREDIT.with_borrow(|c| {
        c.as_ref().is_none_or(|old| {
            (&old.id, &old.name, old.has_logo) != (&service.id, &service.name, service.has_logo)
        })
    });
    if let Some(whose) = dom::get_el("player-service").filter(|_| new) {
        dom::clear(&whose);
        dom::append(&whose, &logo(service, false));
        dom::set_text_of("player-settings", &format!("{} settings", service.name));
        let open = format!("OPEN {}", service.name.to_uppercase());
        dom::set_text_of("player-open", &open);
        CREDIT.set(Some(service.clone()));
    }
    dom::set_text_of("player-note", if track.is_some() { note } else { "" });
    if let Some(open) = dom::get_el("player-open") {
        dom::set_link(&open, track.map_or("", |t| &t.link));
    }
}

fn show_position(view: &View) {
    let duration = services::duration(view.playing);
    let part = match (&view.playing.track, duration) {
        (None, _) => f64::from(view.playing.prompt.percent) / 100.0,
        (_, 0) => 0.0,
        _ => f64::from(view.position_ms) / f64::from(duration),
    };
    ovation::set_ring(part);
    controls::show_position(view.position_ms, duration);
}

/// Moves the time on while music plays, as the speaker only reports jumps.
fn keep_time(on: bool) {
    match (on, TIMER.get()) {
        (true, None) => TIMER.set(Some(dom::set_interval(tick, 1000))),
        (false, Some(id)) => {
            dom::window().clear_interval_with_handle(id);
            TIMER.set(None);
        }
        _ => {}
    }
}

fn tick() {
    crate::state::with(|s| {
        if let Some(view) = s.services.view_shown(dom::time_of_day()) {
            show_position(&view);
        }
    });
}

/// Rests while nobody looks at the Stage.
pub fn stop() {
    keep_time(false);
    ovation::park();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_button_that_is_known_does_something() {
        let button = |press| Button {
            text: "Go".into(),
            press,
        };
        let all = [
            Press::TurnOn,
            Press::Unknown,
            Press::Retry,
            Press::OpenPage,
            Press::TurnOff,
        ];
        let prompt = Prompt {
            buttons: all.map(button).into(),
            ..Default::default()
        };
        let does = |id: &str| -> Vec<Do> {
            let service = Service {
                id: id.into(),
                has_page: true,
                ..Default::default()
            };
            let all = buttons(&prompt, &service);
            all.into_iter().map(|(_, what)| what).collect()
        };
        let (on, off) = (Do::Turn(true), Do::Turn(false));
        let retry = Do::Order(Order::Retry);
        let page = Do::Open("settings/devices");
        assert_eq!(does("bluetooth"), [on, retry, page, off]);
        let settings = Do::OpenSettings;
        assert_eq!(
            does("radio"),
            [on, retry, settings, off],
            "it has no page here"
        );
    }

    #[test]
    fn covers_are_pictures_and_nothing_else() {
        for here in ["https://example.com/a.jpg", "data:image/png;base64,AA=="] {
            assert_eq!(cover(here), Some(Cover::Anywhere));
        }
        let on_speaker = cover("/api/services/radio/cover?3");
        assert_eq!(on_speaker, Some(Cover::OnSpeaker));
        let odd = ["", "javascript:alert(1)", "data:text/html,x", "http://a/b"];
        for odd in odd.into_iter().chain(["/ca.crt", "//example.com/a.jpg"]) {
            assert_eq!(cover(odd), None, "{odd}");
        }
    }
}
