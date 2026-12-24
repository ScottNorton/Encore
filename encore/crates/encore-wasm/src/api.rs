//! Requests to the speaker that need an answer. Everything else goes over the WebSocket.

const UNREACHABLE: &str = "The speaker didn't answer. Is it still on the network?";

/// Sends a request. If the speaker refuses, the error is its own explanation.
pub async fn send(method: &str, path: &str, json: Option<String>) -> Result<(), String> {
    let answer = crate::link::request(method, path, json)
        .await
        .map_err(|_| UNREACHABLE.to_string())?;
    if answer.ok() {
        return Ok(());
    }
    Err(explanation(&answer.body)
        .unwrap_or_else(|| format!("The speaker answered {}", answer.status)))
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
