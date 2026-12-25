//! Several questions in one trip.
//!
//! A page often needs what a dozen routes tell, and far from the server every trip counts. An app
//! can send those questions together. Each one then goes the way that it goes alone, with the
//! token of whoever asks, so it meets the same rules, limits and waits. Nothing is decided here.

use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Request, Uri};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::value::RawValue;
use tokio::time::{Instant, timeout_at};
use tower::ServiceExt;

use crate::auth::Session;
use crate::error::{ApiError, ApiResult};

/// Questions in one request.
const MOST: usize = 100;
/// Once the answers are this long, nothing more is asked, so that a slow line can carry them.
const ENOUGH: usize = 512 * 1024;
/// What is not known after this long is left out. The app gives up on a server much later.
const LONGEST: Duration = Duration::from_secs(4);

/// The routes that can be asked here. This one is not among them.
#[derive(Clone)]
pub struct Routes(Router);

impl Routes {
    pub fn new(routes: Router) -> Self {
        Self(routes.fallback(ask_it_alone))
    }
}

/// What is not JSON is left out below.
async fn ask_it_alone() -> &'static str {
    "ask it alone"
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    paths: Vec<String>,
}

#[derive(Serialize)]
pub struct Answers {
    /// In the order of the questions. Whatever is `null` has to be asked alone.
    answers: Vec<Option<Answer>>,
}

#[derive(Serialize)]
struct Answer {
    status: u16,
    body: Box<RawValue>,
}

/// One after another, so that a page takes no more connections to the database than a till. Only a
/// question that is given up after `LONGEST` can still hold one while the app asks it again.
pub async fn answer(
    // Strangers stop here. Whoever is let in is looked up again for every question.
    _: Session,
    Extension(Routes(routes)): Extension<Routes>,
    headers: HeaderMap,
    Json(Asked { paths }): Json<Asked>,
) -> ApiResult<Json<Answers>> {
    let token = headers.get(AUTHORIZATION);
    let token = token.ok_or_else(ApiError::unauthorized)?;
    let wrong = |path: &&String| !path.starts_with('/') || path.parse::<Uri>().is_err();
    if paths.len() > MOST {
        return Err(ApiError::invalid("invalid_request").with(json!({ "most": MOST })));
    }
    if let Some(path) = paths.iter().find(wrong) {
        return Err(ApiError::invalid("invalid_request").with(json!({ "path": path })));
    }
    let end = Instant::now() + LONGEST;
    let mut length = 0;
    let mut answers = Vec::with_capacity(paths.len());
    for path in &paths {
        let answer = match length < ENOUGH && Instant::now() < end {
            true => timeout_at(end, ask(&routes, path, token)).await,
            false => Ok(None),
        };
        let answer = answer.ok().flatten();
        length += answer.as_ref().map_or(0, |answer| answer.body.get().len());
        answers.push(answer);
    }
    Ok(Json(Answers { answers }))
}

async fn ask(routes: &Router, path: &str, token: &HeaderValue) -> Option<Answer> {
    let request = Request::get(path).header(AUTHORIZATION, token);
    let request = request.body(Body::empty()).ok()?;
    let Ok(response) = routes.clone().oneshot(request).await;
    let kind = response.headers().get(CONTENT_TYPE);
    if kind.is_none_or(|kind| kind != "application/json") {
        return None;
    }
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.ok()?;
    let body = serde_json::from_slice(&bytes).ok()?;
    Some(Answer { status, body })
}
