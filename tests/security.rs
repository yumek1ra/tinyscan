//! Безопасность: bind, Host/Origin-guard, токен сессии, заголовки, лимит тела
//! и неутекание токена бота. Тесты идут против настоящего бинаря с `--ui --port 0`.

mod common;

use axum::http::Method;
use common::*;
use serde_json::json;
use std::{process::Command, time::Duration};

const WAIT: Duration = Duration::from_secs(25);
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' blob:; media-src 'self' blob:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

fn assert_security_headers(label: &str, r: &R) {
    assert_eq!(r.hdr("content-security-policy"), CSP, "{label}: CSP");
    assert_eq!(r.hdr("x-content-type-options"), "nosniff", "{label}: nosniff");
    assert_eq!(r.hdr("referrer-policy"), "no-referrer", "{label}: referrer-policy");
    assert_eq!(r.hdr("cache-control"), "no-store", "{label}: cache-control");
}

// ───────────────────────── bind ─────────────────────────

fn listening_addrs(port: u16, pid: u32) -> Vec<String> {
    let suffix = format!(":{port}");
    if cfg!(windows) {
        let out = Command::new("netstat").args(["-ano"]).output().expect("netstat");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains("LISTENING"))
            .filter_map(|l| {
                let cols: Vec<&str> = l.split_whitespace().collect();
                (cols.len() >= 5 && cols[1].ends_with(&suffix) && cols[4] == pid.to_string()).then(|| cols[1].to_string())
            })
            .collect()
    } else {
        let out = Command::new("ss").args(["-ltn"]).output().expect("ss");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split_whitespace().nth(3).filter(|a| a.ends_with(&suffix)).map(str::to_string))
            .collect()
    }
}

#[tokio::test]
async fn server_listens_on_loopback_only() {
    let srv = Server::start_default().await;
    let addrs = listening_addrs(srv.port, srv.pid());
    assert!(!addrs.is_empty(), "netstat must show the listener on port {}", srv.port);
    assert!(addrs.iter().all(|a| *a == format!("127.0.0.1:{}", srv.port)), "listening on {addrs:?}");
}

// ───────────────────────── Host-guard (DNS rebinding) ─────────────────────────

#[tokio::test]
async fn foreign_host_header_is_403_forbidden_host_even_with_a_valid_token() {
    let srv = Server::start_default().await;
    let p = srv.port;
    for host in [
        "evil.com".to_string(),
        format!("evil.com:{p}"),
        format!("127.0.0.1:{p}.evil.com"),
        format!("127.0.0.1.evil.com:{p}"),
        format!("[::1]:{p}"),
        "127.0.0.1".to_string(),
        format!("127.0.0.1:{}", p.wrapping_add(1)),
        String::new(),
    ] {
        for path in ["/api/status", "/api/config", "/", "/app.js"] {
            let r = srv.send(srv.rb(Method::GET, path).header("Host", host.as_str())).await;
            assert_eq!(r.status, 403, "Host {host:?} on {path}: {}", r.text());
            if path.starts_with("/api") {
                assert_eq!(r.json()["error"], "forbidden_host", "Host {host:?}");
            }
            assert_security_headers(&format!("403 host {host:?}"), &r);
        }
    }
}

#[tokio::test]
async fn foreign_host_wins_over_a_missing_token() {
    let srv = Server::start_default().await;
    let r = srv.send(srv.anon(Method::GET, "/api/status").header("Host", "evil.com")).await;
    assert_eq!(r.status, 403);
}

#[tokio::test]
async fn both_loopback_host_spellings_are_accepted() {
    let srv = Server::start_default().await;
    let p = srv.port;
    for host in [format!("127.0.0.1:{p}"), format!("localhost:{p}")] {
        let r = srv.send(srv.rb(Method::GET, "/api/status").header("Host", host.as_str())).await;
        assert_eq!(r.status, 200, "Host {host}: {}", r.text());
    }
}

#[tokio::test]
async fn foreign_host_on_the_event_stream_is_403() {
    let srv = Server::start_default().await;
    let r = srv.send(srv.anon(Method::GET, "/api/events").query(&[("token", srv.token.as_str())]).header("Host", "evil.com")).await;
    assert_eq!(r.status, 403);
}

// ───────────────────────── Origin-guard (CSRF) ─────────────────────────

#[tokio::test]
async fn foreign_origin_on_state_changing_requests_is_403_and_has_no_effect() {
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    let p = srv.port;
    let origins = ["http://evil.com".to_string(), "null".to_string(), format!("http://127.0.0.1:{}", p + 1), format!("https://127.0.0.1:{p}"), format!("http://127.0.0.1:{p}.evil.com")];
    for origin in &origins {
        for (m, path) in [
            (Method::POST, "/api/run/start"),
            (Method::POST, "/api/preview"),
            (Method::PUT, "/api/config"),
            (Method::PUT, "/api/telegram"),
            (Method::DELETE, "/api/finds/abcde"),
            (Method::POST, "/api/telegram/test"),
        ] {
            let r = srv.send(srv.rb(m.clone(), path).header("Origin", origin.as_str()).header("content-type", "application/json").body("{}")).await;
            assert_eq!(r.status, 403, "{m} {path} Origin {origin}: {}", r.text());
            assert_eq!(r.json()["error"], "forbidden_origin");
            assert_security_headers("403 origin", &r);
        }
    }
    assert_eq!(srv.get("/api/status").await.json()["state"], "idle", "a forbidden POST /api/run/start must not start the engine");
    assert_eq!(tme.total(), 0);
}

#[tokio::test]
async fn own_origin_is_accepted_on_post() {
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    let p = srv.port;
    for origin in [format!("http://127.0.0.1:{p}"), format!("http://localhost:{p}")] {
        let r = srv.send(srv.rb(Method::POST, "/api/preview").header("Origin", origin.as_str()).json(&json!({"count": 1}))).await;
        assert_eq!(r.status, 200, "Origin {origin}: {}", r.text());
    }
}

#[tokio::test]
async fn foreign_origin_on_the_event_stream_is_403() {
    let srv = Server::start_default().await;
    let r = srv.send(srv.anon(Method::GET, "/api/events").query(&[("token", srv.token.as_str())]).header("Origin", "http://evil.com")).await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json()["error"], "forbidden_origin");
    let r = srv.send(srv.rb(Method::GET, "/api/events").header("Origin", "null")).await;
    assert_eq!(r.status, 403);
}

#[tokio::test]
async fn preflight_options_is_403_and_no_cors_headers_are_ever_set() {
    let srv = Server::start_default().await;
    for path in ["/api/config", "/api/run/start", "/api/events", "/"] {
        let r = srv
            .send(
                srv.anon(Method::OPTIONS, path)
                    .header("Origin", "http://evil.com")
                    .header("Access-Control-Request-Method", "POST")
                    .header("Access-Control-Request-Headers", "authorization,content-type"),
            )
            .await;
        assert_eq!(r.status, 403, "OPTIONS {path}");
        assert_security_headers("preflight", &r);
        assert!(r.headers.keys().all(|k| !k.as_str().starts_with("access-control-")), "{:?}", r.headers);
    }
    // даже «свой» OPTIONS с токеном не проходит
    let r = srv.send(srv.rb(Method::OPTIONS, "/api/config")).await;
    assert_eq!(r.status, 403);
    // обычные ответы без CORS-заголовков
    let ok = srv.get("/api/status").await;
    assert!(ok.headers.keys().all(|k| !k.as_str().starts_with("access-control-")));
}

// ───────────────────────── токен сессии ─────────────────────────

#[tokio::test]
async fn wrong_tokens_of_every_shape_are_rejected() {
    let srv = Server::start_default().await;
    let t = srv.token.clone();
    let flip = |s: &str, at: usize| {
        let mut b = s.as_bytes().to_vec();
        b[at] = if b[at] == b'x' { b'y' } else { b'x' };
        String::from_utf8(b).unwrap()
    };
    let candidates = vec![
        flip(&t, 0),
        flip(&t, t.len() - 1),
        flip(&t, t.len() / 2),
        t[..t.len() - 1].to_string(),
        format!("{t}x"),
        format!("{t}{t}"),
        t.to_uppercase(),
        t[..1].to_string(),
        "x".repeat(4096),
        String::new(),
    ];
    for bad in candidates {
        let r = srv.send(srv.http.get(srv.url("/api/status")).header("Authorization", format!("Bearer {bad}"))).await;
        assert_eq!(r.status, 401, "token {:?}", &bad[..bad.len().min(40)]);
        assert_eq!(r.json()["error"], "unauthorized");
    }
    let basic = srv.send(srv.http.get(srv.url("/api/status")).header("Authorization", format!("Basic {t}"))).await;
    assert_eq!(basic.status, 401);
    let raw = srv.send(srv.http.get(srv.url("/api/status")).header("Authorization", t.as_str())).await;
    assert_eq!(raw.status, 401, "token without the Bearer scheme");
    assert_eq!(srv.get("/api/status").await.status, 200);
}

#[tokio::test]
async fn query_token_works_only_on_events_and_export() {
    let srv = Server::start_default().await;
    let q = [("token", srv.token.as_str())];
    for path in ["/api/status", "/api/config", "/api/log", "/api/finds", "/api/telegram", "/api/presets", "/api/stats/history"] {
        let r = srv.send(srv.anon(Method::GET, path).query(&q)).await;
        assert_eq!(r.status, 401, "?token= must not authorize GET {path}");
    }
    for (m, path) in [(Method::POST, "/api/run/start"), (Method::POST, "/api/preview"), (Method::PUT, "/api/config"), (Method::DELETE, "/api/finds/abcde")] {
        let r = srv.send(srv.anon(m.clone(), path).query(&q).header("content-type", "application/json").body("{}")).await;
        assert_eq!(r.status, 401, "?token= must not authorize {m} {path}");
    }
    assert_eq!(srv.get("/api/status").await.json()["state"], "idle");

    let export = srv.send(srv.anon(Method::GET, "/api/finds/export").query(&q)).await;
    assert_eq!(export.status, 200, "export accepts ?token=");
    let bad = srv.send(srv.anon(Method::GET, "/api/finds/export").query(&[("token", "nope")])).await;
    assert_eq!(bad.status, 401);
    assert_eq!(srv.send(srv.anon(Method::GET, "/api/finds/export")).await.status, 401);

    let ev = srv.http.get(srv.url("/api/events")).query(&q).send().await.unwrap();
    assert_eq!(ev.status().as_u16(), 200, "events accepts ?token=");
    assert!(ev.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
    let ev_bad = srv.http.get(srv.url("/api/events")).query(&[("token", "nope")]).send().await.unwrap();
    assert_eq!(ev_bad.status().as_u16(), 401);
    assert_eq!(srv.http.get(srv.url("/api/events")).send().await.unwrap().status().as_u16(), 401);
}

// ───────────────────────── заголовки ─────────────────────────

#[tokio::test]
async fn security_headers_are_present_on_every_kind_of_response() {
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), found_txt: Some(fixture_bytes("found.txt")), ..Default::default() }).await;
    let p = srv.port;
    let big = vec![b'x'; 2 * 1024 * 1024 + 4096];
    let cases: Vec<(&str, u16, reqwest::RequestBuilder)> = vec![
        ("static /", 200, srv.anon(Method::GET, "/")),
        ("static /app.js", 200, srv.anon(Method::GET, "/app.js")),
        ("static /app.css", 200, srv.anon(Method::GET, "/app.css")),
        ("unknown non-api path", 404, srv.anon(Method::GET, "/nothing-here")),
        ("401", 401, srv.anon(Method::GET, "/api/status")),
        ("200 json", 200, srv.rb(Method::GET, "/api/status")),
        ("404 api", 404, srv.rb(Method::GET, "/api/nope")),
        ("403 host", 403, srv.rb(Method::GET, "/api/status").header("Host", "evil.com")),
        ("403 origin", 403, srv.rb(Method::POST, "/api/run/start").header("Origin", "http://evil.com")),
        ("403 preflight", 403, srv.anon(Method::OPTIONS, "/api/config")),
        ("400 bad json", 400, srv.rb(Method::PUT, "/api/config").header("content-type", "application/json").body("{")),
        ("422", 422, srv.rb(Method::PUT, "/api/config").json(&json!({"generator": {"min_len": 1}}))),
        ("409", 409, srv.rb(Method::POST, "/api/run/stop")),
        ("204", 204, srv.rb(Method::DELETE, "/api/finds/fixone")),
        ("413", 413, srv.rb(Method::POST, "/api/preview").header("content-type", "application/json").body(big)),
        ("export csv", 200, srv.rb(Method::GET, "/api/finds/export?format=csv")),
        ("export json", 200, srv.rb(Method::GET, "/api/finds/export?format=json")),
        ("host localhost", 200, srv.rb(Method::GET, "/api/status").header("Host", format!("localhost:{p}"))),
    ];
    for (label, status, rb) in cases {
        let r = srv.send(rb).await;
        assert_eq!(r.status, status, "{label}: {}", r.text());
        assert_security_headers(label, &r);
    }
    let ev = srv.http.get(srv.url("/api/events")).query(&[("token", srv.token.as_str())]).send().await.unwrap();
    for (h, want) in [("content-security-policy", CSP), ("x-content-type-options", "nosniff"), ("referrer-policy", "no-referrer"), ("cache-control", "no-store")] {
        assert_eq!(ev.headers()[h].to_str().unwrap(), want, "SSE {h}");
    }
}

#[tokio::test]
async fn csp_allows_only_self_and_blob_and_no_unsafe_or_data_or_external_sources() {
    let srv = Server::start_default().await;
    let csp = srv.send(srv.anon(Method::GET, "/")).await.hdr("content-security-policy");
    for bad in ["unsafe-inline", "unsafe-eval", "data:", "http:", "https:", "*", "//"] {
        assert!(!csp.contains(bad), "CSP must not contain {bad:?}: {csp}");
    }
    let mut seen = std::collections::BTreeMap::new();
    for directive in csp.split(';').map(str::trim).filter(|d| !d.is_empty()) {
        let mut it = directive.split_whitespace();
        let name = it.next().unwrap().to_string();
        let sources: Vec<&str> = it.collect();
        assert!(sources.iter().all(|s| ["'self'", "'none'", "blob:"].contains(s)), "{name}: unexpected sources {sources:?}");
        seen.insert(name, sources.join(" "));
    }
    assert_eq!(seen["img-src"], "'self' blob:");
    assert_eq!(seen["media-src"], "'self' blob:");
    assert_eq!(seen["script-src"], "'self'");
    assert_eq!(seen["frame-ancestors"], "'none'");
    assert_eq!(seen["base-uri"], "'none'");
    assert_eq!(seen["form-action"], "'self'");
}

// ───────────────────────── размер тела ─────────────────────────

#[tokio::test]
async fn body_over_2_mib_is_413_too_large() {
    let srv = Server::start_default().await;
    let body = format!("{{\"count\":1,\"pad\":\"{}\"}}", "x".repeat(2 * 1024 * 1024 + 64));
    let r = srv.send(srv.rb(Method::POST, "/api/preview").header("content-type", "application/json").body(body)).await;
    assert_eq!(r.status, 413, "{}", r.text());
    let v = r.json();
    assert_eq!(v["error"], "too_large");
    assert!(v["message"].is_string() && v["fields"].is_object());
    // тот же лимит на PUT-ручках
    let r = srv.send(srv.rb(Method::PUT, "/api/config").header("content-type", "application/json").body(vec![b' '; 2 * 1024 * 1024 + 1])).await;
    assert_eq!(r.status, 413);
    assert_eq!(srv.get("/api/status").await.status, 200, "server must survive oversized bodies");
}

#[tokio::test]
async fn a_dictionary_just_under_the_limit_is_accepted() {
    let srv = Server::start_default().await;
    // 50000 слов по 20 символов: около 1.2 МБ JSON — под лимитом 2 МБ
    let words: Vec<String> = (0..50_000).map(|i| format!("word{i:016}")).collect();
    let body = json!({"generator": {"words": words, "words_share": 0.5}, "count": 5});
    assert!(serde_json::to_vec(&body).unwrap().len() > 1_000_000);
    let r = srv.post_json("/api/preview", &body).await;
    assert_eq!(r.status, 200, "{}", &r.text()[..r.text().len().min(300)]);
    assert_eq!(r.json()["names"].as_array().unwrap().len(), 5);
}

// ───────────────────────── токен бота не утекает ─────────────────────────

fn disk_sources(srv: &Server) -> Vec<(String, String)> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(&srv.dir).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == ".env" || !e.path().is_file() {
            continue; // .env законно хранит токен: на то он и .env
        }
        v.push((format!("file {name}"), String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()).into_owned()));
    }
    v
}

fn all_sources(srv: &Server, sse: &Sse) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = srv.recorded().into_iter().map(|(l, t)| (format!("response {l}"), t)).collect();
    v.extend(sse.seen.iter().map(|e| (format!("sse {}", e.event), e.data.clone())));
    v.extend(disk_sources(srv));
    v.push(("server stdout".into(), srv.stdout()));
    v.push(("server stderr".into(), srv.stderr()));
    v
}

#[tokio::test]
async fn bot_token_never_leaks_through_api_sse_files_or_console() {
    assert_detector_is_sane();
    let tme = TmeMock::start(|_, _| Reply::Page("channel_posts.html"), 0).await;
    let bot = BotMock::start(BotReply::UnauthorizedEcho, vec![]).await; // сервер эхом возвращает путь вместе с токеном
    let srv = Server::start(ServerOpts {
        tme_base: Some(tme.base.clone()),
        bot_base: Some(bot.base.clone()),
        // токен приходит так же, как у пользователя: из ./.env (main::load_dotenv)
        env_file: Some(format!("TG_BOT_TOKEN={TOKEN}\nTG_CHAT_ID={CHAT}\n")),
        found_txt: Some(fixture_bytes("found.txt")),
        ..Default::default()
    })
    .await;
    let mut sse = srv.sse().await;

    // 1. обычные GET-эндпоинты и статика
    assert_eq!(srv.get("/api/telegram").await.json()["token_set"], true, "token from .env must be picked up (control)");
    for path in ["/api/config", "/api/status", "/api/stats/history", "/api/log", "/api/finds", "/api/presets", "/api/telegram", "/api/finds/export?format=csv", "/api/finds/export?format=json"] {
        assert_eq!(srv.get(path).await.status, 200, "{path}");
    }
    for path in ["/", "/app.js", "/app.css"] {
        srv.send(srv.anon(Method::GET, path)).await;
    }

    // 2. ошибочные пути, в которых легко «отразить» ввод
    let near_token = format!("{TOKEN}!");
    assert_eq!(srv.put_json("/api/telegram", &json!({"token": near_token, "chat_id": CHAT})).await.status, 422);
    let broken = format!("{{\"token\": \"{TOKEN}\"");
    let r = srv.send(srv.rb(Method::PUT, "/api/telegram").header("content-type", "application/json").body(broken)).await;
    assert_eq!(r.status, 400);
    srv.delete(&format!("/api/finds/{TOKEN}")).await;
    srv.send(srv.rb(Method::GET, "/api/finds").query(&[("q", TOKEN), ("sort", TOKEN)])).await;

    // 3. запись токена через API, тест, повторная отправка
    let r = srv.put_json("/api/telegram", &json!({"token": TOKEN, "chat_id": CHAT, "enabled": true})).await;
    assert_eq!(r.status, 200);
    let t = srv.post("/api/telegram/test").await;
    assert_eq!(t.json()["ok"], false);
    let rs = srv.post("/api/finds/nocnt/resend").await;
    assert_eq!(rs.json()["ok"], false);

    // 4. прогон с находками: каждая уходит в Bot API и получает 401 с эхом токена
    let mut cfg = srv.get("/api/config").await.json();
    cfg["limits"]["limit"] = json!(3);
    cfg["limits"]["delay_ms"] = json!(300);
    cfg["limits"]["jitter_pct"] = json!(0);
    assert_eq!(srv.put_json("/api/config", &cfg).await.status, 200);
    srv.post("/api/run/start").await;
    sse.collect_until(WAIT, |e| e.event == "state" && e.json()["state"] == "idle").await;
    srv.get("/api/log").await;
    srv.get("/api/status").await;
    // дочитать то, что осталось в потоке (tg-события могли прийти после idle)
    sse.collect_until(Duration::from_secs(3), |e| e.event == "stats").await;

    // контроль: мок получил настоящий токен и вернул его эхом, т.е. санитайзеру было что стирать
    let reqs = bot.requests();
    assert!(reqs.len() >= 5, "expected test+resend+3 hits, got {}", reqs.len());
    assert!(reqs.iter().all(|r| r.path == format!("/bot{TOKEN}/sendMessage")));
    assert!(reqs.iter().all(|r| r.reply.contains(NEEDLE)));
    assert!(sse.seen.iter().any(|e| e.event == "tg" && e.json()["ok"] == false), "tg error event must be observed");
    assert!(srv.get("/api/log").await.text().contains("401"), "bot error must be in the log (in sanitized form)");

    let sources = all_sources(&srv, &sse);
    assert!(sources.len() > 20, "{} sources", sources.len());
    assert_eq!(find_leak(&sources), None, "bot token leaked");

    // проверка способна упасть: если подмешать .env (где токен лежит по праву), детектор срабатывает
    let mut tainted = sources.clone();
    tainted.push(("file .env".into(), srv.read_file(".env").unwrap()));
    assert_eq!(find_leak(&tainted).as_deref(), Some("file .env"));
}

#[tokio::test]
async fn network_errors_to_bot_api_carry_no_url_and_no_token() {
    assert_detector_is_sane();
    // 127.0.0.1:9 — закрытый порт: reqwest упадёт с connect-ошибкой, URL которой содержит токен
    let srv = Server::start(ServerOpts { bot_base: Some("http://127.0.0.1:9".into()), bot_token: Some(TOKEN.into()), chat_id: Some(CHAT.into()), ..Default::default() }).await;
    let mut sse = srv.sse().await;
    let r = srv.post("/api/telegram/test").await;
    let v = r.json();
    assert_eq!(v["ok"], false, "{v}");
    let err = v["error"].as_str().unwrap().to_lowercase();
    assert!(!err.is_empty());
    for forbidden in ["http://", "https://", "127.0.0.1", "/bot", "sendmessage", "1234567"] {
        assert!(!err.contains(forbidden), "error text must not contain {forbidden:?}: {err}");
    }
    sse.collect_until(Duration::from_secs(5), |e| e.event == "stats").await;
    assert_eq!(find_leak(&all_sources(&srv, &sse)), None);
    let log = srv.get("/api/log").await.text().to_lowercase();
    assert!(!log.contains("/sendmessage") && !log.contains("1234567"), "{log}");
}

#[tokio::test]
async fn the_leak_scanner_really_detects_a_token_planted_in_a_response() {
    // Негативный контроль на реальных данных: тот же сбор источников, но токен подмешан в «ответ».
    let srv = Server::start_default().await;
    let sse = srv.sse().await;
    srv.get("/api/status").await;
    let clean = all_sources(&srv, &sse);
    assert_eq!(find_leak(&clean), None);
    let mut planted = clean.clone();
    planted.push(("response planted".into(), format!("{{\"error\":\"Bot API 401: bot{TOKEN}\"}}")));
    assert_eq!(find_leak(&planted).as_deref(), Some("response planted"));
}

#[test]
fn version_flag_prints_one_line_and_exits_zero() {
    let dir = std::env::temp_dir().join(format!("tinyscan_ver_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let want = format!("tinyscan {}\n", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let out = Command::new(env!("CARGO_BIN_EXE_tinyscan")).arg(flag).current_dir(&dir).output().expect("run");
        assert_eq!(out.status.code(), Some(0), "{flag}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{flag}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
