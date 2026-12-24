//! Asking the speaker for something that somebody has to confirm there with the button.
//!
//! The speaker only does it after a long press of its Bluetooth button. So these pages have to tell
//! the owner reliably when to press and when not to. "Press now" is only shown while the speaker
//! itself keeps confirming that it is waiting for this page's request.

use crate::dom;
use serde::Deserialize;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;
use web_sys::Element;

const UNREACHABLE: &str = "No answer from the speaker";
/// Stop asking for the press this many seconds before the speaker stops waiting.
const TOO_LATE: u64 = 5;
/// How long an answer may take. While the page waits for one, it still shows the last state,
/// so this has to be short when that state is "press now".
const PROGRESS_LIMIT: i32 = 2_000;
pub const LIMIT: i32 = 10_000;
/// "Press now" is never shown for longer than this, whatever the speaker says. It waits 60
/// seconds, counted from later than this.
const PRESS_LIMIT: f64 = 55_000.0;

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum Progress {
    Waiting {
        seconds: u64,
    },
    Working,
    Done {
        /// If that was what the page has asked for. It comes only once.
        key: Option<String>,
    },
    Failed {
        error: String,
    },
    Expired,
    Cancelled,
    Unknown,
}

/// `api` is where requests of this kind go, such as "/api/ssh".
pub async fn call(
    api: &str,
    path: &str,
    body: Option<serde_json::Value>,
    limit: i32,
) -> Result<String, String> {
    let method = if body.is_some() { "POST" } else { "GET" };
    let path = format!("{api}{path}");
    let answer = crate::link::request_within(limit, method, &path, body.map(|b| b.to_string()))
        .await
        .map_err(|_| UNREACHABLE.to_string())?;
    if answer.ok() {
        return Ok(answer.body);
    }
    Err(field(&answer.body, "error").unwrap_or_else(|| format!("Error {}", answer.status)))
}

fn field(json: &str, name: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_str(json).ok()?;
    Some(json.get(name)?.as_str()?.to_string())
}

async fn progress(api: &str, id: &str) -> Option<Progress> {
    let answer = call(
        api,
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

/// A message under the buttons. Read out by screen readers when it changes.
pub fn message_line() -> Element {
    let line = dom::el("div", "text-sm mt-12", None);
    dom::set_attr(&line, "role", "status");
    dom::set_attr(&line, "aria-live", "assertive");
    dom::set_style(&line, "line-height", "1.5");
    line
}

pub fn say(line: &Element, color: &str, text: &str) {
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

/// What somebody has to confirm.
pub struct Wish {
    /// Where the request goes, such as "/api/ssh",
    pub api: &'static str,
    pub path: &'static str,
    pub body: serde_json::Value,
    /// and what it is about, such as "to make a new key". Whoever presses the button has to know.
    pub why: String,
}

/// Send a request and guide the owner through the button press. `done` runs if it worked, and gets
/// the new key if it was about one.
pub async fn confirm_with_button(
    wish: Wish,
    line: &Element,
    buttons: &[Element],
    done: impl FnOnce(Option<String>),
) {
    disable(buttons, true);
    say(line, "var(--text)", "\u{2026}");
    let asked = js_sys::Date::now();
    let api = wish.api;
    let id = match call(api, wish.path, Some(wish.body), LIMIT).await {
        Ok(answer) => field(&answer, "id").unwrap_or_default(),
        Err(why) => {
            say(line, "var(--red)", &why);
            disable(buttons, false);
            return;
        }
    };
    let result = follow(api, &id, &wish.why, line, asked).await;
    disable(buttons, false);
    match result {
        Ok(key) => done(key),
        Err(why) => say(line, "var(--red)", &why),
    }
}

async fn follow(
    api: &str,
    id: &str,
    why: &str,
    line: &Element,
    asked: f64,
) -> Result<Option<String>, String> {
    let hold = format!("Hold the speaker's Bluetooth button {why}");
    let mut silent = 0;
    loop {
        // Whoever leaves the page can't see any more when to press.
        if !line.is_connected() {
            let _ = call(api, "/cancel", Some(serde_json::json!({ "id": id })), LIMIT).await;
            return Err("Cancelled".into());
        }
        let progress = progress(api, id).await;
        let in_time = || (0.0..PRESS_LIMIT).contains(&(js_sys::Date::now() - asked));
        silent = if progress.is_some() { 0 } else { silent + 1 };
        match progress {
            Some(Progress::Waiting { seconds }) if seconds > TOO_LATE && in_time() => {
                say(line, "var(--accent)", &hold);
            }
            Some(Progress::Waiting { .. }) => say(line, "var(--red)", "Too late, don't press"),
            Some(Progress::Working) => say(line, "var(--text)", "Saving\u{2026}"),
            Some(Progress::Done { key }) => return Ok(key),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_speaker_answers() {
        let is = |json: &str| serde_json::from_str::<Progress>(json).unwrap();
        assert!(matches!(
            is(r#"{"state":"waiting","seconds":59}"#),
            Progress::Waiting { seconds: 59 }
        ));
        let done = is(r#"{"state":"done"}"#);
        assert!(matches!(done, Progress::Done { key: None }));
        let done = is(r#"{"state":"done","key":"abc="}"#);
        assert!(matches!(done, Progress::Done { key: Some(key) } if key == "abc="));
    }
}
