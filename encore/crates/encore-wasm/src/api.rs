//! Requests to the speaker that need an answer. Everything else goes over the WebSocket.

use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

const UNREACHABLE: &str = "The speaker didn't answer. Is it still on the network?";

/// Sends a request. If the speaker refuses, the error is its own explanation.
pub async fn send(method: &str, path: &str, json: Option<String>) -> Result<(), String> {
    let unreachable = |_: JsValue| UNREACHABLE.to_string();
    let options = web_sys::RequestInit::new();
    options.set_method(method);
    if let Some(json) = &json {
        let headers = web_sys::Headers::new().map_err(unreachable)?;
        headers
            .set("Content-Type", "application/json")
            .map_err(unreachable)?;
        options.set_headers(&headers);
        options.set_body(&JsValue::from_str(json));
    }
    let url = format!("{}{}", crate::dom::api_origin(), path);
    let request = web_sys::Request::new_with_str_and_init(&url, &options).map_err(unreachable)?;
    let answer = JsFuture::from(crate::dom::window().fetch_with_request(&request)).await;
    let answer: web_sys::Response = answer.map_err(unreachable)?.unchecked_into();
    if answer.ok() {
        return Ok(());
    }
    let text = JsFuture::from(answer.text().map_err(unreachable)?).await;
    let text = text.ok().and_then(|t| t.as_string()).unwrap_or_default();
    Err(explanation(&text).unwrap_or_else(|| format!("The speaker answered {}", answer.status())))
}

/// What the speaker says is wrong, from its JSON answer.
fn explanation(answer: &str) -> Option<String> {
    let answer: serde_json::Value = serde_json::from_str(answer).ok()?;
    Some(answer.get("error")?.as_str()?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speakers_own_words_are_used() {
        let is = |answer, words: Option<&str>| assert_eq!(explanation(answer).as_deref(), words);
        is(r#"{"error":"Try again"}"#, Some("Try again"));
        is(r#"{"status":"ok"}"#, None);
        is("<html>", None);
    }
}
