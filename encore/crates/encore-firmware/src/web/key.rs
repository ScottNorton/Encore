//! `/api/voice/key` — ask for a new key for the voice assistant.
//!
//! Like the rest of the API this has no login. Asking changes nothing: the key is made once somebody
//! presses the button on the speaker. Then the page that has asked gets it, once, as the answer to its
//! own question. No other page, message or log ever has it. See [`crate::voice::key`].

use super::press::{asked, not_understood, refuse, refused, state, Answer, RequestBody, MAX_BODY};
use crate::press::Progress;
use crate::voice::key::KeyStore;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::{middleware, Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use tracing::warn;

pub fn router<S: Clone + Send + Sync + 'static>(keys: Arc<KeyStore>) -> Router<S> {
    Router::new()
        .route("/", post(ask))
        .route("/progress", post(progress))
        .route("/cancel", post(cancel))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::map_response(never_store))
        .with_state(keys)
}

async fn never_store(mut answer: Response) -> Response {
    let no_store = HeaderValue::from_static("no-store");
    answer.headers_mut().insert(header::CACHE_CONTROL, no_store);
    answer
}

/// Takes a body like the others, so that a web page can't send it without asking first.
#[derive(Deserialize)]
struct AskBody {}

type Body<T> = Result<Json<T>, JsonRejection>;

async fn ask(State(keys): State<Arc<KeyStore>>, body: Body<AskBody>) -> Answer {
    if body.is_err() {
        return not_understood();
    }
    match keys.ask() {
        Ok(Ok(id)) => asked(id),
        Ok(Err(refusal)) => refused(refusal),
        Err(e) => {
            warn!("Voice: could not ask for a key: {e:#}");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong")
        }
    }
}

async fn progress(State(keys): State<Arc<KeyStore>>, body: Body<RequestBody>) -> Answer {
    let Ok(Json(body)) = body else {
        return not_understood();
    };
    let progress = keys.progress(&body.id);
    let is_done = progress == Progress::Done;
    let mut answer = state(progress);
    if is_done {
        match keys.collect(&body.id) {
            Some(key) => answer["key"] = json!(key.text()),
            None => {
                answer = json!({ "state": "failed", "error": "The key was already shown. Make a new one" })
            }
        }
    }
    (StatusCode::OK, Json(answer))
}

async fn cancel(State(keys): State<Arc<KeyStore>>, body: Body<RequestBody>) -> Answer {
    let Ok(Json(body)) = body else {
        return not_understood();
    };
    keys.cancel(&body.id);
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::key::tests::{press, store};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn the_page_that_asked_gets_the_key_once_and_nobody_may_store_it() {
        let keys = store("web");
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = door.local_addr().unwrap();
        let app: Router = Router::new().nest("/key", router(keys.clone()));
        tokio::spawn(async move { axum::serve(door, app).await });
        let post = async |path: &str, body: &str| {
            let mut stream = TcpStream::connect(at).await.unwrap();
            let request = format!(
                "POST /key{path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.unwrap();
            let (head, body) = answer.split_once("\r\n\r\n").unwrap();
            assert!(head.contains("cache-control: no-store"), "{head}");
            serde_json::from_str::<serde_json::Value>(body).unwrap()
        };
        assert!(post("", "").await["error"].is_string());
        let id = post("", "{}").await["id"].clone();
        assert_eq!(post("", "{}").await["busy"], true);
        let mine = json!({ "id": id }).to_string();
        assert_eq!(post("/progress", &mine).await["state"], "waiting");
        press(&keys);
        while keys.progress(id.as_str().unwrap()) != Progress::Done {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let other = post("/progress", r#"{"id":"other"}"#).await;
        assert!(other["state"] == "unknown" && other["key"].is_null());
        let key = keys.follow().borrow().as_ref().unwrap().text();
        assert_eq!(post("/progress", &mine).await["key"], key);
        let again = post("/progress", &mine).await;
        assert!(again["state"] == "failed" && again["key"].is_null());
    }
}
