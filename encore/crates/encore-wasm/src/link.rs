//! Every request to the speaker. Only the live messages take another way (`ws`).
//!
//! In a browser this is `fetch`. In the desktop and phone app it is a command to the app, which
//! makes the connection and checks the speaker's certificate (`encore-app/src/speaker.rs`). A
//! `fetch` of its own can't work there: the webview doesn't trust the speaker.

pub mod socket;

use crate::dom;
use base64::{engine::general_purpose::STANDARD, Engine};
use encore_common::app_link::{Answer, LinkError};
use js_sys::{Function, Object, Reflect};
use serde_json::{json, Value};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortController, Blob, Headers, Request, RequestInit, Response, XmlHttpRequest};

const UNREACHABLE: &str = "could not reach the speaker";
/// How much of a file the app gets at a time.
const PIECE: f64 = 512.0 * 1024.0;

/// Longer than a Wi-Fi scan takes.
const LIMIT_MS: i32 = 60_000;

/// Sends a request, with JSON if there is any. The error is only for when no answer comes.
pub async fn request(method: &str, path: &str, json: Option<String>) -> Result<Answer, String> {
    request_within(LIMIT_MS, method, path, json).await
}

/// The same with a time limit of its own. When it is over, the request is called off, so it
/// can't arrive later.
pub async fn request_within(
    limit_ms: i32,
    method: &str,
    path: &str,
    json: Option<String>,
) -> Result<Answer, String> {
    if dom::has_tauri() {
        let args = json!({
            "host": host(), "method": method, "path": path, "json": json, "limitMs": limit_ms,
        });
        return answer(invoke("speaker_request", &to_js(&args)).await);
    }
    fetch(limit_ms, method, path, json)
        .await
        .map_err(|_| UNREACHABLE.to_string())
}

/// The text of a page that has to be there.
pub async fn get(path: &str) -> Result<String, String> {
    let answer = request("GET", path, None).await?;
    if answer.ok() {
        Ok(answer.body)
    } else {
        Err(format!("HTTP {}", answer.status))
    }
}

/// An address to load a picture of the speaker's from, given its path there.
pub async fn picture(path: &str) -> Option<String> {
    if !dom::has_tauri() {
        return Some(format!("{}{path}", origin()));
    }
    let args = json!({ "host": host(), "path": path });
    let picture = invoke("speaker_picture", &to_js(&args)).await;
    picture.ok()?.as_string()
}

/// Sends a file, and reports how many bytes of it are gone.
pub async fn upload(
    path: &str,
    file: &Blob,
    progress: impl Fn(f64) + 'static,
) -> Result<Answer, String> {
    if dom::has_tauri() {
        upload_through_app(path, file, progress).await
    } else {
        upload_from_browser(path, file, progress).await
    }
}

// ── In a browser ──

/// The dashboard's own address, or the speaker that was chosen on the connect page.
fn origin() -> String {
    match dom::get_local("encore_speaker_host") {
        Some(host) => format!("https://{host}"),
        None => dom::window().location().origin().unwrap_or_default(),
    }
}

async fn fetch(
    limit_ms: i32,
    method: &str,
    path: &str,
    json: Option<String>,
) -> Result<Answer, JsValue> {
    let options = RequestInit::new();
    let abort = AbortController::new()?;
    options.set_signal(Some(&abort.signal()));
    // Once the answer is there, this does nothing.
    dom::set_timeout(move || abort.abort(), limit_ms);
    options.set_method(method);
    if let Some(json) = json {
        let headers = Headers::new()?;
        headers.set("Content-Type", "application/json")?;
        options.set_headers(&headers);
        options.set_body(&JsValue::from_str(&json));
    }
    let request = Request::new_with_str_and_init(&format!("{}{path}", origin()), &options)?;
    let response = JsFuture::from(dom::window().fetch_with_request(&request)).await?;
    let response: Response = response.unchecked_into();
    let body = JsFuture::from(response.text()?).await?;
    Ok(Answer {
        status: response.status(),
        body: body.as_string().unwrap_or_default(),
    })
}

/// `fetch` can't tell how far it is, so this is the older way.
async fn upload_from_browser(
    path: &str,
    file: &Blob,
    progress: impl Fn(f64) + 'static,
) -> Result<Answer, String> {
    let failed = |_: JsValue| UNREACHABLE.to_string();
    let xhr = XmlHttpRequest::new().map_err(failed)?;
    xhr.open_with_async("POST", &format!("{}{path}", origin()), true)
        .map_err(failed)?;

    let on_progress = Closure::<dyn FnMut(_)>::new(move |e: web_sys::ProgressEvent| {
        progress(e.loaded());
    });
    let target = xhr.upload().map_err(failed)?;
    target.set_onprogress(Some(on_progress.as_ref().unchecked_ref()));

    // The browser reads the file from disk as it goes.
    xhr.send_with_opt_blob(Some(file)).map_err(failed)?;
    let ended = js_sys::Promise::new(&mut |resolve, _| {
        // After success, failure and abort alike.
        xhr.set_onloadend(Some(&resolve));
    });
    JsFuture::from(ended).await.map_err(failed)?;
    match xhr.status().unwrap_or(0) {
        0 => Err(UNREACHABLE.to_string()),
        status => Ok(Answer {
            status,
            body: xhr.response_text().ok().flatten().unwrap_or_default(),
        }),
    }
}

// ── In the app ──

/// The speaker the app is to talk to.
fn host() -> String {
    crate::state::with(|s| s.speaker_host.clone())
        .or_else(|| dom::get_local("encore_speaker_host"))
        .unwrap_or_default()
}

/// Calls one of the app's commands.
pub async fn invoke(command: &str, args: &JsValue) -> Result<JsValue, LinkError> {
    let call = || -> Result<js_sys::Promise, JsValue> {
        let core = tauri_core()?;
        let invoke: Function = Reflect::get(&core, &"invoke".into())?.dyn_into()?;
        invoke.call2(&core, &command.into(), args)?.dyn_into()
    };
    let result = match call() {
        Ok(promise) => JsFuture::from(promise).await,
        Err(e) => Err(e),
    };
    result.map_err(|e| {
        from_js(&e).unwrap_or_else(|| LinkError::Unreachable {
            detail: format!("{e:?}"),
        })
    })
}

/// The part of Tauri's script that the dashboard uses.
pub fn tauri_core() -> Result<JsValue, JsValue> {
    let tauri = Reflect::get(dom::window().as_ref(), &"__TAURI__".into())?;
    Reflect::get(&tauri, &"core".into())
}

pub fn to_js(value: &Value) -> JsValue {
    js_sys::JSON::parse(&value.to_string()).unwrap_or_else(|_| Object::new().into())
}

pub fn from_js<T: serde::de::DeserializeOwned>(value: &JsValue) -> Option<T> {
    let text = js_sys::JSON::stringify(value).ok()?.as_string()?;
    serde_json::from_str(&text).ok()
}

fn answer(result: Result<JsValue, LinkError>) -> Result<Answer, String> {
    let value = result.map_err(|e| e.to_string())?;
    from_js(&value).ok_or_else(|| UNREACHABLE.to_string())
}

async fn upload_through_app(
    path: &str,
    file: &Blob,
    progress: impl Fn(f64),
) -> Result<Answer, String> {
    let size = file.size();
    let args = json!({ "host": host(), "path": path, "size": size as u64 });
    let id = invoke("speaker_upload_start", &to_js(&args)).await;
    let id = id.map_err(|e| e.to_string())?.as_f64().unwrap_or_default() as u32;

    let mut sent = 0.0;
    while sent < size {
        let end = (sent + PIECE).min(size);
        // A file that can't be read any more ends the upload early, and with it the
        // connection, so the speaker drops what it has.
        let Some(piece) = read(file, sent, end).await else {
            break;
        };
        let args = json!({ "id": id, "piece": STANDARD.encode(piece) });
        match invoke("speaker_upload_piece", &to_js(&args)).await {
            Ok(taken) if taken.is_truthy() => {}
            _ => break,
        }
        sent = end;
        progress(sent);
    }
    let args = json!({ "id": id });
    answer(invoke("speaker_upload_finish", &to_js(&args)).await)
}

async fn read(file: &Blob, from: f64, to: f64) -> Option<Vec<u8>> {
    let piece = file.slice_with_f64_and_f64(from, to).ok()?;
    let buffer = JsFuture::from(piece.array_buffer()).await.ok()?;
    Some(js_sys::Uint8Array::new(&buffer).to_vec())
}
