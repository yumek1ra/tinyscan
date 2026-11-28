//! Host/Origin guard, Bearer-токен и заголовки безопасности.

use super::{ApiError, AppState};
use axum::{
    extract::{Query, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use rand::RngCore;
use std::{collections::HashMap, sync::Arc};

const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' blob:; media-src 'self' blob:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// 32 случайных байта OsRng в hex; `TSC_UI_TOKEN` переопределяет (для тестов).
pub fn session_token() -> String {
    if let Ok(t) = std::env::var("TSC_UI_TOKEN") {
        if !t.is_empty() {
            return t;
        }
    }
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Сравнение за константное время (по длине более длинной строки).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as usize;
    }
    diff == 0
}

fn with_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(HeaderName::from_static("content-security-policy"), HeaderValue::from_static(CSP));
    h.insert(HeaderName::from_static("x-content-type-options"), HeaderValue::from_static("nosniff"));
    h.insert(HeaderName::from_static("referrer-policy"), HeaderValue::from_static("no-referrer"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// None — заголовка нет; Some(true) — значение в списке допустимых.
fn header_in(headers: &HeaderMap, name: HeaderName, allowed: &[String]) -> Option<bool> {
    let v = headers.get(name)?;
    Some(v.to_str().map(|s| allowed.iter().any(|a| a == s)).unwrap_or(false))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(rest.trim())
}

fn check(st: &AppState, req: &Request) -> Result<(), ApiError> {
    let port = st.port;
    let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if header_in(req.headers(), header::HOST, &hosts) != Some(true) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_host", "host not allowed"));
    }

    let path = req.uri().path();
    let method = req.method();
    // preflight не поддерживается: CORS не выставляем
    if method == Method::OPTIONS {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_origin", "cross-origin requests are not allowed"));
    }
    if (method != Method::GET && method != Method::HEAD) || path == "/api/events" {
        let origins = [format!("http://127.0.0.1:{port}"), format!("http://localhost:{port}")];
        if header_in(req.headers(), header::ORIGIN, &origins) == Some(false) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_origin", "origin not allowed"));
        }
    }

    if path.starts_with("/api/") {
        let mut got = bearer(req.headers()).map(str::to_string);
        if got.is_none() && method == Method::GET && (path == "/api/events" || path == "/api/finds/export") {
            got = Query::<HashMap<String, String>>::try_from_uri(req.uri()).ok().and_then(|q| q.0.get("token").cloned());
        }
        if !got.is_some_and(|t| ct_eq(t.as_bytes(), st.token.as_bytes())) {
            return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "missing or invalid token"));
        }
    }
    Ok(())
}

pub async fn guard(State(st): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let resp = match check(&st, &req) {
        Ok(()) => next.run(req).await,
        Err(e) => e.into_response(),
    };
    with_headers(resp)
}
