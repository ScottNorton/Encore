//! The few settings Spotify has here. Everything else is in the Spotify app.

use super::{enter_key, setup};
use crate::components::{modal::Modal, toast};
use crate::dom;
use encore_common::protocol::{ClientMsg, EncoreConfig};

/// The choices Soloist offers, and what they are called here.
const LOUDNESS: [(&str, &str); 5] = [
    ("auto", "Automatic"),
    ("off", "Off"),
    ("quiet", "Quiet"),
    ("normal", "Normal"),
    ("loud", "Loud"),
];

/// Changes the speaker's settings and saves them.
pub fn change(how: impl FnOnce(&mut EncoreConfig)) {
    let config = crate::state::with_mut(|s| {
        let config = s.config.as_mut()?;
        how(config);
        Some(config.clone())
    });
    match config {
        Some(config) => crate::ws::send_msg(&ClientMsg::SaveConfig(Box::new(config))),
        None => toast::error("The speaker's settings haven't arrived yet. Try again in a moment."),
    }
}

/// Builds the button and the settings it opens.
pub fn render(card: &web_sys::Element) {
    let all = dom::el("details", "sp-settings", None);
    all.set_id("sp-settings");
    dom::append(
        &all,
        &dom::el("summary", "sp-settings-btn", Some("Spotify settings")),
    );

    let row = dom::el("label", "sp-setting", None);
    let words = dom::el("div", "", None);
    dom::append(&words, &dom::el("div", "", Some("Even out loudness")));
    let hint = "Quiet and loud songs sound about the same";
    dom::append(&words, &dom::el("div", "text-muted text-sm", Some(hint)));
    dom::append(&row, &words);
    let choice = dom::el("select", "input", None);
    choice.set_id("sp-loudness");
    for (value, text) in LOUDNESS {
        let option = dom::el("option", "", Some(text));
        dom::set_attr(&option, "value", value);
        dom::append(&choice, &option);
    }
    dom::on_change(&choice, |value| {
        change(|c| c.spotify_loudness = value);
        toast::success("Saved. It takes effect once the music has stopped.");
    });
    dom::append(&row, &choice);
    dom::append(&all, &row);

    let quality = "Sound quality is up to the Spotify app: look for \u{201c}Media quality\u{201d} in its settings.";
    dom::append(&all, &dom::el("p", "text-muted text-sm", Some(quality)));
    let version = dom::el("p", "text-muted text-sm", None);
    version.set_id("sp-version");
    dom::append(&all, &version);

    let buttons = dom::el("div", "sp-settings-buttons", None);
    let replace = dom::el("button", "btn btn-sm", Some("Use another key"));
    dom::on_click(&replace, || enter_key(true));
    let remove = dom::el(
        "button",
        "btn btn-sm btn-danger",
        Some("Remove Spotify from this speaker"),
    );
    dom::on_click(&remove, || {
        let question = "Remove Spotify from this speaker? It deletes your key and your Spotify login here. You can set it up again at any time.";
        Modal::confirm(question, "Remove", forget, || {});
    });
    dom::append(&buttons, &replace);
    dom::append(&buttons, &remove);
    dom::append(&all, &buttons);
    dom::append(&all, &setup::terms());
    dom::append(card, &all);
}

fn forget() {
    wasm_bindgen_futures::spawn_local(async {
        match crate::api::send("DELETE", "/api/spotify", None).await {
            Ok(()) => toast::success("Spotify is gone from this speaker."),
            Err(why) => toast::error(&why),
        }
    });
}

/// Fills in the current values. `in_use` is whether Spotify has been set up at all.
pub fn update(in_use: bool) {
    if let Some(all) = dom::get_el("sp-settings") {
        dom::set_style(&all, "display", if in_use { "" } else { "none" });
    }
    let (loudness, version) = crate::state::with(|s| {
        let loudness = s.config.as_ref().map(|c| c.spotify_loudness.clone());
        let version = s.spotify_setup.as_ref().map(|s| s.version.clone());
        (loudness.unwrap_or_default(), version.unwrap_or_default())
    });
    let known = LOUDNESS.iter().any(|(value, _)| *value == loudness);
    if let Some(choice) = dom::get_el("sp-loudness") {
        let value = if known { loudness.as_str() } else { "auto" };
        // Not while someone has it open.
        if dom::document().active_element().as_ref() != Some(&choice) {
            let _ = js_sys::Reflect::set(&choice, &"value".into(), &value.into());
        }
    }
    if let Some(el) = dom::get_el("sp-version") {
        let text = match version.as_str() {
            "" => String::new(),
            v => format!("Spotify Soloist {v}, running from memory"),
        };
        dom::set_text(&el, &text);
    }
}
