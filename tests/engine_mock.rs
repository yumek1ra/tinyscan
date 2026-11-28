//! Engine против мока t.me и мока Bot API (TSC_TME_BASE / TSC_BOT_API_BASE).
//! Переменные окружения общие для процесса, поэтому каждый тест берёт `env_guard()`.

mod common;

use common::*;
use std::{sync::Arc, time::Duration};
use tinyscan::{
    client::build_client,
    config::AppConfig,
    engine::{Engine, Event, RunState},
    sender::TgSender,
    store::{Find, FindQuery, Store},
};

const WAIT: Duration = Duration::from_secs(20);

fn cfg(limit: u64, concurrency: usize, delay_ms: u64) -> AppConfig {
    let mut c = AppConfig::default();
    c.limits.limit = limit;
    c.limits.concurrency = concurrency;
    c.limits.delay_ms = delay_ms;
    c.limits.jitter_pct = 0;
    c
}

fn engine(cfg: AppConfig, creds: Option<(&str, &str)>) -> (Arc<Engine>, TempDir) {
    let dir = TempDir::new("eng");
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let sender = TgSender::new(build_client(), creds.map(|c| c.0.to_string()), creds.map(|c| c.1.to_string()));
    (Engine::new(cfg, store, sender), dir)
}

async fn wait_idle(e: &Engine) {
    wait_until("engine idle", WAIT, || e.status().state == RunState::Idle).await;
}

fn all_finds(e: &Engine) -> Vec<Find> {
    e.store.list_finds(&FindQuery { q: String::new(), sort: "name".into(), desc: false, offset: 0, limit: 500 }).items
}

fn drain(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<Event> {
    let mut v = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        v.push(ev);
    }
    v
}

/// Прогон `limit` проверок, на каждое имя мок отдаёт страницу `fixture`.
async fn scan_fixture(fixture: &'static str, limit: u64) -> (tinyscan::engine::Status, Vec<Find>) {
    let _g = env_guard().await;
    let tme = TmeMock::start(move |_, _| Reply::Page(fixture), 0).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(limit, 2, 300), None);
    e.start().unwrap();
    wait_idle(&e).await;
    (e.status(), all_finds(&e))
}

// ───────────────────────── что считается находкой ─────────────────────────

#[tokio::test]
async fn channel_with_posts_and_few_subscribers_is_a_hit() {
    let (st, finds) = scan_fixture("channel_posts.html", 3).await;
    assert_eq!((st.checked, st.hits, st.misses), (3, 3, 0), "{st:?}");
    assert_eq!(finds.len(), 3);
    for f in &finds {
        assert_eq!((f.subs, f.posts, f.last_id), (Some(3), 3, 3), "{f:?}");
        assert_eq!((f.title.as_str(), f.snippet.as_str()), ("Test & Co", "hello world 3"));
        assert_eq!(f.url, format!("https://t.me/{}", f.name));
        assert_eq!((f.source.as_str(), f.sent), ("scan", false));
        assert!(f.found_at > 0);
    }
}

#[tokio::test]
async fn hit_events_are_emitted_once_per_find() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Page("channel_posts.html"), 0).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(4, 2, 300), None);
    let mut rx = e.subscribe();
    e.start().unwrap();
    wait_idle(&e).await;
    let events = drain(&mut rx);
    let hits: Vec<_> = events.iter().filter_map(|ev| if let Event::Hit { find } = ev { Some(find.name.clone()) } else { None }).collect();
    assert_eq!(hits.len(), 4);
    let mut names = all_finds(&e).into_iter().map(|f| f.name).collect::<Vec<_>>();
    let mut got = hits;
    names.sort();
    got.sort();
    assert_eq!(got, names);
}

#[tokio::test]
async fn service_messages_are_not_counted_as_posts() {
    let (st, finds) = scan_fixture("channel_mixed_service.html", 2).await;
    assert_eq!(st.hits, 2, "{st:?}");
    // сервисные сообщения: 1, 2 и 4; настоящий пост только #3
    for f in &finds {
        assert_eq!((f.posts, f.last_id), (1, 3), "{f:?}");
    }
}

#[tokio::test]
async fn channel_with_only_channel_created_is_not_a_hit() {
    let (st, finds) = scan_fixture("channel_created_only.html", 3).await;
    assert_eq!((st.checked, st.hits, st.misses), (3, 0, 3), "{st:?}");
    assert!(finds.is_empty());
}

#[tokio::test]
async fn channel_with_more_than_max_subs_is_not_a_hit() {
    let (st, finds) = scan_fixture("channel_many_subs.html", 3).await; // «1.2K»
    assert_eq!((st.hits, st.misses), (0, 3), "{st:?}");
    assert!(finds.is_empty());
}

#[tokio::test]
async fn channel_without_posts_is_not_a_hit() {
    let (st, finds) = scan_fixture("channel_no_posts.html", 3).await;
    assert_eq!((st.hits, st.misses), (0, 3), "{st:?}");
    assert!(finds.is_empty());
}

#[tokio::test]
async fn channel_without_counter_counts_as_zero_subscribers_and_is_a_hit() {
    let (st, finds) = scan_fixture("channel_no_counter.html", 2).await;
    assert_eq!(st.hits, 2, "{st:?}");
    assert!(finds.iter().all(|f| f.subs.is_none() && f.posts == 2));
}

#[tokio::test]
async fn redirect_means_miss() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(4, 2, 300), None);
    e.start().unwrap();
    wait_idle(&e).await;
    let st = e.status();
    assert_eq!((st.checked, st.hits, st.misses, st.failed, st.limited), (4, 0, 4, 0, 0), "{st:?}");
}

// ───────────────────────── лимит, параллельность ─────────────────────────

#[tokio::test]
async fn limit_is_exact_both_in_counters_and_in_requests_sent() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 30).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(7, 4, 300), None);
    e.start().unwrap();
    wait_idle(&e).await;
    assert_eq!(e.status().checked, 7);
    assert_eq!(tme.total(), 7, "engine must not send more requests than limit");
    let names = tme.names();
    let uniq: std::collections::HashSet<_> = names.iter().collect();
    assert_eq!(uniq.len(), names.len(), "a name must not be checked twice");
}

#[tokio::test]
async fn concurrency_is_not_exceeded_and_is_actually_used() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 400).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(9, 3, 300), None);
    e.start().unwrap();
    wait_idle(&e).await;
    assert_eq!(tme.max_concurrent(), 3, "mock must observe exactly the configured parallelism");
}

#[tokio::test]
async fn concurrency_one_never_overlaps_requests() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 150).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(4, 1, 300), None);
    e.start().unwrap();
    wait_idle(&e).await;
    assert_eq!(tme.max_concurrent(), 1);
    assert_eq!(tme.total(), 4);
}

// ───────────────────────── 429 и общий backoff ─────────────────────────

#[tokio::test]
async fn after_429_all_workers_stay_silent_until_the_shared_pause_ends() {
    let _g = env_guard().await;
    // первый запрос получает 429 + Retry-After: 2, остальные — 302
    let tme = TmeMock::start(|_, idx| if idx == 0 { Reply::Limited(2) } else { Reply::Redirect }, 0).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let mut c = cfg(0, 3, 300);
    c.limits.max_backoff_s = 15; // нижняя граница по validate: пауза = 15 с
    let (e, _dir) = engine(c, None);
    let mut rx = e.subscribe();
    e.start().unwrap();

    wait_until("first three requests", WAIT, || tme.total() >= 3).await;
    wait_until("backoff state", WAIT, || e.status().state == RunState::Backoff).await;
    let limited_at = std::time::Instant::now();
    let st = e.status();
    // st.strikes здесь не проверяем: ответы 302 воркеров, чьи запросы ушли до 429, вызывают on_ok()
    // и обнуляют счётчик (см. отчёт); strikes проверяется по событию limited ниже.
    assert_eq!(st.limited, 1, "{st:?}");
    assert!(st.backoff_until.is_some(), "{st:?}");
    assert!(!e.store.seen_contains(&tme.names()[0]), "the name that got 429 must be forgotten, not marked as seen");
    let ev = drain(&mut rx)
        .into_iter()
        .find_map(|ev| if let Event::Limited { retry_after_s, backoff_s, strikes, until } = ev { Some((retry_after_s, backoff_s, strikes, until)) } else { None })
        .expect("limited event");
    assert_eq!((ev.0, ev.1, ev.2), (2, 15, 1));
    assert!(ev.3 >= tinyscan::store::now_secs() + 10, "until must be about now+15s, got {}", ev.3);

    // воркеры спят дольше, чем delay_ms*jitter: если бы пауза не работала, они бы уже постучались
    let n = tme.total();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(tme.total(), n, "workers must not hit t.me during the shared backoff");
    assert_eq!(e.status().state, RunState::Backoff);

    // после паузы работа возобновляется сама
    wait_until("requests resume after backoff", Duration::from_secs(25), || tme.total() > n).await;
    assert!(limited_at.elapsed() >= Duration::from_secs(13), "resumed too early: {:?}", limited_at.elapsed());
    e.stop().unwrap();
    wait_idle(&e).await;
}

#[tokio::test]
async fn a_limited_request_is_not_counted_as_checked() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Limited(2), 0).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(0, 1, 300), None);
    e.start().unwrap();
    wait_until("limited counter", WAIT, || e.status().limited >= 1).await;
    let st = e.status();
    assert_eq!((st.checked, st.hits, st.misses), (0, 0, 0), "{st:?}");
    e.stop().unwrap();
    wait_idle(&e).await;
}

// ───────────────────────── pause / resume / stop ─────────────────────────

#[tokio::test]
async fn pause_silences_requests_and_resume_restores_them() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(0, 2, 300), None);
    e.start().unwrap();
    wait_until("some requests", WAIT, || tme.total() >= 2).await;

    assert_eq!(e.pause().unwrap().state, RunState::Paused);
    tokio::time::sleep(Duration::from_millis(800)).await; // доделываются уже начатые запросы и сон воркеров
    let n = tme.total();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(tme.total(), n, "no requests while paused");

    assert_eq!(e.resume().unwrap().state, RunState::Running);
    wait_until("requests after resume", WAIT, || tme.total() > n).await;
    e.stop().unwrap();
    wait_idle(&e).await;
}

#[tokio::test]
async fn stop_ends_the_run_and_nothing_is_sent_afterwards() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(0, 2, 300), None);
    e.start().unwrap();
    wait_until("some requests", WAIT, || tme.total() >= 2).await;
    assert_eq!(e.stop().unwrap().state, RunState::Stopping);
    wait_idle(&e).await;
    let n = tme.total();
    assert_eq!(e.status().checked as usize, n, "every request that left must have been counted");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(tme.total(), n, "no requests after stop");
}

#[tokio::test]
async fn stop_while_paused_still_terminates() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    set_bases(&tme.base, "http://127.0.0.1:9");
    let (e, _dir) = engine(cfg(0, 2, 300), None);
    e.start().unwrap();
    wait_until("some requests", WAIT, || tme.total() >= 1).await;
    e.pause().unwrap();
    e.stop().unwrap();
    wait_idle(&e).await;
}

// ───────────────────────── Bot API: темп и секретность ─────────────────────────

#[tokio::test]
async fn consecutive_bot_api_sends_are_at_least_one_second_apart() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Page("channel_posts.html"), 0).await;
    let bot = BotMock::start(BotReply::Ok, vec![]).await;
    set_bases(&tme.base, &bot.base);
    let (e, _dir) = engine(cfg(4, 4, 300), Some((TOKEN, CHAT)));
    e.start().unwrap();
    wait_idle(&e).await; // Idle наступает после опустошения очереди отправки

    let reqs = bot.requests();
    assert_eq!(reqs.len(), 4, "one message per find");
    for r in &reqs {
        assert_eq!(r.method, "POST");
        assert_eq!(r.path, format!("/bot{TOKEN}/sendMessage"), "the mock must really receive the token, otherwise the leak tests prove nothing");
        assert!(r.body.contains(CHAT), "{}", r.body);
    }
    for w in reqs.windows(2) {
        let gap = w[1].at.duration_since(w[0].at);
        assert!(gap >= Duration::from_millis(1000), "sends only {gap:?} apart");
    }
    assert!(all_finds(&e).iter().all(|f| f.sent), "successfully delivered finds must be marked sent");
}

#[tokio::test]
async fn manual_sends_share_the_same_one_per_second_queue() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let bot = BotMock::start(BotReply::Ok, vec![]).await;
    set_bases(&tme.base, &bot.base);
    let (e, _dir) = engine(AppConfig::default(), Some((TOKEN, CHAT)));
    let (a, b, c) = tokio::join!(e.send_test(), e.send_test(), e.send_test());
    assert!(a.is_ok() && b.is_ok() && c.is_ok(), "{a:?} {b:?} {c:?}");
    let reqs = bot.requests();
    assert_eq!(reqs.len(), 3);
    for w in reqs.windows(2) {
        assert!(w[1].at.duration_since(w[0].at) >= Duration::from_millis(1000));
    }
}

#[tokio::test]
async fn resend_delivers_a_stored_find_and_rejects_unknown_names() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let bot = BotMock::start(BotReply::Ok, vec![]).await;
    set_bases(&tme.base, &bot.base);
    let (e, _dir) = engine(AppConfig::default(), Some((TOKEN, CHAT)));
    let f = Find {
        name: "stored1".into(),
        url: "https://t.me/stored1".into(),
        title: "Stored".into(),
        subs: Some(1),
        posts: 1,
        last_id: 1,
        snippet: "s".into(),
        found_at: 1,
        sent: false,
        source: "scan".into(),
    };
    e.store.add_find(&f).unwrap();
    assert_eq!(e.resend("stored1").await, Ok(()));
    assert!(bot.requests()[0].body.contains("https://t.me/stored1"));
    assert!(e.store.get_find("stored1").unwrap().sent);
    assert!(e.resend("nope12345").await.is_err());
    assert_eq!(bot.count(), 1, "unknown name must not reach Bot API");
}

#[tokio::test]
async fn bot_api_401_does_not_leak_the_token_anywhere() {
    assert_detector_is_sane();
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Page("channel_posts.html"), 0).await;
    // враждебный сервер возвращает путь запроса (с токеном) прямо в description
    let bot = BotMock::start(BotReply::UnauthorizedEcho, vec![]).await;
    set_bases(&tme.base, &bot.base);
    let (e, _dir) = engine(cfg(3, 3, 300), Some((TOKEN, CHAT)));
    let mut rx = e.subscribe();
    e.start().unwrap();
    wait_idle(&e).await;
    let manual = e.send_test().await;
    let st = e.status();

    assert!(bot.requests().iter().all(|r| r.path.contains(TOKEN)), "mock must have been sent the token");
    assert!(bot.requests().iter().any(|r| r.reply.contains(NEEDLE)), "mock really echoes the token back");

    let mut sources: Vec<(String, String)> = Vec::new();
    let events = drain(&mut rx);
    let tg_errors: Vec<_> = events.iter().filter_map(|ev| if let Event::Tg { ok: false, error } = ev { error.clone() } else { None }).collect();
    assert!(!tg_errors.is_empty() && tg_errors.iter().all(|m| m.contains("401")), "{tg_errors:?}");
    for ev in &events {
        sources.push(("event json".into(), serde_json::to_string(ev).unwrap()));
        sources.push(("event debug".into(), format!("{ev:?}")));
    }
    for l in e.log_tail(0) {
        sources.push(("log".into(), format!("{l:?}")));
    }
    sources.push(("send_test result".into(), format!("{manual:?}")));
    sources.push(("status".into(), format!("{st:?}")));
    sources.push(("engine sender debug".into(), format!("{:?}", e.sender)));
    assert!(manual.is_err());
    assert_eq!(find_leak(&sources), None);
}

#[tokio::test]
async fn bot_api_401_error_text_is_exactly_what_the_contract_says() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let bot = BotMock::start(BotReply::Unauthorized, vec![]).await;
    set_bases(&tme.base, &bot.base);
    let (e, _dir) = engine(AppConfig::default(), Some((TOKEN, CHAT)));
    assert_eq!(e.send_test().await, Err("Bot API 401: Unauthorized".to_string()));
}

#[tokio::test]
async fn unconfigured_telegram_sends_nothing_and_reports_an_error() {
    let _g = env_guard().await;
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let bot = BotMock::start(BotReply::Ok, vec![]).await;
    set_bases(&tme.base, &bot.base);
    let (e, _dir) = engine(AppConfig::default(), None);
    assert!(e.send_test().await.is_err());
    assert_eq!(bot.count(), 0);
}
