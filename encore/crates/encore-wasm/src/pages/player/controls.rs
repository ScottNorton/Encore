//! Position, transport and volume.

use crate::dom;
use crate::graphics::icons;
use crate::services;
use encore_common::service::{Order, Playing, Repeat};
use std::cell::Cell;

thread_local! {
    /// Someone is moving a slider, so its value isn't to be touched.
    static VOLUME_HELD: Cell<bool> = const { Cell::new(false) };
    static SEEK_HELD: Cell<bool> = const { Cell::new(false) };
}

/// Milliseconds as `m:ss`, or `h:mm:ss` once past an hour.
fn format_time(ms: u32) -> String {
    let total = ms / 1000;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `position` moved by `by` milliseconds, within the song.
fn moved(position: u32, duration: u32, by: i64) -> u32 {
    (i64::from(position) + by).clamp(0, i64::from(duration)) as u32
}

/// Which controls to offer, and which of them work right now.
#[derive(Debug, Default, PartialEq)]
struct Works {
    play_pause: bool,
    seek: bool,
    /// Shuffle and repeat are there, though maybe only one of them works.
    modes: bool,
    /// Jumps by this much instead of shuffle and repeat, for podcasts.
    step_ms: u32,
}

fn works(playing: &Playing) -> Works {
    let can = &playing.can;
    let has_end = services::duration(playing) > 0;
    let step_ms = if has_end { can.step_ms } else { 0 };
    Works {
        play_pause: if playing.is_playing {
            can.pause
        } else {
            can.play
        },
        seek: can.seek && has_end,
        modes: step_ms == 0 && (can.shuffle || can.repeat),
        step_ms,
    }
}

/// Off, everything, this song, and off again.
fn after(repeat: Repeat) -> Repeat {
    match repeat {
        Repeat::Off => Repeat::All,
        Repeat::All => Repeat::One,
        Repeat::One => Repeat::Off,
    }
}

/// Looks at what is on the Stage, and at which position it is.
fn shown<T>(look: impl FnOnce(&Playing, u32) -> T) -> Option<T> {
    crate::state::with(|s| {
        let view = s.services.view_shown(dom::time_of_day())?;
        Some(look(view.playing, view.position_ms))
    })
}

pub fn render(player: &web_sys::Element) {
    VOLUME_HELD.set(false);
    SEEK_HELD.set(false);
    let all = dom::el("div", "", None);
    all.set_id("player-controls");
    render_position(&all);
    render_transport(&all);
    render_volume(&all);
    dom::append(player, &all);
}

fn slider(id: &str, label: &str, max: &str) -> web_sys::Element {
    let slider = dom::el("input", "player-range", None);
    slider.set_id(id);
    for (name, value) in [
        ("type", "range"),
        ("min", "0"),
        ("max", max),
        ("value", "0"),
        ("aria-label", label),
    ] {
        dom::set_attr(&slider, name, value);
    }
    slider
}

fn render_position(parent: &web_sys::Element) {
    let row = dom::el("div", "player-time", None);
    row.set_id("player-time");
    let now = dom::el("span", "", None);
    now.set_id("player-now");
    let position = slider("player-position", "Position", "1");
    // While it moves only the time follows. The jump comes when it is let go.
    dom::on_input(&position, |seconds| {
        SEEK_HELD.set(true);
        if let Some(duration) = shown(|p, _| services::duration(p)) {
            write_position(in_ms(&seconds), duration);
        }
    });
    dom::on_change(&position, |seconds| {
        SEEK_HELD.set(false);
        seek_to(in_ms(&seconds));
    });
    let end = dom::el("span", "", None);
    end.set_id("player-end");
    for el in [&now, &position, &end] {
        dom::append(&row, el);
    }
    dom::append(parent, &row);
}

fn in_ms(seconds: &str) -> u32 {
    seconds.parse::<u32>().unwrap_or(0).saturating_mul(1000)
}

fn seek_to(position_ms: u32) {
    services::order_shown(Order::Seek { position_ms });
    super::update();
}

/// Jumps to a part of the song between 0 and 1, if that is possible.
pub fn seek_to_part(part: f64) {
    let duration = shown(|p, _| works(p).seek.then(|| services::duration(p))).flatten();
    if let Some(duration) = duration {
        seek_to((part * f64::from(duration)) as u32);
    }
}

/// Jumps by the step that podcasts offer.
fn step(forward: bool) {
    let to = shown(|p, position| {
        let by = i64::from(p.can.step_ms) * if forward { 1 } else { -1 };
        moved(position, services::duration(p), by)
    });
    if let Some(to) = to {
        seek_to(to);
    }
}

fn button(
    row: &web_sys::Element,
    (id, class, label): (&str, &str, &str),
    icon: &'static str,
    go: impl Fn() + 'static,
) {
    let b = dom::el("button", class, None);
    b.set_id(id);
    b.set_inner_html(icon);
    dom::set_attr(&b, "aria-label", label);
    dom::on_click(&b, go);
    dom::append(row, &b);
}

fn render_transport(parent: &web_sys::Element) {
    let row = dom::el("div", "player-transport", None);
    let back = ("player-back", "player-btn player-jump", "Back");
    button(&row, back, icons::BACK, || step(false));
    let shuffle = ("player-shuffle", "player-btn", "Shuffle");
    button(&row, shuffle, icons::SHUFFLE, || {
        if let Some(is_on) = shown(|p, _| p.shuffle) {
            services::order_shown(Order::Shuffle { on: !is_on });
        }
    });
    let previous = ("player-previous", "player-skip", "Previous");
    button(&row, previous, icons::PREV, || {
        services::order_shown(Order::Previous)
    });
    let play = ("player-play", "player-play", "Play");
    button(&row, play, icons::PLAY, || {
        services::order_shown(match shown(|p, _| p.is_playing) {
            Some(true) => Order::Pause,
            _ => Order::Play,
        })
    });
    let next = ("player-next", "player-skip", "Next");
    button(&row, next, icons::NEXT, || {
        services::order_shown(Order::Next)
    });
    let repeat = ("player-repeat", "player-btn", "Repeat");
    button(&row, repeat, icons::REPEAT, || {
        if let Some(mode) = shown(|p, _| after(p.repeat)) {
            services::order_shown(Order::Repeat { mode });
        }
    });
    let ahead = ("player-ahead", "player-btn player-jump", "Ahead");
    button(&row, ahead, icons::AHEAD, || step(true));
    dom::append(parent, &row);
}

fn render_volume(parent: &web_sys::Element) {
    let row = dom::el("div", "player-volume", None);
    let icon = dom::el("div", "player-volume-icon", None);
    icon.set_id("player-volume-icon");
    dom::set_attr(&icon, "aria-hidden", "true");
    let level = slider("player-volume", "Volume", "100");
    dom::on_input(&level, |level| {
        VOLUME_HELD.set(true);
        if let Ok(level) = level.parse() {
            crate::pages::home::set_volume(level);
        }
    });
    dom::on_change(&level, |_| VOLUME_HELD.set(false));
    let label = dom::el("div", "text-muted text-sm player-volume-label", None);
    label.set_id("player-volume-label");
    for el in [&icon, &level, &label] {
        dom::append(&row, el);
    }
    dom::append(parent, &row);
}

pub fn show(playing: &Playing) {
    let (works, can) = (works(playing), &playing.can);
    for (id, on) in [
        ("player-previous", can.previous),
        ("player-next", can.next),
        ("player-play", works.play_pause),
        ("player-position", works.seek),
        ("player-shuffle", can.shuffle),
        ("player-repeat", can.repeat),
    ] {
        dom::enable(id, on);
    }
    for (id, on) in [
        ("player-back", works.step_ms > 0),
        ("player-ahead", works.step_ms > 0),
        ("player-shuffle", works.modes),
        ("player-repeat", works.modes),
        ("player-time", services::duration(playing) > 0),
    ] {
        dom::show(id, on);
    }
    crate::graphics::ovation::can_seek(works.seek);
    show_steps(works.step_ms / 1000);
    show_states(playing);
}

fn show_steps(seconds: u32) {
    for (id, word) in [("player-back", "Back"), ("player-ahead", "Ahead")] {
        if let Some(el) = dom::get_el(id) {
            dom::set_attr(&el, "aria-label", &format!("{word} {seconds} seconds"));
            dom::set_attr(&el, "data-step", &seconds.to_string());
        }
    }
}

fn show_states(playing: &Playing) {
    let (icon, word) = if playing.is_playing {
        (icons::PAUSE, "Pause")
    } else {
        (icons::PLAY, "Play")
    };
    icons::set("player-play", icon);
    let (repeat, repeats) = match playing.repeat {
        Repeat::One => (icons::REPEAT_ONE, "Repeat this one"),
        _ => (icons::REPEAT, "Repeat"),
    };
    icons::set("player-repeat", repeat);
    for (id, label) in [("player-play", word), ("player-repeat", repeats)] {
        if let Some(el) = dom::get_el(id) {
            dom::set_attr(&el, "aria-label", label);
        }
    }
    for (id, on) in [
        ("player-shuffle", playing.shuffle),
        ("player-repeat", playing.repeat != Repeat::Off),
    ] {
        if let Some(el) = dom::get_el(id) {
            let class = if on {
                "player-btn active"
            } else {
                "player-btn"
            };
            dom::set_class(&el, class);
            dom::set_attr(&el, "aria-pressed", if on { "true" } else { "false" });
        }
    }
}

pub fn show_position(position: u32, duration: u32) {
    if duration == 0 || SEEK_HELD.get() {
        return;
    }
    dom::set_text_of("player-end", &format_time(duration));
    if let Some(el) = dom::get_el("player-position") {
        dom::set_attr(&el, "max", &(duration / 1000).max(1).to_string());
    }
    dom::set_value("player-position", &(position / 1000).to_string());
    write_position(position, duration);
}

fn write_position(position: u32, duration: u32) {
    dom::set_text_of("player-now", &format_time(position));
    if let Some(el) = dom::get_el("player-position") {
        let part = f64::from(position) / f64::from(duration.max(1));
        fill(&el, (part * 100.0).min(100.0));
        let words = format!("{} of {}", format_time(position), format_time(duration));
        dom::set_attr(&el, "aria-valuetext", &words);
    }
}

/// The volume of the speaker, which all services share. `None` while nobody knows it.
pub fn show_volume(level: Option<u8>) {
    dom::enable("player-volume", level.is_some());
    let text = level.map_or("\u{2013}".into(), |l| format!("{l}%"));
    dom::set_text_of("player-volume-label", &text);
    icons::set("player-volume-icon", icons::volume(level));
    let level = level.unwrap_or(0);
    if let Some(el) = dom::get_el("player-volume") {
        fill(&el, f64::from(level));
    }
    if !VOLUME_HELD.get() {
        dom::set_value("player-volume", &level.to_string());
    }
}

/// How much of a slider is gold.
fn fill(slider: &web_sys::Element, percent: f64) {
    dom::set_style(slider, "--fill", &format!("{percent:.1}%"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_common::service::{Can, Track};

    fn song() -> Playing {
        Playing {
            is_playing: true,
            track: Some(Track {
                duration_ms: 200_000,
                ..Default::default()
            }),
            can: Can {
                pause: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn only_what_is_allowed_works() {
        let mut p = song();
        let only_pause = Works {
            play_pause: true,
            ..Default::default()
        };
        assert_eq!(works(&p), only_pause);
        p.is_playing = false;
        assert!(!works(&p).play_pause, "it may be paused, but not played");
        p.can.play = true;
        assert!(works(&p).play_pause);
        p.can.seek = true;
        assert!(works(&p).seek);
        p.track.as_mut().unwrap().duration_ms = 0;
        assert!(!works(&p).seek, "nowhere to go");
    }

    #[test]
    fn play_goes_on_with_the_last_thing_if_the_service_can() {
        let mut p = Playing::default();
        assert_eq!(works(&p), Works::default());
        p.can.play = true;
        assert!(works(&p).play_pause);
    }

    #[test]
    fn shuffle_and_repeat_step_aside() {
        let mut p = song();
        assert!(!works(&p).modes, "neither works");
        p.can.repeat = true;
        assert!(works(&p).modes, "one of them does");
        p.can.step_ms = 15_000;
        let podcast = works(&p);
        assert_eq!((podcast.modes, podcast.step_ms), (false, 15_000));
    }

    #[test]
    fn repeat_goes_around() {
        let all = [Repeat::Off, Repeat::All, Repeat::One, Repeat::Off];
        for pair in all.windows(2) {
            assert_eq!(after(pair[0]), pair[1]);
        }
    }

    #[test]
    fn jumps_stay_within_the_episode() {
        assert_eq!(moved(60_000, 200_000, 15_000), 75_000);
        assert_eq!(moved(5_000, 200_000, -15_000), 0);
        assert_eq!(moved(195_000, 200_000, 15_000), 200_000);
    }

    #[test]
    fn time_has_hours_only_if_needed() {
        assert_eq!(format_time(0), "0:00");
        assert_eq!(format_time(42_000), "0:42");
        assert_eq!(format_time(125_000), "2:05");
        assert_eq!(format_time(3_661_000), "1:01:01");
    }
}
