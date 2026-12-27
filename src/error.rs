use axum::Json;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::db;

/// These never leave the server: `into_response` calls them busy.
const CLASH: &str = "clash";
const UNAVAILABLE: &str = "unavailable";

/// The type of the one page that this server has.
pub const PAGE: &str = "text/html; charset=utf-8";

/// An error the client can act on. `code` is stable; the client translates it.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub detail: Value,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str) -> Self {
        Self {
            status,
            code,
            detail: Value::Null,
        }
    }

    pub fn with(mut self, detail: Value) -> Self {
        self.detail = detail;
        self
    }

    pub fn invalid(code: &'static str) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code)
    }

    pub fn conflict(code: &'static str) -> Self {
        Self::new(StatusCode::CONFLICT, code)
    }

    /// Something changed before it could be locked. The voucher is tried again from the start.
    pub fn changed_meanwhile() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, CLASH)
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found")
    }

    pub fn forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden")
    }

    /// The person lacks a right that the owner can give them.
    pub fn missing_right(right: &'static str) -> Self {
        Self::forbidden().with(json!({ "right": right }))
    }

    pub fn unknown_product(id: i64) -> Self {
        Self::invalid("unknown_reference").with(json!({ "product_id": id }))
    }

    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized")
    }

    /// Too much to do at once, or no database for a moment. Sending it again is safe.
    pub fn busy() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "busy")
    }

    /// The database is not there. Nothing was saved.
    pub fn is_unavailable(&self) -> bool {
        self.code == UNAVAILABLE
    }

    /// Says nothing about any voucher, only that the request has to be sent again.
    pub fn is_try_again(&self) -> bool {
        self.status == StatusCode::SERVICE_UNAVAILABLE
    }

    /// The work got in the way of another voucher, and trying it again can succeed.
    pub fn is_clash(&self) -> bool {
        self.code == CLASH
    }

    /// The voucher may be saved or not. Sending it again with the same key tells.
    pub fn outcome_unknown(context: impl std::fmt::Display) -> Self {
        eprintln!("no answer to a commit: {context}");
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "outcome_unknown")
    }

    pub fn internal(context: impl std::fmt::Display) -> Self {
        eprintln!("internal error: {context}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal")
    }
}

impl From<db::Error> for ApiError {
    fn from(error: db::Error) -> Self {
        if let Some(field) = error.repeated_field() {
            Self::conflict("already_exists").with(json!({ "field": field }))
        } else if error.is_other_side() {
            Self::conflict("other_side")
        } else if error.is_missing_reference() {
            Self::invalid("unknown_reference")
        } else if error.is_clash() {
            Self::new(StatusCode::SERVICE_UNAVAILABLE, CLASH)
        } else if error.is_bad_text() {
            Self::invalid("invalid_text")
        } else if error.is_unavailable() {
            eprintln!("the database is not available: {error}");
            Self::new(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE)
        } else {
            Self::internal(error)
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = match self.code {
            CLASH | UNAVAILABLE => "busy",
            code => code,
        };
        let body = Json(json!({ "error": code, "detail": self.detail }));
        match self.status {
            StatusCode::SERVICE_UNAVAILABLE => {
                (self.status, [(RETRY_AFTER, "1")], body).into_response()
            }
            _ => (self.status, body).into_response(),
        }
    }
}

/// Gives errors raised before any handler ran, such as broken JSON, the same shape.
pub async fn always_json(response: Response) -> Response {
    let status = response.status();
    let ours = response
        .headers()
        .get(CONTENT_TYPE)
        // The sign-in page for assistants is for people.
        .is_some_and(|kind| kind == "application/json" || kind == PAGE);
    if ours || !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let code = match status {
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
        StatusCode::PAYLOAD_TOO_LARGE => "too_large",
        _ => "invalid_request",
    };
    let text = to_bytes(response.into_body(), 4096)
        .await
        .unwrap_or_default();
    ApiError::new(status, code)
        .with(String::from_utf8_lossy(&text).into())
        .into_response()
}
