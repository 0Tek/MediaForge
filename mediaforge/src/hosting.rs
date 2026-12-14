//! Settings and protections that matter once the server is reachable by others.
//!
//! On your own computer none of this needs configuring.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;

use crate::App;

pub struct Config {
    /// True when listening beyond this computer.
    pub remote: bool,
    pub allow_any_host: bool,
    pub password: Option<String>,
    /// Largest accepted upload in bytes, 0 for no limit.
    pub max_upload: u64,
    /// How long untouched files and results are kept.
    pub keep: Option<Duration>,
    pub max_jobs: usize,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

impl Config {
    pub fn from_env(bind: &str) -> Result<Self> {
        let remote = bind != "127.0.0.1" && bind != "::1";
        let password = var("APP_PASSWORD");
        // An open media converter on the internet gets found and abused.
        if remote && password.is_none() && var("ALLOW_NO_PASSWORD").as_deref() != Some("1") {
            bail!(
                "Set APP_PASSWORD before putting this on a network. \
                 (To run without one anyway, set ALLOW_NO_PASSWORD=1.)"
            );
        }
        let number = |name: &str, default: f64| {
            var(name)
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n >= 0.0)
                .unwrap_or(default)
        };
        let keep = number("KEEP_MINUTES", if remote { 60.0 } else { 0.0 });
        Ok(Self {
            remote,
            allow_any_host: var("ALLOW_ANY_HOST").as_deref() == Some("1"),
            password,
            max_upload: (number("MAX_UPLOAD_MB", if remote { 500.0 } else { 0.0 }) * 1e6) as u64,
            keep: (keep > 0.0).then(|| Duration::from_secs_f64(keep * 60.0)),
            max_jobs: (number("MAX_JOBS", 2.0) as usize).clamp(1, 16),
        })
    }
}

fn refuse(status: StatusCode, text: &str) -> Response {
    (status, axum::Json(serde_json::json!({ "error": text }))).into_response()
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|h| h.to_str().ok())
}

fn is_local(host: &str) -> bool {
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    matches!(name, "localhost" | "127.0.0.1" | "::1")
}

/// Is this request from our own page? Other websites must not be able to drive
/// the server through a visitor's browser. None of these headers can be set by
/// a foreign page's script.
fn same_site(headers: &HeaderMap, method: &Method) -> bool {
    let fetch_site = text(headers, "sec-fetch-site");
    let Some(origin) = text(headers, "origin") else {
        // Plain navigations carry no Origin; anything that changes state does.
        return method == Method::GET || method == Method::HEAD || fetch_site != Some("cross-site");
    };
    let authority = origin.split_once("://").map(|(_, a)| a);
    // Hosting proxies may rewrite Host, so also accept the forwarded name.
    fetch_site == Some("same-origin")
        || (authority.is_some()
            && (authority == text(headers, "host") || authority == text(headers, "x-forwarded-host")))
}

pub async fn guard(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host_ok = app.config.allow_any_host || is_local(text(headers, "host").unwrap_or(""));
    if !host_ok || !same_site(headers, request.method()) {
        return refuse(StatusCode::FORBIDDEN, "Request refused: it did not come from this app's own page.");
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

fn matches_password(given: &[u8], expected: &[u8]) -> bool {
    // Compare every byte so timing does not reveal how much was right.
    given.len() == expected.len()
        && given.iter().zip(expected).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
}

/// HTTP Basic sign-in: any user name, the password from APP_PASSWORD.
pub async fn password(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let Some(expected) = app.config.password.as_deref() else {
        return next.run(request).await;
    };
    let given = text(request.headers(), "authorization")
        .and_then(|h| h.strip_prefix("Basic "))
        .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b.trim()).ok());
    if let Some(pair) = &given {
        let secret = pair.iter().position(|&c| c == b':').map(|i| &pair[i + 1..]);
        if secret.is_some_and(|s| matches_password(s, expected.as_bytes())) {
            return next.run(request).await;
        }
        // Slow down guessing.
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    let mut response = refuse(StatusCode::UNAUTHORIZED, "Sign in with the server's password.");
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Mediaforge\", charset=\"UTF-8\""),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(list: &[(&'static str, &str)]) -> HeaderMap {
        list.iter().map(|(k, v)| (header::HeaderName::from_static(k), v.parse().unwrap())).collect()
    }

    #[test]
    fn only_our_own_page_may_post() {
        let post = Method::POST;
        let ours = [("host", "a.example"), ("origin", "https://a.example")];
        assert!(same_site(&headers(&ours), &post));
        let proxied = [("host", "10.0.0.5:7860"), ("origin", "https://a.example"), ("sec-fetch-site", "same-origin")];
        assert!(same_site(&headers(&proxied), &post));
        let foreign = [("host", "a.example"), ("origin", "https://evil.example"), ("sec-fetch-site", "cross-site")];
        assert!(!same_site(&headers(&foreign), &post));
        assert!(!same_site(&headers(&[("host", "a.example"), ("origin", "null")]), &post));
        // Arriving from a link on another site is fine.
        assert!(same_site(&headers(&[("host", "a.example"), ("sec-fetch-site", "cross-site")]), &Method::GET));
    }
}
