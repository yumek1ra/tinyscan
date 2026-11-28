//! Отправка находок в Telegram: очередь ≤1 сообщения/с, токен не утекает в логи.

use crate::client::base_from_env;
use crate::store::Find;
use regex::Regex;
use reqwest::{Client, StatusCode};
use std::{
    fmt,
    sync::{
        atomic::{AtomicUsize, Ordering::Relaxed},
        Arc, OnceLock, RwLock,
    },
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{sleep, Instant},
};

/// Базовый URL Bot API; подменяется переменной `TSC_BOT_API_BASE`.
pub fn bot_api_base() -> String {
    base_from_env("TSC_BOT_API_BASE", "https://api.telegram.org")
}

/// Секретная строка: `Debug`/`Display` всегда `***`, `Serialize` намеренно нет.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// Единственный способ получить значение — явный вызов (для URL запроса).
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

fn token_patterns() -> &'static [Regex; 2] {
    static P: OnceLock<[Regex; 2]> = OnceLock::new();
    P.get_or_init(|| {
        [
            Regex::new(r"bot\d+:[A-Za-z0-9_-]+").unwrap(),
            Regex::new(r"\d{5,}:[A-Za-z0-9_-]{30,}").unwrap(),
        ]
    })
}

/// Вырезает query (и fragment) из любых URL в тексте: у Telegram CDN в `?token=…` лежит секрет.
pub fn redact_url(s: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(https?://[^\s?#"\x27)<>]+)[?#][^\s"\x27)<>]*"#).unwrap()).replace_all(s, "$1").into_owned()
}

/// Стирает из текста всё, что похоже на токен бота (`bot123:ABC...` и голый `123:ABC...`).
/// Любой текст, уходящий в лог, событие или ответ API, обязан пройти через неё.
pub fn redact(s: &str) -> String {
    let mut out = s.to_string();
    for re in token_patterns() {
        out = re.replace_all(&out, "***").into_owned();
    }
    redact_url(&out)
}

#[derive(Default)]
struct Creds {
    token: Option<Secret>,
    chat_id: Option<String>,
}

struct Inner {
    client: Client,
    creds: RwLock<Creds>,
    /// момент последней отправки; держится на время запроса => строго последовательная очередь
    gate: Mutex<Option<Instant>>,
    pending: AtomicUsize,
}

/// Отправитель в Telegram. Дешёвый `Clone`: все копии делят учётные данные и очередь.
#[derive(Clone)]
pub struct TgSender(Arc<Inner>);

impl fmt::Debug for TgSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TgSender").field("token", &"***").field("configured", &self.is_configured()).finish()
    }
}

impl TgSender {
    pub fn new(client: Client, token: Option<String>, chat_id: Option<String>) -> Self {
        let creds = Creds { token: token.filter(|t| !t.is_empty()).map(Secret::new), chat_id: chat_id.filter(|c| !c.is_empty()) };
        Self(Arc::new(Inner { client, creds: RwLock::new(creds), gate: Mutex::new(None), pending: AtomicUsize::new(0) }))
    }

    /// Из окружения (TG_BOT_TOKEN / TG_CHAT_ID).
    pub fn from_env(client: Client) -> Self {
        Self::new(client, std::env::var("TG_BOT_TOKEN").ok(), std::env::var("TG_CHAT_ID").ok())
    }

    /// Сменить только токен, chat_id остаётся.
    pub fn set_token(&self, token: Option<String>) {
        self.0.creds.write().unwrap_or_else(|e| e.into_inner()).token = token.filter(|t| !t.is_empty()).map(Secret::new);
    }

    /// Сменить только chat_id, токен остаётся.
    pub fn set_chat_id(&self, chat_id: Option<String>) {
        self.0.creds.write().unwrap_or_else(|e| e.into_inner()).chat_id = chat_id.filter(|c| !c.is_empty());
    }

    pub fn is_configured(&self) -> bool {
        let c = self.0.creds.read().unwrap_or_else(|e| e.into_inner());
        c.token.is_some() && c.chat_id.is_some()
    }

    pub fn token_set(&self) -> bool {
        self.0.creds.read().unwrap_or_else(|e| e.into_inner()).token.is_some()
    }

    pub fn chat_id(&self) -> Option<String> {
        self.0.creds.read().unwrap_or_else(|e| e.into_inner()).chat_id.clone()
    }

    fn sanitize(&self, s: &str) -> String {
        let mut out = s.to_string();
        if let Some(t) = &self.0.creds.read().unwrap_or_else(|e| e.into_inner()).token {
            out = out.replace(t.expose(), "***");
        }
        redact(&out)
    }

    /// Отправка текста (HTML) с соблюдением ≤1 msg/с. Ошибка — уже санированный текст.
    pub async fn send_text(&self, text: &str) -> Result<(), String> {
        self.0.pending.fetch_add(1, Relaxed);
        let r = self.send_inner(text).await;
        self.0.pending.fetch_sub(1, Relaxed);
        r
    }

    pub async fn send_hit(&self, find: &Find) -> Result<(), String> {
        self.send_text(&format_hit(find)).await
    }

    /// Для `POST /api/telegram/test`.
    pub async fn send_test(&self) -> Result<(), String> {
        self.send_text("Tinyscan: тестовое сообщение").await
    }

    async fn send_inner(&self, text: &str) -> Result<(), String> {
        let (token, chat) = {
            let c = self.0.creds.read().unwrap_or_else(|e| e.into_inner());
            match (&c.token, &c.chat_id) {
                (Some(t), Some(c)) => (t.clone(), c.clone()),
                _ => return Err("Telegram не настроен (нет токена или chat_id)".into()),
            }
        };
        let url = format!("{}/bot{}/sendMessage", bot_api_base(), token.expose());
        let body = serde_json::json!({
            "chat_id": chat,
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
        });

        let mut gate = self.0.gate.lock().await;
        let mut last_err = String::new();
        for _ in 0..3 {
            if let Some(t) = *gate {
                let min_gap = Duration::from_millis(1100);
                let el = t.elapsed();
                if el < min_gap {
                    sleep(min_gap - el).await;
                }
            }
            let sent = self.0.client.post(&url).json(&body).send().await;
            *gate = Some(Instant::now());
            let resp = match sent {
                Ok(r) => r,
                Err(e) => {
                    // URL с токеном наружу не отдаём: без URL + вид ошибки
                    let kind = if e.is_timeout() {
                        "timeout"
                    } else if e.is_connect() {
                        "connect"
                    } else {
                        "request"
                    };
                    last_err = self.sanitize(&format!("сетевая ошибка ({kind}): {}", e.without_url()));
                    sleep(Duration::from_secs(3)).await;
                    continue;
                }
            };
            let status = resp.status();
            if status.is_success() {
                return Ok(());
            }
            let v: serde_json::Value = resp.json().await.unwrap_or_default();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let s = v["parameters"]["retry_after"].as_u64().unwrap_or(5);
                last_err = "Bot API 429: Too Many Requests".into();
                sleep(Duration::from_secs(s.min(60) + 1)).await;
                continue;
            }
            return Err(self.sanitize(&format!("Bot API {}: {}", status.as_u16(), v["description"].as_str().unwrap_or("?"))));
        }
        Err(last_err)
    }
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Текст сообщения о находке (HTML).
pub fn format_hit(f: &Find) -> String {
    format!(
        "<b>{}</b>\nhttps://t.me/{}\nподписчиков: {} · постов на странице: {} · последний пост #{}\n{}",
        esc(&f.title),
        f.name,
        f.subs.unwrap_or(0), // нет счётчика = Telegram пишет «no subscribers» = 0
        f.posts,
        f.last_id,
        esc(&f.snippet)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "1234567:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[test]
    fn secret_debug_and_display_are_masked() {
        let s = Secret::new(TOKEN);
        assert_eq!(format!("{s:?}"), "***");
        assert_eq!(format!("{s}"), "***");
        let tg = TgSender::new(Client::new(), Some(TOKEN.into()), Some("1".into()));
        assert!(!format!("{tg:?}").contains("AAAA"));
    }

    #[test]
    fn redact_hides_token_in_any_form() {
        let url = format!("error sending request for url (https://api.telegram.org/bot{TOKEN}/sendMessage)");
        let r = redact(&url);
        assert!(!r.contains("AAAA") && !r.contains("1234567"), "{r}");
        let bare = redact(&format!("token={TOKEN} done"));
        assert_eq!(bare, "token=*** done");
        assert_eq!(redact("обычный текст 12345"), "обычный текст 12345");
    }

    #[test]
    fn format_hit_escapes_html() {
        let f = Find {
            name: "mychan".into(),
            url: "https://t.me/mychan".into(),
            title: "A <b> & B".into(),
            subs: None,
            posts: 2,
            last_id: 5,
            snippet: "x<y".into(),
            found_at: 1,
            sent: false,
            source: "scan".into(),
        };
        let t = format_hit(&f);
        assert!(t.contains("A &lt;b&gt; &amp; B") && t.contains("подписчиков: 0") && t.contains("x&lt;y"), "{t}");
    }

    #[test]
    fn redact_url_strips_query_of_cdn_links() {
        let t = "fail https://cdn4.telesco.pe/file/a.mp4?token=SECRET&x=1 and (https://t.me/x#frag) done";
        let r = redact(t);
        assert!(!r.contains("SECRET") && !r.contains("frag") && r.contains("https://cdn4.telesco.pe/file/a.mp4"), "{r}");
        assert_eq!(redact_url("https://a.b/c?d=1"), "https://a.b/c");
    }
}
