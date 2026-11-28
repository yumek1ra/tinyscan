//! Общие помощники для интеграционных тестов: моки t.me и Bot API (axum, 127.0.0.1:0),
//! запуск настоящего бинаря с `--ui`, SSE-клиент, поиск утечек токена.
//! Реальные t.me и api.telegram.org здесь недостижимы: базовые URL всегда подменяются.
#![allow(dead_code)]

mod media;
#[allow(unused_imports)]
pub use media::*;

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderName, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Router,
};
use reqwest::RequestBuilder;
use serde_json::Value;
use std::{
    collections::VecDeque,
    future::Future,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// Фиктивный токен бота из ТЗ. Настоящих токенов тесты не видят.
pub const TOKEN: &str = "1234567:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
/// Подстрока, по которой ищем утечку.
pub const NEEDLE: &str = "AAAAAAAAAAAAAAAAAAAA";
pub const CHAT: &str = "424242";

// ───────────────────────── утечки ─────────────────────────

/// Ищет токен (или его хвост) в наборе (источник, текст). Some(источник) — утечка.
pub fn find_leak(sources: &[(String, String)]) -> Option<String> {
    sources.iter().find(|(_, text)| text.contains(NEEDLE) || text.contains(TOKEN)).map(|(name, _)| name.clone())
}

/// Проверки самой проверки: искомая строка именно та, что в токене, токен валиден для API Telegram,
/// детектор ловит подмешанный токен и не срабатывает на чистый текст.
pub fn assert_detector_is_sane() {
    assert!(TOKEN.contains(NEEDLE), "NEEDLE must be part of TOKEN");
    assert_eq!(NEEDLE, "A".repeat(20));
    assert!(tinyscan::store::valid_token(TOKEN), "fake token must look like a real one");
    let tainted = vec![("control".to_string(), format!("some log line with bot{TOKEN}/sendMessage"))];
    assert_eq!(find_leak(&tainted).as_deref(), Some("control"), "detector must catch a planted token");
    let tail_only = vec![("control".to_string(), format!("..{NEEDLE}.."))];
    assert!(find_leak(&tail_only).is_some(), "detector must catch the token tail");
    let clean = vec![("clean".to_string(), "Bot API 401: Unauthorized, token ***".to_string())];
    assert!(find_leak(&clean).is_none(), "detector must not fire on clean text");
}

// ───────────────────────── утилиты ─────────────────────────

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let p = std::env::temp_dir().join(format!("tsc_d_{tag}_{}_{}_{n}", std::process::id(), N.fetch_add(1, SeqCst)));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(name)
}

pub fn fixture_bytes(name: &str) -> Vec<u8> {
    std::fs::read(fixture_path(name)).unwrap_or_else(|e| panic!("fixture {name}: {e}"))
}

/// Ждёт условие с опросом; без фиксированных пауз.
pub async fn wait_until(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + timeout;
    loop {
        if f() {
            return;
        }
        assert!(Instant::now() < end, "timeout ({timeout:?}) waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// То же для асинхронного условия, которое возвращает значение.
pub async fn poll<T, F, Fut>(what: &str, timeout: Duration, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let end = Instant::now() + timeout;
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < end, "timeout ({timeout:?}) waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn spawn_server(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    format!("http://{addr}")
}

// ───────────────────────── мок t.me ─────────────────────────

#[derive(Clone, Debug)]
pub enum Reply {
    /// 302 — свободное имя / не канал
    Redirect,
    /// 200 со страницей из tests/fixtures (подстановка {{NAME}} -> имя)
    Page(&'static str),
    /// страница из tests/fixtures: {{NAME}} -> имя, {{CDN}} -> база мок-CDN
    PageCdn(&'static str, String),
    /// готовый HTML ({{NAME}} подставляется)
    Raw(String),
    /// 429 с Retry-After
    Limited(u64),
    Status(u16),
    /// 200 с телом заданного размера (проверка лимита на размер ответа)
    Big(usize),
}

type Behavior = Box<dyn Fn(&str, usize) -> Reply + Send + Sync>;

pub struct TmeState {
    behavior: Behavior,
    latency: Duration,
    total: AtomicUsize,
    cur: AtomicUsize,
    max_cur: AtomicUsize,
    log: Mutex<Vec<(Instant, String)>>,
}

pub struct TmeMock {
    pub base: String,
    st: Arc<TmeState>,
}

impl TmeMock {
    /// `behavior(name, index_запроса)` решает, что ответить; `latency_ms` держит запрос открытым.
    pub async fn start(behavior: impl Fn(&str, usize) -> Reply + Send + Sync + 'static, latency_ms: u64) -> TmeMock {
        let st = Arc::new(TmeState {
            behavior: Box::new(behavior),
            latency: Duration::from_millis(latency_ms),
            total: AtomicUsize::new(0),
            cur: AtomicUsize::new(0),
            max_cur: AtomicUsize::new(0),
            log: Mutex::new(Vec::new()),
        });
        let app = Router::new().fallback(tme_handler).with_state(st.clone());
        TmeMock { base: spawn_server(app).await, st }
    }

    pub fn total(&self) -> usize {
        self.st.total.load(SeqCst)
    }

    pub fn max_concurrent(&self) -> usize {
        self.st.max_cur.load(SeqCst)
    }

    /// Имена в порядке прихода запросов.
    pub fn names(&self) -> Vec<String> {
        self.st.log.lock().unwrap().iter().map(|(_, n)| n.clone()).collect()
    }
}

async fn tme_handler(State(st): State<Arc<TmeState>>, uri: Uri) -> Response {
    let idx = st.total.fetch_add(1, SeqCst);
    let cur = st.cur.fetch_add(1, SeqCst) + 1;
    st.max_cur.fetch_max(cur, SeqCst);
    let name = uri.path().strip_prefix("/s/").unwrap_or("").to_string();
    st.log.lock().unwrap().push((Instant::now(), name.clone()));
    if !st.latency.is_zero() {
        tokio::time::sleep(st.latency).await;
    }
    let reply = (st.behavior)(&name, idx);
    st.cur.fetch_sub(1, SeqCst);
    match reply {
        Reply::Redirect => (StatusCode::FOUND, [(header::LOCATION, format!("https://t.me/{name}"))]).into_response(),
        Reply::PageCdn(file, cdn) => {
            let html = String::from_utf8(fixture_bytes(file)).unwrap().replace("{{NAME}}", &name).replace("{{CDN}}", &cdn);
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
        }
        Reply::Raw(html) => {
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html.replace("{{NAME}}", &name)).into_response()
        }
        Reply::Page(file) => {
            let html = String::from_utf8(fixture_bytes(file)).unwrap().replace("{{NAME}}", &name);
            (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
        }
        Reply::Limited(s) => {
            (StatusCode::TOO_MANY_REQUESTS, [(HeaderName::from_static("retry-after"), s.to_string())], "Too Many Requests").into_response()
        }
        Reply::Status(c) => StatusCode::from_u16(c).unwrap().into_response(),
        Reply::Big(n) => (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], "x".repeat(n)).into_response(),
    }
}

// ───────────────────────── мок Bot API ─────────────────────────

#[derive(Clone, Copy, Debug)]
pub enum BotReply {
    Ok,
    Unauthorized,
    /// враждебный сервер: в description эхом возвращает путь запроса вместе с токеном
    UnauthorizedEcho,
    Limited(u64),
}

#[derive(Clone, Debug)]
pub struct BotReq {
    pub at: Instant,
    pub method: String,
    pub path: String,
    pub body: String,
    pub status: u16,
    pub reply: String,
}

pub struct BotState {
    script: Mutex<VecDeque<BotReply>>,
    default: BotReply,
    requests: Mutex<Vec<BotReq>>,
}

pub struct BotMock {
    pub base: String,
    st: Arc<BotState>,
}

impl BotMock {
    /// `script` — ответы по порядку, потом всегда `default`.
    pub async fn start(default: BotReply, script: Vec<BotReply>) -> BotMock {
        let st = Arc::new(BotState { script: Mutex::new(script.into()), default, requests: Mutex::new(Vec::new()) });
        let app = Router::new().fallback(bot_handler).with_state(st.clone());
        BotMock { base: spawn_server(app).await, st }
    }

    pub fn requests(&self) -> Vec<BotReq> {
        self.st.requests.lock().unwrap().clone()
    }

    pub fn count(&self) -> usize {
        self.st.requests.lock().unwrap().len()
    }
}

async fn bot_handler(State(st): State<Arc<BotState>>, method: Method, uri: Uri, body: Bytes) -> Response {
    let path = uri.path().to_string();
    let reply = st.script.lock().unwrap().pop_front().unwrap_or(st.default);
    let (status, json) = match reply {
        BotReply::Ok => (200, serde_json::json!({"ok": true, "result": {"message_id": 1}})),
        BotReply::Unauthorized => (401, serde_json::json!({"ok": false, "error_code": 401, "description": "Unauthorized"})),
        BotReply::UnauthorizedEcho => {
            (401, serde_json::json!({"ok": false, "error_code": 401, "description": format!("Unauthorized: {path}")}))
        }
        BotReply::Limited(s) => (
            429,
            serde_json::json!({"ok": false, "error_code": 429, "description": "Too Many Requests", "parameters": {"retry_after": s}}),
        ),
    };
    let text = json.to_string();
    st.requests.lock().unwrap().push(BotReq {
        at: Instant::now(),
        method: method.to_string(),
        path,
        body: String::from_utf8_lossy(&body).into_owned(),
        status,
        reply: text.clone(),
    });
    (StatusCode::from_u16(status).unwrap(), [(header::CONTENT_TYPE, "application/json")], text).into_response()
}

// ───────────────────────── окружение в процессе тестов ─────────────────────────

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Переменные окружения общие для процесса: тесты Engine берут эту блокировку и идут по одному.
pub async fn env_guard() -> tokio::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().await
}

pub fn set_bases(tme: &str, bot: &str) {
    std::env::set_var("TSC_TME_BASE", tme);
    std::env::set_var("TSC_BOT_API_BASE", bot);
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    for k in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
        std::env::remove_var(k);
    }
}

// ───────────────────────── настоящий сервер ─────────────────────────

#[derive(Default)]
pub struct ServerOpts {
    pub tme_base: Option<String>,
    pub bot_base: Option<String>,
    pub bot_token: Option<String>,
    pub chat_id: Option<String>,
    /// содержимое .env в cwd перед стартом
    pub env_file: Option<String>,
    /// содержимое found.txt в data-dir перед стартом
    pub found_txt: Option<Vec<u8>>,
    /// готовый каталог (иначе временный)
    pub dir: Option<PathBuf>,
    /// дополнительные переменные окружения процесса сервера
    pub extra_env: Vec<(String, String)>,
}

pub struct R {
    pub status: u16,
    pub headers: reqwest::header::HeaderMap,
    pub body: Vec<u8>,
}

impl R {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): status {} body {:?}", self.status, self.text()))
    }

    pub fn hdr(&self, name: &str) -> String {
        self.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
    }
}

pub struct Server {
    child: Child,
    pub port: u16,
    pub token: String,
    pub dir: PathBuf,
    _tmp: Option<TempDir>,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
    pub http: reqwest::Client,
    record: Mutex<Vec<(String, String)>>,
}

fn pump(stream: impl std::io::Read + Send + 'static, sink: Arc<Mutex<String>>) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            let mut s = sink.lock().unwrap();
            s.push_str(&line);
            s.push('\n');
        }
    });
}

impl Server {
    pub async fn start(opts: ServerOpts) -> Server {
        static N: AtomicUsize = AtomicUsize::new(0);
        let (tmp, dir) = match opts.dir.clone() {
            Some(d) => (None, d),
            None => {
                let t = TempDir::new("srv");
                let p = t.path().to_path_buf();
                (Some(t), p)
            }
        };
        if let Some(b) = &opts.found_txt {
            std::fs::write(dir.join("found.txt"), b).unwrap();
        }
        if let Some(e) = &opts.env_file {
            std::fs::write(dir.join(".env"), e).unwrap();
        }
        let token = format!("test-session-token-{}-{}", std::process::id(), N.fetch_add(1, SeqCst));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tinyscan"));
        cmd.args(["--ui", "--port", "0", "--no-open"])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("TSC_UI_TOKEN", &token)
            // без явного мока обращения уходят в закрытый порт, а не в интернет
            .env("TSC_TME_BASE", opts.tme_base.as_deref().unwrap_or("http://127.0.0.1:9"))
            .env("TSC_BOT_API_BASE", opts.bot_base.as_deref().unwrap_or("http://127.0.0.1:9"))
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("TG_BOT_TOKEN")
            .env_remove("TG_CHAT_ID")
            .env_remove("TSC_ALLOW_TEST_MEDIA_HOST");
        for (k, v) in &opts.extra_env {
            cmd.env(k, v);
        }
        for k in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
            cmd.env_remove(k);
        }
        if let Some(t) = &opts.bot_token {
            cmd.env("TG_BOT_TOKEN", t);
        }
        if let Some(c) = &opts.chat_id {
            cmd.env("TG_CHAT_ID", c);
        }
        let mut child = cmd.spawn().expect("spawn server");
        let stdout = Arc::new(Mutex::new(String::new()));
        let stderr = Arc::new(Mutex::new(String::new()));
        pump(child.stdout.take().unwrap(), stdout.clone());
        pump(child.stderr.take().unwrap(), stderr.clone());

        let end = Instant::now() + Duration::from_secs(20);
        let port = loop {
            let found = stdout.lock().unwrap().lines().find_map(|l| {
                let rest = l.strip_prefix("http://127.0.0.1:")?;
                let (p, tail) = rest.split_once('/')?;
                tail.contains("#s=").then(|| p.parse::<u16>().ok()).flatten()
            });
            if let Some(p) = found {
                break p;
            }
            if let Ok(Some(st)) = child.try_wait() {
                panic!("server exited early: {st}\nstdout:\n{}\nstderr:\n{}", stdout.lock().unwrap(), stderr.lock().unwrap());
            }
            assert!(Instant::now() < end, "server did not print its URL");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let line = stdout.lock().unwrap().lines().find(|l| l.contains("#s=")).unwrap().to_string();
        assert_eq!(line.split("#s=").nth(1).unwrap().trim(), token, "printed session token must be the one from TSC_UI_TOKEN");
        let http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(40)).build().unwrap();
        Server { child, port, token, dir, _tmp: tmp, stdout, stderr, http, record: Mutex::new(Vec::new()) }
    }

    pub async fn start_default() -> Server {
        Server::start(ServerOpts::default()).await
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Запрос с Bearer-токеном сессии.
    pub fn rb(&self, m: Method, path: &str) -> RequestBuilder {
        self.http.request(m, self.url(path)).bearer_auth(&self.token)
    }

    /// Запрос без авторизации.
    pub fn anon(&self, m: Method, path: &str) -> RequestBuilder {
        self.http.request(m, self.url(path))
    }

    pub async fn send(&self, rb: RequestBuilder) -> R {
        let req = rb.build().expect("build request");
        let label = format!("{} {}", req.method(), req.url().path());
        let resp = self.http.execute(req).await.unwrap_or_else(|e| panic!("{label}: {e}"));
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body = resp.bytes().await.unwrap_or_else(|e| panic!("{label}: body: {e}")).to_vec();
        self.record.lock().unwrap().push((label, format!("{headers:?}\n{}", String::from_utf8_lossy(&body))));
        R { status, headers, body }
    }

    pub async fn get(&self, path: &str) -> R {
        self.send(self.rb(Method::GET, path)).await
    }

    pub async fn post(&self, path: &str) -> R {
        self.send(self.rb(Method::POST, path)).await
    }

    pub async fn post_json(&self, path: &str, body: &Value) -> R {
        self.send(self.rb(Method::POST, path).json(body)).await
    }

    pub async fn put_json(&self, path: &str, body: &Value) -> R {
        self.send(self.rb(Method::PUT, path).json(body)).await
    }

    pub async fn delete(&self, path: &str) -> R {
        self.send(self.rb(Method::DELETE, path)).await
    }

    /// Ждёт состояние движка через GET /api/status.
    pub async fn wait_state(&self, state: &str, timeout: Duration) -> Value {
        poll(&format!("engine state {state}"), timeout, || async {
            let st = self.get("/api/status").await.json();
            (st["state"] == state).then_some(st)
        })
        .await
    }

    pub fn stdout(&self) -> String {
        self.stdout.lock().unwrap().clone()
    }

    pub fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    pub fn read_file(&self, name: &str) -> Option<String> {
        std::fs::read(self.dir.join(name)).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    /// Все ответы сервера (заголовки + тело), которые видел этот клиент.
    pub fn recorded(&self) -> Vec<(String, String)> {
        self.record.lock().unwrap().clone()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Открыть SSE `/api/events?token=` (токен в query — как делает EventSource).
    pub async fn sse(&self) -> Sse {
        let resp = self
            .http
            .get(self.url(&format!("/api/events?token={}", self.token)))
            .send()
            .await
            .expect("sse connect");
        assert_eq!(resp.status().as_u16(), 200, "sse status");
        Sse { resp, buf: Vec::new(), seen: Vec::new() }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ───────────────────────── SSE-клиент ─────────────────────────

#[derive(Clone, Debug)]
pub struct SseEvent {
    pub id: Option<u64>,
    pub event: String,
    pub data: String,
}

impl SseEvent {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.data).unwrap_or_else(|e| panic!("sse data is not JSON ({e}): {}", self.data))
    }
}

pub struct Sse {
    resp: reqwest::Response,
    buf: Vec<u8>,
    /// всё, что уже прочитано (для проверок утечки)
    pub seen: Vec<SseEvent>,
}

fn parse_block(block: &str) -> Option<SseEvent> {
    let (mut id, mut event, mut data) = (None, String::new(), Vec::new());
    for line in block.lines() {
        if let Some(v) = line.strip_prefix("id:") {
            id = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("event:") {
            event = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("data:") {
            data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
        }
    }
    (!event.is_empty() || !data.is_empty()).then(|| SseEvent { id, event, data: data.join("\n") })
}

impl Sse {
    async fn next(&mut self) -> Option<SseEvent> {
        loop {
            if let Some(pos) = self.buf.windows(2).position(|w| w == b"\n\n") {
                let block: Vec<u8> = self.buf.drain(..pos + 2).collect();
                if let Some(ev) = parse_block(&String::from_utf8_lossy(&block)) {
                    self.seen.push(ev.clone());
                    return Some(ev);
                }
                continue;
            }
            match self.resp.chunk().await {
                Ok(Some(c)) => self.buf.extend_from_slice(&c.replace_crlf()),
                _ => return None,
            }
        }
    }

    /// Читает события, пока `pred` не вернёт true; все прочитанные события возвращаются.
    pub async fn collect_until(&mut self, timeout: Duration, mut pred: impl FnMut(&SseEvent) -> bool) -> Vec<SseEvent> {
        let mut out = Vec::new();
        let end = Instant::now() + timeout;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let ev = match tokio::time::timeout(left, self.next()).await {
                Ok(Some(e)) => e,
                Ok(None) => panic!("sse stream closed; got so far: {out:?}"),
                Err(_) => panic!("sse timeout ({timeout:?}); got so far: {out:?}"),
            };
            let done = pred(&ev);
            out.push(ev);
            if done {
                return out;
            }
        }
    }

    /// Дождаться первого события типа `kind`, удовлетворяющего `pred` по JSON.
    pub async fn wait_event(&mut self, kind: &str, timeout: Duration, mut pred: impl FnMut(&Value) -> bool) -> SseEvent {
        let evs = self.collect_until(timeout, |e| e.event == kind && pred(&e.json())).await;
        evs.last().unwrap().clone()
    }
}

/// CRLF -> LF в куске потока (SSE допускает оба; axum шлёт LF).
trait ReplaceCrlf {
    fn replace_crlf(&self) -> Vec<u8>;
}

impl ReplaceCrlf for Bytes {
    fn replace_crlf(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len());
        for (i, b) in self.iter().enumerate() {
            if *b == b'\r' && self.get(i + 1) == Some(&b'\n') {
                continue;
            }
            out.push(*b);
        }
        out
    }
}
