//! Sendspin (Music Assistant) Stage player card.
//!
//! Renders album artwork (when provided by Music Assistant), track metadata,
//! interactive progress/seek bar with 1 Hz interpolation, full controller
//! transport (shuffle, prev, play/pause, next, repeat), volume + independent
//! mute controls, live format/clock-sync badges, and a collapsible settings drawer.

use std::cell::RefCell;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::dom;
use encore_common::protocol::{ClientMsg, SendspinAction, SendspinStatus};

thread_local! {
    static POSITION_TIMER: RefCell<Option<i32>> = const { RefCell::new(None) };
    static LAST_ART_URL: RefCell<String> = const { RefCell::new(String::new()) };
    static VOL_DRAGGING: RefCell<bool> = const { RefCell::new(false) };
    static DELAY_LOADED: RefCell<bool> = const { RefCell::new(false) };
}

// Inline SVG icons matching pages/spotify.rs (24x24, currentColor).
const ICON_SHUFFLE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 7h3.5l3 4.5"/><path d="M14.5 16.5l1 1.5H21"/><path d="M3 17h3.5l11-13H21"/><path d="M18.5 2.5 21 4l-2.5 1.5"/><path d="M18.5 16 21 17.5 18.5 19"/></svg>"#;
const ICON_PREV: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M7 5.5a1 1 0 0 0-2 0v13a1 1 0 0 0 2 0V13l9.4 5.6a1 1 0 0 0 1.6-.86V6.26a1 1 0 0 0-1.6-.86L7 11V5.5z"/></svg>"#;
const ICON_NEXT: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M17 5.5a1 1 0 0 1 2 0v13a1 1 0 0 1-2 0V13l-9.4 5.6A1 1 0 0 1 6 17.74V6.26a1 1 0 0 1 1.6-.86L17 11V5.5z"/></svg>"#;
const ICON_PLAY: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M8 5.14v13.72a1 1 0 0 0 1.54.84l10.3-6.86a1 1 0 0 0 0-1.68L9.54 4.3A1 1 0 0 0 8 5.14z"/></svg>"#;
const ICON_PAUSE: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="6" y="4.5" width="4" height="15" rx="1"/><rect x="14" y="4.5" width="4" height="15" rx="1"/></svg>"#;
const ICON_REPEAT: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17 2.5 20.5 6 17 9.5"/><path d="M3.5 11V9.5a3.5 3.5 0 0 1 3.5-3.5h13.5"/><path d="M7 21.5 3.5 18 7 14.5"/><path d="M20.5 13v1.5a3.5 3.5 0 0 1-3.5 3.5H3.5"/></svg>"#;
const ICON_REPEAT_ONE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17 2.5 20.5 6 17 9.5"/><path d="M3.5 11V9.5a3.5 3.5 0 0 1 3.5-3.5h13.5"/><path d="M7 21.5 3.5 18 7 14.5"/><path d="M20.5 13v1.5a3.5 3.5 0 0 1-3.5 3.5H3.5"/><path d="M11.3 16.5v-5l-1.4 1" stroke-width="1.6"/></svg>"#;

const ICON_VOL_MUTE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M11 5L6 9H2v6h4l5 4V5z"/><line x1="23" y1="9" x2="17" y2="15"/><line x1="17" y1="9" x2="23" y2="15"/></svg>"#;
const ICON_VOL_LOW: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M11 5L6 9H2v6h4l5 4V5z"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07"/></svg>"#;
const ICON_VOL_HIGH: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M11 5L6 9H2v6h4l5 4V5z"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14"/></svg>"#;

fn vol_icon_svg(vol: u8, muted: bool) -> &'static str {
    if muted || vol == 0 {
        ICON_VOL_MUTE
    } else if vol < 50 {
        ICON_VOL_LOW
    } else {
        ICON_VOL_HIGH
    }
}

/// Format milliseconds as `m:ss` (or `h:mm:ss` past one hour). Pure.
pub fn format_time(ms: u32) -> String {
    let total = ms / 1000;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{}:{:02}", m, s)
    }
}

/// Cycle repeat mode off → all → one → off. Pure.
pub fn next_repeat_mode(current: &str) -> &'static str {
    match current {
        "off" | "" => "all",
        "all" => "one",
        _ => "off",
    }
}

/// Step seek position by `delta_secs` seconds clamped to `[0, duration_ms]`. Pure.
pub fn seek_step_ms(position_ms: u32, duration_ms: u32, delta_secs: i32) -> u32 {
    let next = position_ms as i64 + (delta_secs as i64) * 1000;
    next.clamp(0, duration_ms as i64) as u32
}

/// Human-readable sync pill text for the Stage Sendspin card. Pure.
pub fn format_sync_pill(status: &SendspinStatus) -> String {
    if !status.connected {
        return "Standby".into();
    }
    if status.clock_synced {
        "Clock synced".into()
    } else {
        "Syncing clock\u{2026}".into()
    }
}

fn set_text_if_changed(id: &str, text: &str) {
    if let Some(el) = dom::get_el(id) {
        if el.text_content().as_deref() != Some(text) {
            dom::set_text(&el, text);
        }
    }
}

fn set_icon_if_changed(id: &str, svg: &str) {
    if let Some(el) = dom::get_el(id) {
        if el.inner_html() != svg {
            el.set_inner_html(svg);
        }
    }
}

fn start_position_timer() {
    stop_position_timer();
    let id = dom::set_interval(
        || {
            let should_update = crate::state::with_mut(|s| {
                if let Some(ref mut st) = s.sendspin_status {
                    if st.is_playing && st.playback_speed > 0 {
                        let step = st.playback_speed.max(0) as u32;
                        if st.duration_ms > 0 {
                            if st.position_ms < st.duration_ms {
                                st.position_ms = (st.position_ms + step).min(st.duration_ms);
                                return true;
                            }
                        } else {
                            st.position_ms = st.position_ms.saturating_add(step);
                            return true;
                        }
                    }
                }
                false
            });
            if should_update {
                update_progress_only();
            }
        },
        1000,
    );
    POSITION_TIMER.with(|t| *t.borrow_mut() = Some(id));
}

/// Stop the 1 Hz position interpolation interval (called on route teardown or card hide).
pub fn stop_position_timer() {
    POSITION_TIMER.with(|t| {
        if let Some(id) = t.borrow_mut().take() {
            dom::window().clear_interval_with_handle(id);
        }
    });
}

fn update_progress_only() {
    crate::state::with(|s| {
        if let Some(st) = s.sendspin_status.as_ref() {
            apply_progress(st);
        }
    });
}

fn apply_progress(st: &SendspinStatus) {
    let has_dur = st.duration_ms > 0;
    if let Some(fill) = dom::get_el("ss-progress-fill") {
        let pct = if has_dur {
            (st.position_ms as f64 / st.duration_ms as f64 * 100.0).clamp(0.0, 100.0)
        } else if st.is_playing {
            100.0
        } else {
            0.0
        };
        dom::set_style(&fill, "width", &format!("{:.1}%", pct));
    }
    set_text_if_changed("ss-time-cur", &format_time(st.position_ms));
    let dur_label = if has_dur {
        format_time(st.duration_ms)
    } else if st.is_playing {
        "Live".to_string()
    } else {
        "0:00".to_string()
    };
    set_text_if_changed("ss-time-dur", &dur_label);

    if let Some(track) = dom::get_el("ss-progress-track") {
        let can_seek = has_dur && st.supported_commands.iter().any(|c| c == "seek");
        dom::set_style(
            &track,
            "cursor",
            if can_seek { "pointer" } else { "default" },
        );
        let pct = if has_dur {
            (st.position_ms as f64 / st.duration_ms as f64 * 100.0).clamp(0.0, 100.0) as u32
        } else {
            0
        };
        let valuetext = format!("{} of {}", format_time(st.position_ms), dur_label);
        dom::set_attr(&track, "aria-valuenow", &pct.to_string());
        dom::set_attr(&track, "aria-valuetext", &valuetext);
        if let Some(overlay) = dom::get_el("ss-seek-overlay") {
            dom::set_style(
                &overlay,
                "cursor",
                if can_seek { "pointer" } else { "default" },
            );
            dom::set_attr(&overlay, "aria-valuenow", &pct.to_string());
            dom::set_attr(&overlay, "aria-valuetext", &valuetext);
        }
    }
    crate::graphics::ovation::repaint_static();
}

/// Wire the Sendspin Ovation ring seek overlay (`#ss-seek-overlay`) for pointer
/// click and arrow-key seeking when Music Assistant reports seek support.
fn wire_seek_overlay() {
    let Some(overlay) = dom::get_el("ss-seek-overlay") else {
        return;
    };

    {
        let cb = Closure::wrap(Box::new(move |e: web_sys::MouseEvent| {
            let (can_seek, duration) = crate::state::with(|s| {
                s.sendspin_status
                    .as_ref()
                    .map(|st| {
                        (
                            st.duration_ms > 0 && st.supported_commands.iter().any(|c| c == "seek"),
                            st.duration_ms,
                        )
                    })
                    .unwrap_or((false, 0))
            });
            if !can_seek {
                return;
            }
            if let Some(o) = dom::get_el("ss-seek-overlay") {
                let rect = o.get_bounding_client_rect();
                if rect.width() > 0.0 {
                    let pct = ((e.client_x() as f64 - rect.left()) / rect.width()).clamp(0.0, 1.0);
                    let pos = (pct * duration as f64) as u32;
                    send_action(SendspinAction::Seek { position_ms: pos });
                }
            }
        }) as Box<dyn FnMut(_)>);
        overlay
            .add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())
            .ok();
        cb.forget();
    }

    dom::on_keydown(&overlay, |e: web_sys::KeyboardEvent| {
        let (can_seek, pos, dur) = crate::state::with(|s| {
            s.sendspin_status
                .as_ref()
                .map(|st| {
                    (
                        st.duration_ms > 0 && st.supported_commands.iter().any(|c| c == "seek"),
                        st.position_ms,
                        st.duration_ms,
                    )
                })
                .unwrap_or((false, 0, 0))
        });
        if !can_seek {
            return;
        }
        let target = match e.key().as_str() {
            "ArrowRight" | "ArrowUp" => seek_step_ms(pos, dur, 5),
            "ArrowLeft" | "ArrowDown" => seek_step_ms(pos, dur, -5),
            "Home" => 0,
            "End" => dur,
            _ => return,
        };
        e.prevent_default();
        send_action(SendspinAction::Seek {
            position_ms: target,
        });
    });
}

fn send_action(action: SendspinAction) {
    crate::ws::send_msg(&ClientMsg::SendspinControl(action));
}

pub fn render(container: &web_sys::Element) {
    stop_position_timer();
    LAST_ART_URL.with(|s| s.borrow_mut().clear());
    VOL_DRAGGING.with(|d| *d.borrow_mut() = false);
    DELAY_LOADED.with(|d| *d.borrow_mut() = false);

    let card = dom::create_div();
    dom::set_class(&card, "card glass-card sp-card");
    card.set_id("sendspin-card");

    // ── Ovation Bloom hero: circular album art + gold progress arc + audio-reactive rays ──
    crate::graphics::ovation::render_sendspin(&card);
    wire_seek_overlay();

    // ── Track metadata ──
    let meta = dom::create_div();
    meta.set_id("ss-meta");
    dom::set_class(&meta, "sp-meta text-center");
    dom::set_attr(&meta, "aria-live", "polite");
    dom::set_attr(&meta, "aria-atomic", "true");

    let title = dom::el("div", "sp-title", Some("Sendspin"));
    title.set_id("ss-title");
    let artist = dom::el("div", "sp-artist text-muted", Some("Music Assistant"));
    artist.set_id("ss-artist");
    let album = dom::el("div", "sp-album text-muted text-sm mt-4", None);
    album.set_id("ss-album");

    dom::append(&meta, &title);
    dom::append(&meta, &artist);
    dom::append(&meta, &album);
    dom::append(&card, &meta);

    // ── Progress bar + time labels ──
    let prog_wrap = dom::el("div", "ss-progress-wrap", None);
    let track = dom::el("div", "ss-progress-track", None);
    track.set_id("ss-progress-track");
    dom::set_attr(&track, "role", "slider");
    dom::set_attr(&track, "tabindex", "0");
    dom::set_attr(&track, "aria-label", "Track progress");
    dom::set_attr(&track, "aria-valuemin", "0");
    dom::set_attr(&track, "aria-valuemax", "100");
    dom::set_attr(&track, "aria-valuenow", "0");

    let fill = dom::el("div", "ss-progress-fill", None);
    fill.set_id("ss-progress-fill");
    dom::append(&track, &fill);

    // Pointer seek on progress track
    {
        let cb = Closure::wrap(Box::new(|e: web_sys::MouseEvent| {
            let (can_seek, duration) = crate::state::with(|s| {
                s.sendspin_status
                    .as_ref()
                    .map(|st| {
                        (
                            st.duration_ms > 0 && st.supported_commands.iter().any(|c| c == "seek"),
                            st.duration_ms,
                        )
                    })
                    .unwrap_or((false, 0))
            });
            if !can_seek {
                return;
            }
            if let Some(el) = dom::get_el("ss-progress-track") {
                let rect = el.get_bounding_client_rect();
                if rect.width() > 0.0 {
                    let pct = ((e.client_x() as f64 - rect.left()) / rect.width()).clamp(0.0, 1.0);
                    let pos = (pct * duration as f64) as u32;
                    send_action(SendspinAction::Seek { position_ms: pos });
                }
            }
        }) as Box<dyn FnMut(_)>);
        track
            .add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())
            .ok();
        cb.forget();
    }
    // Keyboard seek (5s nudges)
    dom::on_keydown(&track, |e: web_sys::KeyboardEvent| {
        let (can_seek, pos, dur) = crate::state::with(|s| {
            s.sendspin_status
                .as_ref()
                .map(|st| {
                    (
                        st.duration_ms > 0 && st.supported_commands.iter().any(|c| c == "seek"),
                        st.position_ms,
                        st.duration_ms,
                    )
                })
                .unwrap_or((false, 0, 0))
        });
        if !can_seek {
            return;
        }
        let target = match e.key().as_str() {
            "ArrowRight" | "ArrowUp" => seek_step_ms(pos, dur, 5),
            "ArrowLeft" | "ArrowDown" => seek_step_ms(pos, dur, -5),
            "Home" => 0,
            "End" => dur,
            _ => return,
        };
        e.prevent_default();
        send_action(SendspinAction::Seek {
            position_ms: target,
        });
    });

    dom::append(&prog_wrap, &track);

    let time_row = dom::el(
        "div",
        "flex justify-between text-muted text-sm sp-time-row",
        None,
    );
    let time_cur = dom::el("div", "", Some("0:00"));
    time_cur.set_id("ss-time-cur");
    let time_dur = dom::el("div", "", Some("0:00"));
    time_dur.set_id("ss-time-dur");
    dom::append(&time_row, &time_cur);
    dom::append(&time_row, &time_dur);
    dom::append(&prog_wrap, &time_row);
    dom::append(&card, &prog_wrap);

    // ── Transport controls (Shuffle, Prev, Play/Pause, Next, Repeat) ──
    let controls = dom::el("div", "sp-transport mt-16", None);

    let shuffle_btn = dom::el("button", "sp-btn", None);
    shuffle_btn.set_id("ss-shuffle");
    dom::set_attr(&shuffle_btn, "aria-label", "Toggle shuffle");
    shuffle_btn.set_inner_html(ICON_SHUFFLE);
    dom::on_click(&shuffle_btn, || {
        let cur = crate::state::with(|s| {
            s.sendspin_status
                .as_ref()
                .map(|st| st.shuffle)
                .unwrap_or(false)
        });
        send_action(SendspinAction::Shuffle { enabled: !cur });
    });
    dom::append(&controls, &shuffle_btn);

    let prev_btn = dom::el("button", "sp-btn-skip", None);
    prev_btn.set_id("ss-prev");
    dom::set_attr(&prev_btn, "aria-label", "Previous track");
    prev_btn.set_inner_html(ICON_PREV);
    dom::on_click(&prev_btn, || send_action(SendspinAction::Previous));
    dom::append(&controls, &prev_btn);

    let play_btn = dom::el("button", "sp-btn-play", None);
    play_btn.set_id("ss-playpause");
    dom::set_attr(&play_btn, "aria-label", "Play or pause");
    play_btn.set_inner_html(ICON_PLAY);
    dom::on_click(&play_btn, || {
        let playing = crate::state::with(|s| {
            s.sendspin_status
                .as_ref()
                .map(|st| st.is_playing)
                .unwrap_or(false)
        });
        send_action(if playing {
            SendspinAction::Pause
        } else {
            SendspinAction::Play
        });
    });
    dom::append(&controls, &play_btn);

    let next_btn = dom::el("button", "sp-btn-skip", None);
    next_btn.set_id("ss-next");
    dom::set_attr(&next_btn, "aria-label", "Next track");
    next_btn.set_inner_html(ICON_NEXT);
    dom::on_click(&next_btn, || send_action(SendspinAction::Next));
    dom::append(&controls, &next_btn);

    let repeat_btn = dom::el("button", "sp-btn", None);
    repeat_btn.set_id("ss-repeat");
    dom::set_attr(&repeat_btn, "aria-label", "Cycle repeat mode");
    repeat_btn.set_inner_html(ICON_REPEAT);
    dom::on_click(&repeat_btn, || {
        let cur = crate::state::with(|s| {
            s.sendspin_status
                .as_ref()
                .map(|st| st.repeat.clone())
                .unwrap_or_else(|| "off".into())
        });
        send_action(SendspinAction::Repeat {
            mode: next_repeat_mode(&cur).into(),
        });
    });
    dom::append(&controls, &repeat_btn);
    dom::append(&card, &controls);

    // ── Volume & independent mute row ──
    let vol_row = dom::el("div", "sp-vol-row mt-16", None);
    let mute_btn = dom::el("button", "sp-vol-icon ss-mute-btn", None);
    mute_btn.set_id("ss-mute-btn");
    dom::set_attr(&mute_btn, "aria-label", "Toggle mute");
    mute_btn.set_inner_html(ICON_VOL_LOW);
    dom::on_click(&mute_btn, || {
        let cur_muted = crate::state::with(|s| {
            s.sendspin_status
                .as_ref()
                .map(|st| st.muted)
                .unwrap_or(false)
        });
        send_action(SendspinAction::SetMute { muted: !cur_muted });
    });

    let init_vol = crate::state::with(|s| {
        s.sendspin_status
            .as_ref()
            .map(|st| st.volume)
            .unwrap_or(s.master_volume)
    });
    let vol_slider = dom::create_el("input");
    vol_slider.set_id("ss-vol-slider");
    dom::set_attr(&vol_slider, "type", "range");
    dom::set_attr(&vol_slider, "min", "0");
    dom::set_attr(&vol_slider, "max", "100");
    dom::set_attr(&vol_slider, "value", &init_vol.to_string());
    dom::set_attr(&vol_slider, "aria-label", "Sendspin volume");
    dom::set_style(&vol_slider, "--sp-vol-fill", &format!("{}%", init_vol));

    {
        let down = Closure::wrap(Box::new(|_: web_sys::Event| {
            VOL_DRAGGING.with(|d| *d.borrow_mut() = true);
        }) as Box<dyn FnMut(_)>);
        vol_slider
            .add_event_listener_with_callback("mousedown", down.as_ref().unchecked_ref())
            .ok();
        vol_slider
            .add_event_listener_with_callback("touchstart", down.as_ref().unchecked_ref())
            .ok();
        down.forget();
    }
    {
        let up = Closure::wrap(Box::new(|_: web_sys::Event| {
            VOL_DRAGGING.with(|d| *d.borrow_mut() = false);
        }) as Box<dyn FnMut(_)>);
        vol_slider
            .add_event_listener_with_callback("mouseup", up.as_ref().unchecked_ref())
            .ok();
        vol_slider
            .add_event_listener_with_callback("touchend", up.as_ref().unchecked_ref())
            .ok();
        up.forget();
    }
    {
        let cb = Closure::wrap(Box::new(|e: web_sys::Event| {
            if let Some(input) = e
                .target()
                .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
            {
                let val = input.value_as_number().clamp(0.0, 100.0) as u8;
                set_text_if_changed("ss-vol-label", &format!("{}%", val));
                dom::set_style(&input, "--sp-vol-fill", &format!("{}%", val));
                let muted = crate::state::with(|s| {
                    s.sendspin_status
                        .as_ref()
                        .map(|st| st.muted)
                        .unwrap_or(false)
                });
                set_icon_if_changed("ss-mute-btn", vol_icon_svg(val, muted));
                send_action(SendspinAction::SetVolume { level: val });
            }
        }) as Box<dyn FnMut(_)>);
        vol_slider
            .add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())
            .ok();
        cb.forget();
    }

    let vol_label = dom::el("div", "text-muted text-sm", Some(&format!("{}%", init_vol)));
    vol_label.set_id("ss-vol-label");
    dom::set_style(&vol_label, "min-width", "36px");
    dom::set_style(&vol_label, "text-align", "right");

    dom::append(&vol_row, &mute_btn);
    dom::append(&vol_row, &vol_slider);
    dom::append(&vol_row, &vol_label);
    dom::append(&card, &vol_row);

    // ── Connection & telemetry pills ──
    let conn = dom::el("div", "text-center text-muted text-sm mt-16", None);
    conn.set_id("ss-connected");
    dom::append(&card, &conn);

    let pills = dom::el("div", "ss-pills", None);
    pills.set_id("ss-pills");
    dom::append(&card, &pills);

    // ── Collapsible quick settings drawer (mirrors Spotify settings) ──
    let settings_toggle = dom::el("button", "sp-settings-btn", Some("Sendspin settings"));
    dom::on_click(&settings_toggle, || {
        if let Some(el) = dom::get_el("ss-settings") {
            let hidden = js_sys::Reflect::get(&el, &"hidden".into())
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let _ = js_sys::Reflect::set(&el, &"hidden".into(), &(!hidden).into());
        }
    });
    dom::append(&card, &settings_toggle);

    let settings = dom::create_div();
    settings.set_id("ss-settings");
    dom::set_attr(&settings, "hidden", "");
    dom::set_style(&settings, "margin-top", "12px");

    let delay_row = dom::create_div();
    dom::set_class(&delay_row, "mb-12");
    let delay_hdr = dom::el("div", "flex justify-between mb-8", None);
    dom::append(
        &delay_hdr,
        &dom::el("label", "stat-label", Some("Output sync delay")),
    );
    let delay_val = dom::el("span", "stat-value text-sm", Some("0 ms"));
    delay_val.set_id("ss-delay-val");
    dom::append(&delay_hdr, &delay_val);
    dom::append(&delay_row, &delay_hdr);

    let delay_slider = dom::create_el("input");
    delay_slider.set_id("ss-delay-slider");
    dom::set_attr(&delay_slider, "type", "range");
    dom::set_attr(&delay_slider, "min", "0");
    dom::set_attr(&delay_slider, "max", "500");
    dom::set_attr(&delay_slider, "step", "5");
    dom::set_attr(&delay_slider, "value", "0");
    {
        let cb = Closure::wrap(Box::new(|e: web_sys::Event| {
            if let Some(input) = e
                .target()
                .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
            {
                set_text_if_changed("ss-delay-val", &format!("{} ms", input.value()));
            }
        }) as Box<dyn FnMut(_)>);
        delay_slider
            .add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())
            .ok();
        cb.forget();
    }
    dom::append(&delay_row, &delay_slider);
    dom::append(&settings, &delay_row);

    let btn_row = dom::el("div", "flex gap-8", None);
    let save_delay = dom::el("button", "sp-save-btn", Some("Apply delay"));
    dom::set_style(&save_delay, "flex", "1");
    dom::on_click(&save_delay, || {
        if let Some(input) = dom::get_el("ss-delay-slider")
            .and_then(|el| el.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            let ms = input.value().parse::<u16>().unwrap_or(0).min(5000);
            crate::state::with_mut(|s| {
                if let Some(ref mut cfg) = s.config {
                    cfg.sendspin_output_delay_ms = ms;
                }
            });
            send_action(SendspinAction::SetOutputDelay { delay_ms: ms });
            crate::components::toast::success(&format!("Sendspin sync delay set to {} ms", ms));
        }
    });
    let more_btn = dom::el("button", "btn btn-sm", Some("Integrations \u{203A}"));
    dom::on_click(&more_btn, || {
        dom::window()
            .location()
            .set_hash("settings/integrations")
            .ok();
    });
    dom::append(&btn_row, &save_delay);
    dom::append(&btn_row, &more_btn);
    dom::append(&settings, &btn_row);

    dom::append(&card, &settings);
    dom::append(container, &card);

    update();
}

pub fn update() {
    let Some(card) = dom::get_el("sendspin-card") else {
        return;
    };

    let (status_opt, cfg_port, cfg_delay, master_vol) = crate::state::with(|s| {
        (
            s.sendspin_status.clone(),
            s.config.as_ref().map(|c| c.sendspin_port).unwrap_or(8928),
            s.config
                .as_ref()
                .map(|c| c.sendspin_output_delay_ms)
                .unwrap_or(0),
            s.master_volume,
        )
    });

    let st = status_opt.unwrap_or_else(|| SendspinStatus {
        enabled: false,
        volume: master_vol,
        output_delay_ms: cfg_delay,
        repeat: "off".into(),
        ..Default::default()
    });

    // Idle dimming mirrors Spotify card when disconnected.
    if st.connected {
        dom::remove_class(&card, "sp-idle");
    } else {
        dom::add_class(&card, "sp-idle");
    }

    // Manage 1 Hz interpolation timer.
    if st.is_playing && st.playback_speed > 0 {
        let timer_running = POSITION_TIMER.with(|t| t.borrow().is_some());
        if !timer_running {
            start_position_timer();
        }
    } else {
        stop_position_timer();
    }

    // ── Artwork ──
    let art_changed = LAST_ART_URL.with(|last| {
        let mut r = last.borrow_mut();
        if *r == st.artwork_url {
            false
        } else {
            *r = st.artwork_url.clone();
            true
        }
    });
    if art_changed {
        if let Some(img) = dom::get_el("ss-art-img") {
            if st.artwork_url.is_empty() {
                dom::set_style(&img, "display", "none");
                img.remove_attribute("src").ok();
            } else {
                dom::set_attr(&img, "src", &st.artwork_url);
                dom::set_style(&img, "display", "block");
            }
        }
    }

    // ── Metadata ──
    let (title_text, artist_text, album_text) = if !st.title.is_empty() {
        (st.title.clone(), st.artist.clone(), st.album.clone())
    } else if st.connected {
        let srv = if st.server_name.is_empty() {
            "Music Assistant".to_string()
        } else {
            st.server_name.clone()
        };
        let sub = if st.is_playing {
            "Streaming audio".to_string()
        } else {
            "Connected \u{00B7} Ready to play".to_string()
        };
        (srv, sub, String::new())
    } else {
        (
            "Sendspin Ready".to_string(),
            "Waiting for Music Assistant".to_string(),
            format!("Port {} \u{00B7} _sendspin._tcp", cfg_port),
        )
    };
    set_text_if_changed("ss-title", &title_text);
    set_text_if_changed("ss-artist", &artist_text);
    set_text_if_changed("ss-album", &album_text);
    if let Some(el) = dom::get_el("ss-album") {
        dom::set_style(
            &el,
            "display",
            if album_text.is_empty() { "none" } else { "" },
        );
    }

    // ── Progress ──
    apply_progress(&st);

    // ── Transport buttons ──
    set_icon_if_changed(
        "ss-playpause",
        if st.is_playing { ICON_PAUSE } else { ICON_PLAY },
    );

    let supports = |cmd: &str| {
        st.connected
            && (st.supported_commands.is_empty() || st.supported_commands.iter().any(|c| c == cmd))
    };

    if let Some(btn) = dom::get_el("ss-shuffle") {
        if st.shuffle {
            dom::add_class(&btn, "active");
        } else {
            dom::remove_class(&btn, "active");
        }
        let can = supports("shuffle") || supports("unshuffle");
        dom::set_style(&btn, "opacity", if can { "" } else { "0.35" });
    }
    if let Some(btn) = dom::get_el("ss-repeat") {
        let is_one = st.repeat == "one";
        let is_active = st.repeat == "all" || is_one;
        set_icon_if_changed(
            "ss-repeat",
            if is_one { ICON_REPEAT_ONE } else { ICON_REPEAT },
        );
        if is_active {
            dom::add_class(&btn, "active");
        } else {
            dom::remove_class(&btn, "active");
        }
        let can = supports("repeat_all") || supports("repeat_one") || supports("repeat_off");
        dom::set_style(&btn, "opacity", if can { "" } else { "0.35" });
    }
    if let Some(btn) = dom::get_el("ss-prev") {
        dom::set_style(
            &btn,
            "opacity",
            if supports("previous") { "" } else { "0.35" },
        );
    }
    if let Some(btn) = dom::get_el("ss-next") {
        dom::set_style(&btn, "opacity", if supports("next") { "" } else { "0.35" });
    }

    // ── Volume & mute ──
    let effective_vol = if st.connected { st.volume } else { master_vol };
    set_icon_if_changed("ss-mute-btn", vol_icon_svg(effective_vol, st.muted));
    if let Some(btn) = dom::get_el("ss-mute-btn") {
        if st.muted {
            dom::add_class(&btn, "active");
        } else {
            dom::remove_class(&btn, "active");
        }
    }
    if !VOL_DRAGGING.with(|d| *d.borrow()) {
        if let Some(slider) = dom::get_el("ss-vol-slider")
            .and_then(|el| el.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            slider.set_value(&effective_vol.to_string());
            dom::set_style(&slider, "--sp-vol-fill", &format!("{}%", effective_vol));
        }
        set_text_if_changed(
            "ss-vol-label",
            &if st.muted {
                "Muted".to_string()
            } else {
                format!("{}%", effective_vol)
            },
        );
    }

    // ── Connection badge + telemetry pills ──
    let conn_line = if st.connected {
        match (st.server_name.is_empty(), st.group_name.is_empty()) {
            (false, false) => format!("{} \u{00B7} {}", st.server_name, st.group_name),
            (false, true) => format!("Connected to {}", st.server_name),
            (true, false) => format!("Group: {}", st.group_name),
            (true, true) => "Connected via Sendspin".to_string(),
        }
    } else {
        "Listening for Music Assistant (Sendspin RC1)".to_string()
    };
    set_text_if_changed("ss-connected", &conn_line);

    if let Some(pills) = dom::get_el("ss-pills") {
        dom::clear(&pills);
        let sync_pill = dom::el("span", "home-chip", Some(&format_sync_pill(&st)));
        dom::append(&pills, &sync_pill);
        if !st.format.is_empty() {
            let fmt_pill = dom::el("span", "home-chip", Some(&st.format));
            dom::append(&pills, &fmt_pill);
        }
        if st.output_delay_ms > 0 {
            let d_pill = dom::el(
                "span",
                "home-chip",
                Some(&format!("Delay {} ms", st.output_delay_ms)),
            );
            dom::append(&pills, &d_pill);
        }
    }

    // Populate sync delay slider once from live status/config.
    let loaded = DELAY_LOADED.with(|d| *d.borrow());
    if !loaded {
        let delay = st.output_delay_ms.min(500);
        if let Some(slider) = dom::get_el("ss-delay-slider")
            .and_then(|el| el.dyn_into::<web_sys::HtmlInputElement>().ok())
        {
            slider.set_value(&delay.to_string());
            set_text_if_changed("ss-delay-val", &format!("{} ms", delay));
            DELAY_LOADED.with(|d| *d.borrow_mut() = true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_time_correctly() {
        assert_eq!(format_time(0), "0:00");
        assert_eq!(format_time(9_000), "0:09");
        assert_eq!(format_time(125_000), "2:05");
        assert_eq!(format_time(3_661_000), "1:01:01");
    }

    #[test]
    fn cycles_repeat_modes() {
        assert_eq!(next_repeat_mode("off"), "all");
        assert_eq!(next_repeat_mode(""), "all");
        assert_eq!(next_repeat_mode("all"), "one");
        assert_eq!(next_repeat_mode("one"), "off");
    }

    #[test]
    fn seek_step_clamps_bounds() {
        assert_eq!(seek_step_ms(2_000, 60_000, -5), 0);
        assert_eq!(seek_step_ms(58_000, 60_000, 5), 60_000);
        assert_eq!(seek_step_ms(20_000, 60_000, 5), 25_000);
    }

    #[test]
    fn sync_pill_reflects_connection_and_clock() {
        let mut st = SendspinStatus::default();
        assert_eq!(format_sync_pill(&st), "Standby");
        st.connected = true;
        assert_eq!(format_sync_pill(&st), "Syncing clock\u{2026}");
        st.clock_synced = true;
        assert_eq!(format_sync_pill(&st), "Clock synced");
    }
}
