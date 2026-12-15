//! Source Tuner — a horizontal backlit dial bar with data-driven stations
//! (Spotify / Bluetooth / Voice). It is an INDICATOR plus navigation, not a
//! switch: the active station is derived from playback state
//! (`crate::state::active_source`) and tapping a station navigates to its
//! controls. The accessible primary is a `radiogroup` of `role="radio"` buttons
//! laid over the bar; a glowing gold needle div glides to the active station.
//!
//! The bar is built from DOM (a rounded-rect panel with a `repeating-linear-
//! gradient` tick texture and an absolutely-positioned needle) rather than
//! canvas — a crisper, simpler shape for a flat horizontal dial.

use std::cell::Cell;

/// Monochrome SVG icons for each Stage source station. All use `currentColor`
/// so CSS `.tuner-icon` (faded muted) and `.tuner-icon.active` (lit accent +
/// glow) drive both dark and light themes cleanly.
const ICON_SPOTIFY: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M12 2C6.477 2 2 6.477 2 12s4.477 10 10 10 10-4.477 10-10S17.523 2 12 2zm4.586 14.424a.622.622 0 0 1-.857.207c-2.348-1.435-5.304-1.76-8.785-.964a.623.623 0 0 1-.277-1.215c3.809-.87 7.076-.496 9.712 1.115a.623.623 0 0 1 .207.857zm1.224-2.722a.78.78 0 0 1-1.072.257c-2.687-1.652-6.785-2.131-9.965-1.166a.78.78 0 0 1-.973-.519.781.781 0 0 1 .52-.973c3.632-1.102 8.147-.568 11.234 1.328a.78.78 0 0 1 .256 1.073zm.105-2.835C14.692 8.95 9.375 8.775 6.297 9.71a.937.937 0 1 1-.543-1.794c3.532-1.072 9.404-.865 13.115 1.338a.937.937 0 0 1-.954 1.613z"/></svg>"#;

const ICON_SENDSPIN: &str = r#"<svg viewBox="0 -10.5 115 115" fill="currentColor" aria-hidden="true"><path d="M43.185 56.5889C42.5167 57.2572 41.4317 57.2138 40.7981 56.5107C35.1738 50.2875 32.1012 42.311 32.1012 33.8658C32.1012 24.8391 35.6164 16.3419 42.0046 9.96241C54.7722 -2.80518 75.2906 -3.20444 88.5442 8.75596C89.2473 9.38957 89.2907 10.4832 88.6223 11.1515L85.5324 14.2414C84.9249 14.849 83.9441 14.8924 83.3105 14.3195C76.0804 7.87065 65.8472 5.82228 55.9092 9.5458C55.8571 9.56316 55.7964 9.58919 55.7443 9.61523C45.5979 14.2414 39.7305 23.6066 39.7305 33.8658C39.7305 40.3495 42.074 46.4772 46.353 51.2683C46.9259 51.9106 46.8825 52.8827 46.2749 53.4903L43.185 56.5802V56.5889Z"/><path d="M51.5868 45.6526C47.438 40.6272 46.1534 33.7269 48.601 27.009C48.6271 26.9482 48.6531 26.8788 48.6791 26.818C54.1646 14.5278 68.6507 12.1062 77.6948 19.5532C78.4412 20.1695 78.4846 21.2978 77.8076 21.9748L74.7004 25.0821C74.1188 25.6636 73.1988 25.707 72.5392 25.2036C68.2688 21.9314 62.1064 22.2526 58.2006 26.1584C56.1435 28.2154 55.0065 30.9582 55.0065 33.8745C55.0065 36.2961 55.7963 38.6048 57.2458 40.497C57.7492 41.1566 57.7145 42.0766 57.1243 42.6668L54.0257 45.7654C53.34 46.4511 52.2117 46.399 51.5955 45.6526H51.5868Z"/><path d="M11.7651 88.0088C11.0968 88.6771 10.0031 88.6337 9.36953 87.9307C3.58029 81.5165 0.690002 73.4011 0.690002 65.2944C0.690002 57.1877 3.58029 49.0724 9.36953 42.6582C10.0031 41.9552 11.0968 41.9118 11.7651 42.5801L13.2753 44.0903L14.855 45.67C15.4626 46.2776 15.506 47.2497 14.9331 47.892C10.5239 52.8393 8.31931 59.0712 8.31931 65.3031C8.31931 71.535 10.5239 77.7669 14.9331 82.7143C15.506 83.3565 15.4539 84.3286 14.855 84.9362L13.2753 86.5159L11.7651 88.0261V88.0088Z"/><path d="M22.5885 77.1854C21.9115 77.8624 20.7831 77.8277 20.1756 77.0899C17.4328 73.7743 15.9399 69.6516 15.9399 65.2944C15.9399 60.9373 17.4328 56.8145 20.1756 53.499C20.7831 52.7612 21.9115 52.7265 22.5885 53.4035L25.6957 56.5107C26.2859 57.101 26.3207 58.021 25.8172 58.6806C24.3678 60.5728 23.5779 62.8815 23.5779 65.3031C23.5779 67.7247 24.3678 70.0335 25.8172 71.9256C26.3207 72.5852 26.2859 73.5053 25.6957 74.0955L22.5885 77.2028V77.1854Z"/><path d="M106.242 50.5305C105.608 51.2336 104.515 51.277 103.846 50.6086L102.336 49.0984L100.756 47.5187C100.149 46.9112 100.105 45.9391 100.678 45.2968C105.087 40.3494 107.292 34.1175 107.292 27.8856C107.292 21.6537 105.087 15.4218 100.678 10.4745C100.105 9.8322 100.157 8.8601 100.756 8.25253L102.336 6.67285L103.846 5.16261C104.515 4.49429 105.608 4.53769 106.242 5.24073C112.031 11.6549 114.921 19.7616 114.921 27.8769C114.921 35.9923 112.031 44.099 106.242 50.5132V50.5305Z"/><path d="M93.0315 39.7853L89.9243 36.678C89.334 36.0878 89.2993 35.1678 89.8027 34.5081C91.2522 32.616 92.0421 30.3072 92.0421 27.8856C92.0421 25.464 91.2522 23.1553 89.8027 21.2632C89.2993 20.6035 89.334 19.6835 89.9243 19.0933L93.0315 15.986C93.7085 15.309 94.8369 15.3437 95.4444 16.0815C98.1872 19.3971 99.6801 23.5198 99.6801 27.877C99.6801 32.2341 98.1872 36.3569 95.4444 39.6724C94.8369 40.4102 93.7085 40.4449 93.0315 39.7679V39.7853Z"/><path d="M49.712 93.1036C41.5966 93.1036 33.49 90.2134 27.0758 84.4241C26.3727 83.7905 26.3293 82.6969 26.9977 82.0286L30.0876 78.9386C30.6951 78.3311 31.6673 78.2877 32.3095 78.8605C42.5774 88.0088 58.3829 87.6703 68.2254 77.819C78.068 67.9764 78.4152 52.171 69.267 41.9031C68.6941 41.2608 68.7462 40.2887 69.3451 39.6811L72.435 36.5912C73.1033 35.9229 74.197 35.9663 74.8306 36.6693C86.791 49.923 86.3917 70.4501 73.6241 83.2177C67.0364 89.8054 58.3742 93.1036 49.7207 93.1036H49.712Z"/><path d="M49.712 77.8449C45.5198 77.8449 41.3363 76.4388 37.9252 73.6267C37.1874 73.0191 37.144 71.8908 37.821 71.2138L40.9283 68.1065C41.5098 67.525 42.4299 67.4816 43.0895 67.985C47.3598 71.2572 53.5223 70.9447 57.4281 67.0302C61.3339 63.1244 61.655 56.962 58.3829 52.6916C57.8794 52.032 57.9228 51.112 58.5044 50.5304L61.6116 47.4232C62.2886 46.7462 63.417 46.7809 64.0246 47.5273C70.0308 54.8008 69.6315 65.6241 62.8268 72.4289C59.2161 76.0396 54.4597 77.8536 49.712 77.8536V77.8449Z"/></svg>"#;

const ICON_BLUETOOTH: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6.5 6.5l11 11L12 23V1l5.5 5.5-11 11"/></svg>"#;

const ICON_VOICE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="2.5" width="6" height="11" rx="3"/><path d="M5.5 10.5a6.5 6.5 0 0 0 13 0"/><path d="M12 17v4"/><path d="M8.5 21h7"/><path d="M2.5 8.5v3"/><path d="M21.5 8.5v3"/></svg>"#;

/// The v1 source list (data-driven so AirPlay/Cast/line-in can be added later).
/// `(id, label, icon_svg)` — `id` matches `crate::state::active_source` return
/// values; `icon_svg` is the monochrome SVG painted in the row above the bar.
pub const STATIONS: &[(&str, &str, &str)] = &[
    ("spotify", "Spotify", ICON_SPOTIFY),
    ("sendspin", "Sendspin", ICON_SENDSPIN),
    ("bluetooth", "Bluetooth", ICON_BLUETOOTH),
    ("voice", "Voice", ICON_VOICE),
];

thread_local! {
    /// Epoch for the needle glide loop — bumped on each glide start and on stop
    /// so a new target cancels the previous glide (the led_ring pattern).
    static TUNER_EPOCH: Cell<u32> = const { Cell::new(0) };
}

/// Index of the station whose id matches `source`, or 0 if unknown.
pub fn station_index(source: &str) -> usize {
    STATIONS
        .iter()
        .position(|(id, _, _)| *id == source)
        .unwrap_or(0)
}

/// Map a horizontal tap (fraction 0.0..1.0 across the dial width) to a station
/// index. Evenly partitions the width into `STATIONS.len()` bands.
///
// `#[allow(dead_code)]`: the tap-to-station hit path consumes this in P4 (the
// current `render` navigates via per-station button clicks). Exercised by tests.
#[allow(dead_code)]
pub fn station_from_x(frac: f64) -> usize {
    let n = STATIONS.len();
    if n == 0 {
        return 0;
    }
    let clamped = frac.clamp(0.0, 0.999_999);
    (clamped * n as f64) as usize
}

/// Horizontal position of a station's center as a percentage (0..100) across the
/// bar width. With `n` stations they sit at the center of `n` even bands, so the
/// needle and labels share one geometry. Pure.
pub fn needle_pct(index: usize) -> f64 {
    let n = STATIONS.len();
    if n == 0 {
        return 50.0;
    }
    let i = index.min(n - 1);
    (i as f64 + 0.5) / n as f64 * 100.0
}

/// Build the Tuner into `container`: a source-icon row, then a backlit dial bar
/// (a `radiogroup` of station buttons over a tick-textured panel) with a gold
/// needle div. The active station is derived (not stored). Tapping a station
/// navigates to its controls.
pub fn render(container: &web_sys::Element) {
    use crate::dom;

    let active = crate::state::with(crate::state::active_source);
    let active_idx = station_index(active);

    let stack = dom::create_div();
    dom::set_class(&stack, "tuner");

    // ── Source-icon row (monochrome SVGs; faded when idle, lit gold when active). ──
    let icons = dom::create_div();
    dom::set_class(&icons, "tuner-icons");
    dom::set_attr(&icons, "aria-hidden", "true");
    for (i, (id, _label, icon_svg)) in STATIONS.iter().enumerate() {
        let icon = dom::el("span", "tuner-icon", None);
        icon.set_id(&format!("tuner-icon-{}", id));
        icon.set_inner_html(icon_svg);
        if i == active_idx {
            dom::add_class(&icon, "active");
        }
        dom::append(&icons, &icon);
    }
    dom::append(&stack, &icons);

    // ── Backlit dial bar: tick-textured panel + needle + station radiogroup. ──
    let bar = dom::create_div();
    dom::set_class(&bar, "tuner-bar");

    // Tick texture layer (decorative; the repeating gradient lives in CSS).
    let ticks = dom::create_div();
    dom::set_class(&ticks, "tuner-ticks");
    dom::set_attr(&ticks, "aria-hidden", "true");
    dom::append(&bar, &ticks);

    // Glowing gold needle, positioned over the active station.
    let needle = dom::create_div();
    needle.set_id("tuner-needle");
    dom::set_class(&needle, "tuner-needle");
    dom::set_attr(&needle, "aria-hidden", "true");
    dom::set_style(&needle, "left", &format!("{:.4}%", needle_pct(active_idx)));
    dom::append(&bar, &needle);

    // Accessible radiogroup of station labels laid across the bar.
    let group = dom::create_div();
    dom::set_class(&group, "tuner-stations");
    dom::set_attr(&group, "role", "radiogroup");
    dom::set_attr(&group, "aria-label", "Audio source");

    for (i, (id, label, _glyph)) in STATIONS.iter().enumerate() {
        let btn = dom::el("button", "tuner-station", Some(label));
        btn.set_id(&format!("tuner-station-{}", id));
        dom::set_attr(&btn, "role", "radio");
        let is_active = i == active_idx;
        dom::set_attr(
            &btn,
            "aria-checked",
            if is_active { "true" } else { "false" },
        );
        dom::set_attr(&btn, "tabindex", if is_active { "0" } else { "-1" });
        if is_active {
            dom::add_class(&btn, "active");
        }
        let id_owned = id.to_string();
        dom::on_click(&btn, move || navigate_to_source(&id_owned));
        dom::append(&group, &btn);
    }
    dom::append(&bar, &group);
    dom::append(&stack, &bar);
    dom::append(container, &stack);

    glide_to(active_idx);
}

/// Update the Tuner needle and active station styling from live playback state.
pub fn update() {
    let active = crate::state::with(crate::state::active_source);
    let active_idx = station_index(active);
    glide_to(active_idx);
}

/// Navigate to a source's controls. Tapping Spotify or Sendspin focuses that
/// source card on Stage when idle; Bluetooth and Voice navigate to their settings.
fn navigate_to_source(id: &str) {
    match id {
        "spotify" => {
            crate::state::with_mut(|s| s.stage_source_override = Some("spotify"));
            if crate::state::with(|s| s.active_page == "home") {
                crate::pages::home::update();
            } else {
                crate::dom::window().location().set_hash("#home").ok();
            }
        }
        "sendspin" => {
            crate::state::with_mut(|s| s.stage_source_override = Some("sendspin"));
            if crate::state::with(|s| s.active_page == "home") {
                crate::pages::home::update();
            } else {
                crate::dom::window().location().set_hash("#home").ok();
            }
        }
        "bluetooth" => {
            crate::dom::window()
                .location()
                .set_hash("#settings/devices")
                .ok();
        }
        "voice" => {
            crate::dom::window()
                .location()
                .set_hash("#settings/integrations")
                .ok();
        }
        _ => {
            crate::dom::window().location().set_hash("#home").ok();
        }
    }
}

/// Glide the needle to `target_idx` over a short ease (or jump under reduced
/// motion). The DOM needle has a CSS transition, so this just sets the final
/// position; the epoch is still bumped so `stop()` can cancel a pending glide.
fn glide_to(target_idx: usize) {
    TUNER_EPOCH.with(|e| e.set(e.get().wrapping_add(1)));
    set_needle(target_idx);
}

/// Position the needle div over `target_idx` and recolor the icon & station rows.
fn set_needle(target_idx: usize) {
    use crate::dom;
    if let Some(needle) = dom::get_el("tuner-needle") {
        dom::set_style(&needle, "left", &format!("{:.4}%", needle_pct(target_idx)));
    }
    for (i, (id, _label, _glyph)) in STATIONS.iter().enumerate() {
        let is_active = i == target_idx;
        if let Some(icon) = dom::get_el(&format!("tuner-icon-{}", id)) {
            if is_active {
                dom::add_class(&icon, "active");
            } else {
                dom::remove_class(&icon, "active");
            }
        }
        if let Some(btn) = dom::get_el(&format!("tuner-station-{}", id)) {
            if is_active {
                dom::add_class(&btn, "active");
            } else {
                dom::remove_class(&btn, "active");
            }
            dom::set_attr(
                &btn,
                "aria-checked",
                if is_active { "true" } else { "false" },
            );
            dom::set_attr(&btn, "tabindex", if is_active { "0" } else { "-1" });
        }
    }
}

/// Stop any pending needle glide (called by `app.rs` route teardown). The DOM
/// bar has no rAF loop, so this only invalidates the epoch; kept so the route
/// teardown contract is unchanged.
pub fn stop() {
    TUNER_EPOCH.with(|e| e.set(e.get().wrapping_add(1)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_matches_ids() {
        assert_eq!(station_index("spotify"), 0);
        assert_eq!(station_index("sendspin"), 1);
        assert_eq!(station_index("bluetooth"), 2);
        assert_eq!(station_index("voice"), 3);
        assert_eq!(station_index("nonsense"), 0);
    }

    #[test]
    fn x_partitions_into_bands() {
        // 4 stations -> [0,0.25) spotify, [0.25,0.5) sendspin, [0.5,0.75) bluetooth, [0.75,1) voice.
        assert_eq!(station_from_x(0.0), 0);
        assert_eq!(station_from_x(0.24), 0);
        assert_eq!(station_from_x(0.26), 1);
        assert_eq!(station_from_x(0.49), 1);
        assert_eq!(station_from_x(0.51), 2);
        assert_eq!(station_from_x(0.76), 3);
        assert_eq!(station_from_x(1.0), 3); // clamped, never out of range
    }

    #[test]
    fn x_never_out_of_range() {
        for i in 0..=100 {
            let idx = station_from_x(i as f64 / 100.0);
            assert!(idx < STATIONS.len());
        }
        assert!(station_from_x(-5.0) < STATIONS.len());
        assert!(station_from_x(99.0) < STATIONS.len());
    }

    #[test]
    fn needle_centers_each_band() {
        // 4 stations -> centers at 12.5%, 37.5%, 62.5%, 87.5%.
        assert!((needle_pct(0) - 12.5).abs() < 1e-9);
        assert!((needle_pct(1) - 37.5).abs() < 1e-9);
        assert!((needle_pct(2) - 62.5).abs() < 1e-9);
        assert!((needle_pct(3) - 87.5).abs() < 1e-9);
    }

    #[test]
    fn needle_clamps_out_of_range_index() {
        // Out-of-range index clamps to the last station, never overruns 100%.
        assert_eq!(needle_pct(99), needle_pct(STATIONS.len() - 1));
        assert!(needle_pct(99) < 100.0);
    }

    #[test]
    fn station_icons_are_monochrome_svgs() {
        for (id, _label, svg) in STATIONS {
            assert!(svg.starts_with("<svg "), "station {id} should use an SVG");
            assert!(
                svg.contains("currentColor"),
                "station {id} SVG should inherit theme color via currentColor"
            );
        }
    }
}
