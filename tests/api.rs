//! HTTP API против настоящего бинаря (`--ui --port 0`) в изолированной
//! временной папке: cwd = data-dir = временный каталог, поэтому `.env` пишется туда, а не в проект.
//! t.me и Bot API подменены локальными моками.

mod common;

use axum::http::Method;
use common::*;
use regex::Regex;
use serde_json::{json, Value};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);

fn is_valid_username(s: &str) -> bool {
    Regex::new(r"^[a-z][a-z0-9_]{4,31}$").unwrap().is_match(s) && !s.ends_with('_') && !s.contains("__")
}

async fn limited_run(srv: &Server, limit: u64) {
    let mut cfg = srv.get("/api/config").await.json();
    cfg["limits"]["limit"] = json!(limit);
    cfg["limits"]["delay_ms"] = json!(300);
    cfg["limits"]["jitter_pct"] = json!(0);
    let r = srv.put_json("/api/config", &cfg).await;
    assert_eq!(r.status, 200, "{}", r.text());
}

fn assert_error(r: &R, status: u16, code: &str) -> Value {
    assert_eq!(r.status, status, "{}", r.text());
    let v = r.json();
    assert_eq!(v["error"], code, "{v}");
    assert!(v["message"].is_string(), "{v}");
    assert!(v["fields"].is_object(), "{v}");
    assert!(r.hdr("content-type").starts_with("application/json"), "{}", r.hdr("content-type"));
    v
}

// ───────────────────────── общие правила ─────────────────────────

#[tokio::test]
async fn api_without_token_is_401_with_error_body() {
    let srv = Server::start_default().await;
    let r = srv.send(srv.anon(Method::GET, "/api/status")).await;
    assert_error(&r, 401, "unauthorized");
    let r = srv.send(srv.http.get(srv.url("/api/status")).bearer_auth("wrong")).await;
    assert_error(&r, 401, "unauthorized");
}

#[tokio::test]
async fn unknown_api_path_is_404_not_found() {
    let srv = Server::start_default().await;
    assert_error(&srv.get("/api/nope").await, 404, "not_found");
}

#[tokio::test]
async fn malformed_json_is_400_bad_json() {
    let srv = Server::start_default().await;
    let r = srv.send(srv.rb(Method::PUT, "/api/config").header("content-type", "application/json").body("{not json")).await;
    assert_error(&r, 400, "bad_json");
}

#[tokio::test]
async fn static_pages_are_served_without_a_token() {
    let srv = Server::start_default().await;
    for (path, needle) in [("/", "<html"), ("/app.js", "function"), ("/app.css", "{")] {
        let r = srv.send(srv.anon(Method::GET, path)).await;
        assert_eq!(r.status, 200, "{path}");
        assert!(r.text().contains(needle), "{path} does not look right");
    }
}

/// mock.js не встраивается в бинарь: сервер его не отдаёт.
#[tokio::test]
async fn mock_js_is_not_embedded_into_the_binary() {
    let srv = Server::start_default().await;
    assert_eq!(srv.send(srv.anon(Method::GET, "/mock.js")).await.status, 404);
}

// ───────────────────────── конфиг ─────────────────────────

#[tokio::test]
async fn get_config_has_token_set_and_never_a_token_key() {
    let srv = Server::start_default().await;
    let r = srv.get("/api/config").await;
    assert_eq!(r.status, 200);
    let v = r.json();
    for k in ["generator", "filter", "limits", "storage", "telegram"] {
        assert!(v[k].is_object(), "missing {k}: {v}");
    }
    assert_eq!(v["telegram"]["token_set"], false);
    assert!(v["telegram"].get("token").is_none());
    assert_eq!((v["generator"]["min_len"].as_u64(), v["generator"]["max_len"].as_u64()), (Some(5), Some(32)));
    assert_eq!(v["limits"]["concurrency"], 2);
    assert_eq!(v["filter"]["min_posts"], 1);
}

#[tokio::test]
async fn put_config_roundtrips_and_is_persisted_to_config_json() {
    let srv = Server::start_default().await;
    let mut cfg = srv.get("/api/config").await.json();
    cfg["generator"]["min_len"] = json!(6);
    cfg["generator"]["max_len"] = json!(9);
    cfg["generator"]["prefix"] = json!("ab");
    cfg["generator"]["words"] = json!(["koshkina", "radost"]);
    cfg["filter"]["max_subs"] = json!(25);
    cfg["limits"]["concurrency"] = json!(3);
    let r = srv.put_json("/api/config", &cfg).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let back = srv.get("/api/config").await.json();
    assert_eq!(back["generator"]["min_len"], 6);
    assert_eq!(back["generator"]["prefix"], "ab");
    assert_eq!(back["generator"]["words"], json!(["koshkina", "radost"]));
    assert_eq!(back["filter"]["max_subs"], 25);
    assert_eq!(back["limits"]["concurrency"], 3);
    let saved: Value = serde_json::from_str(&srv.read_file("config.json").expect("config.json")).unwrap();
    assert_eq!(saved["generator"]["max_len"], 9);
}

#[tokio::test]
async fn put_config_with_invalid_values_is_422_with_fields_and_changes_nothing() {
    let srv = Server::start_default().await;
    let before = srv.get("/api/config").await.json();
    let mut cfg = before.clone();
    cfg["generator"]["min_len"] = json!(4);
    cfg["limits"]["delay_ms"] = json!(100);
    cfg["limits"]["concurrency"] = json!(0);
    let r = srv.put_json("/api/config", &cfg).await;
    let v = assert_error(&r, 422, "validation");
    for k in ["generator.min_len", "limits.delay_ms", "limits.concurrency"] {
        assert!(v["fields"][k].is_string(), "fields must mention {k}: {v}");
    }
    assert_eq!(srv.get("/api/config").await.json(), before);
}

#[tokio::test]
async fn put_config_partial_body_with_bad_min_len_is_422() {
    let srv = Server::start_default().await;
    let r = srv.put_json("/api/config", &json!({"generator": {"min_len": 4}})).await;
    let v = assert_error(&r, 422, "validation");
    assert!(v["fields"]["generator.min_len"].is_string());
}

#[tokio::test]
async fn put_config_ignores_telegram_block() {
    let srv = Server::start_default().await;
    let mut cfg = srv.get("/api/config").await.json();
    cfg["telegram"] = json!({"enabled": false, "chat_id": "999999", "token_set": true});
    let r = srv.put_json("/api/config", &cfg).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let back = r.json();
    assert_eq!(back["telegram"]["enabled"], true, "enabled changes only via PUT /api/telegram");
    assert_eq!(back["telegram"]["chat_id"], "");
    assert_eq!(back["telegram"]["token_set"], false);
}

#[tokio::test]
async fn put_config_while_running_is_409() {
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    assert_eq!(srv.post("/api/run/start").await.status, 200);
    let cfg = srv.get("/api/config").await.json();
    assert_error(&srv.put_json("/api/config", &cfg).await, 409, "invalid_state");
    assert_eq!(srv.post("/api/run/stop").await.status, 200);
}

// ───────────────────────── preview ─────────────────────────

#[tokio::test]
async fn preview_returns_valid_names_and_stats_and_does_not_touch_config() {
    let srv = Server::start_default().await;
    let before = srv.get("/api/config").await.json();
    let r = srv.post_json("/api/preview", &json!({"generator": {"min_len": 6, "max_len": 8}, "count": 40})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = r.json();
    let names = v["names"].as_array().unwrap();
    assert_eq!(names.len(), 40);
    for n in names {
        let n = n.as_str().unwrap();
        assert!(is_valid_username(n) && (6..=8).contains(&n.len()), "bad name {n:?}");
    }
    for k in ["avg_len", "underscore_share", "digit_share", "words_share"] {
        assert!(v["stats"][k].is_number(), "stats.{k}: {v}");
    }
    assert_eq!(srv.get("/api/config").await.json(), before);
}

#[tokio::test]
async fn preview_default_count_is_30_and_prefix_suffix_are_applied() {
    let srv = Server::start_default().await;
    let v = srv.post_json("/api/preview", &json!({"generator": {"prefix": "qq", "suffix": "zz", "max_len": 12}})).await.json();
    let names = v["names"].as_array().unwrap();
    assert_eq!(names.len(), 30);
    assert!(names.iter().all(|n| {
        let n = n.as_str().unwrap();
        n.starts_with("qq") && n.ends_with("zz") && is_valid_username(n) && n.len() <= 12
    }));
}

#[tokio::test]
async fn preview_with_invalid_generator_is_422_with_generator_prefixed_fields() {
    let srv = Server::start_default().await;
    let r = srv.post_json("/api/preview", &json!({"generator": {"min_len": 4, "prefix": "1x"}})).await;
    let v = assert_error(&r, 422, "validation");
    let keys: Vec<_> = v["fields"].as_object().unwrap().keys().cloned().collect();
    assert!(keys.contains(&"generator.min_len".to_string()) && keys.contains(&"generator.prefix".to_string()), "{keys:?}");
    assert!(keys.iter().all(|k| k.starts_with("generator.")), "{keys:?}");
}

#[tokio::test]
async fn preview_count_must_be_within_1_to_200() {
    let srv = Server::start_default().await;
    for bad in [0, 201, 100000] {
        assert_error(&srv.post_json("/api/preview", &json!({"count": bad})).await, 422, "validation");
    }
    assert_eq!(srv.post_json("/api/preview", &json!({"count": 200})).await.json()["names"].as_array().unwrap().len(), 200);
    assert_eq!(srv.post_json("/api/preview", &json!({"count": 1})).await.json()["names"].as_array().unwrap().len(), 1);
}

// ───────────────────────── запуск и статус ─────────────────────────

#[tokio::test]
async fn status_has_every_field_of_the_contract_while_idle() {
    let srv = Server::start_default().await;
    let v = srv.get("/api/status").await.json();
    for k in [
        "state", "started_at", "uptime_s", "checked", "hits", "misses", "failed", "limited", "rate_per_min", "hit_rate", "backoff_until", "strikes",
        "seen_size", "send_queue", "limit",
    ] {
        assert!(v.get(k).is_some(), "status lacks {k}: {v}");
    }
    assert_eq!(v["state"], "idle");
    assert!(v["backoff_until"].is_null() && v["started_at"].is_null());
}

#[tokio::test]
async fn run_state_machine_returns_409_on_invalid_transitions() {
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    for p in ["pause", "resume", "stop"] {
        assert_error(&srv.post(&format!("/api/run/{p}")).await, 409, "invalid_state");
    }
    let r = srv.post("/api/run/start").await;
    assert_eq!((r.status, r.json()["state"].clone()), (200, json!("running")), "{}", r.text());
    assert_error(&srv.post("/api/run/start").await, 409, "invalid_state");
    assert_error(&srv.post("/api/run/resume").await, 409, "invalid_state");
    assert_eq!(srv.post("/api/run/pause").await.json()["state"], "paused");
    assert_error(&srv.post("/api/run/pause").await, 409, "invalid_state");
    assert_eq!(srv.post("/api/run/resume").await.json()["state"], "running");
    assert_eq!(srv.post("/api/run/stop").await.json()["state"], "stopping");
    srv.wait_state("idle", WAIT).await;
}

#[tokio::test]
async fn limited_run_finishes_by_itself_with_exact_counters() {
    let tme = TmeMock::start(|_, _| Reply::Page("channel_posts.html"), 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    limited_run(&srv, 3).await;
    srv.post("/api/run/start").await;
    let st = srv.wait_state("idle", WAIT).await;
    assert_eq!((st["checked"].as_u64(), st["hits"].as_u64(), st["misses"].as_u64(), st["limit"].as_u64()), (Some(3), Some(3), Some(0), Some(3)), "{st}");
    assert_eq!(tme.total(), 3);
    let hist = srv.get("/api/stats/history").await.json();
    let rows = hist.as_array().unwrap();
    assert!(!rows.is_empty());
    for k in ["t", "checked", "hits", "limited"] {
        assert!(rows[0][k].is_number(), "history row lacks {k}: {}", rows[0]);
    }
    assert_eq!(rows.iter().map(|r| r["hits"].as_u64().unwrap()).sum::<u64>(), 3);
}

#[tokio::test]
async fn log_endpoint_returns_entries_after_since() {
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    limited_run(&srv, 2).await;
    srv.post("/api/run/start").await;
    srv.wait_state("idle", WAIT).await;
    let all = srv.get("/api/log").await.json();
    let all = all.as_array().unwrap();
    assert!(all.len() >= 2, "{all:?}");
    for e in all {
        assert!(e["seq"].is_u64() && e["ts"].is_u64() && e["msg"].is_string());
        assert!(["info", "warn", "error"].contains(&e["level"].as_str().unwrap()), "{e}");
    }
    let seqs: Vec<u64> = all.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq must grow: {seqs:?}");
    let mid = seqs[0];
    let tail = srv.get(&format!("/api/log?since={mid}")).await.json();
    assert_eq!(tail.as_array().unwrap().len(), all.len() - 1);
    assert_eq!(srv.get(&format!("/api/log?since={}", seqs.last().unwrap())).await.json(), json!([]));
    assert_error(&srv.get("/api/log?since=abc").await, 422, "validation");
}

// ───────────────────────── находки ─────────────────────────

async fn srv_with_finds() -> Server {
    Server::start(ServerOpts { found_txt: Some(fixture_bytes("found.txt")), ..Default::default() }).await
}

fn names(v: &Value) -> Vec<String> {
    v["items"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn finds_list_has_total_items_and_all_find_fields() {
    let srv = srv_with_finds().await;
    let v = srv.get("/api/finds").await.json();
    assert_eq!(v["total"], 4);
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    for f in items {
        for k in ["name", "url", "title", "subs", "posts", "last_id", "snippet", "found_at", "sent", "source"] {
            assert!(f.get(k).is_some(), "find lacks {k}: {f}");
        }
        assert_eq!(f["source"], "import");
        assert_eq!(f["sent"], true);
        assert_eq!(f["url"], format!("https://t.me/{}", f["name"].as_str().unwrap()));
    }
    let nocnt = items.iter().find(|f| f["name"] == "nocnt").unwrap();
    assert!(nocnt["subs"].is_null(), "-1 in found.txt must become null");
}

#[tokio::test]
async fn finds_search_is_case_insensitive_over_name_title_and_snippet() {
    let srv = srv_with_finds().await;
    let by_name = srv.send(srv.rb(Method::GET, "/api/finds").query(&[("q", "FIXON")])).await.json();
    assert_eq!(names(&by_name), ["fixone"]);
    assert_eq!(by_name["total"], 1);
    let by_title = srv.send(srv.rb(Method::GET, "/api/finds").query(&[("q", "QUOTED")])).await.json();
    assert_eq!(names(&by_title), ["nocnt"]);
    let by_cyr = srv.send(srv.rb(Method::GET, "/api/finds").query(&[("q", "привет")])).await.json();
    assert_eq!(names(&by_cyr), ["zeta9"]);
    let none = srv.send(srv.rb(Method::GET, "/api/finds").query(&[("q", "zzzzzz")])).await.json();
    assert_eq!((none["total"].clone(), none["items"].clone()), (json!(0), json!([])));
}

#[tokio::test]
async fn finds_sort_by_name_posts_and_subs_in_both_directions() {
    let srv = srv_with_finds().await;
    let get = |sort: &'static str, order: &'static str| {
        let rb = srv.rb(Method::GET, "/api/finds").query(&[("sort", sort), ("order", order)]);
        async { srv.send(rb).await.json() }
    };
    assert_eq!(names(&get("name", "asc").await), ["fixone", "nocnt", "sampletwo", "zeta9"]);
    assert_eq!(names(&get("name", "desc").await), ["zeta9", "sampletwo", "nocnt", "fixone"]);
    assert_eq!(names(&get("posts", "desc").await), ["zeta9", "fixone", "sampletwo", "nocnt"]);
    assert_eq!(names(&get("posts", "asc").await), ["nocnt", "sampletwo", "fixone", "zeta9"]);
    let by_subs = get("subs", "desc").await;
    let subs: Vec<u64> = by_subs["items"].as_array().unwrap().iter().map(|f| f["subs"].as_u64().unwrap_or(0)).collect();
    assert_eq!(subs, [4, 1, 0, 0], "null counts as 0");
    let asc = get("subs", "asc").await;
    assert_eq!(names(&asc).last().unwrap(), "fixone");
}

#[tokio::test]
async fn finds_pagination_returns_a_window_and_the_full_total() {
    let srv = srv_with_finds().await;
    let page = |offset: &'static str, limit: &'static str| {
        let rb = srv.rb(Method::GET, "/api/finds").query(&[("sort", "name"), ("order", "asc"), ("offset", offset), ("limit", limit)]);
        async { srv.send(rb).await.json() }
    };
    let p = page("1", "2").await;
    assert_eq!((names(&p), p["total"].clone()), (vec!["nocnt".to_string(), "sampletwo".to_string()], json!(4)));
    assert_eq!(names(&page("3", "10").await), ["zeta9"]);
    assert_eq!(names(&page("10", "10").await), Vec::<String>::new());
    assert_eq!(page("0", "1").await["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn finds_rejects_unknown_sort_and_order() {
    let srv = srv_with_finds().await;
    let r = srv.send(srv.rb(Method::GET, "/api/finds").query(&[("sort", "color")])).await;
    assert!(assert_error(&r, 422, "validation")["fields"]["sort"].is_string());
    let r = srv.send(srv.rb(Method::GET, "/api/finds").query(&[("order", "sideways")])).await;
    assert!(assert_error(&r, 422, "validation")["fields"]["order"].is_string());
}

#[tokio::test]
async fn export_csv_has_bom_crlf_rfc4180_quoting_and_attachment_header() {
    let srv = srv_with_finds().await;
    // токен только в query, как у ссылки «Скачать»; offset/limit экспорт игнорирует
    let r = srv
        .send(srv.anon(Method::GET, "/api/finds/export").query(&[("format", "csv"), ("token", srv.token.as_str()), ("limit", "1"), ("offset", "3"), ("sort", "name"), ("order", "asc")]))
        .await;
    assert_eq!(r.status, 200);
    assert!(r.hdr("content-type").starts_with("text/csv"), "{}", r.hdr("content-type"));
    let disp = r.hdr("content-disposition");
    assert!(Regex::new(r#"^attachment; filename="finds-\d+\.csv"$"#).unwrap().is_match(&disp), "{disp}");
    assert_eq!(&r.body[..3], &[0xEF, 0xBB, 0xBF], "UTF-8 BOM");
    let text = String::from_utf8(r.body[3..].to_vec()).unwrap();
    assert!(!text.contains("\r\n\r\n") && text.ends_with("\r\n"));
    let lines: Vec<&str> = text.trim_end_matches("\r\n").split("\r\n").collect();
    assert_eq!(lines[0], "name,url,title,subs,posts,last_id,snippet,found_at,sent,source");
    assert_eq!(lines.len(), 5, "header + 4 rows regardless of limit/offset: {lines:?}");
    assert!(lines[1].starts_with("fixone,https://t.me/fixone,fixone,4,3,3,,") && lines[1].ends_with(",true,import"), "{}", lines[1]);
    assert!(lines[2].starts_with(r#"nocnt,https://t.me/nocnt,"No counter, ""quoted""",,1,7,,"#), "{}", lines[2]);
    assert!(lines[4].contains(",Привет,") || lines[4].contains("Привет"), "{}", lines[4]);
}

#[tokio::test]
async fn export_json_is_a_full_array_of_finds_filtered_by_q() {
    let srv = srv_with_finds().await;
    let all = srv.send(srv.anon(Method::GET, "/api/finds/export").query(&[("format", "json"), ("token", srv.token.as_str())])).await;
    assert_eq!(all.status, 200);
    assert!(all.hdr("content-type").starts_with("application/json"));
    assert!(Regex::new(r#"^attachment; filename="finds-\d+\.json"$"#).unwrap().is_match(&all.hdr("content-disposition")));
    let arr = all.json();
    assert_eq!(arr.as_array().unwrap().len(), 4);
    let demo_user = arr.as_array().unwrap().iter().find(|f| f["name"] == "sampletwo").unwrap();
    assert_eq!(demo_user["title"], "@demo_user", "JSON export must be lossless");
    let one = srv.send(srv.rb(Method::GET, "/api/finds/export").query(&[("format", "json"), ("q", "fixone")])).await.json();
    assert_eq!(one.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn export_with_unknown_format_is_422() {
    let srv = srv_with_finds().await;
    assert_error(&srv.get("/api/finds/export?format=xml").await, 422, "validation");
}

#[tokio::test]
async fn delete_find_is_204_then_404_and_the_file_is_rewritten() {
    let srv = srv_with_finds().await;
    let r = srv.delete("/api/finds/fixone").await;
    assert_eq!(r.status, 204);
    assert!(r.body.is_empty());
    assert_eq!(srv.get("/api/finds").await.json()["total"], 3);
    assert_error(&srv.delete("/api/finds/fixone").await, 404, "not_found");
    assert_error(&srv.delete("/api/finds/never_existed").await, 404, "not_found");
    assert_error(&srv.delete("/api/finds/bad%20name").await, 404, "not_found");
    let jsonl = srv.read_file("finds.jsonl").unwrap();
    assert_eq!(jsonl.lines().count(), 3);
    assert!(!jsonl.contains("\"fixone\""));
}

#[tokio::test]
async fn resend_posts_the_find_to_bot_api_and_reports_ok() {
    let bot = BotMock::start(BotReply::Ok, vec![]).await;
    let srv = Server::start(ServerOpts {
        found_txt: Some(fixture_bytes("found.txt")),
        bot_base: Some(bot.base.clone()),
        bot_token: Some(TOKEN.into()),
        chat_id: Some(CHAT.into()),
        ..Default::default()
    })
    .await;
    let r = srv.post("/api/finds/nocnt/resend").await;
    assert_eq!((r.status, r.json()), (200, json!({"ok": true})));
    let reqs = bot.requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].body.contains("https://t.me/nocnt") && reqs[0].body.contains(CHAT), "{}", reqs[0].body);
}

#[tokio::test]
async fn resend_reports_bot_api_failure_as_ok_false_with_sanitized_text() {
    let bot = BotMock::start(BotReply::Unauthorized, vec![]).await;
    let srv = Server::start(ServerOpts {
        found_txt: Some(fixture_bytes("found.txt")),
        bot_base: Some(bot.base.clone()),
        bot_token: Some(TOKEN.into()),
        chat_id: Some(CHAT.into()),
        ..Default::default()
    })
    .await;
    let r = srv.post("/api/finds/nocnt/resend").await;
    assert_eq!((r.status, r.json()), (200, json!({"ok": false, "error": "Bot API 401: Unauthorized"})));
}

#[tokio::test]
async fn resend_of_unknown_find_is_404_and_without_telegram_is_ok_false() {
    let srv = srv_with_finds().await;
    assert_error(&srv.post("/api/finds/unknown1/resend").await, 404, "not_found");
    let r = srv.post("/api/finds/nocnt/resend").await;
    assert_eq!(r.status, 200);
    let v = r.json();
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().is_some_and(|s| !s.is_empty()), "{v}");
}

// ───────────────────────── миграция ─────────────────────────

#[tokio::test]
async fn found_txt_is_imported_once_and_left_byte_for_byte_untouched() {
    let original = fixture_bytes("found.txt");
    let tmp = TempDir::new("mig");
    {
        let srv = Server::start(ServerOpts { found_txt: Some(original.clone()), dir: Some(tmp.path().to_path_buf()), ..Default::default() }).await;
        let jsonl = std::fs::read_to_string(tmp.path().join("finds.jsonl")).expect("finds.jsonl after start");
        assert_eq!(jsonl.lines().count(), 4, "4 valid lines of 5 in found.txt (one is broken)");
        for line in jsonl.lines() {
            let f: Value = serde_json::from_str(line).unwrap();
            assert_eq!((f["source"].clone(), f["sent"].clone()), (json!("import"), json!(true)));
        }
        assert_eq!(std::fs::read(tmp.path().join("found.txt")).unwrap(), original);
        assert_eq!(srv.get("/api/finds").await.json()["total"], 4);
        let log = srv.get("/api/log").await.text();
        assert!(log.contains("found.txt:4"), "broken line must be reported in the log: {log}");
    }
    // повторный старт на том же каталоге: дублей нет, found.txt прежний
    let srv = Server::start(ServerOpts { dir: Some(tmp.path().to_path_buf()), ..Default::default() }).await;
    assert_eq!(srv.get("/api/finds").await.json()["total"], 4);
    assert_eq!(std::fs::read_to_string(tmp.path().join("finds.jsonl")).unwrap().lines().count(), 4);
    assert_eq!(std::fs::read(tmp.path().join("found.txt")).unwrap(), original);
}

// ───────────────────────── пресеты ─────────────────────────

#[tokio::test]
async fn presets_list_has_four_builtin_without_telegram_and_storage() {
    let srv = Server::start_default().await;
    let v = srv.get("/api/presets").await.json();
    let list = v.as_array().unwrap();
    let mut got: Vec<_> = list.iter().filter(|p| p["builtin"] == true).map(|p| p["name"].as_str().unwrap().to_string()).collect();
    got.sort();
    assert_eq!(got, ["pronounceable", "short-5-6", "universal", "words-mix"]);
    for p in list {
        for k in ["generator", "filter", "limits"] {
            assert!(p["config"][k].is_object(), "{p}");
        }
        assert!(p["config"].get("telegram").is_none() && p["config"].get("storage").is_none(), "{p}");
    }
    let short = list.iter().find(|p| p["name"] == "short-5-6").unwrap();
    assert_eq!((short["config"]["generator"]["min_len"].clone(), short["config"]["generator"]["max_len"].clone()), (json!(5), json!(6)));
}

#[tokio::test]
async fn user_preset_can_be_created_listed_replaced_and_deleted() {
    let srv = Server::start_default().await;
    let body = json!({"config": {"generator": {"min_len": 6, "max_len": 8}, "filter": {"max_subs": 3, "min_posts": 2}, "limits": {"concurrency": 1}}});
    let r = srv.put_json("/api/presets/my-preset_1", &body).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let p = r.json();
    assert_eq!((p["name"].clone(), p["builtin"].clone()), (json!("my-preset_1"), json!(false)));
    let list = srv.get("/api/presets").await.json();
    assert!(list.as_array().unwrap().iter().any(|p| p["name"] == "my-preset_1" && p["builtin"] == false));
    assert!(srv.read_file("presets.json").unwrap().contains("my-preset_1"));
    // перезапись под тем же именем
    let body2 = json!({"config": {"generator": {"min_len": 7, "max_len": 9}}});
    assert_eq!(srv.put_json("/api/presets/my-preset_1", &body2).await.status, 200);
    let list = srv.get("/api/presets").await.json();
    let mine: Vec<_> = list.as_array().unwrap().iter().filter(|p| p["name"] == "my-preset_1").collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0]["config"]["generator"]["min_len"], 7);
    assert_eq!(srv.delete("/api/presets/my-preset_1").await.status, 204);
    assert_error(&srv.delete("/api/presets/my-preset_1").await, 404, "not_found");
}

#[tokio::test]
async fn builtin_presets_cannot_be_overwritten_or_deleted() {
    let srv = Server::start_default().await;
    for name in ["universal", "short-5-6", "pronounceable", "words-mix"] {
        assert_error(&srv.put_json(&format!("/api/presets/{name}"), &json!({"config": {}})).await, 409, "invalid_state");
        assert_error(&srv.delete(&format!("/api/presets/{name}")).await, 409, "invalid_state");
    }
}

#[tokio::test]
async fn preset_with_bad_name_or_config_is_422() {
    let srv = Server::start_default().await;
    for bad in ["Upper", "has%20space", "dot.dot", &"x".repeat(41)] {
        let r = srv.put_json(&format!("/api/presets/{bad}"), &json!({"config": {}})).await;
        assert_error(&r, 422, "validation");
    }
    let r = srv.put_json("/api/presets/okname", &json!({"config": {"generator": {"min_len": 3}}})).await;
    assert!(assert_error(&r, 422, "validation")["fields"]["generator.min_len"].is_string());
    let list = srv.get("/api/presets").await.json();
    assert!(list.as_array().unwrap().iter().all(|p| p["builtin"] == true), "nothing must have been saved");
}

#[tokio::test]
async fn applying_a_preset_changes_and_persists_the_config() {
    let srv = Server::start_default().await;
    let r = srv.post("/api/presets/short-5-6/apply").await;
    assert_eq!(r.status, 200, "{}", r.text());
    let cfg = r.json();
    assert_eq!((cfg["generator"]["min_len"].clone(), cfg["generator"]["max_len"].clone()), (json!(5), json!(6)));
    assert_eq!(srv.get("/api/config").await.json()["generator"]["max_len"], 6);
    let saved: Value = serde_json::from_str(&srv.read_file("config.json").unwrap()).unwrap();
    assert_eq!(saved["generator"]["max_len"], 6);
    assert!(cfg["telegram"].is_object() && cfg["storage"].is_object(), "apply returns a full AppConfig");

    srv.put_json("/api/presets/mine", &json!({"config": {"filter": {"max_subs": 77, "min_posts": 1}}})).await;
    assert_eq!(srv.post("/api/presets/mine/apply").await.json()["filter"]["max_subs"], 77);
    assert_error(&srv.post("/api/presets/missing/apply").await, 404, "not_found");
}

#[tokio::test]
async fn applying_a_preset_while_running_is_409() {
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    srv.post("/api/run/start").await;
    assert_error(&srv.post("/api/presets/universal/apply").await, 409, "invalid_state");
    srv.post("/api/run/stop").await;
    srv.wait_state("idle", WAIT).await;
}

// ───────────────────────── Telegram ─────────────────────────

#[tokio::test]
async fn telegram_get_reports_state_without_any_token() {
    let srv = Server::start_default().await;
    let r = srv.get("/api/telegram").await;
    assert_eq!(r.json(), json!({"enabled": true, "token_set": false, "chat_id": "", "chat_id_set": false}));
}

#[tokio::test]
async fn telegram_put_writes_env_in_the_isolated_cwd_and_keeps_other_lines() {
    let srv = Server::start(ServerOpts { env_file: Some("# keep me\nOTHER=1\n".into()), ..Default::default() }).await;
    let r = srv.put_json("/api/telegram", &json!({"token": TOKEN, "chat_id": CHAT, "enabled": true})).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.json(), json!({"enabled": true, "token_set": true, "chat_id": CHAT, "chat_id_set": true}));
    assert!(!r.text().contains(NEEDLE));
    assert_eq!(srv.read_file(".env").unwrap(), format!("# keep me\nOTHER=1\nTG_BOT_TOKEN={TOKEN}\nTG_CHAT_ID={CHAT}\n"));
    assert!(!srv.dir.join(".env.tmp").exists(), "atomic write must not leave the tmp file");
    let again = srv.get("/api/telegram").await;
    assert_eq!(again.json()["token_set"], true);
    assert!(!again.text().contains("AAAA"), "token is write-only");
    assert_eq!(srv.get("/api/config").await.json()["telegram"]["token_set"], true);
}

#[tokio::test]
async fn telegram_clear_token_removes_only_the_token_line() {
    let srv = Server::start(ServerOpts { env_file: Some("# keep me\nOTHER=1\n".into()), ..Default::default() }).await;
    srv.put_json("/api/telegram", &json!({"token": TOKEN, "chat_id": CHAT})).await;
    let r = srv.put_json("/api/telegram", &json!({"clear_token": true})).await;
    assert_eq!((r.status, r.json()["token_set"].clone()), (200, json!(false)));
    assert_eq!(srv.read_file(".env").unwrap(), format!("# keep me\nOTHER=1\nTG_CHAT_ID={CHAT}\n"));
}

#[tokio::test]
async fn telegram_garbage_token_or_chat_id_is_422_and_env_stays_untouched() {
    let srv = Server::start(ServerOpts { env_file: Some("OTHER=1\n".into()), ..Default::default() }).await;
    let r = srv.put_json("/api/telegram", &json!({"token": "not-a-token"})).await;
    assert!(assert_error(&r, 422, "validation")["fields"]["token"].is_string());
    let r = srv.put_json("/api/telegram", &json!({"chat_id": "a b"})).await;
    assert!(assert_error(&r, 422, "validation")["fields"]["chat_id"].is_string());
    let r = srv.put_json("/api/telegram", &json!({"token": "123:short", "chat_id": "??"})).await;
    let v = assert_error(&r, 422, "validation");
    assert!(v["fields"]["token"].is_string() && v["fields"]["chat_id"].is_string());
    assert_eq!(srv.read_file(".env").unwrap(), "OTHER=1\n");
    assert_eq!(srv.get("/api/telegram").await.json()["token_set"], false);
}

#[tokio::test]
async fn telegram_enabled_flag_is_visible_in_config() {
    let srv = Server::start_default().await;
    let r = srv.put_json("/api/telegram", &json!({"enabled": false})).await;
    assert_eq!(r.json()["enabled"], false);
    assert_eq!(srv.get("/api/config").await.json()["telegram"]["enabled"], false);
}

#[tokio::test]
async fn telegram_test_uses_the_saved_token_and_reports_ok() {
    let bot = BotMock::start(BotReply::Ok, vec![]).await;
    let srv = Server::start(ServerOpts { bot_base: Some(bot.base.clone()), ..Default::default() }).await;
    srv.put_json("/api/telegram", &json!({"token": TOKEN, "chat_id": CHAT})).await;
    let r = srv.post("/api/telegram/test").await;
    assert_eq!((r.status, r.json()), (200, json!({"ok": true})));
    let reqs = bot.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, format!("/bot{TOKEN}/sendMessage"));
    assert!(reqs[0].body.contains("Tinyscan"));
}

#[tokio::test]
async fn telegram_test_with_rejected_token_returns_the_contract_error_text() {
    let bot = BotMock::start(BotReply::Unauthorized, vec![]).await;
    let srv = Server::start(ServerOpts { bot_base: Some(bot.base.clone()), bot_token: Some(TOKEN.into()), chat_id: Some(CHAT.into()), ..Default::default() }).await;
    let r = srv.post("/api/telegram/test").await;
    assert_eq!((r.status, r.json()), (200, json!({"ok": false, "error": "Bot API 401: Unauthorized"})));
}

#[tokio::test]
async fn telegram_test_without_credentials_is_ok_false() {
    let srv = Server::start_default().await;
    let v = srv.post("/api/telegram/test").await.json();
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().is_some_and(|s| !s.is_empty()));
}

// ───────────────────────── SSE ─────────────────────────

#[tokio::test]
async fn sse_delivers_stats_state_hit_and_log_with_growing_ids() {
    let tme = TmeMock::start(|_, _| Reply::Page("channel_posts.html"), 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    limited_run(&srv, 3).await;
    let mut sse = srv.sse().await;
    // stats приходит раз в секунду и в idle
    let stats = sse.wait_event("stats", Duration::from_secs(5), |_| true).await.json();
    assert_eq!(stats["type"], "stats");
    assert!(stats["state"].is_string() && stats["checked"].is_number());

    srv.post("/api/run/start").await;
    let evs = sse.collect_until(WAIT, |e| e.event == "state" && e.json()["state"] == "idle").await;
    let kinds: Vec<&str> = evs.iter().map(|e| e.event.as_str()).collect();
    for k in ["state", "hit", "log"] {
        assert!(kinds.contains(&k), "no {k} event in {kinds:?}");
    }
    let hits: Vec<_> = evs.iter().filter(|e| e.event == "hit").map(|e| e.json()).collect();
    assert_eq!(hits.len(), 3);
    for h in &hits {
        assert_eq!(h["type"], "hit");
        let f = &h["find"];
        assert_eq!((f["subs"].clone(), f["posts"].clone(), f["source"].clone()), (json!(3), json!(3), json!("scan")));
        assert!(f["url"].as_str().unwrap().starts_with("https://t.me/"));
    }
    let states: Vec<_> = evs.iter().filter(|e| e.event == "state").map(|e| e.json()).collect();
    assert_eq!(states[0], json!({"type": "state", "state": "running"}), "state carries only the state");
    let log = evs.iter().find(|e| e.event == "log").unwrap().json();
    assert!(log["seq"].is_u64() && log["ts"].is_u64() && log["level"].is_string() && log["msg"].is_string(), "{log}");
    for e in &sse.seen {
        assert_eq!(e.json()["type"], e.event.as_str(), "event: must equal type");
    }
    let ids: Vec<u64> = sse.seen.iter().map(|e| e.id.expect("every message has id")).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "ids must grow: {ids:?}");
}

#[tokio::test]
async fn sse_reports_pause_and_keeps_sending_stats_while_paused() {
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    let mut sse = srv.sse().await;
    srv.post("/api/run/start").await;
    sse.wait_event("state", WAIT, |v| v["state"] == "running").await;
    srv.post("/api/run/pause").await;
    sse.wait_event("state", WAIT, |v| v["state"] == "paused").await;
    sse.wait_event("stats", Duration::from_secs(5), |v| v["state"] == "paused").await;
    srv.post("/api/run/resume").await;
    sse.wait_event("state", WAIT, |v| v["state"] == "running").await;
    srv.post("/api/run/stop").await;
    sse.wait_event("state", WAIT, |v| v["state"] == "idle").await;
}

#[tokio::test]
async fn sse_limited_event_carries_retry_after_backoff_strikes_and_until() {
    let tme = TmeMock::start(|_, idx| if idx == 0 { Reply::Limited(2) } else { Reply::Redirect }, 0).await;
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), ..Default::default() }).await;
    let mut cfg = srv.get("/api/config").await.json();
    cfg["limits"]["max_backoff_s"] = json!(15);
    cfg["limits"]["delay_ms"] = json!(300);
    srv.put_json("/api/config", &cfg).await;
    let mut sse = srv.sse().await;
    srv.post("/api/run/start").await;
    let ev = sse.wait_event("limited", WAIT, |_| true).await.json();
    assert_eq!(ev["type"], "limited");
    assert_eq!((ev["retry_after_s"].clone(), ev["backoff_s"].clone(), ev["strikes"].clone()), (json!(2), json!(15), json!(1)));
    assert!(ev["until"].as_u64().is_some_and(|u| u > 1_700_000_000), "until is required: {ev}");
    sse.wait_event("stats", Duration::from_secs(5), |v| v["state"] == "backoff" && v["backoff_until"].is_number()).await;
    srv.post("/api/run/stop").await;
    srv.wait_state("idle", WAIT).await;
}

#[tokio::test]
async fn sse_tg_event_reports_sanitized_bot_api_error() {
    let bot = BotMock::start(BotReply::Unauthorized, vec![]).await;
    let srv = Server::start(ServerOpts { bot_base: Some(bot.base.clone()), bot_token: Some(TOKEN.into()), chat_id: Some(CHAT.into()), ..Default::default() }).await;
    let mut sse = srv.sse().await;
    srv.post("/api/telegram/test").await;
    let ev = sse.wait_event("tg", WAIT, |_| true).await.json();
    assert_eq!(ev, json!({"type": "tg", "ok": false, "error": "Bot API 401: Unauthorized"}));
}

// ───────────────────────── методы и кривые пути ─────────────────────────

#[tokio::test]
async fn wrong_method_is_405_method_not_allowed_in_json_format() {
    let srv = Server::start_default().await;
    for (m, path) in [(Method::POST, "/"), (Method::PUT, "/app.js"), (Method::DELETE, "/api/config")] {
        let r = srv.send(srv.rb(m.clone(), path)).await;
        assert_error(&r, 405, "method_not_allowed");
        assert!(r.hdr("content-type").starts_with("application/json"), "{m} {path}");
    }
}

#[tokio::test]
async fn invalid_utf8_in_path_is_400_bad_request_but_in_query_is_200() {
    let srv = srv_with_finds().await;
    let r = srv.delete("/api/finds/%FF").await;
    assert_error(&r, 400, "bad_request");
    assert_eq!(srv.get("/api/finds?q=%FF").await.status, 200);
}

// ───────────────────────── предпросмотр канала ─────────────────────────

const PV_PATH: &str = "/api/finds/prevchan/preview";

/// Сервер с одной находкой `prevchan`, записанной в finds.jsonl (UTF-8, без BOM).
async fn preview_srv(tme: &TmeMock) -> (Server, TempDir) {
    let tmp = TempDir::new("pv");
    let line = r#"{"name":"prevchan","url":"https://t.me/prevchan","title":"T","subs":3,"posts":3,"last_id":3,"snippet":"s","found_at":1,"sent":true,"source":"scan"}"#;
    std::fs::write(tmp.path().join("finds.jsonl"), format!("{line}\n")).unwrap();
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), dir: Some(tmp.path().to_path_buf()), ..Default::default() }).await;
    (srv, tmp)
}

#[tokio::test]
async fn preview_returns_newest_first_posts_with_all_fields() {
    let tme = TmeMock::start(|_, _| Reply::Page("preview_channel.html"), 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    let r = srv.get(PV_PATH).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let v = r.json();
    assert_eq!(tme.names(), ["prevchan"], "template must be filled with the requested name");
    assert_eq!((v["name"].clone(), v["url"].clone()), (json!("prevchan"), json!("https://t.me/prevchan")));
    assert_eq!((v["title"].clone(), v["description"].clone(), v["subs"].clone()), (json!("Preview Channel"), json!("About & more of prevchan"), json!(7)));
    assert!(v["fetched_at"].as_u64().is_some_and(|t| t > 1_700_000_000), "{v}");
    let posts = v["posts"].as_array().unwrap();
    let ids: Vec<u64> = posts.iter().map(|p| p["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [5, 4, 3, 2, 1], "newest first");
    for p in posts {
        for k in ["id", "date", "text", "views", "media", "service"] {
            assert!(p.get(k).is_some(), "post lacks {k}: {p}");
        }
    }
    let by = |id: u64| posts.iter().find(|p| p["id"] == id).unwrap();
    assert_eq!(by(1)["service"], true);
    assert!(posts.iter().filter(|p| p["id"] != 1).all(|p| p["service"] == false));
    assert_eq!((by(2)["text"].clone(), by(2)["date"].clone(), by(2)["views"].clone()), (json!("first post"), json!("2024-01-01T10:00:00+00:00"), json!("1.2K")));
    assert_eq!((by(2)["media"].clone(), by(3)["media"].clone(), by(4)["media"].clone()), (json!([]), json!(["photo"]), json!(["video", "link"])));
    assert_eq!((by(5)["text"].clone(), by(4)["views"].clone()), (json!("newest post"), json!(null)));
}

#[tokio::test]
async fn preview_limit_cuts_the_post_list() {
    let tme = TmeMock::start(|_, _| Reply::Page("preview_channel.html"), 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    let v = srv.get(&format!("{PV_PATH}?limit=2")).await.json();
    let ids: Vec<u64> = v["posts"].as_array().unwrap().iter().map(|p| p["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [5, 4]);
}

#[tokio::test]
async fn preview_text_is_plain_data_without_tags_or_attributes() {
    let tme = TmeMock::start(|_, _| Reply::Page("preview_channel.html"), 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    let r = srv.get(PV_PATH).await;
    let v = r.json();
    let post3 = v["posts"].as_array().unwrap().iter().find(|p| p["id"] == 3).unwrap();
    let text = post3["text"].as_str().unwrap();
    assert!(text.contains("bold") && text.contains("click") && text.contains("tail"), "{text}");
    for bad in ["<", ">", "href", "onclick", "onerror", "evil.example"] {
        assert!(!r.text().contains(bad), "response must not contain {bad:?}: {}", r.text());
    }
    let log = srv.get("/api/log").await.text();
    assert!(!log.contains("<b>") && !log.contains("onerror"), "{log}");
}

#[tokio::test]
async fn preview_of_a_name_that_is_not_a_find_is_404_without_touching_t_me() {
    let tme = TmeMock::start(|_, _| Reply::Page("preview_channel.html"), 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    assert_error(&srv.get("/api/finds/nosuchname/preview").await, 404, "not_found");
    assert_error(&srv.get("/api/finds/bad%20name/preview").await, 404, "not_found");
    assert_eq!(tme.total(), 0);
}

#[tokio::test]
async fn preview_of_a_channel_that_redirects_is_410_preview_unavailable() {
    let tme = TmeMock::start(|_, _| Reply::Redirect, 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    assert_error(&srv.get(PV_PATH).await, 410, "preview_unavailable");
}

#[tokio::test]
async fn preview_429_carries_retry_after_and_the_pause_blocks_further_t_me_requests() {
    let tme = TmeMock::start(|_, _| Reply::Limited(2), 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    for round in 0..2 {
        let r = srv.get(PV_PATH).await;
        let v = assert_error(&r, 429, "rate_limited");
        let body_s = v["retry_after_s"].as_u64().unwrap_or_else(|| panic!("retry_after_s missing: {v}"));
        assert!(body_s >= 2, "{v}");
        let hdr: u64 = r.hdr("retry-after").parse().unwrap_or_else(|_| panic!("Retry-After header missing: {:?}", r.headers));
        assert!(hdr >= 1);
        assert_eq!(tme.total(), 1, "round {round}: during the pause t.me must not be contacted again");
    }
}

#[tokio::test]
async fn preview_of_an_oversized_t_me_body_is_502_upstream_error() {
    let tme = TmeMock::start(|_, _| Reply::Big(3 * 1024 * 1024), 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    assert_error(&srv.get(PV_PATH).await, 502, "upstream_error");
}

#[tokio::test]
async fn preview_limit_outside_1_to_20_or_not_a_number_is_422_with_fields_limit() {
    let tme = TmeMock::start(|_, _| Reply::Page("preview_channel.html"), 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    for bad in ["0", "21", "abc", "-1"] {
        let v = assert_error(&srv.get(&format!("{PV_PATH}?limit={bad}")).await, 422, "validation");
        assert!(v["fields"]["limit"].is_string(), "limit={bad}: {v}");
    }
    assert_eq!(tme.total(), 0, "invalid limit must be rejected before any request to t.me");
    for ok in ["1", "20"] {
        assert_eq!(srv.get(&format!("{PV_PATH}?limit={ok}")).await.status, 200, "limit={ok}");
    }
}

#[tokio::test]
async fn preview_requires_bearer_token_and_a_loopback_host_and_ignores_query_token() {
    let tme = TmeMock::start(|_, _| Reply::Page("preview_channel.html"), 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    assert_error(&srv.send(srv.anon(Method::GET, PV_PATH)).await, 401, "unauthorized");
    let q = srv.send(srv.anon(Method::GET, PV_PATH).query(&[("token", srv.token.as_str())])).await;
    assert_error(&q, 401, "unauthorized");
    let h = srv.send(srv.rb(Method::GET, PV_PATH).header("Host", "evil.com")).await;
    assert_eq!(h.status, 403);
    assert_eq!(tme.total(), 0, "rejected requests must not reach t.me");
}

#[tokio::test]
async fn preview_is_cached_two_requests_make_one_t_me_request() {
    let tme = TmeMock::start(|_, _| Reply::Page("preview_channel.html"), 0).await;
    let (srv, _t) = preview_srv(&tme).await;
    let a = srv.get(PV_PATH).await.json();
    let b = srv.get(&format!("{PV_PATH}?limit=1")).await.json();
    assert_eq!(tme.total(), 1);
    assert_eq!(a["posts"].as_array().unwrap().len(), 5);
    assert_eq!(b["posts"].as_array().unwrap().len(), 1, "cache must still honour limit");
    assert_eq!(a["fetched_at"], b["fetched_at"]);
}

// ───────────────────────── медиа-прокси ─────────────────────────

struct MediaEnv {
    srv: Server,
    cdn: CdnMock,
    tme: TmeMock,
    _t: TempDir,
}

/// Находка `prevchan`, мок t.me, мок CDN. `specs = None` — страница из фикстуры media_channel.html.
/// `hook = false` — сервер без TSC_ALLOW_TEST_MEDIA_HOST (боевой whitelist).
async fn media_env(specs: Option<Vec<MediaSpec>>, latency_ms: u64, hook: bool) -> MediaEnv {
    let cdn = CdnMock::start(latency_ms).await;
    let base = cdn.base.clone();
    let tme = match specs {
        Some(s) => {
            let page = media_page(&base, &s);
            TmeMock::start(move |_, _| Reply::Raw(page.clone()), 0).await
        }
        None => TmeMock::start(move |_, _| Reply::PageCdn("media_channel.html", base.clone()), 0).await,
    };
    let tmp = TempDir::new("media");
    let line = r#"{"name":"prevchan","url":"https://t.me/prevchan","title":"T","subs":3,"posts":3,"last_id":3,"snippet":"s","found_at":1,"sent":true,"source":"scan"}"#;
    std::fs::write(tmp.path().join("finds.jsonl"), format!("{line}\n")).unwrap();
    let extra_env = if hook { vec![("TSC_ALLOW_TEST_MEDIA_HOST".to_string(), cdn.host.clone())] } else { vec![] };
    let srv = Server::start(ServerOpts { tme_base: Some(tme.base.clone()), dir: Some(tmp.path().to_path_buf()), extra_env, ..Default::default() }).await;
    MediaEnv { srv, cdn, tme, _t: tmp }
}

/// Посты предпросмотра по возрастанию id.
async fn media_posts(env: &MediaEnv) -> Vec<Value> {
    let r = env.srv.get("/api/finds/prevchan/preview?limit=20").await;
    assert_eq!(r.status, 200, "{}", r.text());
    let mut posts = r.json()["posts"].as_array().unwrap().clone();
    posts.sort_by_key(|p| p["id"].as_u64().unwrap());
    posts
}

/// id основного файла первого media_item поста с номером `post_id`.
fn item_id(posts: &[Value], post_id: u64) -> String {
    posts.iter().find(|p| p["id"] == post_id).unwrap()["media_items"][0]["id"].as_str().unwrap().to_string()
}

fn is_hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[tokio::test]
async fn preview_media_items_describe_photo_video_and_roundvideo_without_raw_urls() {
    let env = media_env(None, 0, true).await;
    let r = env.srv.get("/api/finds/prevchan/preview?limit=20").await;
    let text = r.text();
    for bad in ["127.0.0.1", CDN_SECRET, "/file/", "telesco", "http://"] {
        assert!(!text.contains(bad), "preview must not expose CDN URLs ({bad:?}): {text}");
    }
    let mut posts = r.json()["posts"].as_array().unwrap().clone();
    posts.sort_by_key(|p| p["id"].as_u64().unwrap());
    let it = |i: usize| posts[i]["media_items"].clone();
    let photo = it(0)[0].clone();
    assert_eq!((photo["kind"].clone(), photo["width"].clone(), photo["height"].clone()), (json!("photo"), json!(800), json!(600)));
    assert!(photo["thumb_id"].is_null() && photo["duration"].is_null());
    let video = it(1)[0].clone();
    assert_eq!((video["kind"].clone(), video["width"].clone(), video["height"].clone(), video["duration"].clone()), (json!("video"), json!(320), json!(240), json!("0:12")));
    let round = it(2)[0].clone();
    assert_eq!((round["kind"].clone(), round["duration"].clone()), (json!("roundvideo"), json!("0:05")));
    assert_eq!(it(3), json!([]), "sticker is only a caption in media[]");
    assert!(posts[3]["media"].as_array().unwrap().contains(&json!("sticker")));
    assert!(posts[0]["media"].as_array().unwrap().contains(&json!("photo")), "media captions are kept");
    let ids: Vec<String> = vec![
        photo["id"].as_str().unwrap().to_string(),
        video["id"].as_str().unwrap().to_string(),
        round["id"].as_str().unwrap().to_string(),
        video["thumb_id"].as_str().unwrap().to_string(),
        round["thumb_id"].as_str().unwrap().to_string(),
    ];
    assert!(ids.iter().all(|i| is_hex16(i)), "{ids:?}");
    let uniq: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(uniq.len(), ids.len(), "ids must be unique");
}

#[tokio::test]
async fn media_is_served_byte_for_byte_with_no_store_and_a_server_side_cache() {
    let env = media_env(None, 0, true).await;
    let posts = media_posts(&env).await;
    let thumb = |post: usize| posts[post]["media_items"][0]["thumb_id"].as_str().unwrap().to_string();
    let cases = [
        (item_id(&posts, 1), "/file/photo.jpg", "image/jpeg"),
        (item_id(&posts, 2), "/file/video.mp4", "video/mp4"),
        (thumb(1), "/file/thumb.jpg", "image/jpeg"),
        (item_id(&posts, 3), "/file/round.mp4", "video/mp4"),
        (thumb(2), "/file/round.jpg", "image/jpeg"),
    ];
    for (id, path, ct) in &cases {
        let r = env.srv.get(&format!("/api/media/{id}")).await;
        assert_eq!(r.status, 200, "{path}: {}", r.text());
        assert_eq!(r.body, cdn_bytes(path), "{path}: body must be byte-identical");
        assert_eq!(r.hdr("content-type"), *ct, "{path}");
        assert_eq!(r.hdr("x-content-type-options"), "nosniff");
        assert_eq!(r.hdr("cache-control"), "no-store");
        assert_eq!(r.hdr("content-disposition"), "inline");
    }
    for (id, path, _) in &cases {
        assert_eq!(env.srv.get(&format!("/api/media/{id}")).await.status, 200);
        assert_eq!(env.cdn.hits(path), 1, "{path}: second request must come from the cache");
    }
    assert!(env.cdn.requests().iter().all(|r| !r.has_referer && !r.has_cookie), "no Referer/Cookie to the CDN");
    assert!(env.cdn.requests().iter().any(|r| r.path_and_query.contains(CDN_SECRET)), "control: proxy used the full CDN URL");
}

#[tokio::test]
async fn media_with_unknown_malformed_or_uppercase_id_is_404_or_400_without_cdn_requests() {
    let env = media_env(None, 0, true).await;
    let posts = media_posts(&env).await;
    let real = item_id(&posts, 1);
    for bad in ["0123456789abcdef", "zzzzzzzzzzzzzzzz", "abc", "0123456789abcdef0", real.to_uppercase().as_str()] {
        assert_error(&env.srv.get(&format!("/api/media/{bad}")).await, 404, "not_found");
    }
    assert_error(&env.srv.get("/api/media/%FF").await, 400, "bad_request");
    assert_eq!(env.cdn.total(), 0);
}

#[tokio::test]
async fn media_of_disallowed_content_type_is_415() {
    let specs = vec![
        MediaSpec::Photo("/file/html.jpg".into()),
        MediaSpec::Photo("/file/svg.jpg".into()),
        MediaSpec::Photo("/file/wrongtype.jpg".into()),
        MediaSpec::Video("/file/v-image.jpg".into()),
    ];
    let env = media_env(Some(specs), 0, true).await;
    let posts = media_posts(&env).await;
    for post in 1..=4 {
        let r = env.srv.get(&format!("/api/media/{}", item_id(&posts, post))).await;
        assert_error(&r, 415, "unsupported_media");
    }
}

#[tokio::test]
async fn media_over_the_size_limit_is_413_and_exactly_at_the_limit_is_200() {
    let specs = vec![
        MediaSpec::Photo("/file/big-9-cl.jpg".into()),
        MediaSpec::Photo("/file/big-9-chunk.jpg".into()),
        MediaSpec::Video("/file/big-31-cl.mp4".into()),
        MediaSpec::Video("/file/big-31-chunk.mp4".into()),
        MediaSpec::Photo("/file/big-8-cl.jpg".into()),
    ];
    let env = media_env(Some(specs), 0, true).await;
    let posts = media_posts(&env).await;
    for (post, what) in [(1, "photo 9 MB with Content-Length"), (2, "photo 9 MB chunked"), (3, "video 31 MB with Content-Length"), (4, "video 31 MB chunked")] {
        let r = env.srv.get(&format!("/api/media/{}", item_id(&posts, post))).await;
        assert_eq!(r.status, 413, "{what}: {}", r.text().chars().take(200).collect::<String>());
        assert_eq!(r.json()["error"], "too_large", "{what}");
    }
    let r = env.srv.get(&format!("/api/media/{}", item_id(&posts, 5))).await;
    assert_eq!((r.status, r.body.len()), (200, 8 << 20), "photo of exactly 8 MiB is allowed");
}

#[tokio::test]
async fn cdn_429_gives_rate_limited_and_the_pause_protects_the_cdn() {
    let specs = vec![MediaSpec::Photo("/file/limited.jpg".into()), MediaSpec::Photo("/file/other1.jpg".into()), MediaSpec::Photo("/file/other2.jpg".into())];
    let env = media_env(Some(specs), 0, true).await;
    let posts = media_posts(&env).await;
    let (a, b, c) = (item_id(&posts, 1), item_id(&posts, 2), item_id(&posts, 3));
    let r = env.srv.get(&format!("/api/media/{a}")).await;
    let v = assert_error(&r, 429, "rate_limited");
    assert!(v["retry_after_s"].as_u64().is_some_and(|s| s >= 2), "{v}");
    assert!(r.hdr("retry-after").parse::<u64>().is_ok(), "Retry-After header: {:?}", r.headers);
    assert_eq!(env.cdn.total(), 1);
    for id in [&a, &b, &c, &a] {
        assert_error(&env.srv.get(&format!("/api/media/{id}")).await, 429, "rate_limited");
    }
    assert_eq!(env.cdn.total(), 1, "during the pause the CDN must not be contacted");
}

#[tokio::test]
async fn cdn_404_and_redirect_are_502_upstream_error_without_urls_or_secrets() {
    let specs = vec![MediaSpec::Photo("/file/missing.jpg".into()), MediaSpec::Photo("/file/redirect.jpg".into())];
    let env = media_env(Some(specs), 0, true).await;
    let posts = media_posts(&env).await;
    for post in [1, 2] {
        let r = env.srv.get(&format!("/api/media/{}", item_id(&posts, post))).await;
        assert_error(&r, 502, "upstream_error");
        let t = r.text();
        for bad in ["127.0.0.1", CDN_SECRET, "http://", "/file/"] {
            assert!(!t.contains(bad), "{bad:?} in {t}");
        }
    }
    assert_eq!(env.cdn.hits("/file/redirect.jpg"), 1, "redirect is not followed");
}

#[tokio::test]
async fn cdn_that_never_answers_in_time_is_504_after_the_20s_timeout() {
    let env = media_env(Some(vec![MediaSpec::Photo("/file/slow.jpg".into())]), 0, true).await;
    let posts = media_posts(&env).await;
    let started = std::time::Instant::now();
    let r = env.srv.get(&format!("/api/media/{}", item_id(&posts, 1))).await;
    assert_eq!(r.status, 504, "{}", r.text());
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(18) && took < Duration::from_secs(30), "{took:?}");
}

#[tokio::test]
async fn media_requires_bearer_token_loopback_host_and_ignores_query_token() {
    let env = media_env(None, 0, true).await;
    let id = item_id(&media_posts(&env).await, 1);
    let path = format!("/api/media/{id}");
    assert_error(&env.srv.send(env.srv.anon(Method::GET, &path)).await, 401, "unauthorized");
    assert_error(&env.srv.send(env.srv.anon(Method::GET, &path).query(&[("token", env.srv.token.as_str())])).await, 401, "unauthorized");
    assert_error(&env.srv.send(env.srv.http.get(env.srv.url(&path)).bearer_auth("wrong")).await, 401, "unauthorized");
    assert_error(&env.srv.send(env.srv.anon(Method::GET, "/api/media")).await, 401, "unauthorized");
    assert_eq!(env.srv.send(env.srv.rb(Method::GET, &path).header("Host", "evil.com")).await.status, 403);
    assert_eq!(env.cdn.total(), 0, "rejected requests must not reach the CDN");
}

#[tokio::test]
async fn at_most_three_media_downloads_run_at_once() {
    let specs: Vec<MediaSpec> = (1..=8).map(|i| MediaSpec::Photo(format!("/file/c{i}.jpg"))).collect();
    let env = media_env(Some(specs), 400, true).await;
    let posts = media_posts(&env).await;
    let mut tasks = Vec::new();
    for post in 1..=8u64 {
        let (http, url, token) = (env.srv.http.clone(), env.srv.url(&format!("/api/media/{}", item_id(&posts, post))), env.srv.token.clone());
        tasks.push(tokio::spawn(async move { http.get(url).bearer_auth(token).send().await.unwrap().status().as_u16() }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap(), 200);
    }
    assert_eq!(env.cdn.total(), 8);
    assert_eq!(env.cdn.max_concurrent(), 3, "the CDN must see exactly 3 parallel downloads");
}

#[tokio::test]
async fn cdn_urls_and_their_query_secrets_never_leak_anywhere() {
    assert!(!CDN_SECRET.is_empty());
    let specs = vec![
        MediaSpec::Photo("/file/ok.jpg".into()),
        MediaSpec::Video("/file/ok.mp4".into()),
        MediaSpec::Photo("/file/redirect.jpg".into()),
        MediaSpec::Photo("/file/missing.jpg".into()),
        MediaSpec::Photo("/file/html.jpg".into()),
    ];
    let env = media_env(Some(specs), 0, true).await;
    let srv = &env.srv;
    let mut sse = srv.sse().await;
    let posts = media_posts(&env).await;
    for post in 1..=5 {
        srv.get(&format!("/api/media/{}", item_id(&posts, post))).await;
    }
    srv.get("/api/log").await;
    srv.get("/api/status").await;
    sse.collect_until(Duration::from_secs(3), |e| e.event == "stats").await;

    // контроль: прокси ходил по полным URL, в которых секрет есть
    assert!(env.cdn.requests().iter().filter(|r| r.path_and_query.contains(CDN_SECRET)).count() >= 4);
    assert!(env.tme.total() >= 1);
    let sources = leak_sources(srv, &sse);
    assert!(sources.len() > 10);
    assert_eq!(find_needle(&sources, CDN_SECRET), None, "CDN query secret leaked");
    assert_eq!(find_needle(&sources, &env.cdn.host), None, "CDN address leaked");
    // детектор способен сработать
    let mut planted = sources.clone();
    planted.push(("planted".into(), format!("GET {}/file/a.jpg?token={CDN_SECRET}", env.cdn.base)));
    assert_eq!(find_needle(&planted, CDN_SECRET).as_deref(), Some("planted"));
}
#[tokio::test]
async fn media_from_a_non_whitelisted_host_is_not_registered_and_never_proxied() {
    // сервер БЕЗ TSC_ALLOW_TEST_MEDIA_HOST: 127.0.0.1 в whitelist нет
    let env = media_env(Some(vec![MediaSpec::Photo("/file/ok.jpg".into())]), 0, false).await;
    let posts = media_posts(&env).await;
    assert_eq!(posts[0]["media_items"], json!([]), "a non-whitelisted URL must not get an id");
    assert!(!serde_json::to_string(&posts).unwrap().contains("127.0.0.1"));
    for id in ["0123456789abcdef", "ffffffffffffffff"] {
        assert_error(&env.srv.get(&format!("/api/media/{id}")).await, 404, "not_found");
    }
    assert_eq!(env.cdn.total(), 0, "a non-whitelisted host must never be contacted");
}
