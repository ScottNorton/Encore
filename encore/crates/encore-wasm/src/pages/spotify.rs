//! Spotify's own page: entering a key in two steps, the terms, and removing it all again.

use crate::components::{logo, modal::Modal, toast};
use crate::dom;
use crate::services;
use encore_common::service::{Change, Service};
use wasm_bindgen::JsCast;

const ID: &str = "spotify";

const KEY_PAGE: &str = "https://developer.spotify.com/dashboard/soloist";

pub fn render(container: &web_sys::Element) {
    render_form(container);
    render_removal(container);
}

fn render_form(container: &web_sys::Element) {
    let form = dom::el("form", "sp-form", None);
    let head = dom::el("div", "sp-form-head", None);
    let spotify = Service {
        id: ID.into(),
        name: "Spotify".into(),
        has_logo: true,
        ..Default::default()
    };
    dom::append(&head, &logo(&spotify, false));
    let text = "Once this is done, the speaker shows up in the Spotify app like any other.";
    dom::append(&head, &dom::el("h2", "", Some("Set up Spotify")));
    dom::append(&head, &dom::el("p", "", Some(text)));
    dom::append(&form, &head);

    // ── Step 1 ──
    let first = step(
        &form,
        "1",
        "Get your key",
        "Sign in with your Premium account and generate a key. If Spotify asks you to accept its terms, or to create an app first, do that and come back to the page.",
    );
    dom::append(
        &first,
        &dom::link("btn btn-primary", "Open Spotify's key page", KEY_PAGE),
    );

    // ── Step 2 ──
    let second = step(
        &form,
        "2",
        "Paste it here",
        "It stays on this speaker, and only Spotify gets to see it. Don't share it with anyone.",
    );
    let row = dom::el("div", "sp-key-row", None);
    let key = dom::el("input", "input", None);
    key.set_id("sp-key");
    for (name, value) in [
        ("type", "password"),
        ("aria-label", "Your key from Spotify"),
        ("placeholder", "Your key"),
        ("autocomplete", "off"),
        ("autocapitalize", "off"),
        ("spellcheck", "false"),
        ("maxlength", "4200"),
    ] {
        dom::set_attr(&key, name, value);
    }
    let show = dom::el("button", "btn", Some("Show"));
    dom::set_attr(&show, "type", "button");
    {
        let (key, button) = (key.clone(), show.clone());
        dom::on_click(&show, move || {
            let hidden = key.get_attribute("type").as_deref() == Some("password");
            dom::set_attr(&key, "type", if hidden { "text" } else { "password" });
            dom::set_text(&button, if hidden { "Hide" } else { "Show" });
        });
    }
    dom::append(&row, &key);
    dom::append(&row, &show);
    dom::append(&second, &row);

    // ── The terms ──
    let agree = dom::el("label", "sp-agree", None);
    let tick = dom::el("input", "", None);
    tick.set_id("sp-agreed");
    dom::set_attr(&tick, "type", "checkbox");
    dom::append(&agree, &tick);
    let words = "I have read and accept the terms and the privacy notice below.";
    dom::append(&agree, &dom::el("span", "", Some(words)));
    dom::append(&form, &agree);
    dom::append(&form, &terms());

    let problem = dom::el("div", "sp-problem", None);
    problem.set_id("sp-problem");
    dom::set_attr(&problem, "role", "alert");
    dom::append(&form, &problem);

    let buttons = dom::el("div", "sp-form-buttons", None);
    let cancel = dom::el("button", "btn", Some("Not now"));
    dom::set_attr(&cancel, "type", "button");
    dom::on_click(&cancel, || dom::go_to("home"));
    let done = dom::el("button", "btn btn-primary", Some("Set up Spotify"));
    done.set_id("sp-submit");
    dom::set_attr(&done, "type", "submit");
    dom::append(&buttons, &cancel);
    dom::append(&buttons, &done);
    dom::append(&form, &buttons);
    dom::on_submit(&form, submit);
    dom::append(container, &form);
}

/// Adds a numbered step and returns the place for what belongs to it.
fn step(form: &web_sys::Element, number: &str, title: &str, text: &str) -> web_sys::Element {
    let step = dom::el("div", "sp-step", None);
    let circle = dom::el("div", "sp-step-number", Some(number));
    dom::set_attr(&circle, "aria-hidden", "true");
    dom::append(&step, &circle);
    let body = dom::el("div", "sp-step-body", None);
    dom::append(&body, &dom::el("h3", "", Some(title)));
    dom::append(&body, &dom::el("p", "", Some(text)));
    dom::append(&step, &body);
    dom::append(form, &step);
    body
}

fn input(id: &str) -> Option<web_sys::HtmlInputElement> {
    dom::get_el(id)?.dyn_into().ok()
}

fn say(problem: &str) {
    if let Some(el) = dom::get_el("sp-problem") {
        dom::set_text(&el, problem);
    }
}

/// What is missing, if anything.
fn missing(key: &str, agreed: bool) -> Option<&'static str> {
    if key.is_empty() {
        Some("Paste your key first. You get it from Spotify in step 1.")
    } else if key.contains(char::is_whitespace) {
        Some("There is a space or a line break in the key. Copy it once more, just the key itself.")
    } else if !agreed {
        Some("Please read the terms below and tick the box.")
    } else {
        None
    }
}

fn submit() {
    let (Some(key), Some(tick)) = (input("sp-key"), input("sp-agreed")) else {
        return;
    };
    let entered = key.value().trim().to_string();
    if let Some(problem) = missing(&entered, tick.checked()) {
        say(problem);
        return;
    }
    say("");
    busy(true);
    wasm_bindgen_futures::spawn_local(async move {
        let body = serde_json::json!({ "key": entered, "agreed": true }).to_string();
        let result = crate::api::send("POST", "/api/spotify", Some(body)).await;
        busy(false);
        match result {
            Ok(()) => {
                key.set_value("");
                turn_on().await;
                // Show how it goes on, even if something else plays.
                crate::state::with_mut(|s| s.services.pick(ID));
                dom::go_to("home");
            }
            Err(why) => say(&why),
        }
    });
}

/// Whoever enters a key wants to use it, so a service that is off is switched on.
async fn turn_on() {
    let is_off = crate::state::with(|s| {
        let mut list = s.services.list().unwrap_or_default().iter();
        list.any(|service| service.id == ID && !service.on)
    });
    if is_off {
        services::change(ID, Change::power(true)).await;
    }
}

fn busy(on: bool) {
    if let Some(button) = dom::get_el("sp-submit") {
        dom::set_text(
            &button,
            if on {
                "One moment\u{2026}"
            } else {
                "Set up Spotify"
            },
        );
        if on {
            dom::set_attr(&button, "disabled", "");
        } else {
            let _ = button.remove_attribute("disabled");
        }
    }
}

fn render_removal(container: &web_sys::Element) {
    let part = dom::el("div", "sp-removal", None);
    let text = "This deletes your key and your Spotify login from this speaker.";
    dom::append(&part, &dom::el("p", "", Some(text)));
    let button = dom::el(
        "button",
        "btn btn-danger",
        Some("Remove Spotify from this speaker"),
    );
    dom::on_click(&button, || {
        let question = "Remove Spotify from this speaker? It deletes your key and your Spotify login here. You can set it up again at any time.";
        Modal::confirm(question, "Remove", forget, || {});
    });
    dom::append(&part, &button);
    dom::append(container, &part);
}

fn forget() {
    wasm_bindgen_futures::spawn_local(async {
        match crate::api::send("DELETE", "/api/spotify", None).await {
            Ok(()) => {
                toast::success("Spotify is gone from this speaker.");
                dom::go_to("settings/services");
            }
            Err(why) => toast::error(&why),
        }
    });
}

/// The terms and the privacy notice, folded up. Spotify requires both from everything that is
/// built with its services, and says what has to be in them.
fn terms() -> web_sys::Element {
    let all = dom::el("details", "sp-terms", None);
    dom::append(&all, &dom::el("summary", "", Some("Terms and privacy")));
    let part = |title: &str, lines: &[&str]| {
        dom::append(&all, &dom::el("h4", "", Some(title)));
        let list = dom::el("ul", "", None);
        for line in lines {
            dom::append(&list, &dom::el("li", "", Some(line)));
        }
        dom::append(&all, &list);
    };
    part(
        "Terms for Spotify on Encore",
        &[
            "Encore is free community software. It isn't made, checked or supported by Spotify or Harman.",
            "To play Spotify, this speaker downloads Soloist, a player made by Spotify, and runs it with your key. Spotify's own terms apply to Soloist, to your key and to the music.",
            "The key is only for you. Everyone else needs a key of their own.",
            "You may not change Soloist or any other part of Spotify's services, build on them, or take them apart to find out how they work.",
            "Encore comes as it is, without any warranty. In particular, nobody promises anything on behalf of Spotify, including that Spotify's services are fit for a purpose, of a certain quality, or free of other people's rights.",
            "The people behind Encore are responsible for Encore. Spotify isn't, and isn't liable for anything that comes of using it.",
            "Spotify may rely on these terms and enforce them.",
        ],
    );
    let links = dom::el("p", "sp-terms-links", None);
    for (text, to) in [
        (
            "Spotify Terms of Use",
            "https://www.spotify.com/legal/end-user-agreement/",
        ),
        (
            "Spotify Developer Terms",
            "https://developer.spotify.com/terms",
        ),
        (
            "Spotify Privacy Policy",
            "https://www.spotify.com/legal/privacy-policy/",
        ),
    ] {
        dom::append(&links, &dom::link("", text, to));
    }
    dom::append(&all, &links);
    part(
        "Privacy",
        &[
            "Your key and your Spotify login are stored on this speaker and nowhere else. Only Spotify receives them. Encore has no servers and collects nothing.",
            "While something plays, everyone on your home network who opens this page can see what it is. The speaker doesn't store it.",
            "Your browser loads the covers directly from Spotify, which can therefore see your internet address.",
            "This page doesn't use cookies. Your browser only remembers how you like the page to look.",
            "\u{201c}Remove Spotify from this speaker\u{201d} at the end of this page deletes the key and the login at once. To make the key useless everywhere, replace it on Spotify's key page.",
            "Questions? Ask at github.com/ScottNorton/Encore.",
        ],
    );
    all
}

#[cfg(test)]
mod tests {
    use super::missing;

    #[test]
    fn problems_are_pointed_out_one_at_a_time() {
        assert!(missing("", false).unwrap().contains("Paste"));
        assert!(missing("spak a", true).unwrap().contains("space"));
        assert!(missing("spak_a", false).unwrap().contains("tick"));
        assert_eq!(missing("spak_a", true), None);
    }
}
