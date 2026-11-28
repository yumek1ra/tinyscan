//! Локальный HTTP-сервер: API, статика, защита (Host/Origin, токен сессии).

pub mod api;
pub mod assets;
pub mod auth;

use crate::engine::{Engine, RunState};
use crate::store::Store;
use axum::{
    extract::DefaultBodyLimit,
    http::{header, HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    Router,
};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{atomic::AtomicU64, Arc},
    time::Duration,
};
use tokio::{net::TcpListener, sync::watch};


/// Лимит тела запроса (под словарь).
const BODY_LIMIT: usize = 2 * 1024 * 1024;

pub struct AppState {
    pub engine: Arc<Engine>,
    pub store: Arc<Store>,
    pub token: String,
    pub port: u16,
    /// сквозной номер SSE-сообщений
    pub seq: AtomicU64,
    /// становится true при Ctrl+C: SSE-потоки закрываются, graceful shutdown не зависает
    pub shutdown: watch::Receiver<bool>,
    /// сериализует PUT /api/telegram
    pub telegram_lock: tokio::sync::Mutex<()>,
}

/// Единый формат ошибок `{"error","message","fields"}`.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub fields: BTreeMap<String, String>,
    pub retry_after_s: Option<u64>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: crate::sender::redact(&message.into()), fields: BTreeMap::new(), retry_after_s: None }
    }

    pub fn validation(fields: BTreeMap<String, String>) -> Self {
        Self { status: StatusCode::UNPROCESSABLE_ENTITY, code: "validation", message: "validation failed".into(), fields, retry_after_s: None }
    }

    pub fn field(name: &str, msg: &str) -> Self {
        Self::validation(BTreeMap::from([(name.to_string(), msg.to_string())]))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = serde_json::json!({ "error": self.code, "message": self.message, "fields": self.fields });
        if let Some(s) = self.retry_after_s {
            body["retry_after_s"] = s.into();
        }
        let mut resp = json_response(self.status, &body);
        if let Some(s) = self.retry_after_s {
            resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(s));
        }
        resp
    }
}

pub fn json_response<T: Serialize>(status: StatusCode, v: &T) -> Response {
    match serde_json::to_vec(v) {
        Ok(body) => (
            status,
            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"))],
            body,
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .merge(assets::router())
        .merge(api::router())
        .fallback(api::not_found)
        .method_not_allowed_fallback(api::method_not_allowed)
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn_with_state(state.clone(), auth::guard))
        .with_state(state)
}

/// Запускает сервер на 127.0.0.1:`port` (0 = свободный порт) и печатает ссылку с токеном сессии.
/// Возвращается при Ctrl+C.
pub async fn serve(engine: Arc<Engine>, store: Arc<Store>, port: u16) -> std::io::Result<()> {
    let token = auth::session_token();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    let port = listener.local_addr()?.port();
    let (sd_tx, sd_rx) = watch::channel(false);
    let state = Arc::new(AppState {
        engine: engine.clone(),
        store: store.clone(),
        token: token.clone(),
        port,
        seq: AtomicU64::new(0),
        shutdown: sd_rx.clone(),
        telegram_lock: tokio::sync::Mutex::new(()),
    });
    println!("http://127.0.0.1:{port}/#s={token}");
    let mut sd = sd_rx;
    let server = axum::serve(listener, router(state)).with_graceful_shutdown(async move {
        let _ = sd.wait_for(|v| *v).await;
    });
    let mut handle = tokio::spawn(async move { server.await });
    tokio::select! {
        r = &mut handle => return r.unwrap_or_else(|e| Err(std::io::Error::other(e))),
        _ = tokio::signal::ctrl_c() => {}
    }
    eprintln!("остановка (повторный Ctrl+C — выход сразу)");
    let _ = sd_tx.send(true);
    tokio::spawn(async {
        let _ = tokio::signal::ctrl_c().await;
        std::process::exit(130);
    });
    let _ = tokio::time::timeout(Duration::from_secs(3), &mut handle).await;
    let _ = engine.stop();
    for _ in 0..30 {
        if engine.status().state == RunState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = store.flush_seen();
    Ok(())
}
