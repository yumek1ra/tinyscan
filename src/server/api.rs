//! Хендлеры HTTP API.

use super::{json_response, ApiError, AppState};
use crate::config::{AppConfig, FilterConfig, GenConfig, LimitsConfig};
use crate::engine::{EngineError, Event, MediaError, PreviewError};
use crate::generator::preview as gen_preview;
use crate::store::{finds_to_csv, finds_to_json, update_env_file, valid_chat_id, valid_token, FindQuery, Preset, PresetError};
use axum::{
    body::Bytes,
    async_trait,
    extract::{rejection::BytesRejection, FromRequestParts, Path, Query, State},
    http::{header, request::Parts, HeaderValue, StatusCode},
    response::{sse, IntoResponse, Response},
    routing::{delete, get, post, put},
    Router,
};
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    io,
    path::Path as FsPath,
    sync::{atomic::Ordering, Arc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast::error::RecvError, mpsc};
use tokio_stream::wrappers::ReceiverStream;

type St = State<Arc<AppState>>;
type ApiResult = Result<Response, ApiError>;


pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/preview", post(preview))
        .route("/api/run/start", post(run_start))
        .route("/api/run/pause", post(run_pause))
        .route("/api/run/resume", post(run_resume))
        .route("/api/run/stop", post(run_stop))
        .route("/api/status", get(status))
        .route("/api/stats/history", get(history))
        .route("/api/events", get(events))
        .route("/api/log", get(log))
        .route("/api/finds", get(finds))
        .route("/api/finds/export", get(finds_export))
        .route("/api/finds/:name", delete(find_delete))
        .route("/api/finds/:name/resend", post(find_resend))
        .route("/api/finds/:name/preview", get(find_preview))
        .route("/api/media/:id", get(media))
        .route("/api/presets", get(presets_list))
        .route("/api/presets/:name", put(preset_put).delete(preset_delete))
        .route("/api/presets/:name/apply", post(preset_apply))
        .route("/api/telegram", get(telegram_get).put(telegram_put))
        .route("/api/telegram/test", post(telegram_test))
}

/// Path<String>/Query с ошибкой разбора (например `%FF`) -> 400 в общем формате вместо text/plain.
pub struct Name(String);
pub struct Params(HashMap<String, String>);

#[async_trait]
impl FromRequestParts<Arc<AppState>> for Name {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, st: &Arc<AppState>) -> Result<Self, ApiError> {
        Path::<String>::from_request_parts(parts, st)
            .await
            .map(|p| Name(p.0))
            .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "bad_request", "invalid path parameter"))
    }
}

#[async_trait]
impl FromRequestParts<Arc<AppState>> for Params {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, st: &Arc<AppState>) -> Result<Self, ApiError> {
        Query::<HashMap<String, String>>::from_request_parts(parts, st)
            .await
            .map(|q| Params(q.0))
            .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "bad_request", "invalid query string"))
    }
}

pub async fn method_not_allowed() -> ApiError {
    ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "method not allowed")
}

pub async fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", "not found")
}

// ───────────────────── общие помощники ─────────────────────

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn ok_json<T: serde::Serialize>(v: &T) -> ApiResult {
    Ok(json_response(StatusCode::OK, v))
}

fn eng_err(e: EngineError) -> ApiError {
    match e {
        EngineError::InvalidState => {
            ApiError::new(StatusCode::CONFLICT, "invalid_state", "not allowed in the current state")
        }
        EngineError::Validation(f) => ApiError::validation(f),
    }
}

fn io_err(_: io::Error) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "io_error", "storage error")
}

fn parse_body<T: DeserializeOwned>(b: Result<Bytes, BytesRejection>) -> Result<T, ApiError> {
    let b = b.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "request body is too large (limit 2 MiB)")
        } else {
            ApiError::new(StatusCode::BAD_REQUEST, "bad_json", "cannot read request body")
        }
    })?;
    serde_json::from_slice(&b).map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, "bad_json", e.to_string()))
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// ───────────────────── Telegram: токен и чат ─────────────────────

fn current_chat(st: &AppState) -> Option<String> {
    st.engine.sender.chat_id().or_else(|| Some(st.engine.config().telegram.chat_id).filter(|c| !c.is_empty()))
}

// ───────────────────── конфиг ─────────────────────

fn config_view(st: &AppState) -> AppConfig {
    let mut c = st.engine.config();
    c.telegram.token_set = st.engine.sender.token_set();
    c
}

async fn get_config(State(st): St) -> ApiResult {
    ok_json(&config_view(&st))
}

async fn put_config(State(st): St, body: Result<Bytes, BytesRejection>) -> ApiResult {
    let mut cfg: AppConfig = parse_body(body)?;
    // telegram из тела игнорируется (источник истины — PUT /api/telegram), поэтому подменяем его до validate()
    cfg.telegram = st.engine.config().telegram;
    cfg.telegram.token_set = false;
    cfg.validate().map_err(ApiError::validation)?;
    st.engine.set_config(cfg.clone()).map_err(eng_err)?;
    ok_json(&config_view(&st))
}

// ───────────────────── предпросмотр ─────────────────────

#[derive(Deserialize)]
#[serde(default)]
struct PreviewReq {
    generator: GenConfig,
    count: usize,
}

impl Default for PreviewReq {
    fn default() -> Self {
        Self { generator: GenConfig::default(), count: 30 }
    }
}

async fn preview(body: Result<Bytes, BytesRejection>) -> ApiResult {
    let req: PreviewReq = parse_body(body)?;
    if !(1..=200).contains(&req.count) {
        return Err(ApiError::field("count", "1..=200"));
    }
    let probe = AppConfig { generator: req.generator.clone(), ..AppConfig::default() };
    probe.validate().map_err(ApiError::validation)?;
    let (names, stats) = gen_preview(&req.generator, req.count);
    ok_json(&serde_json::json!({ "names": names, "stats": stats }))
}

// ───────────────────── запуск, статус, события, лог ─────────────────────

async fn run_start(State(st): St) -> ApiResult {
    ok_json(&st.engine.start().map_err(eng_err)?)
}

async fn run_pause(State(st): St) -> ApiResult {
    ok_json(&st.engine.pause().map_err(eng_err)?)
}

async fn run_resume(State(st): St) -> ApiResult {
    ok_json(&st.engine.resume().map_err(eng_err)?)
}

async fn run_stop(State(st): St) -> ApiResult {
    ok_json(&st.engine.stop().map_err(eng_err)?)
}

async fn status(State(st): St) -> ApiResult {
    ok_json(&st.engine.status())
}

async fn history(State(st): St) -> ApiResult {
    ok_json(&st.engine.history())
}

fn encode(ev: &Event) -> Option<(&'static str, String)> {
    let name = match ev {
        Event::Stats(_) => "stats",
        Event::Hit { .. } => "hit",
        Event::Limited { .. } => "limited",
        Event::State { .. } => "state",
        Event::Tg { .. } => "tg",
        Event::Log(_) => "log",
    };
    serde_json::to_string(ev).ok().map(|d| (name, d))
}

async fn events(State(st): St) -> sse::Sse<ReceiverStream<Result<sse::Event, Infallible>>> {
    let (tx, rx) = mpsc::channel(64);
    let mut sub = st.engine.subscribe();
    let mut sd = st.shutdown.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            // stats шлём сами раз в секунду; одноимённые события движка пропускаем
            let msg = tokio::select! {
                _ = tx.closed() => break,
                _ = sd.wait_for(|v| *v) => break,
                _ = tick.tick() => encode(&Event::Stats(st.engine.status())),
                r = sub.recv() => match r {
                    Ok(Event::Stats(_)) => None,
                    Ok(e) => encode(&e),
                    Err(RecvError::Lagged(_)) => Some(("resync", "{}".to_string())),
                    Err(RecvError::Closed) => break,
                },
            };
            if let Some((name, data)) = msg {
                let id = st.seq.fetch_add(1, Ordering::Relaxed) + 1;
                let ev = sse::Event::default().event(name).id(id.to_string()).data(data);
                if tx.send(Ok(ev)).await.is_err() {
                    break;
                }
            }
        }
    });
    sse::Sse::new(ReceiverStream::new(rx)).keep_alive(sse::KeepAlive::default())
}

async fn log(State(st): St, Params(q): Params) -> ApiResult {
    let since = match q.get("since") {
        Some(s) => s.parse::<u64>().map_err(|_| ApiError::field("since", "unsigned integer"))?,
        None => 0,
    };
    ok_json(&st.engine.log_tail(since))
}

// ───────────────────── находки ─────────────────────

fn find_query(q: &HashMap<String, String>, offset: usize, limit: usize) -> Result<FindQuery, ApiError> {
    let sort = q.get("sort").map_or("found_at", String::as_str);
    if !["found_at", "subs", "posts", "name"].contains(&sort) {
        return Err(ApiError::field("sort", "found_at|subs|posts|name"));
    }
    let desc = match q.get("order").map_or("desc", String::as_str) {
        "desc" => true,
        "asc" => false,
        _ => return Err(ApiError::field("order", "desc|asc")),
    };
    Ok(FindQuery { q: q.get("q").cloned().unwrap_or_default(), sort: sort.to_string(), desc, offset, limit })
}

fn num_param(q: &HashMap<String, String>, key: &str, default: usize) -> Result<usize, ApiError> {
    match q.get(key) {
        Some(s) => s.parse::<usize>().map_err(|_| ApiError::field(key, "unsigned integer")),
        None => Ok(default),
    }
}

async fn finds(State(st): St, Params(q): Params) -> ApiResult {
    let offset = num_param(&q, "offset", 0)?;
    let limit = num_param(&q, "limit", 50)?.clamp(1, 500);
    ok_json(&st.store.list_finds(&find_query(&q, offset, limit)?))
}

fn guard_formula(s: &str) -> String {
    // защита от формул в Excel: поле, начинающееся с = + - @, получает префикс '
    if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{s}")
    } else {
        s.to_string()
    }
}

async fn finds_export(State(st): St, Params(q): Params) -> ApiResult {
    let csv = match q.get("format").map_or("csv", String::as_str) {
        "csv" => true,
        "json" => false,
        _ => return Err(ApiError::field("format", "csv|json")),
    };
    let mut items = st.store.list_finds(&find_query(&q, 0, usize::MAX)?).items;
    let (ct, ext, body) = if csv {
        for f in &mut items {
            f.title = guard_formula(&f.title);
            f.snippet = guard_formula(&f.snippet);
        }
        ("text/csv; charset=utf-8", "csv", finds_to_csv(&items))
    } else {
        ("application/json; charset=utf-8", "json", finds_to_json(&items).into_bytes())
    };
    let disp = format!("attachment; filename=\"finds-{}.{ext}\"", now());
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(ct)),
            (header::CONTENT_DISPOSITION, HeaderValue::from_str(&disp).unwrap_or_else(|_| HeaderValue::from_static("attachment"))),
        ],
        body,
    )
        .into_response())
}

async fn find_delete(State(st): St, Name(name): Name) -> ApiResult {
    if !valid_name(&name) || !st.store.delete_find(&name).map_err(io_err)? {
        return Err(not_found().await);
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn find_preview(State(st): St, Name(name): Name, Params(q): Params) -> ApiResult {
    let limit = match q.get("limit") {
        Some(s) => s.parse::<usize>().ok().filter(|n| (1..=20).contains(n)).ok_or_else(|| ApiError::field("limit", "1..=20"))?,
        None => 10,
    };
    if !valid_name(&name) {
        return Err(not_found().await);
    }
    match st.engine.preview_channel(&name, limit).await {
        Ok(p) => ok_json(&p),
        Err(PreviewError::NotFound) => Err(not_found().await),
        Err(PreviewError::Unavailable) => {
            Err(ApiError::new(StatusCode::GONE, "preview_unavailable", "channel is no longer public"))
        }
        Err(PreviewError::Limited { retry_after_s }) => {
            let mut e = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "rate limited by t.me");
            e.retry_after_s = Some(retry_after_s);
            Err(e)
        }
        Err(PreviewError::Upstream(t)) => Err(ApiError::new(StatusCode::BAD_GATEWAY, "upstream_error", t)),
    }
}

async fn media(State(st): St, Name(id): Name) -> ApiResult {
    if id.len() != 16 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(not_found().await);
    }
    let blob = st.engine.fetch_media(&id).await.map_err(|e| match e {
        MediaError::NotFound => not_found_err(),
        MediaError::Expired => ApiError::new(StatusCode::NOT_FOUND, "media_expired", "media link expired, reload the preview"),
        MediaError::TooLarge => ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "media is too large"),
        MediaError::Unsupported => ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media", "unsupported media type"),
        MediaError::Limited { retry_after_s } => {
            let mut e = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "rate limited by CDN");
            e.retry_after_s = Some(retry_after_s);
            e
        }
        MediaError::Timeout => ApiError::new(StatusCode::GATEWAY_TIMEOUT, "upstream_timeout", "media download timed out"),
        MediaError::Upstream(t) => ApiError::new(StatusCode::BAD_GATEWAY, "upstream_error", t),
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(blob.content_type)),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (header::CONTENT_DISPOSITION, HeaderValue::from_static("inline")),
        ],
        axum::body::Body::from((*blob.bytes).clone()),
    )
        .into_response())
}

fn not_found_err() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", "not found")
}

async fn find_resend(State(st): St, Name(name): Name) -> ApiResult {
    if !valid_name(&name) || st.store.get_find(&name).is_none() {
        return Err(not_found().await);
    }
    match st.engine.resend(&name).await {
        Ok(()) => ok_json(&serde_json::json!({ "ok": true })),
        Err(e) => ok_json(&serde_json::json!({ "ok": false, "error": e })),
    }
}

// ───────────────────── пресеты ─────────────────────

/// В пресете нет telegram и storage.
fn preset_json(p: &Preset) -> serde_json::Value {
    let mut v = serde_json::to_value(p).unwrap_or_default();
    if let Some(c) = v.get_mut("config").and_then(|c| c.as_object_mut()) {
        c.remove("telegram");
        c.remove("storage");
    }
    v
}

fn preset_err(e: PresetError) -> ApiError {
    match e {
        PresetError::Builtin => ApiError::new(StatusCode::CONFLICT, "invalid_state", "built-in preset cannot be changed"),
        PresetError::InvalidName => ApiError::field("name", "[a-z0-9_-]{1,40}"),
        PresetError::Invalid(f) => ApiError::validation(f),
        PresetError::Io(e) => io_err(e),
    }
}

async fn presets_list(State(st): St) -> ApiResult {
    let all: Vec<_> = st.store.presets().iter().map(preset_json).collect();
    ok_json(&all)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PresetCfg {
    generator: GenConfig,
    filter: FilterConfig,
    limits: LimitsConfig,
}

#[derive(Deserialize)]
struct PresetBody {
    config: PresetCfg,
}

async fn preset_put(State(st): St, Name(name): Name, body: Result<Bytes, BytesRejection>) -> ApiResult {
    let b: PresetBody = parse_body(body)?;
    let config = AppConfig { generator: b.config.generator, filter: b.config.filter, limits: b.config.limits, ..AppConfig::default() };
    st.store.save_preset(&name, &config).map_err(preset_err)?;
    let preset = st.store.get_preset(&name).ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "io_error", "storage error"))?;
    ok_json(&preset_json(&preset))
}

async fn preset_delete(State(st): St, Name(name): Name) -> ApiResult {
    if !st.store.delete_preset(&name).map_err(preset_err)? {
        return Err(not_found().await);
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn preset_apply(State(st): St, Name(name): Name) -> ApiResult {
    let preset = st.store.get_preset(&name);
    let Some(p) = preset else { return Err(not_found().await) };
    let mut cfg = st.engine.config();
    // словарь пресетом не затираем, если в пресете его нет
    let words = std::mem::take(&mut cfg.generator.words);
    cfg.generator = p.config.generator;
    if cfg.generator.words.is_empty() {
        cfg.generator.words = words;
    }
    cfg.filter = p.config.filter;
    cfg.limits = p.config.limits;
    cfg.validate().map_err(ApiError::validation)?;
    st.engine.set_config(cfg.clone()).map_err(eng_err)?;
    ok_json(&config_view(&st))
}

// ───────────────────── Telegram ─────────────────────

fn telegram_view(st: &AppState) -> serde_json::Value {
    let chat = current_chat(st);
    serde_json::json!({
        "enabled": st.engine.config().telegram.enabled,
        "token_set": st.engine.sender.token_set(),
        "chat_id": chat.clone().unwrap_or_default(),
        "chat_id_set": chat.is_some(),
    })
}

async fn telegram_get(State(st): St) -> ApiResult {
    ok_json(&telegram_view(&st))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TelegramPut {
    token: Option<String>,
    chat_id: Option<String>,
    enabled: Option<bool>,
    clear_token: bool,
}

async fn telegram_put(State(st): St, body: Result<Bytes, BytesRejection>) -> ApiResult {
    let b: TelegramPut = parse_body(body)?;
    // один PUT за раз: .env, sender и config.json не расходятся
    let _guard = st.telegram_lock.lock().await;
    let mut fields = BTreeMap::new();
    let token = b.token.as_deref().map(str::trim).filter(|t| !t.is_empty());
    if let Some(t) = token {
        if !valid_token(t) {
            fields.insert("token".to_string(), "expected <digits>:<30+ chars [A-Za-z0-9_-]>".to_string());
        }
    }
    let chat = b.chat_id.as_deref().map(str::trim);
    if let Some(c) = chat.filter(|c| !c.is_empty()) {
        if !valid_chat_id(c) {
            fields.insert("chat_id".to_string(), "numeric id or @channelname".to_string());
        }
    }
    if !fields.is_empty() {
        return Err(ApiError::validation(fields));
    }

    // .env первым: при ошибке записи состояние не меняется
    let mut env: Vec<(&str, Option<&str>)> = Vec::new();
    if let Some(t) = token {
        env.push(("TG_BOT_TOKEN", Some(t)));
    } else if b.clear_token {
        env.push(("TG_BOT_TOKEN", None));
    }
    if let Some(c) = chat {
        env.push(("TG_CHAT_ID", (!c.is_empty()).then_some(c)));
    }
    if !env.is_empty() {
        update_env_file(FsPath::new(".env"), &env).map_err(io_err)?;
    }
    let token_changed = token.is_some() || b.clear_token;
    if let Some(t) = token {
        st.engine.sender.set_token(Some(t.to_string()));
    } else if b.clear_token {
        st.engine.sender.set_token(None);
    }
    // enabled/chat_id применяются в любом состоянии (в т.ч. Running), конфиг сохраняет движок
    if b.enabled.is_some() || chat.is_some() || token.is_some() || b.clear_token {
        let enabled = b.enabled.unwrap_or_else(|| st.engine.config().telegram.enabled);
        st.engine.set_telegram(enabled, chat.map(str::to_string)).map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                if token_changed {
                    format!("токен сохранён, настройки не записаны: {e}")
                } else {
                    format!("настройки не записаны: {e}")
                },
            )
        })?;
    }
    ok_json(&telegram_view(&st))
}

async fn telegram_test(State(st): St) -> ApiResult {
    match st.engine.send_test().await {
        Ok(()) => ok_json(&serde_json::json!({ "ok": true })),
        Err(e) => ok_json(&serde_json::json!({ "ok": false, "error": e })),
    }
}
