//! SSH access: who can log in, setting a password, removing it.
//!
//! The speaker only makes a change after a long press of its Bluetooth button. So these pages
//! have to tell the owner reliably when to press and when not to. "Press now" is only shown
//! while the speaker itself keeps confirming that it is waiting for this page's request.

use crate::dom;
use serde::Deserialize;
use std::rc::Rc;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::Element;

const UNREACHABLE: &str = "No answer from the speaker";
/// Stop asking for the press this many seconds before the speaker stops waiting.
const TOO_LATE: u64 = 5;
/// How long an answer may take. While the page waits for one, it still shows the last state,
/// so this has to be short when that state is "press now".
const PROGRESS_LIMIT: i32 = 2_000;
const LIMIT: i32 = 10_000;
/// "Press now" is never shown for longer than this, whatever the speaker says. It waits 60
/// seconds, counted from later than this.
const PRESS_LIMIT: f64 = 55_000.0;
const DOCS: &str =
    "https://github.com/ScottNorton/Encore/blob/main/docs/troubleshooting.md#ssh-access";
/// Letters and digits that are hard to mix up. No i, l, o, 0 or 1.
const EASY_CHARS: &[u8; 31] = b"abcdefghjkmnpqrstuvwxyz23456789";

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Access {
    Shared,
    Own,
    Closed,
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum HostKey {
    Shared,
    Next,
    Own,
}

#[derive(Clone, Copy, Deserialize)]
struct Status {
    access: Option<Access>,
    host_key: HostKey,
    waiting: bool,
    can_change: bool,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum Progress {
    Waiting { seconds: u64 },
    Working,
    Done,
    Failed { error: String },
    Expired,
    Cancelled,
    Unknown,
}

// ── Requests ──

async fn call(path: &str, body: Option<serde_json::Value>, limit: i32) -> Result<String, String> {
    let unreachable = |_: JsValue| UNREACHABLE.to_string();
    let options = web_sys::RequestInit::new();
    let abort = web_sys::AbortController::new().map_err(unreachable)?;
    options.set_signal(Some(&abort.signal()));
    dom::set_timeout(move || abort.abort(), limit);
    if let Some(body) = body {
        let headers = web_sys::Headers::new().map_err(unreachable)?;
        headers
            .set("Content-Type", "application/json")
            .map_err(unreachable)?;
        options.set_method("POST");
        options.set_headers(&headers);
        options.set_body(&JsValue::from_str(&body.to_string()));
    }
    let url = format!("{}/api/ssh{}", dom::api_origin(), path);
    let request = web_sys::Request::new_with_str_and_init(&url, &options).map_err(unreachable)?;
    let answer = JsFuture::from(dom::window().fetch_with_request(&request)).await;
    let answer: web_sys::Response = answer.map_err(unreachable)?.unchecked_into();
    let text = JsFuture::from(answer.text().map_err(unreachable)?).await;
    let text = text.map_err(unreachable)?.as_string().unwrap_or_default();
    if answer.ok() {
        return Ok(text);
    }
    Err(field(&text, "error").unwrap_or_else(|| format!("Error {}", answer.status())))
}

fn field(json: &str, name: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_str(json).ok()?;
    Some(json.get(name)?.as_str()?.to_string())
}

/// `None` if the speaker doesn't answer, or runs firmware without this.
async fn status() -> Option<Status> {
    serde_json::from_str(&call("", None, LIMIT).await.ok()?).ok()
}

async fn progress(id: &str) -> Option<Progress> {
    let answer = call(
        "/progress",
        Some(serde_json::json!({ "id": id })),
        PROGRESS_LIMIT,
    )
    .await;
    serde_json::from_str(&answer.ok()?).ok()
}

async fn sleep(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        dom::set_timeout(
            move || {
                let _ = resolve.call0(&JsValue::NULL);
            },
            ms,
        );
    });
    let _ = JsFuture::from(promise).await;
}

/// A password like `k7wm-3xpa-9dtr-hq2e`: 16 random characters, about 79 bits.
fn random_password() -> Option<String> {
    let crypto = dom::window().crypto().ok()?;
    let mut password = String::new();
    let mut count = 0;
    while count < 16 {
        let mut byte = [0u8; 1];
        crypto.get_random_values_with_u8_array(&mut byte).ok()?;
        // Skip the last few values, or some characters would come up more often.
        let Some(c) = easy_char(byte[0]) else {
            continue;
        };
        if count > 0 && count % 4 == 0 {
            password.push('-');
        }
        password.push(c);
        count += 1;
    }
    Some(password)
}

fn easy_char(byte: u8) -> Option<char> {
    let n = EASY_CHARS.len();
    let byte = usize::from(byte);
    (byte < 256 / n * n).then(|| EASY_CHARS[byte % n] as char)
}

// ── Parts of the page ──

/// A message under the buttons. Read out by screen readers when it changes.
fn message_line() -> Element {
    let line = dom::el("div", "text-sm mt-12", None);
    dom::set_attr(&line, "role", "status");
    dom::set_attr(&line, "aria-live", "assertive");
    dom::set_style(&line, "line-height", "1.5");
    line
}

fn say(line: &Element, color: &str, text: &str) {
    // Unchanged text isn't written again, so it isn't read out every second.
    if line.text_content().as_deref() != Some(text) {
        dom::set_text(line, text);
    }
    dom::set_style(line, "color", color);
}

fn disable(buttons: &[Element], off: bool) {
    for button in buttons {
        if off {
            dom::set_attr(button, "disabled", "true");
        } else {
            let _ = button.remove_attribute("disabled");
        }
    }
}

/// Send a request and guide the owner through the button press. `done` runs if it worked.
async fn confirm_with_button(
    path: &str,
    body: serde_json::Value,
    line: &Element,
    buttons: &[Element],
    done: impl FnOnce(),
) {
    disable(buttons, true);
    say(line, "var(--text)", "\u{2026}");
    let asked = js_sys::Date::now();
    let id = match call(path, Some(body), LIMIT).await {
        Ok(answer) => field(&answer, "id").unwrap_or_default(),
        Err(why) => {
            say(line, "var(--red)", &why);
            disable(buttons, false);
            return;
        }
    };
    let result = follow(&id, line, asked).await;
    disable(buttons, false);
    match result {
        Ok(()) => done(),
        Err(why) => say(line, "var(--red)", &why),
    }
}

async fn follow(id: &str, line: &Element, asked: f64) -> Result<(), String> {
    let mut silent = 0;
    loop {
        // Whoever leaves the page can't see any more when to press.
        if !line.is_connected() {
            let _ = call("/cancel", Some(serde_json::json!({ "id": id })), LIMIT).await;
            return Err("Cancelled".into());
        }
        let progress = progress(id).await;
        let in_time = || (0.0..PRESS_LIMIT).contains(&(js_sys::Date::now() - asked));
        silent = if progress.is_some() { 0 } else { silent + 1 };
        match progress {
            Some(Progress::Waiting { seconds }) if seconds > TOO_LATE && in_time() => {
                say(line, "var(--accent)", "Hold the speaker's Bluetooth button");
            }
            Some(Progress::Waiting { .. }) => say(line, "var(--red)", "Too late, don't press"),
            Some(Progress::Working) => say(line, "var(--text)", "Saving\u{2026}"),
            Some(Progress::Done) => return Ok(()),
            Some(Progress::Failed { error }) => return Err(error),
            Some(Progress::Expired) => return Err("Timed out, nothing changed".into()),
            Some(Progress::Cancelled) => return Err("Cancelled".into()),
            Some(Progress::Unknown) => return Err("Request lost, don't press".into()),
            None if silent > 60 => return Err("Connection lost, check again later".into()),
            None => say(line, "var(--red)", "No connection, don't press"),
        }
        sleep(1000).await;
    }
}

/// The field for a new password with its buttons. `done` runs once it is set.
fn password_form(container: &Element, host_key: HostKey, done: impl Fn() + 'static) {
    let label = dom::el("label", "field", Some("New password"));
    let input = dom::create_el("input");
    // Readable on purpose: a typo would lock the owner out, and it is only shown here.
    for (name, value) in [
        ("type", "text"),
        ("autocomplete", "off"),
        ("autocapitalize", "none"),
        ("spellcheck", "false"),
        ("maxlength", "64"),
        ("placeholder", "10+ characters"),
    ] {
        dom::set_attr(&input, name, value);
    }
    dom::append(&label, &input);
    dom::append(container, &label);

    let row = dom::el("div", "flex gap-8 mt-12", None);
    dom::set_style(&row, "flex-wrap", "wrap");
    let set = dom::el("button", "btn btn-primary", Some("Set"));
    let suggest = dom::el("button", "btn", Some("Suggest"));
    dom::append(&row, &set);
    dom::append(&row, &suggest);
    dom::append(container, &row);
    let line = message_line();
    dom::append(container, &line);

    let input: web_sys::HtmlInputElement = input.unchecked_into();
    let (field, note) = (input.clone(), line.clone());
    dom::on_click(&suggest, move || match random_password() {
        Some(password) => {
            field.set_value(&password);
            say(&note, "var(--text)", "Save it now, it won't be shown again");
        }
        None => say(&note, "var(--red)", "Not supported by this browser"),
    });

    let done = Rc::new(done);
    let buttons = [set.clone(), suggest, input.clone().unchecked_into()];
    dom::on_click(&set, move || {
        let (input, line, buttons, done) =
            (input.clone(), line.clone(), buttons.clone(), done.clone());
        spawn_local(async move {
            let body = serde_json::json!({ "password": input.value() });
            confirm_with_button("/password", body, &line, &buttons, || {
                let text = match host_key {
                    HostKey::Own => "Saved",
                    // The new host key only counts from then on.
                    _ => "Saved. Restart before you log in",
                };
                say(&line, "var(--green)", text);
                done();
            })
            .await;
        });
    });
}

fn remove_button(container: &Element, done: impl Fn() + 'static) {
    let button = dom::el("button", "btn btn-danger mt-12", Some("Close SSH"));
    let line = message_line();
    dom::append(container, &button);
    dom::append(container, &line);
    let done = Rc::new(done);
    let buttons = [button.clone()];
    dom::on_click(&button, move || {
        let (line, buttons, done) = (line.clone(), buttons.clone(), done.clone());
        spawn_local(async move {
            confirm_with_button("/close", serde_json::json!({}), &line, &buttons, || {
                say(&line, "var(--green)", "Closed");
                done();
            })
            .await;
        });
    });
}

/// The state in one word, with a link to what it means.
fn show_access(value: &Element, access: Option<Access>) {
    let (text, color) = match access {
        Some(Access::Shared) => ("Default ", "var(--warning)"),
        Some(Access::Own) => ("Own ", ""),
        Some(Access::Closed) => ("Closed ", ""),
        None => ("Unknown ", ""),
    };
    dom::set_text(value, text);
    dom::set_style(value, "color", color);
    dom::append(value, &help());
}

/// A "?" that opens the documentation.
fn help() -> Element {
    let link = dom::el("a", "hint", Some("?"));
    dom::set_attr(&link, "href", DOCS);
    dom::set_attr(&link, "target", "_blank");
    dom::set_attr(&link, "rel", "noopener");
    dom::set_attr(&link, "aria-label", "SSH documentation");
    link
}

fn note(container: &Element, color: &str, text: &str) {
    let note = dom::el("div", "text-sm mt-8", Some(text));
    dom::set_style(&note, "color", color);
    dom::append(container, &note);
}

// ── What the pages use ──

/// The "SSH" card on the About page.
pub fn card(container: &Element) {
    let card = dom::el("div", "card mt-12", None);
    dom::append(&card, &dom::el("div", "card-title", Some("SSH")));
    let row = dom::el("div", "stat-row", None);
    dom::append(&row, &dom::el("span", "stat-label", Some("Password")));
    let value = dom::el("span", "stat-value", Some("\u{2026}"));
    dom::append(&row, &value);
    dom::append(&card, &row);
    crate::components::stat_row(&card, "User", "root");
    crate::components::stat_row(&card, "Port", "22");
    let body = dom::create_div();
    dom::append(&card, &body);
    dom::append(container, &card);

    spawn_local(async move {
        let status = status().await;
        show_access(&value, status.and_then(|s| s.access));
        let Some(status) = status else {
            return;
        };
        if status.waiting {
            note(
                &body,
                "var(--red)",
                "Being changed by someone. Not you? Don't press the button",
            );
        }
        if !status.can_change {
            note(&body, "var(--text-muted)", "Needs a full firmware update");
            return;
        }
        let form = dom::el("div", "mt-12", None);
        dom::append(&body, &form);
        let shown = value.clone();
        password_form(&form, status.host_key, move || {
            show_access(&shown, Some(Access::Own));
        });
        if status.access != Some(Access::Closed) {
            remove_button(&body, move || show_access(&value, Some(Access::Closed)));
        }
    });
}

/// A warning on the start page while the default password still works.
pub fn warning(container: &Element) {
    let place = dom::create_div();
    dom::append(container, &place);
    spawn_local(async move {
        let shared = |s: Status| s.access == Some(Access::Shared);
        if !status().await.is_some_and(shared) {
            return;
        }
        dom::set_class(&place, "card flex justify-between items-center");
        dom::set_style(&place, "border-left", "4px solid var(--warning)");
        dom::set_style(&place, "background", "var(--warning-soft)");
        dom::set_style(&place, "margin-bottom", "16px");
        let text = dom::el("span", "", Some("Default SSH password "));
        dom::append(&text, &help());
        dom::append(&place, &text);
        let button = dom::el("button", "btn btn-primary", Some("Change"));
        dom::on_click(&button, || {
            dom::window()
                .location()
                .set_hash("settings/system/about")
                .ok();
        });
        dom::append(&place, &button);
    });
}

/// What setup shows about SSH.
pub fn setup_form(container: &Element) {
    let place = dom::create_div();
    dom::append(container, &place);
    spawn_local(async move {
        match status().await {
            Some(status) if status.access == Some(Access::Own) => {
                note(&place, "var(--text-muted)", "Already set");
            }
            Some(status) if status.can_change => password_form(&place, status.host_key, || {}),
            _ => note(&place, "var(--text-muted)", "Not available right now"),
        }
    });
}

/// What a factory reset does to SSH, with the button that removes a password as well.
pub fn before_reset(container: &Element) {
    let place = dom::el("div", "text-center", None);
    dom::append(container, &place);
    spawn_local(async move {
        let Some(status) = status().await else {
            return;
        };
        match status.access {
            Some(Access::Own) => {
                note(&place, "var(--text-muted)", "Keeps the SSH password");
                if status.can_change {
                    remove_button(&place, || {});
                }
            }
            Some(Access::Shared) if status.can_change => {
                note(&place, "var(--text-muted)", "Closes SSH");
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_suggested_character_is_equally_likely() {
        let mut count = [0; 128];
        for c in (0..=255).filter_map(easy_char) {
            count[c as usize] += 1;
        }
        assert!(EASY_CHARS.iter().all(|c| count[usize::from(*c)] == 8));
    }

    #[test]
    fn reads_what_the_speaker_answers() {
        let is = |json: &str| serde_json::from_str::<Progress>(json).unwrap();
        assert!(matches!(
            is(r#"{"state":"waiting","seconds":59}"#),
            Progress::Waiting { seconds: 59 }
        ));
        assert!(matches!(is(r#"{"state":"done"}"#), Progress::Done));
        let status = r#"{"access":"shared","host_key":"next","waiting":false,"can_change":true}"#;
        let status: Status = serde_json::from_str(status).unwrap();
        assert!(status.access == Some(Access::Shared) && status.host_key == HostKey::Next);
    }
}
