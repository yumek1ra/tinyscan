//! HTTP-клиент и проверка одного имени через https://t.me/s/<name>.

use crate::parser::{parse, Hit, Parsers};
use reqwest::{redirect::Policy, Client, StatusCode};
use rand::Rng;
use std::{
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
        Mutex,
    },
    time::{Duration, Instant},
};

/// Базовый URL t.me; подменяется переменной `TSC_TME_BASE` (офлайн-тесты).
pub fn tme_base() -> String {
    base_from_env("TSC_TME_BASE", "https://t.me")
}

pub(crate) fn base_from_env(var: &str, default: &str) -> String {
    match std::env::var(var) {
        Ok(v) if !v.trim().is_empty() => v.trim().trim_end_matches('/').to_string(),
        _ => default.to_string(),
    }
}

pub fn build_client() -> Client {
    Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36")
        .build()
        .expect("http client")
}

pub enum Outcome {
    Miss,
    Hit(Hit),
    Limited(Duration),
    Failed,
}

/// Максимальный размер тела страницы, которое мы читаем.
const MAX_BODY: usize = 2 * 1024 * 1024;

/// Читает тело не больше `max` байт; больше или ошибка чтения — None.
async fn read_limited(mut resp: reqwest::Response, max: usize) -> Option<String> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len() + chunk.len() > max {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Разрешён ли URL медиа для прокси: https, без userinfo и нестандартного порта,
/// хост (после разбора URL) строго `telesco.pe`, `*.telesco.pe`, `cdn-telegram.org` или `*.cdn-telegram.org`.
///
/// Тестовый хук: если задана переменная `TSC_ALLOW_TEST_MEDIA_HOST=127.0.0.1:порт`, то
/// `http://127.0.0.1:порт/…` (ровно этот host:port) тоже разрешён. Для боевого запуска
/// переменную не задавать; в тестах её выставляют на адрес локального мок-CDN.
pub fn is_allowed_media_url(u: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(u) else { return false };
    if let Ok(allow) = std::env::var("TSC_ALLOW_TEST_MEDIA_HOST") {
        if !allow.is_empty() && url.scheme() == "http" && url.username().is_empty() {
            if let (Some(h), Some(p)) = (url.host_str(), url.port()) {
                if format!("{h}:{p}") == allow {
                    return true;
                }
            }
        }
    }
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else { return false };
    let host = host.to_ascii_lowercase();
    ["telesco.pe", "cdn-telegram.org"].iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Клиент для медиа-прокси: без редиректов и cookies, без Referer, таймаут 20 с.
pub fn build_media_client() -> Client {
    Client::builder()
        .no_proxy() // прокси из окружения не должен видеть CDN-адреса с ?token=
        .redirect(Policy::none())
        .timeout(Duration::from_secs(20))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36")
        .build()
        .expect("media client")
}

/// Результат загрузки страницы `t.me/s/<name>`.
pub enum Fetch {
    Html(String),
    /// 429 с Retry-After
    Limited(Duration),
    /// редирект (имя свободно / не публичный канал / удалён)
    Redirect,
    /// сеть, статус или размер; текст не содержит URL (токена там и нет, но URL не отдаём)
    Failed(String),
}

/// Один запрос к `{tme_base}/s/{name}`: без редиректов, тело не больше 2 МБ.
pub async fn fetch_html(client: &Client, name: &str) -> Fetch {
    let resp = match client.get(format!("{}/s/{name}", tme_base())).send().await {
        Ok(r) => r,
        Err(e) => return Fetch::Failed(format!("сетевая ошибка: {}", e.without_url())),
    };
    match resp.status() {
        StatusCode::OK => match read_limited(resp, MAX_BODY).await {
            Some(html) => Fetch::Html(html),
            None => Fetch::Failed("ответ t.me слишком большой или оборван".into()),
        },
        StatusCode::TOO_MANY_REQUESTS => {
            let secs = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(30);
            Fetch::Limited(Duration::from_secs(secs))
        }
        s if s.is_redirection() => Fetch::Redirect,
        s => Fetch::Failed(format!("HTTP {}", s.as_u16())),
    }
}

pub async fn check(client: &Client, p: &Parsers, name: &str, max_subs: u64) -> Outcome {
    match fetch_html(client, name).await {
        Fetch::Html(html) => parse(p, name, &html, max_subs).map_or(Outcome::Miss, Outcome::Hit),
        Fetch::Limited(d) => Outcome::Limited(d),
        Fetch::Redirect => Outcome::Miss,
        Fetch::Failed(_) => Outcome::Failed,
    }
}

/// Общее состояние ограничений на всех воркеров: пауза после 429, strikes, джиттер.
pub struct Limiter {
    pause_until: Mutex<Instant>,
    /// когда началась последняя пауза (для отсева устаревших 429)
    pause_began: Mutex<Option<Instant>>,
    strikes: AtomicU32,
    max_backoff_s: AtomicU64,
    jitter_pct: AtomicU64,
}

/// Результат `Limiter::on_limited`.
#[derive(Clone, Copy, Debug)]
pub struct Backoff {
    pub retry_after: Duration,
    pub backoff: Duration,
    pub strikes: u32,
}

impl Limiter {
    pub fn new(max_backoff_s: u64, jitter_pct: u64) -> Self {
        Self {
            pause_until: Mutex::new(Instant::now()),
            pause_began: Mutex::new(None),
            strikes: AtomicU32::new(0),
            max_backoff_s: AtomicU64::new(max_backoff_s),
            jitter_pct: AtomicU64::new(jitter_pct),
        }
    }

    pub fn set_params(&self, max_backoff_s: u64, jitter_pct: u64) {
        self.max_backoff_s.store(max_backoff_s, Relaxed);
        self.jitter_pct.store(jitter_pct, Relaxed);
    }

    /// Сколько ещё ждать до конца общей паузы (0 — можно работать).
    pub fn remaining(&self) -> Duration {
        self.pause_until.lock().unwrap_or_else(|e| e.into_inner()).saturating_duration_since(Instant::now())
    }

    pub fn strikes(&self) -> u32 {
        self.strikes.load(Relaxed)
    }

    /// Успешный ответ сбрасывает счётчик подряд идущих 429, только если запрос начат
    /// после конца последней паузы; «устаревший» ответ (запрос ушёл до 429) strikes не трогает.
    pub fn on_ok(&self, started: Instant) {
        if started >= *self.pause_until.lock().unwrap_or_else(|e| e.into_inner()) {
            self.strikes.store(0, Relaxed);
        }
    }

    /// 429: пауза = max(Retry-After, 15с << strikes), не больше `max_backoff_s`.
    /// `started` — момент старта запроса: 429 на запрос, начатый до начала текущей паузы,
    /// не наращивает strikes (симметрично `on_ok`).
    pub fn on_limited(&self, retry_after: Duration, started: Instant) -> Backoff {
        let mut began = self.pause_began.lock().unwrap_or_else(|e| e.into_inner());
        let stale = began.is_some_and(|b| started < b);
        let n = if stale { self.strikes.load(Relaxed).max(1) } else { self.strikes.fetch_add(1, Relaxed) + 1 };
        if !stale {
            *began = Some(Instant::now());
        }
        let cap = Duration::from_secs(self.max_backoff_s.load(Relaxed));
        let backoff = retry_after.max(Duration::from_secs(15u64 << n.min(6))).min(cap);
        let until = Instant::now() + backoff;
        let mut p = self.pause_until.lock().unwrap_or_else(|e| e.into_inner());
        if until > *p {
            *p = until;
        }
        Backoff { retry_after, backoff, strikes: n }
    }

    /// Пауза воркера между запросами: `delay_ms` плюс случайный джиттер 0..=jitter_pct%.
    pub fn jittered(&self, delay_ms: u64) -> Duration {
        let max_extra = delay_ms * self.jitter_pct.load(Relaxed).min(100) / 100;
        let extra = if max_extra == 0 { 0 } else { rand::thread_rng().gen_range(0..=max_extra) };
        Duration::from_millis(delay_ms + extra)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_backoff_grows_and_is_capped() {
        let l = Limiter::new(100, 0);
        assert_eq!(l.on_limited(Duration::from_secs(1), Instant::now()).backoff, Duration::from_secs(30));
        assert_eq!(l.on_limited(Duration::from_secs(1), Instant::now()).backoff, Duration::from_secs(60));
        assert_eq!(l.on_limited(Duration::from_secs(500), Instant::now()).backoff, Duration::from_secs(100));
        assert!(l.remaining() > Duration::from_secs(90));
        l.on_ok(Instant::now() + Duration::from_secs(1000));
        assert_eq!(l.strikes(), 0);
    }

    #[test]
    fn limiter_jitter_stays_in_range() {
        let l = Limiter::new(600, 50);
        for _ in 0..200 {
            let d = l.jittered(1000);
            assert!((1000..=1500).contains(&(d.as_millis() as u64)));
        }
        assert_eq!(Limiter::new(600, 0).jittered(700), Duration::from_millis(700));
    }
}

#[cfg(test)]
mod stale_tests {
    use super::*;

    #[test]
    fn stale_ok_does_not_reset_strikes_but_fresh_does() {
        let l = Limiter::new(600, 0);
        let before = Instant::now(); // запрос ушёл до 429
        l.on_limited(Duration::from_secs(1), Instant::now());
        assert_eq!(l.strikes(), 1);
        l.on_ok(before);
        assert_eq!(l.strikes(), 1, "стейл-ответ не сбрасывает");
        l.on_ok(Instant::now()); // начат до конца паузы
        assert_eq!(l.strikes(), 1);
        let fresh = *l.pause_until.lock().unwrap_or_else(|e| e.into_inner()) + Duration::from_millis(1);
        l.on_ok(fresh);
        assert_eq!(l.strikes(), 0, "свежий сбрасывает");
    }
}

#[cfg(test)]
mod stale_limited_tests {
    use super::*;

    #[test]
    fn stale_429_does_not_increase_strikes() {
        let l = Limiter::new(600, 0);
        let t0 = Instant::now(); // оба запроса ушли до первой паузы
        std::thread::sleep(Duration::from_millis(2));
        l.on_limited(Duration::from_secs(1), t0);
        l.on_limited(Duration::from_secs(1), t0);
        assert_eq!(l.strikes(), 1);
        l.on_limited(Duration::from_secs(1), Instant::now());
        assert_eq!(l.strikes(), 2);
    }

    #[tokio::test]
    async fn body_over_limit_is_rejected() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for conn in l.incoming().flatten() {
                let mut s = conn;
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let body = "x".repeat(5000);
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        let c = build_client();
        let big = c.get(format!("http://{addr}/")).send().await.unwrap();
        assert!(read_limited(big, 1000).await.is_none());
        let ok = c.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(read_limited(ok, 10_000).await.unwrap().len(), 5000);
    }

    #[test]
    fn media_url_whitelist_is_strict() {
        let cases = [
            ("https://cdn4.telesco.pe/file/a.jpg?token=1", true),
            ("https://telesco.pe/x", true),
            ("https://CDN4.TELESCO.PE/x", true),
            ("https://cdn-telegram.org/x", true),
            ("https://a.b.cdn-telegram.org/x", true),
            ("https://telesco.pe@evil.com/x", false),
            ("https://user:pw@cdn4.telesco.pe/x", false),
            ("https://telesco.pe.evil.com/x", false),
            ("http://cdn4.telesco.pe/x", false),
            ("https://evil.com/telesco.pe", false),
            ("https://xcdn-telegram.org/x", false),
            ("https://xtelesco.pe/x", false),
            ("https://cdn4.telesco.pe:8443/x", false),
            ("ftp://cdn4.telesco.pe/x", false),
            ("https://127.0.0.1/x", false),
            ("not a url", false),
            ("//cdn4.telesco.pe/x", false),
        ];
        for (u, want) in cases {
            assert_eq!(is_allowed_media_url(u), want, "{u}");
        }
    }
}
