//! `/api/voice` — ask for what somebody has to confirm at the speaker: a new key for the voice
//! assistant, or the address that may listen without one.
//!
//! Like the rest of the API this has no login. Asking changes nothing: it is done once somebody
//! presses the button on the speaker. Then the page that has asked for a key gets it, once, as the
//! answer to its own question. No other page, message or log ever has it. See
//! [`crate::voice::access`].

use super::press::{asked, not_understood, refuse, refused, state, Answer, RequestBody, MAX_BODY};
use crate::press::Progress;
use crate::voice::access::{Access, Wish};
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::{middleware, Json, Router};
use encore_common::config::parse_client_ip;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use tracing::warn;

pub fn router<S: Clone + Send + Sync + 'static>(access: Arc<Access>) -> Router<S> {
    Router::new()
        .route("/key", post(ask_for_key))
        .route("/key/progress", post(key_progress))
        .route("/key/cancel", post(cancel))
        .route("/address", post(ask_for_address))
        .route("/address/progress", post(address_progress))
        .route("/address/cancel", post(cancel))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::map_response(never_store))
        .with_state(access)
}

async fn never_store(mut answer: Response) -> Response {
    let no_store = HeaderValue::from_static("no-store");
    answer.headers_mut().insert(header::CACHE_CONTROL, no_store);
    answer
}

/// Takes a body like the others, so that a web page can't send it without asking first.
#[derive(Deserialize)]
struct KeyBody {}

/// The address that the page shows. What the settings say may be something else by now.
#[derive(Deserialize)]
struct AddressBody {
    address: String,
}

type Body<T> = Result<Json<T>, JsonRejection>;

async fn ask_for_key(State(access): State<Arc<Access>>, body: Body<KeyBody>) -> Answer {
    match body {
        Ok(_) => ask(&access, Wish::NewKey),
        Err(_) => not_understood(),
    }
}

async fn ask_for_address(State(access): State<Arc<Access>>, body: Body<AddressBody>) -> Answer {
    let address = body.ok().and_then(|body| parse_client_ip(&body.address));
    match address {
        Some(address) => ask(&access, Wish::Address(address)),
        None => not_understood(),
    }
}

fn ask(access: &Arc<Access>, wish: Wish) -> Answer {
    match access.ask(wish) {
        Ok(Ok(id)) => asked(id),
        Ok(Err(refusal)) => refused(refusal),
        Err(e) => {
            warn!("Voice: could not ask to {wish}: {e:#}");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong")
        }
    }
}

async fn key_progress(State(access): State<Arc<Access>>, body: Body<RequestBody>) -> Answer {
    let Ok(Json(body)) = body else {
        return not_understood();
    };
    let progress = access.progress(&body.id);
    let is_done = progress == Progress::Done;
    let mut answer = state(progress);
    if is_done {
        match access.collect(&body.id) {
            Some(key) => answer["key"] = json!(key.text()),
            None => {
                answer = json!({ "state": "failed", "error": "The key was already shown. Make a new one" })
            }
        }
    }
    (StatusCode::OK, Json(answer))
}

async fn address_progress(State(access): State<Arc<Access>>, body: Body<RequestBody>) -> Answer {
    let Ok(Json(body)) = body else {
        return not_understood();
    };
    (StatusCode::OK, Json(state(access.progress(&body.id))))
}

async fn cancel(State(access): State<Arc<Access>>, body: Body<RequestBody>) -> Answer {
    let Ok(Json(body)) = body else {
        return not_understood();
    };
    access.cancel(&body.id);
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::access::tests::{done, press, store, HOME};
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn serve(access: &Arc<Access>) -> SocketAddr {
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = door.local_addr().unwrap();
        let app: Router = router(access.clone());
        tokio::spawn(async move { axum::serve(door, app).await });
        at
    }

    async fn post(at: SocketAddr, path: &str, body: &str) -> serde_json::Value {
        let mut stream = TcpStream::connect(at).await.unwrap();
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("cache-control: no-store"), "{head}");
        serde_json::from_str(body).unwrap()
    }

    #[tokio::test]
    async fn the_page_that_asked_gets_the_key_once_and_nobody_may_store_it() {
        let access = store("web-key");
        let at = serve(&access).await;
        assert!(post(at, "/key", "").await["error"].is_string());
        let id = post(at, "/key", "{}").await["id"].clone();
        assert_eq!(post(at, "/key", "{}").await["busy"], true);
        let mine = json!({ "id": id }).to_string();
        assert_eq!(post(at, "/key/progress", &mine).await["state"], "waiting");
        press(&access);
        done(&access, id.as_str().unwrap()).await;
        let other = post(at, "/key/progress", r#"{"id":"other"}"#).await;
        assert!(other["state"] == "unknown" && other["key"].is_null());
        let key = access.follow().borrow().key.as_ref().unwrap().text();
        assert_eq!(post(at, "/key/progress", &mine).await["key"], key);
        let again = post(at, "/key/progress", &mine).await;
        assert!(again["state"] == "failed" && again["key"].is_null());
    }

    #[tokio::test]
    async fn an_address_waits_for_the_button_too() {
        let access = store("web-address");
        let at = serve(&access).await;
        for bad in ["", "{}", r#"{"address":""}"#, r#"{"address":"0.0.0.0"}"#] {
            let answer = post(at, "/address", bad).await;
            assert_eq!(answer["error"], "Invalid request", "{bad}");
        }
        let id = post(at, "/address", r#"{"address":"192.168.1.10"}"#).await["id"].clone();
        let other = post(at, "/address/cancel", r#"{"id":"other"}"#).await;
        assert_eq!(other["status"], "ok", "it doesn't say whether there is one");
        let mine = json!({ "id": id }).to_string();
        let waiting = post(at, "/address/progress", &mine).await;
        assert_eq!(waiting["state"], "waiting");
        assert_eq!(access.follow().borrow().address, None);
        press(&access);
        done(&access, id.as_str().unwrap()).await;
        assert_eq!(post(at, "/address/progress", &mine).await["state"], "done");
        assert_eq!(access.follow().borrow().address, Some(HOME));
    }

    #[tokio::test]
    async fn the_page_can_take_it_back() {
        let access = store("web-cancel");
        let at = serve(&access).await;
        let id = post(at, "/address", r#"{"address":"192.168.1.10"}"#).await["id"].clone();
        let mine = json!({ "id": id }).to_string();
        post(at, "/address/cancel", &mine).await;
        let state = post(at, "/address/progress", &mine).await;
        assert_eq!(state["state"], "cancelled");
        assert_eq!(access.follow().borrow().address, None);
    }
}
