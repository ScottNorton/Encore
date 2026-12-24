//! What pages get to know about a request that waits for the button on the speaker. It is the same,
//! whatever is to be confirmed. Nothing here ever repeats what was sent.

use crate::press::{Id, Progress, Refusal, WAIT};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

pub type Answer = (StatusCode, Json<Value>);

/// Far more than any request here needs.
pub const MAX_BODY: usize = 4096;

/// The id goes in the body, so that it doesn't end up in logs or a browser's history.
#[derive(Deserialize)]
pub struct RequestBody {
    pub id: String,
}

/// The speaker waits for the button now.
pub fn asked(id: Id) -> Answer {
    (
        StatusCode::ACCEPTED,
        Json(json!({ "id": id, "seconds": WAIT.as_secs() })),
    )
}

pub fn refused(refusal: Refusal) -> Answer {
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

pub fn state(progress: Progress) -> Value {
    match progress {
        Progress::Waiting { seconds } => json!({ "state": "waiting", "seconds": seconds }),
        Progress::Working => json!({ "state": "working" }),
        Progress::Done => json!({ "state": "done" }),
        Progress::Failed(why) => json!({ "state": "failed", "error": why }),
        Progress::Expired => json!({ "state": "expired" }),
        Progress::Cancelled => json!({ "state": "cancelled" }),
        Progress::Unknown => json!({ "state": "unknown" }),
    }
}

pub fn refuse(status: StatusCode, why: &str) -> Answer {
    (status, Json(json!({ "error": why })))
}

/// The reason for a rejection could quote the password, so it is left out.
pub fn not_understood() -> Answer {
    refuse(StatusCode::BAD_REQUEST, "Invalid request")
}
