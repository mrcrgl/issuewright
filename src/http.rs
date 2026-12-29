//! The HTTP client of the few calls that go to GitHub's API directly, not
//! through `gh`: as the review app, and to re-run CI with a session's token.

use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::Value;
use ureq::Body;
use ureq::http::Response;

/// An agent with a 30 second timeout that hands back every status, so that
/// [`json`] can say what GitHub answered to a failure.
pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent("issuewright")
        .http_status_as_error(false)
        .build()
        .into()
}

/// The body of a successful response as JSON; for another status, an error
/// with it and GitHub's message.
pub fn json(r: Result<Response<Body>, ureq::Error>) -> Result<Value> {
    let mut r = r?;
    let code = r.status().as_u16();
    if !r.status().is_success() {
        let body = r.body_mut().read_to_string().unwrap_or_default();
        bail!("HTTP {code}: {}", body.trim());
    }
    Ok(r.body_mut().read_json()?)
}

/// [`json`], with `None` for 404.
pub fn json_or_404(r: Result<Response<Body>, ureq::Error>) -> Result<Option<Value>> {
    match r {
        Ok(r) if r.status().as_u16() == 404 => Ok(None),
        r => json(r).map(Some),
    }
}
