//! What plays, and the controls for it.
//!
//! The controls only send commands. What the page shows always comes from the speaker, so it is
//! right no matter who changed it: this page, the Spotify app, the ring on the speaker.

use super::{link, logo, page_on_spotify, prompt, settings, Do};
use crate::dom;
use crate::graphics::ovation;
use encore_common::protocol::{ClientMsg, SpotifyAction, SpotifyStage, SpotifyStatus};
use std::cell::{Cell, RefCell};
use wasm_bindgen::JsCast;

thread_local! {
    static TIMER: Cell<Option<i32>> = const { Cell::new(None) };
    static COVER: RefCell<String> = const { RefCell::new(String::new()) };
    static BUTTONS: RefCell<Vec<(&'static str, Do)>> = const { RefCell::new(Vec::new()) };
    /// Someone is moving a slider, so its value isn't to be touched.
    static VOLUME_HELD: Cell<bool> = const { Cell::new(false) };
    static SEEK_HELD: Cell<bool> = const { Cell::new(false) };
}

// 24x24, drawn in the colour of the text, so that they follow the theme.
const ICON_SHUFFLE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 7h3.5l3 4.5"/><path d="M14.5 16.5l1 1.5H21"/><path d="M3 17h3.5l11-13H21"/><path d="M18.5 2.5 21 4l-2.5 1.5"/><path d="M18.5 16 21 17.5 18.5 19"/></svg>"#;
const ICON_PREV: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M7 5.5a1 1 0 0 0-2 0v13a1 1 0 0 0 2 0V13l9.4 5.6a1 1 0 0 0 1.6-.86V6.26a1 1 0 0 0-1.6-.86L7 11V5.5z"/></svg>"#;
const ICON_NEXT: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M17 5.5a1 1 0 0 1 2 0v13a1 1 0 0 1-2 0V13l-9.4 5.6A1 1 0 0 1 6 17.74V6.26a1 1 0 0 1 1.6-.86L17 11V5.5z"/></svg>"#;
const ICON_PLAY: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M8 5.14v13.72a1 1 0 0 0 1.54.84l10.3-6.86a1 1 0 0 0 0-1.68L9.54 4.3A1 1 0 0 0 8 5.14z"/></svg>"#;
const ICON_PAUSE: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="6" y="4.5" width="4" height="15" rx="1"/><rect x="14" y="4.5" width="4" height="15" rx="1"/></svg>"#;
const ICON_REPEAT: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17 2.5 20.5 6 17 9.5"/><path d="M3.5 11V9.5a3.5 3.5 0 0 1 3.5-3.5h13.5"/><path d="M7 21.5 3.5 18 7 14.5"/><path d="M20.5 13v1.5a3.5 3.5 0 0 1-3.5 3.5H3.5"/></svg>"#;
const ICON_REPEAT_ONE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17 2.5 20.5 6 17 9.5"/><path d="M3.5 11V9.5a3.5 3.5 0 0 1 3.5-3.5h13.5"/><path d="M7 21.5 3.5 18 7 14.5"/><path d="M20.5 13v1.5a3.5 3.5 0 0 1-3.5 3.5H3.5"/><path d="M11.3 16.5v-5l-1.4 1" stroke-width="1.6"/></svg>"#;
const ICON_BACK: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 4.5a8 8 0 1 1-7.4 5"/><path d="M12 1.5 8.5 4.5 12 7.5"/></svg>"#;
const ICON_AHEAD: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 4.5a8 8 0 1 0 7.4 5"/><path d="M12 1.5l3.5 3L12 7.5"/></svg>"#;

fn send(action: SpotifyAction) {
    crate::ws::send_msg(&ClientMsg::SpotifyControl(action));
}

fn status<T>(look: impl FnOnce(&SpotifyStatus) -> T) -> Option<T> {
    crate::state::with(|s| s.spotify_status.as_ref().map(look))
}

fn format_time(ms: u32) -> String {
    crate::components::nowplaying::fmt_time(ms)
}

/// `position` moved by `by` milliseconds, within the song.
fn moved(position: u32, duration: u32, by: i64) -> u32 {
    (position as i64 + by).clamp(0, duration as i64) as u32
}

/// Which controls work right now.
#[derive(Debug, Default, PartialEq)]
struct Works {
    play_pause: bool,
    previous: bool,
    next: bool,
    seek: bool,
    shuffle: bool,
    repeat: bool,
    /// Jumps by this much instead of shuffle and repeat, for podcasts.
    step_ms: u32,
}

fn works(s: &SpotifyStatus) -> Works {
    let can = &s.can;
    Works {
        play_pause: match (s.is_playing, &s.track) {
            (true, _) => can.pause,
            (false, Some(_)) => can.play,
            // Goes on with whatever was playing last, on any device.
            (false, None) => s.signed_in,
        },
        previous: can.previous,
        next: can.next,
        seek: can.seek && s.duration_ms > 0,
        shuffle: can.shuffle,
        repeat: can.repeat,
        step_ms: if s.duration_ms > 0 { can.step_ms } else { 0 },
    }
}

/// What Spotify calls the quality, in words.
fn quality(tier: &str) -> &'static str {
    match tier {
        "lossless" => "Lossless",
        "very_high" => "Very high quality",
        "high" => "High quality",
        "normal" => "Normal quality",
        "low" => "Low quality",
        _ => "",
    }
}

pub fn render(card: &web_sys::Element) {
    COVER.with(|c| c.borrow_mut().clear());
    BUTTONS.with(|b| b.borrow_mut().clear());
    VOLUME_HELD.set(false);
    SEEK_HELD.set(false);

    ovation::render(card, |part| {
        let seconds = status(|s| works(s).seek.then_some(s.duration_ms)).flatten();
        if let Some(duration) = seconds {
            seek_to((part * duration as f64) as u32);
        }
    });

    // ── What it is. Announced when it changes, unlike the time. ──
    let meta = dom::el("div", "sp-meta text-center", None);
    dom::set_attr(&meta, "aria-live", "polite");
    let title = link("sp-title", "", "https://open.spotify.com/");
    title.set_id("sp-title");
    dom::append(&meta, &title);
    let line = dom::el("div", "sp-artist-line", None);
    let explicit = dom::el("span", "sp-explicit", Some("E"));
    explicit.set_id("sp-explicit");
    dom::set_attr(&explicit, "title", "Explicit");
    dom::set_attr(&explicit, "aria-label", "Explicit");
    dom::append(&line, &explicit);
    let artist = dom::el("div", "sp-artist", None);
    artist.set_id("sp-artist");
    dom::append(&line, &artist);
    dom::append(&meta, &line);
    let album = dom::el("div", "sp-album", None);
    album.set_id("sp-album");
    dom::append(&meta, &album);
    let buttons = dom::el("div", "sp-prompt-buttons", None);
    buttons.set_id("sp-prompt-buttons");
    dom::append(card, &meta);
    dom::append(card, &buttons);

    let controls = dom::el("div", "", None);
    controls.set_id("sp-controls");
    render_seek(&controls);
    render_transport(&controls);
    render_volume(&controls);
    dom::append(card, &controls);

    // ── Where it comes from ──
    let credit = dom::el("div", "sp-credit", None);
    credit.set_id("sp-credit");
    dom::append(&credit, &logo(false));
    let tier = dom::el("span", "sp-quality", None);
    tier.set_id("sp-quality");
    dom::append(&credit, &tier);
    let open = link("sp-open", "OPEN SPOTIFY", "https://open.spotify.com/");
    open.set_id("sp-open");
    dom::append(&credit, &open);
    dom::append(card, &credit);

    settings::render(card);
}

fn render_seek(parent: &web_sys::Element) {
    let row = dom::el("div", "sp-time-row", None);
    let now = dom::el("span", "", Some("0:00"));
    now.set_id("sp-time-cur");
    let slider = dom::el("input", "sp-range", None);
    slider.set_id("sp-seek");
    for (name, value) in [
        ("type", "range"),
        ("min", "0"),
        ("max", "1"),
        ("step", "1"),
        ("value", "0"),
        ("aria-label", "Position"),
    ] {
        dom::set_attr(&slider, name, value);
    }
    // While it moves only the time follows. The jump comes when it is let go.
    dom::on_input(&slider, |seconds| {
        SEEK_HELD.set(true);
        let ms = seconds.parse::<u32>().unwrap_or(0) * 1000;
        let duration = status(|s| s.duration_ms).unwrap_or(0);
        show_position(ms, duration);
    });
    dom::on_change(&slider, |seconds| {
        SEEK_HELD.set(false);
        seek_to(seconds.parse::<u32>().unwrap_or(0) * 1000);
    });
    let end = dom::el("span", "", Some("0:00"));
    end.set_id("sp-time-dur");
    for el in [&now, &slider, &end] {
        dom::append(&row, el);
    }
    dom::append(parent, &row);
}

/// Jumps, and shows it at once instead of waiting for the speaker to confirm.
fn seek_to(position_ms: u32) {
    crate::state::with_mut(|s| {
        if let Some(st) = &mut s.spotify_status {
            st.position_ms = position_ms;
        }
    });
    send(SpotifyAction::Seek { position_ms });
    tick(0);
}

fn button(
    parent: &web_sys::Element,
    id: &str,
    class: &str,
    label: &str,
    icon: &str,
    go: impl Fn() + 'static,
) {
    let b = dom::el("button", class, None);
    b.set_id(id);
    b.set_inner_html(icon);
    dom::set_attr(&b, "aria-label", label);
    dom::on_click(&b, go);
    dom::append(parent, &b);
}

fn render_transport(parent: &web_sys::Element) {
    let row = dom::el("div", "sp-transport", None);
    let jump = |forward: bool| {
        move || {
            let to = status(|s| {
                let by = i64::from(s.can.step_ms) * if forward { 1 } else { -1 };
                moved(s.position_ms, s.duration_ms, by)
            });
            if let Some(to) = to {
                seek_to(to);
            }
        }
    };
    button(
        &row,
        "sp-back",
        "sp-btn sp-jump",
        "Back",
        ICON_BACK,
        jump(false),
    );
    button(
        &row,
        "sp-shuffle",
        "sp-btn",
        "Shuffle",
        ICON_SHUFFLE,
        || {
            let enabled = !status(|s| s.shuffle).unwrap_or(false);
            send(SpotifyAction::Shuffle { enabled });
        },
    );
    button(
        &row,
        "sp-prev",
        "sp-btn-skip",
        "Previous",
        ICON_PREV,
        || send(SpotifyAction::Previous),
    );
    button(
        &row,
        "sp-playpause",
        "sp-btn-play",
        "Play",
        ICON_PLAY,
        || {
            let playing = status(|s| s.is_playing).unwrap_or(false);
            send(if playing {
                SpotifyAction::Pause
            } else {
                SpotifyAction::Play
            });
        },
    );
    button(&row, "sp-next", "sp-btn-skip", "Next", ICON_NEXT, || {
        send(SpotifyAction::Next)
    });
    // Off, everything, this song, and off again.
    button(&row, "sp-repeat", "sp-btn", "Repeat", ICON_REPEAT, || {
        let (all, one) = status(|s| (s.repeat_context, s.repeat_track)).unwrap_or_default();
        send(match (all, one) {
            (_, true) => SpotifyAction::Repeat { enabled: false },
            (true, false) => SpotifyAction::RepeatTrack { enabled: true },
            (false, false) => SpotifyAction::Repeat { enabled: true },
        });
    });
    button(
        &row,
        "sp-ahead",
        "sp-btn sp-jump",
        "Ahead",
        ICON_AHEAD,
        jump(true),
    );
    dom::append(parent, &row);
}

fn render_volume(parent: &web_sys::Element) {
    let row = dom::el("div", "sp-vol-row", None);
    let icon = dom::el("div", "sp-vol-icon", None);
    icon.set_id("sp-vol-icon");
    dom::set_attr(&icon, "aria-hidden", "true");
    let slider = dom::el("input", "sp-range", None);
    slider.set_id("sp-vol-slider");
    for (name, value) in [
        ("type", "range"),
        ("min", "0"),
        ("max", "100"),
        ("aria-label", "Volume"),
    ] {
        dom::set_attr(&slider, name, value);
    }
    dom::on_input(&slider, |level| {
        VOLUME_HELD.set(true);
        let level = level.parse().unwrap_or(0);
        show_volume(level);
        send(SpotifyAction::SetVolume { level });
    });
    dom::on_change(&slider, |_| VOLUME_HELD.set(false));
    let label = dom::el("div", "text-muted text-sm sp-vol-label", None);
    label.set_id("sp-vol-label");
    for el in [&icon, &slider, &label] {
        dom::append(&row, el);
    }
    dom::append(parent, &row);
}

pub fn stop() {
    if let Some(id) = TIMER.take() {
        dom::window().clear_interval_with_handle(id);
    }
    ovation::park();
}

/// Moves the time on by `ms` while music plays, as the speaker only reports jumps.
fn tick(ms: u32) {
    let at = crate::state::with_mut(|s| {
        let st = s.spotify_status.as_mut()?;
        if st.is_playing {
            st.position_ms = st.position_ms.saturating_add(ms).min(st.duration_ms);
        }
        Some((st.position_ms, st.duration_ms))
    });
    if let Some((position, duration)) = at.filter(|_| !SEEK_HELD.get()) {
        show_position(position, duration);
        set_value("sp-seek", &(position / 1000).to_string());
    }
}

fn show_position(position: u32, duration: u32) {
    set_text("sp-time-cur", &format_time(position));
    if let Some(el) = dom::get_el("sp-seek") {
        let part = f64::from(position) / f64::from(duration.max(1));
        fill(&el, (part * 100.0).min(100.0));
        let words = format!("{} of {}", format_time(position), format_time(duration));
        dom::set_attr(&el, "aria-valuetext", &words);
    }
    ovation::refresh();
}

fn show_volume(level: u8) {
    set_text("sp-vol-label", &format!("{level}%"));
    set_vol_icon(level);
    if let Some(el) = dom::get_el("sp-vol-slider") {
        fill(&el, f64::from(level));
    }
}

/// How much of a slider is gold.
fn fill(slider: &web_sys::Element, percent: f64) {
    dom::set_style(slider, "--sp-fill", &format!("{percent:.1}%"));
}

pub fn update() {
    let playing = crate::state::with(|s| {
        let nothing = SpotifyStatus::default();
        let st = s.spotify_status.as_ref();
        let stage = s.spotify_setup.as_ref().map(|s| s.stage);
        let prompt = prompt(s.spotify_setup.as_ref(), st);
        let ready = stage.is_none_or(|s| s == SpotifyStage::Ready);
        let st = st.unwrap_or(&nothing);
        match &prompt {
            Some(p) => {
                show_words(&p.title, &p.text, "", false);
                show_cover("", "");
                ovation::set_ring(Some(f64::from(p.percent) / 100.0));
                show_buttons(&p.buttons);
            }
            None => {
                let track = st.track.as_ref();
                let field =
                    |f: fn(&encore_common::protocol::TrackInfo) -> &str| track.map_or("", f);
                let explicit = track.is_some_and(|t| t.is_explicit);
                show_words(
                    field(|t| &t.title),
                    field(|t| &t.artist),
                    field(|t| &t.album),
                    explicit,
                );
                show_cover(field(|t| &t.cover_url), field(|t| &t.album));
                ovation::set_ring(None);
                show_buttons(&[]);
            }
        }
        // Until someone has signed in there is nothing to control.
        let song = prompt.is_none();
        show("sp-controls", song || ready && st.signed_in);
        show("sp-credit", song || ready);
        let page = page_on_spotify(st.track.as_ref().map_or("", |t| t.uri.as_str()));
        for id in ["sp-title", "sp-art-link", "sp-open"] {
            if let Some(el) = dom::get_el(id) {
                // The lines of a prompt aren't links.
                if song || id == "sp-open" {
                    dom::set_attr(&el, "href", &page);
                } else {
                    let _ = el.remove_attribute("href");
                }
            }
        }
        if let Some(card) = dom::get_el("spotify-card") {
            let class = if song {
                "card glass-card sp-card"
            } else {
                "card glass-card sp-card sp-idle"
            };
            dom::set_class(&card, class);
        }
        set_text("sp-quality", if song { quality(&st.quality) } else { "" });
        show_controls(st);
        settings::update(!matches!(
            stage,
            Some(SpotifyStage::NeedsKey | SpotifyStage::Off)
        ));
        st.is_playing && song
    });
    tick(0);
    match (playing, TIMER.get()) {
        (true, None) => TIMER.set(Some(dom::set_interval(|| tick(1000), 1000))),
        (false, Some(id)) => {
            dom::window().clear_interval_with_handle(id);
            TIMER.set(None);
        }
        _ => {}
    }
}

fn show_controls(st: &SpotifyStatus) {
    let works = works(st);
    enable("sp-prev", works.previous);
    enable("sp-next", works.next);
    enable("sp-playpause", works.play_pause);
    enable("sp-seek", works.seek);
    enable("sp-shuffle", works.shuffle);
    enable("sp-repeat", works.repeat);
    let podcast = works.step_ms > 0;
    for (id, on) in [
        ("sp-back", podcast),
        ("sp-ahead", podcast),
        ("sp-shuffle", !podcast),
        ("sp-repeat", !podcast),
    ] {
        show(id, on);
    }
    let step = works.step_ms / 1000;
    for (id, word) in [("sp-back", "Back"), ("sp-ahead", "Ahead")] {
        if let Some(el) = dom::get_el(id) {
            dom::set_attr(&el, "aria-label", &format!("{word} {step} seconds"));
            dom::set_attr(&el, "data-step", &step.to_string());
        }
    }
    if let Some(ring) = dom::get_el("ovation-ring") {
        dom::set_class(
            &ring,
            if works.seek {
                "ovation-ring can-seek"
            } else {
                "ovation-ring"
            },
        );
    }
    let (icon, word) = if st.is_playing {
        (ICON_PAUSE, "Pause")
    } else {
        (ICON_PLAY, "Play")
    };
    set_icon("sp-playpause", icon);
    if let Some(el) = dom::get_el("sp-playpause") {
        dom::set_attr(&el, "aria-label", word);
    }
    set_icon(
        "sp-repeat",
        if st.repeat_track {
            ICON_REPEAT_ONE
        } else {
            ICON_REPEAT
        },
    );
    for (id, on) in [
        ("sp-shuffle", st.shuffle),
        ("sp-repeat", st.repeat_context || st.repeat_track),
    ] {
        if let Some(el) = dom::get_el(id) {
            dom::set_class(&el, if on { "sp-btn active" } else { "sp-btn" });
            dom::set_attr(&el, "aria-pressed", if on { "true" } else { "false" });
        }
    }
    set_text("sp-time-dur", &format_time(st.duration_ms));
    if let Some(el) = dom::get_el("sp-seek") {
        dom::set_attr(&el, "max", &(st.duration_ms / 1000).max(1).to_string());
    }
    if !VOLUME_HELD.get() {
        let level = ((u32::from(st.volume) * 100 + 32_767) / 65_535) as u8;
        set_value("sp-vol-slider", &level.to_string());
        show_volume(level);
    }
}

fn show_words(title: &str, artist: &str, album: &str, explicit: bool) {
    set_text("sp-title", title);
    set_text("sp-artist", artist);
    set_text("sp-album", album);
    show("sp-explicit", explicit);
}

fn show_cover(url: &str, album: &str) {
    // Setting the same address again would load the picture again.
    let same = COVER.with(|c| std::mem::replace(&mut *c.borrow_mut(), url.to_string()) == url);
    if let Some(img) = dom::get_el("sp-art-img").filter(|_| !same) {
        dom::set_attr(&img, "alt", &format!("Cover of {album}"));
        dom::set_attr(&img, "src", url);
    }
    show("sp-art-link", !url.is_empty());
}

fn show_buttons(buttons: &[(&'static str, Do)]) {
    let same =
        BUTTONS.with(|b| std::mem::replace(&mut *b.borrow_mut(), buttons.to_vec()) == buttons);
    let Some(row) = dom::get_el("sp-prompt-buttons").filter(|_| !same) else {
        return;
    };
    dom::clear(&row);
    for (i, (text, what)) in buttons.iter().enumerate() {
        let class = if i == 0 {
            "btn btn-primary"
        } else {
            "btn sp-quiet-btn"
        };
        let b = dom::el("button", class, Some(text));
        let what = *what;
        dom::on_click(&b, move || what.go());
        dom::append(&row, &b);
    }
}

fn show(id: &str, on: bool) {
    if let Some(el) = dom::get_el(id) {
        dom::set_style(&el, "display", if on { "" } else { "none" });
    }
}

fn enable(id: &str, on: bool) {
    if let Some(el) = dom::get_el(id) {
        if on {
            let _ = el.remove_attribute("disabled");
        } else {
            dom::set_attr(&el, "disabled", "");
        }
    }
}

fn set_value(id: &str, value: &str) {
    if let Some(input) =
        dom::get_el(id).and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
    {
        input.set_value(value);
    }
}

fn set_text(id: &str, text: &str) {
    if let Some(el) = dom::get_el(id) {
        if el.text_content().as_deref() != Some(text) {
            dom::set_text(&el, text);
        }
    }
}

fn set_icon(id: &str, svg: &'static str) {
    // The browser gives markup back in its own words, so remember which icon it was instead.
    let key = (svg.as_ptr() as usize).to_string();
    if let Some(el) = dom::get_el(id) {
        if el.get_attribute("data-icon").as_deref() != Some(&key) {
            dom::set_attr(&el, "data-icon", &key);
            el.set_inner_html(svg);
        }
    }
}

/// Inline speaker-icon SVG (currentColor) for the horizontal volume slider,
/// muted / low / loud by level. Pure.
fn vol_icon_svg(val: u8) -> &'static str {
    if val == 0 {
        // Muted: speaker + an X.
        r#"<svg viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true"><path d="M4 9v6h3l5 4V5L7 9z"/><path d="M16 9.5l5 5M21 9.5l-5 5" fill="none"/></svg>"#
    } else if val < 50 {
        // Low: speaker + one wave.
        r#"<svg viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 9v6h3l5 4V5L7 9z"/><path d="M16 9.5a4 4 0 0 1 0 5" fill="none"/></svg>"#
    } else {
        // Loud: speaker + two waves.
        r#"<svg viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 9v6h3l5 4V5L7 9z"/><path d="M16 9.5a4 4 0 0 1 0 5M18.5 7a8 8 0 0 1 0 10" fill="none"/></svg>"#
    }
}

/// Swap the volume speaker icon for the current level.
fn set_vol_icon(val: u8) {
    set_icon("sp-vol-icon", vol_icon_svg(val));
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_common::protocol::{SpotifyCan, TrackInfo};

    fn song() -> SpotifyStatus {
        SpotifyStatus {
            is_playing: true,
            duration_ms: 200_000,
            track: Some(TrackInfo {
                title: "T".into(),
                artist: String::new(),
                album: String::new(),
                duration_ms: 200_000,
                position_ms: 0,
                cover_url: String::new(),
                uri: String::new(),
                is_explicit: false,
            }),
            can: SpotifyCan {
                pause: true,
                next: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn only_what_spotify_allows_works() {
        let mut s = song();
        let w = works(&s);
        assert!(w.play_pause && w.next && !w.previous && !w.seek && !w.shuffle && !w.repeat);
        s.is_playing = false;
        assert!(
            !works(&s).play_pause,
            "pausing is allowed, but playing isn't"
        );
        s.can.play = true;
        assert!(works(&s).play_pause);
        s.can.seek = true;
        assert!(works(&s).seek);
        s.duration_ms = 0;
        assert!(!works(&s).seek, "nowhere to go");
    }

    #[test]
    fn play_goes_on_with_the_last_thing_once_signed_in() {
        let mut s = SpotifyStatus::default();
        assert_eq!(works(&s), Works::default());
        s.signed_in = true;
        assert!(works(&s).play_pause);
    }

    #[test]
    fn jumps_stay_within_the_episode() {
        assert_eq!(moved(60_000, 200_000, 15_000), 75_000);
        assert_eq!(moved(5_000, 200_000, -15_000), 0);
        assert_eq!(moved(195_000, 200_000, 15_000), 200_000);
    }
}
