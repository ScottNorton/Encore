//! `/api/ssh` — see who can log in over SSH, and ask to change it.
//!
//! Like the rest of the API this has no login. Asking changes nothing: the change is made
//! once somebody presses the button on the speaker. Nothing here returns a password or its
//! hash, and errors never repeat what was sent.

use crate::ssh::press::{Progress, Refusal, WAIT};
use crate::ssh::{self, shadow::Password, Change};
use axum::extract::rejection::JsonRejection;
use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;

type Answer = (StatusCode, Json<Value>);

/// Far more than any request here needs.
const MAX_BODY: usize = 4096;

pub fn router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/", get(status))
        .route("/password", post(set_password))
        .route("/close", post(close))
        .route("/progress", post(progress))
        .route("/cancel", post(cancel))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

/// Not `Debug`, because it contains the password.
#[derive(Deserialize)]
struct PasswordBody {
    password: String,
}

/// The id goes in the body, so that it doesn't end up in logs or a browser's history.
#[derive(Deserialize)]
struct RequestBody {
    id: String,
}

/// Takes a body like the others, so that a web page can't send it without asking first.
#[derive(Deserialize)]
struct CloseBody {}

async fn status() -> Result<Json<ssh::Status>, StatusCode> {
    tokio::task::spawn_blocking(|| Json(ssh::status()))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn set_password(body: Result<Json<PasswordBody>, JsonRejection>) -> Answer {
    let Ok(Json(body)) = body else {
        return not_understood();
    };
    match Password::new(&body.password) {
        Ok(password) => ask(Change::SetPassword(password)).await,
        Err(why) => refuse(StatusCode::BAD_REQUEST, why),
    }
}

async fn close(body: Result<Json<CloseBody>, JsonRejection>) -> Answer {
    match body {
        Ok(_) => ask(Change::Close).await,
        Err(_) => not_understood(),
    }
}

async fn ask(change: Change) -> Answer {
    if !ssh::status().can_change {
        return refuse(StatusCode::CONFLICT, "Needs a full firmware update");
    }
    match ssh::request(change).await {
        Ok(Ok(id)) => (
            StatusCode::ACCEPTED,
            Json(json!({ "id": id, "seconds": WAIT.as_secs() })),
        ),
        Ok(Err(refusal)) => refused(refusal),
        Err(e) => {
            warn!("SSH: request failed: {e:#}");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong")
        }
    }
}

fn refused(refusal: Refusal) -> Answer {
    let (status, why) = match refusal {
        Refusal::Busy => (
            StatusCode::CONFLICT,
            "Being changed by someone else, don't press the button".to_string(),
        ),
        Refusal::TooSoon { seconds } => (
            StatusCode::TOO_MANY_REQUESTS,
            format!("Try again in {seconds} seconds"),
        ),
        Refusal::NoButton => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Buttons don't respond, restart the speaker".to_string(),
        ),
        Refusal::HardwareTools => (
            StatusCode::CONFLICT,
            "Debug tools were used, restart the speaker first".to_string(),
        ),
    };
    let busy = refusal == Refusal::Busy;
    (status, Json(json!({ "error": why, "busy": busy })))
}

async fn progress(body: Result<Json<RequestBody>, JsonRejection>) -> Answer {
    let Ok(Json(body)) = body else {
        return not_understood();
    };
    let answer = match ssh::progress(&body.id) {
        Progress::Waiting { seconds } => json!({ "state": "waiting", "seconds": seconds }),
        Progress::Working => json!({ "state": "working" }),
        Progress::Done => json!({ "state": "done" }),
        Progress::Failed(why) => json!({ "state": "failed", "error": why }),
        Progress::Expired => json!({ "state": "expired" }),
        Progress::Cancelled => json!({ "state": "cancelled" }),
        Progress::Unknown => json!({ "state": "unknown" }),
    };
    (StatusCode::OK, Json(answer))
}

async fn cancel(body: Result<Json<RequestBody>, JsonRejection>) -> Answer {
    let Ok(Json(body)) = body else {
        return not_understood();
    };
    ssh::cancel(&body.id);
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

fn refuse(status: StatusCode, why: &str) -> Answer {
    (status, Json(json!({ "error": why })))
}

/// The reason for a rejection could quote the password, so it is left out.
fn not_understood() -> Answer {
    refuse(StatusCode::BAD_REQUEST, "Invalid request")
}
