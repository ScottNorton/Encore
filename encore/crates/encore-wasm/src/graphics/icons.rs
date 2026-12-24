//! Small drawings, 24x24 and in the colour of the text, so that they follow the theme.
//!
//! They are `static`, so that each has an address of its own that [`set`] can compare.

use crate::dom;

pub static SHUFFLE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 7h3.5l3 4.5"/><path d="M14.5 16.5l1 1.5H21"/><path d="M3 17h3.5l11-13H21"/><path d="M18.5 2.5 21 4l-2.5 1.5"/><path d="M18.5 16 21 17.5 18.5 19"/></svg>"#;
pub static PREV: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M7 5.5a1 1 0 0 0-2 0v13a1 1 0 0 0 2 0V13l9.4 5.6a1 1 0 0 0 1.6-.86V6.26a1 1 0 0 0-1.6-.86L7 11V5.5z"/></svg>"#;
pub static NEXT: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M17 5.5a1 1 0 0 1 2 0v13a1 1 0 0 1-2 0V13l-9.4 5.6A1 1 0 0 1 6 17.74V6.26a1 1 0 0 1 1.6-.86L17 11V5.5z"/></svg>"#;
pub static PLAY: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M8 5.14v13.72a1 1 0 0 0 1.54.84l10.3-6.86a1 1 0 0 0 0-1.68L9.54 4.3A1 1 0 0 0 8 5.14z"/></svg>"#;
pub static PAUSE: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="6" y="4.5" width="4" height="15" rx="1"/><rect x="14" y="4.5" width="4" height="15" rx="1"/></svg>"#;
pub static REPEAT: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17 2.5 20.5 6 17 9.5"/><path d="M3.5 11V9.5a3.5 3.5 0 0 1 3.5-3.5h13.5"/><path d="M7 21.5 3.5 18 7 14.5"/><path d="M20.5 13v1.5a3.5 3.5 0 0 1-3.5 3.5H3.5"/></svg>"#;
pub static REPEAT_ONE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M17 2.5 20.5 6 17 9.5"/><path d="M3.5 11V9.5a3.5 3.5 0 0 1 3.5-3.5h13.5"/><path d="M7 21.5 3.5 18 7 14.5"/><path d="M20.5 13v1.5a3.5 3.5 0 0 1-3.5 3.5H3.5"/><path d="M11.3 16.5v-5l-1.4 1" stroke-width="1.6"/></svg>"#;
pub static BACK: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 4.5a8 8 0 1 1-7.4 5"/><path d="M12 1.5 8.5 4.5 12 7.5"/></svg>"#;
pub static AHEAD: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 4.5a8 8 0 1 0 7.4 5"/><path d="M12 1.5l3.5 3L12 7.5"/></svg>"#;
pub static VOLUME_MUTED: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true"><path d="M4 9v6h3l5 4V5L7 9z"/><path d="M16 9.5l5 5M21 9.5l-5 5" fill="none"/></svg>"#;
pub static VOLUME_LOW: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 9v6h3l5 4V5L7 9z"/><path d="M16 9.5a4 4 0 0 1 0 5" fill="none"/></svg>"#;
pub static VOLUME_LOUD: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 9v6h3l5 4V5L7 9z"/><path d="M16 9.5a4 4 0 0 1 0 5M18.5 7a8 8 0 0 1 0 10" fill="none"/></svg>"#;
/// A service that is on, but silent.
pub static NOTE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 17.5V5.5l10-2v12"/><circle cx="6.5" cy="17.5" r="2.5"/><circle cx="16.5" cy="15.5" r="2.5"/></svg>"#;
/// Three bars that move, see `.tuner-plays` in the stylesheet.
pub static PLAYS: &str = r#"<svg class="tuner-plays" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="4" y="5" width="4" height="15" rx="1.2"/><rect x="10" y="5" width="4" height="15" rx="1.2"/><rect x="16" y="5" width="4" height="15" rx="1.2"/></svg>"#;
pub static OFF: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3.5v8"/><path d="M7 6.7a7.5 7.5 0 1 0 10 0"/></svg>"#;
pub static VOICE: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="3" width="6" height="11" rx="3"/><path d="M5.5 11.5a6.5 6.5 0 0 0 13 0"/><path d="M12 18v3"/></svg>"#;

/// Shows one of the drawings in an element.
pub fn set(id: &str, icon: &'static str) {
    // The browser gives markup back in its own words, so remember which icon it was instead.
    let key = (icon.as_ptr() as usize).to_string();
    if let Some(el) = dom::get_el(id) {
        if el.get_attribute("data-icon").as_deref() != Some(&key) {
            dom::set_attr(&el, "data-icon", &key);
            el.set_inner_html(icon);
        }
    }
}

/// A loudspeaker that is muted, low or loud.
pub fn volume(level: Option<u8>) -> &'static str {
    match level {
        Some(0) => VOLUME_MUTED,
        Some(1..50) | None => VOLUME_LOW,
        _ => VOLUME_LOUD,
    }
}
