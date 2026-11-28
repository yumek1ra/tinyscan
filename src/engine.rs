//! Engine: машина состояний, воркеры проверки, статистика и события,
//! плюс CLI-режим поверх Engine.

use crate::client::{build_client, build_media_client, check, fetch_html, is_allowed_media_url, Backoff, Fetch, Limiter, Outcome};
use crate::config::AppConfig;
use crate::generator::gen_name;
use crate::generator::is_valid_username;
use crate::parser::{parse_preview_with_media, ChannelPreview, MediaRef, Parsers};
use crate::sender::{redact, TgSender};
use crate::store::{now_secs, Find, Store};
use reqwest::Client;
use serde::Serialize;
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::Write,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex as StdMutex, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{broadcast, watch, Semaphore},
    time::sleep,
};

const LOG_CAP: usize = 1000;
/// Подряд идущих коллизий с seen до остановки («пространство имён исчерпано»).
const MAX_COLLISIONS: u64 = 10_000;

/// Замок, переживающий отравление (паника в другом потоке не должна валить status()/API).
trait LockExt<T> {
    fn lk(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> LockExt<T> for StdMutex<T> {
    fn lk(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    Idle,
    Running,
    Paused,
    Backoff,
    Stopping,
}

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub state: RunState,
    pub started_at: Option<u64>,
    pub uptime_s: u64,
    pub checked: u64,
    pub hits: u64,
    pub misses: u64,
    pub failed: u64,
    pub limited: u64,
    pub rate_per_min: f64,
    pub hit_rate: f64,
    pub backoff_until: Option<u64>,
    pub strikes: u32,
    pub seen_size: usize,
    pub send_queue: usize,
    pub limit: u64,
}

impl Status {
    pub fn idle(limit: u64) -> Self {
        Self {
            state: RunState::Idle,
            started_at: None,
            uptime_s: 0,
            checked: 0,
            hits: 0,
            misses: 0,
            failed: 0,
            limited: 0,
            rate_per_min: 0.0,
            hit_rate: 0.0,
            backoff_until: None,
            strikes: 0,
            seen_size: 0,
            send_queue: 0,
            limit,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct MinuteBucket {
    pub t: u64,
    pub checked: u64,
    pub hits: u64,
    pub limited: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct LogEntry {
    pub seq: u64,
    pub ts: u64,
    /// info | warn | error
    pub level: String,
    pub msg: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    Stats(Status),
    Hit { find: Find },
    Limited { retry_after_s: u64, backoff_s: u64, strikes: u32, until: u64 },
    State { state: RunState },
    Tg { ok: bool, error: Option<String> },
    Log(LogEntry),
}

#[derive(Debug, PartialEq)]
pub enum EngineError {
    InvalidState,
    /// карта поле → сообщение (как `fields` в ответе 422)
    Validation(BTreeMap<String, String>),
}

/// Ошибки `preview_channel`.
#[derive(Debug, PartialEq)]
pub enum PreviewError {
    /// имени нет среди находок (или оно невалидно)
    NotFound,
    /// канал больше не публичный/удалён (t.me ответил редиректом)
    Unavailable,
    /// идёт общая пауза или t.me ответил 429
    Limited { retry_after_s: u64 },
    /// сеть, статус, слишком большой ответ (текст санирован)
    Upstream(String),
}

/// Тело медиа для отдачи клиенту (дёшево клонируется).
#[derive(Clone)]
pub struct MediaBlob {
    /// image/jpeg|png|webp|gif, video/mp4|webm
    pub content_type: &'static str,
    pub bytes: Arc<Vec<u8>>,
}

impl std::fmt::Debug for MediaBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MediaBlob({}, {} bytes)", self.content_type, self.bytes.len())
    }
}

/// Ошибки `fetch_media` (тексты санированы, URL и токены CDN в них не попадают).
#[derive(Debug, PartialEq)]
pub enum MediaError {
    /// id неизвестен
    NotFound,
    /// id был, но срок (10 мин) вышел: UI должен перезапросить предпросмотр
    Expired,
    /// фото больше 8 МБ или видео больше 30 МБ
    TooLarge,
    /// тип не из белого списка (в т.ч. SVG) или не соответствует виду медиа
    Unsupported,
    /// CDN ответил 429; на этот срок (минимум 30 с) медиа-запросы приостановлены
    Limited { retry_after_s: u64 },
    /// CDN не ответил за 20 с
    Timeout,
    Upstream(String),
}

struct MediaEntry {
    id: String,
    url: String,
    kind: &'static str,
    expires: Instant,
}

#[derive(Default)]
struct MediaCache {
    /// последние использованные в конце
    items: VecDeque<(Instant, String, MediaBlob)>,
    total: usize,
}

impl MediaCache {
    fn get(&mut self, id: &str) -> Option<MediaBlob> {
        self.prune();
        let pos = self.items.iter().position(|(_, i, _)| i == id)?;
        let item = self.items.remove(pos)?;
        let blob = item.2.clone();
        self.items.push_back(item);
        Some(blob)
    }

    fn prune(&mut self) {
        while self.items.front().is_some_and(|(t, _, _)| t.elapsed() >= MEDIA_TTL) {
            if let Some((_, _, b)) = self.items.pop_front() {
                self.total -= b.bytes.len();
            }
        }
    }

    fn insert(&mut self, id: &str, blob: MediaBlob) {
        if blob.bytes.len() > MEDIA_CACHE_MAX_BYTES {
            return;
        }
        if let Some(pos) = self.items.iter().position(|(_, i, _)| i == id) {
            if let Some((_, _, b)) = self.items.remove(pos) {
                self.total -= b.bytes.len();
            }
        }
        self.total += blob.bytes.len();
        self.items.push_back((Instant::now(), id.to_string(), blob));
        while self.total > MEDIA_CACHE_MAX_BYTES {
            if let Some((_, _, b)) = self.items.pop_front() {
                self.total -= b.bytes.len();
            }
        }
    }
}

const MEDIA_TTL: Duration = Duration::from_secs(600);
const MEDIA_REG_MAX: usize = 400;
const MEDIA_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const PHOTO_MAX_BYTES: usize = 8 * 1024 * 1024;
const VIDEO_MAX_BYTES: usize = 30 * 1024 * 1024;
const MEDIA_CONCURRENCY: usize = 3;
const MEDIA_PAUSE_MIN: u64 = 30;
/// Верхняя граница паузы по Retry-After от CDN (защита от огромных значений).
const MEDIA_PAUSE_MAX: u64 = 3600;
/// Сколько недавно вытесненных/просроченных id помним, чтобы отвечать Expired, а не NotFound.
const MEDIA_GONE_MAX: usize = 2000;

/// Белый список Content-Type ответа CDN.
fn media_content_type(ct: &str) -> Option<&'static str> {
    ["image/jpeg", "image/png", "image/webp", "image/gif", "video/mp4", "video/webm"].into_iter().find(|t| *t == ct)
}

/// Оставляет только медиа с разрешённых CDN-хостов и без «висячих» id: UI не получит
/// кнопку, которая гарантированно закончится ошибкой.
fn sanitize_media(p: &mut ChannelPreview, refs: &mut Vec<MediaRef>) {
    refs.retain(|r| is_allowed_media_url(&r.url));
    let ok: std::collections::HashSet<&str> = refs.iter().map(|r| r.id.as_str()).collect();
    for post in &mut p.posts {
        post.media_items.retain(|m| ok.contains(m.id.as_str()));
        for m in &mut post.media_items {
            if m.thumb_id.as_deref().is_some_and(|t| !ok.contains(t)) {
                m.thumb_id = None;
            }
        }
    }
}

const PREVIEW_TTL: Duration = Duration::from_secs(60);
const PREVIEW_CACHE_MAX: usize = 50;
/// сколько постов парсим и кэшируем; наружу отдаём не больше запрошенного limit
const PREVIEW_POSTS_MAX: usize = 20;

#[derive(Default)]
struct Counters {
    checked: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    failed: AtomicU64,
    limited: AtomicU64,
}

#[derive(Default)]
struct RunInfo {
    started_at: Option<u64>,
    started: Option<Instant>,
}

/// Держит слот в `inflight`; Drop возвращает его, чтобы паника не оставляла лимит занятым.
struct SlotGuard<'a>(&'a Engine);

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

enum Reserve {
    Go,
    Wait,
    Done,
}

pub struct Engine {
    me: Weak<Engine>,
    cfg: StdMutex<Arc<AppConfig>>,
    state_tx: watch::Sender<RunState>,
    events: broadcast::Sender<Event>,
    counters: Counters,
    run_info: StdMutex<RunInfo>,
    limiter: StdMutex<Arc<Limiter>>,
    rate: StdMutex<f64>,
    buckets: StdMutex<VecDeque<MinuteBucket>>,
    log: StdMutex<VecDeque<LogEntry>>,
    log_seq: AtomicU64,
    pending_tg: AtomicUsize,
    inflight: StdMutex<u64>,
    ticker_started: AtomicBool,
    samples: StdMutex<VecDeque<(Instant, u64)>>,
    /// кэш предпросмотров: старые первыми, до 50 имён, 60 с
    preview_cache: StdMutex<VecDeque<(Instant, ChannelPreview)>>,
    /// реестр id -> URL медиа (только в памяти, 10 мин, до 400)
    media_reg: StdMutex<VecDeque<MediaEntry>>,
    /// id, вытесненные из реестра (FIFO, до 2000)
    media_gone: StdMutex<VecDeque<String>>,
    media_cache: StdMutex<MediaCache>,
    /// до какого момента медиа-запросы приостановлены (429 от CDN)
    media_pause: StdMutex<Instant>,
    media_sem: Semaphore,
    media_client: Client,
    media_timeout: StdMutex<Duration>,
    legacy_out: StdMutex<Option<String>>,
    client: Client,
    parsers: Arc<Parsers>,
    pub store: Arc<Store>,
    pub sender: TgSender,
}

/// Ждёт, пока воркеру можно работать: false — пора выходить (stop или конец прогона).
async fn gate(rx: &mut watch::Receiver<RunState>) -> bool {
    loop {
        let s = *rx.borrow_and_update();
        match s {
            RunState::Running | RunState::Backoff => return true,
            RunState::Paused => {
                if rx.changed().await.is_err() {
                    return false;
                }
            }
            RunState::Idle | RunState::Stopping => return false,
        }
    }
}

/// Сон, который прерывается остановкой. false — остановка запрошена.
async fn sleep_or_stop(rx: &watch::Receiver<RunState>, d: Duration) -> bool {
    let mut rx = rx.clone();
    tokio::select! {
        _ = sleep(d) => true,
        _ = async {
            loop {
                if matches!(*rx.borrow_and_update(), RunState::Idle | RunState::Stopping) {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        } => false,
    }
}

impl Engine {
    pub fn new(cfg: AppConfig, store: Arc<Store>, sender: TgSender) -> Arc<Engine> {
        let (events, _) = broadcast::channel(1024);
        let (state_tx, _) = watch::channel(RunState::Idle);
        let limiter = Limiter::new(cfg.limits.max_backoff_s, cfg.limits.jitter_pct);
        let engine = Arc::new_cyclic(|me| Engine {
            me: me.clone(),
            cfg: StdMutex::new(Arc::new(cfg)),
            state_tx,
            events,
            counters: Counters::default(),
            run_info: StdMutex::new(RunInfo::default()),
            limiter: StdMutex::new(Arc::new(limiter)),
            rate: StdMutex::new(0.0),
            buckets: StdMutex::new(VecDeque::new()),
            log: StdMutex::new(VecDeque::new()),
            log_seq: AtomicU64::new(0),
            pending_tg: AtomicUsize::new(0),
            inflight: StdMutex::new(0),
            ticker_started: AtomicBool::new(false),
            samples: StdMutex::new(VecDeque::new()),
            preview_cache: StdMutex::new(VecDeque::new()),
            media_reg: StdMutex::new(VecDeque::new()),
            media_gone: StdMutex::new(VecDeque::new()),
            media_cache: StdMutex::new(MediaCache::default()),
            media_pause: StdMutex::new(Instant::now()),
            media_sem: Semaphore::new(MEDIA_CONCURRENCY),
            media_client: build_media_client(),
            media_timeout: StdMutex::new(Duration::from_secs(20)),
            legacy_out: StdMutex::new(None),
            client: build_client(),
            parsers: Arc::new(Parsers::new()),
            store,
            sender,
        });
        for w in engine.store.warnings() {
            engine.log(if w.starts_with("импортировано") { "info" } else { "warn" }, w);
        }
        engine.ensure_ticker();
        engine
    }

    // ───────────── служебное ─────────────

    fn emit(&self, ev: Event) {
        let _ = self.events.send(ev);
    }

    fn log(&self, level: &str, msg: impl Into<String>) {
        let msg = redact(&msg.into());
        let entry = {
            let mut ring = self.log.lk();
            let seq = self.log_seq.fetch_add(1, Relaxed) + 1;
            let entry = LogEntry { seq, ts: now_secs(), level: level.to_string(), msg };
            ring.push_back(entry.clone());
            while ring.len() > LOG_CAP {
                ring.pop_front();
            }
            entry
        };
        self.emit(Event::Log(entry));
    }

    fn transition(&self, f: impl FnOnce(RunState) -> Option<RunState>) -> Result<RunState, EngineError> {
        let mut res = None;
        self.state_tx.send_if_modified(|s| match f(*s) {
            Some(n) if n != *s => {
                *s = n;
                res = Some(n);
                true
            }
            _ => false,
        });
        match res {
            Some(n) => {
                self.emit(Event::State { state: n });
                Ok(n)
            }
            None => Err(EngineError::InvalidState),
        }
    }

    fn bump(&self, f: impl FnOnce(&mut MinuteBucket)) {
        let now = now_secs();
        let t = now / 60 * 60;
        let mut b = self.buckets.lk();
        if b.back().map(|x| x.t) != Some(t) {
            b.push_back(MinuteBucket { t, checked: 0, hits: 0, limited: 0 });
        }
        while b.front().is_some_and(|x| x.t + 3600 <= now) || b.len() > 60 {
            b.pop_front();
        }
        if let Some(last) = b.back_mut() {
            f(last);
        }
    }

    fn limiter(&self) -> Arc<Limiter> {
        self.limiter.lk().clone()
    }

    fn ensure_ticker(&self) {
        if tokio::runtime::Handle::try_current().is_err() || self.ticker_started.swap(true, Relaxed) {
            return;
        }
        let weak = self.me.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(1));
            let mut last_panic_log: Option<Instant> = None;
            loop {
                iv.tick().await;
                let Some(e) = weak.upgrade() else { break };
                // паника в одном тике не должна убивать тикер
                if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| e.tick())) {
                    // не чаще раза в минуту, иначе лог забьётся одинаковыми записями
                    if last_panic_log.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                        last_panic_log = Some(Instant::now());
                        let why = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default();
                        e.log("error", format!("внутренняя ошибка тикера статистики: {why}"));
                    }
                }
            }
        });
    }

    /// Раз в секунду: вход/выход из backoff, скорость, flush seen.txt, событие stats.
    fn tick(&self) {
        // Порядок замков: сначала state_tx (read/transition), потом узкий блок под samples.
        // Под samples нельзя трогать state_tx/status()/flush: start() держит write-замок watch.
        let state = *self.state_tx.borrow();
        let limiter = self.limiter();
        let pending = !limiter.remaining().is_zero();
        let _ = self.transition(|s| match s {
            RunState::Running if pending => Some(RunState::Backoff),
            RunState::Backoff if !pending => Some(RunState::Running),
            _ => None,
        });

        let now = Instant::now();
        let checked = self.counters.checked.load(Relaxed);
        let rate = {
            let mut samples = self.samples.lk();
            if state == RunState::Idle {
                samples.clear();
                Some(0.0)
            } else {
                samples.push_back((now, checked));
                while samples.front().is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(60)) {
                    samples.pop_front();
                }
                if samples.front().is_some_and(|(_, c)| *c > checked) {
                    // счётчики сброшены новым прогоном: старые отсчёты не годятся
                    samples.clear();
                    samples.push_back((now, checked));
                }
                samples.front().and_then(|(t0, c0)| {
                    let dt = now.duration_since(*t0).as_secs_f64();
                    (dt >= 1.0).then(|| checked.saturating_sub(*c0) as f64 / dt * 60.0)
                })
            }
        };
        if let Some(r) = rate {
            *self.rate.lk() = r;
        }

        if let Err(e) = self.store.flush_seen() {
            self.log("error", format!("seen.txt: {e}"));
        }
        self.emit(Event::Stats(self.status()));
    }

    // ───────────── публичный интерфейс ─────────────

    pub fn status(&self) -> Status {
        let state = *self.state_tx.borrow();
        let cfg = self.cfg.lk().clone();
        let checked = self.counters.checked.load(Relaxed);
        let hits = self.counters.hits.load(Relaxed);
        let limiter = self.limiter();
        let remaining = limiter.remaining();
        let (started_at, uptime_s) = if state == RunState::Idle {
            (None, 0)
        } else {
            let ri = self.run_info.lk();
            (ri.started_at, ri.started.map_or(0, |s| s.elapsed().as_secs()))
        };
        Status {
            state,
            started_at,
            uptime_s,
            checked,
            hits,
            misses: self.counters.misses.load(Relaxed),
            failed: self.counters.failed.load(Relaxed),
            limited: self.counters.limited.load(Relaxed),
            rate_per_min: if state == RunState::Idle { 0.0 } else { *self.rate.lk() },
            hit_rate: if checked > 0 { hits as f64 / checked as f64 } else { 0.0 },
            backoff_until: (state == RunState::Backoff && !remaining.is_zero()).then(|| now_secs() + remaining.as_secs_f64().ceil() as u64),
            strikes: limiter.strikes(),
            seen_size: self.store.seen_len(),
            send_queue: self.pending_tg.load(Relaxed),
            limit: cfg.limits.limit,
        }
    }

    pub fn config(&self) -> AppConfig {
        (**self.cfg.lk()).clone()
    }

    /// Только в Idle/Paused; иначе InvalidState (-> 409). Число воркеров меняется лишь при следующем start.
    pub fn set_config(&self, cfg: AppConfig) -> Result<(), EngineError> {
        cfg.validate().map_err(EngineError::Validation)?;
        if !matches!(*self.state_tx.borrow(), RunState::Idle | RunState::Paused) {
            return Err(EngineError::InvalidState);
        }
        self.limiter().set_params(cfg.limits.max_backoff_s, cfg.limits.jitter_pct);
        // telegram-часть живёт отдельно (set_telegram): сохраняем текущую; config.json пишется под тем же замком
        if let Err(e) = self.update_cfg(|c| {
            let tg = std::mem::take(&mut c.telegram);
            *c = cfg;
            c.telegram = tg;
        }) {
            self.log("error", format!("config.json: {e}"));
        }
        Ok(())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Поминутные корзины за последние 60 минут.
    pub fn history(&self) -> Vec<MinuteBucket> {
        let now = now_secs();
        self.buckets.lk().iter().filter(|b| b.t + 3600 > now).cloned().collect()
    }

    /// Записи лога с `seq > since_seq` (кольцо на 1000 записей).
    pub fn log_tail(&self, since_seq: u64) -> Vec<LogEntry> {
        self.log.lk().iter().filter(|e| e.seq > since_seq).cloned().collect()
    }

    pub fn start(&self) -> Result<Status, EngineError> {
        let cfg = self.cfg.lk().clone();
        cfg.validate().map_err(EngineError::Validation)?;
        let limiter = Arc::new(Limiter::new(cfg.limits.max_backoff_s, cfg.limits.jitter_pct));
        // сброс прогона ДО перехода в Running, чтобы тикер/статус не видели старые счётчики
        self.transition(|s| {
            if s != RunState::Idle {
                return None;
            }
            for c in [&self.counters.checked, &self.counters.hits, &self.counters.misses, &self.counters.failed, &self.counters.limited] {
                c.store(0, Relaxed);
            }
            *self.inflight.lk() = 0;
            *self.rate.lk() = 0.0;
            *self.run_info.lk() = RunInfo { started_at: Some(now_secs()), started: Some(Instant::now()) };
            *self.limiter.lk() = limiter.clone();
            Some(RunState::Running)
        })?;

        let me = self.me.upgrade().expect("engine alive");
        me.ensure_ticker();

        let workers: Vec<_> =
            (0..cfg.limits.concurrency).map(|_| tokio::spawn(me.clone().worker(self.state_tx.subscribe(), limiter.clone()))).collect();
        tokio::spawn(me.clone().supervise(workers));
        self.log("info", format!("запуск: воркеров {}, пауза {} мс, limit {}", cfg.limits.concurrency, cfg.limits.delay_ms, cfg.limits.limit));
        Ok(self.status())
    }

    pub fn pause(&self) -> Result<Status, EngineError> {
        self.transition(|s| matches!(s, RunState::Running | RunState::Backoff).then_some(RunState::Paused))?;
        self.log("info", "пауза");
        Ok(self.status())
    }

    pub fn resume(&self) -> Result<Status, EngineError> {
        self.transition(|s| (s == RunState::Paused).then_some(RunState::Running))?;
        self.log("info", "продолжение");
        Ok(self.status())
    }

    pub fn stop(&self) -> Result<Status, EngineError> {
        self.transition(|s| matches!(s, RunState::Running | RunState::Paused | RunState::Backoff).then_some(RunState::Stopping))?;
        self.log("info", "остановка");
        Ok(self.status())
    }

    /// Повторная отправка находки в Telegram: Ok при успехе, иначе санированный текст ошибки.
    pub async fn resend(&self, name: &str) -> Result<(), String> {
        let find = self.store.get_find(name).ok_or_else(|| "находка не найдена".to_string())?;
        let r = self.sender.send_hit(&find).await;
        self.report_tg(&r);
        if r.is_ok() {
            let _ = self.store.set_sent(name, true);
        }
        r
    }

    /// Тестовое сообщение (`POST /api/telegram/test`).
    pub async fn send_test(&self) -> Result<(), String> {
        let r = self.sender.send_test().await;
        self.report_tg(&r);
        r
    }

    fn report_tg(&self, r: &Result<(), String>) {
        match r {
            Ok(()) => self.emit(Event::Tg { ok: true, error: None }),
            Err(e) => {
                self.emit(Event::Tg { ok: false, error: Some(e.clone()) });
                self.log("warn", format!("Telegram: {e}"));
            }
        }
    }

    // ───────────── воркеры ─────────────

    async fn supervise(self: Arc<Self>, workers: Vec<tokio::task::JoinHandle<()>>) {
        for w in workers {
            let _ = w.await;
        }
        // sender дочищает очередь
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.pending_tg.load(Relaxed) > 0 && Instant::now() < deadline {
            sleep(Duration::from_millis(100)).await;
        }
        if let Err(e) = self.store.flush_seen() {
            self.log("error", format!("seen.txt: {e}"));
        }
        let st = self.status();
        self.log("info", format!("итого проверено: {}, найдено: {}", st.checked, st.hits));
        self.state_tx.send_replace(RunState::Idle);
        self.emit(Event::State { state: RunState::Idle });
    }

    fn try_reserve(&self, limit: u64) -> Reserve {
        let mut inflight = self.inflight.lk();
        let done = self.counters.checked.load(Relaxed);
        if limit == 0 || done + *inflight < limit {
            *inflight += 1;
            Reserve::Go
        } else if *inflight == 0 {
            Reserve::Done
        } else {
            Reserve::Wait
        }
    }

    /// Освобождает слот проверки; вызывается из `SlotGuard::drop` (в т.ч. при панике воркера).
    fn release(&self) {
        let mut i = self.inflight.lk();
        *i = i.saturating_sub(1);
    }

    fn record_check(&self, hit: bool) {
        let c = self.counters.checked.fetch_add(1, Relaxed) + 1;
        if hit {
            self.counters.hits.fetch_add(1, Relaxed);
        } else {
            self.counters.misses.fetch_add(1, Relaxed);
        }
        self.bump(|b| {
            b.checked += 1;
            b.hits += hit as u64;
        });
        if c.is_multiple_of(200) {
            self.log("info", format!("проверено: {c}, найдено: {}", self.counters.hits.load(Relaxed)));
        }
    }

    async fn worker(self: Arc<Self>, mut rx: watch::Receiver<RunState>, limiter: Arc<Limiter>) {
        let mut collisions = 0u64;
        loop {
            if !gate(&mut rx).await {
                break;
            }
            let cfg = self.cfg.lk().clone();
            // общая пауза после 429 — одна на всех воркеров
            let wait = limiter.remaining();
            if !wait.is_zero() {
                if !sleep_or_stop(&rx, wait).await {
                    break;
                }
                continue;
            }
            match self.try_reserve(cfg.limits.limit) {
                Reserve::Done => break,
                Reserve::Wait => {
                    if !sleep_or_stop(&rx, Duration::from_millis(50)).await {
                        break;
                    }
                    continue;
                }
                Reserve::Go => {}
            }
            let slot = SlotGuard(&self);

            let name = gen_name(&cfg.generator, &mut rand::thread_rng());
            if !self.store.seen_insert(&name) {
                collisions += 1;
                if collisions >= MAX_COLLISIONS {
                    self.log("error", "пространство имён исчерпано: все варианты по текущим настройкам уже проверялись");
                    let _ = self.transition(|s| matches!(s, RunState::Running | RunState::Paused | RunState::Backoff).then_some(RunState::Stopping));
                    break;
                }
                tokio::task::yield_now().await;
                continue;
            }
            collisions = 0;
            let persist = cfg.storage.persist_misses;

            let started = Instant::now();
            match check(&self.client, &self.parsers, &name, cfg.filter.max_subs).await {
                Outcome::Hit(h) if h.posts as u64 >= cfg.filter.min_posts => {
                    limiter.on_ok(started);
                    self.record_check(true);
                    let find = Find {
                        url: format!("https://t.me/{}", h.name),
                        name: h.name,
                        title: h.title,
                        subs: h.subs,
                        posts: h.posts as u64,
                        last_id: h.last_id,
                        snippet: h.snippet,
                        found_at: now_secs(),
                        sent: false,
                        source: "scan".into(),
                    };
                    // имя помечается проверенным только после успешной записи находки
                    match self.store.add_find(&find) {
                        Ok(()) => self.store.seen_commit(&name),
                        Err(e) => self.log("error", format!("finds.jsonl: не удалось записать находку {}: {e}", find.name)),
                    }
                    self.log("info", format!("найден https://t.me/{} (подписчиков: {})", find.name, find.subs.unwrap_or(0)));
                    self.emit(Event::Hit { find: find.clone() });
                    self.append_legacy(&find);
                    if self.cfg.lk().telegram.enabled && self.sender.is_configured() {
                        self.pending_tg.fetch_add(1, Relaxed);
                        tokio::spawn(self.clone().deliver(find));
                    }
                }
                Outcome::Hit(_) | Outcome::Miss => {
                    limiter.on_ok(started);
                    self.record_check(false);
                    if persist {
                        self.store.seen_commit(&name);
                    }
                }
                Outcome::Limited(retry) => {
                    let b = limiter.on_limited(retry, started);
                    self.store.seen_remove(&name);
                    self.note_limited(b);
                }
                Outcome::Failed => {
                    self.on_failed(&name);
                    drop(slot);
                    if !sleep_or_stop(&rx, Duration::from_secs(2)).await {
                        break;
                    }
                    continue;
                }
            }
            drop(slot); // слот освобождается после обновления checked и до паузы

            if !sleep_or_stop(&rx, limiter.jittered(cfg.limits.delay_ms)).await {
                break;
            }
        }
    }

    /// CLI: дозапись TSV в `--out` прямо в воркере (не через broadcast, чтобы не терять находки).
    fn append_legacy(&self, f: &Find) {
        let Some(path) = self.legacy_out.lk().clone() else { return };
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{}	{}	{}	{}	{}", f.name, f.subs.map_or(-1, |n| n as i64), f.posts, f.last_id, f.title);
        }
    }

    /// Включить дозапись находок в legacy TSV-файл (CLI-режим).
    pub fn set_legacy_out(&self, path: Option<String>) {
        *self.legacy_out.lk() = path;
    }

    /// Telegram-часть конфига в ЛЮБОМ состоянии (в т.ч. Running); `chat_id: None` — не менять.
    /// Сохраняет config.json; воркеры читают `enabled` на каждой находке.
    pub fn set_telegram(&self, enabled: bool, chat_id: Option<String>) -> std::io::Result<()> {
        let token_set = self.sender.token_set();
        if let Some(c) = &chat_id {
            self.sender.set_chat_id(Some(c.clone()));
        }
        let res = self.update_cfg(|c| {
            c.telegram.enabled = enabled;
            if let Some(id) = chat_id {
                c.telegram.chat_id = id;
            }
            c.telegram.token_set = token_set;
        });
        if let Err(e) = &res {
            self.log("error", format!("config.json: {e}"));
        }
        res
    }

    /// Изменение конфига целиком под замком cfg; снимок для config.json берётся и пишется под тем же замком.
    fn update_cfg(&self, f: impl FnOnce(&mut AppConfig)) -> std::io::Result<()> {
        let mut g = self.cfg.lk();
        let mut c = (**g).clone();
        f(&mut c);
        *g = Arc::new(c.clone());
        self.store.save_config(&c)
    }

    /// Учёт 429: счётчики, переход в Backoff, событие и лог.
    fn note_limited(&self, b: Backoff) {
        self.counters.limited.fetch_add(1, Relaxed);
        self.bump(|m| m.limited += 1);
        let _ = self.transition(|s| (s == RunState::Running).then_some(RunState::Backoff));
        self.emit(Event::Limited {
            retry_after_s: b.retry_after.as_secs(),
            backoff_s: b.backoff.as_secs(),
            strikes: b.strikes,
            until: now_secs() + b.backoff.as_secs(),
        });
        self.log("warn", format!("429 от t.me — пауза {}с (подряд: {})", b.backoff.as_secs(), b.strikes));
    }

    /// Предпросмотр найденного канала (посты и описание, новые первыми).
    /// Только имена из finds; запрос идёт через общий Limiter; результат кэшируется на 60 с.
    pub async fn preview_channel(&self, name: &str, limit: usize) -> Result<ChannelPreview, PreviewError> {
        let limit = limit.clamp(1, PREVIEW_POSTS_MAX);
        if !is_valid_username(name) || self.store.get_find(name).is_none() {
            return Err(PreviewError::NotFound);
        }
        let cut = |mut p: ChannelPreview| {
            p.posts.truncate(limit);
            p
        };
        if let Some((_, p)) = self.preview_cache.lk().iter().find(|(t, p)| p.name == name && t.elapsed() < PREVIEW_TTL) {
            return Ok(cut(p.clone()));
        }
        let limiter = self.limiter();
        let wait = limiter.remaining();
        if !wait.is_zero() {
            return Err(PreviewError::Limited { retry_after_s: wait.as_secs_f64().ceil() as u64 });
        }
        let started = Instant::now();
        match fetch_html(&self.client, name).await {
            Fetch::Html(html) => {
                limiter.on_ok(started);
                // разбор тяжёлой страницы не должен занимать поток рантайма
                let parsers = self.parsers.clone();
                let owned = name.to_string();
                let parsed = tokio::task::spawn_blocking(move || parse_preview_with_media(&parsers, &owned, &html, PREVIEW_POSTS_MAX, now_secs()))
                    .await
                    .map_err(|_| PreviewError::Upstream("внутренняя ошибка разбора страницы".into()))?;
                let (mut p, mut refs) = parsed;
                sanitize_media(&mut p, &mut refs);
                self.register_media(refs);
                let mut cache = self.preview_cache.lk();
                cache.retain(|(t, c)| c.name != name && t.elapsed() < PREVIEW_TTL);
                while cache.len() >= PREVIEW_CACHE_MAX {
                    cache.pop_front();
                }
                cache.push_back((Instant::now(), p.clone()));
                Ok(cut(p))
            }
            Fetch::Limited(retry) => {
                let b = limiter.on_limited(retry, started);
                self.note_limited(b);
                Err(PreviewError::Limited { retry_after_s: b.backoff.as_secs() })
            }
            Fetch::Redirect => Err(PreviewError::Unavailable),
            Fetch::Failed(msg) => Err(PreviewError::Upstream(redact(&msg))),
        }
    }

    fn register_media(&self, refs: Vec<MediaRef>) {
        let mut reg = self.media_reg.lk();
        let now = Instant::now();
        for r in refs {
            reg.push_back(MediaEntry { id: r.id, url: r.url, kind: r.kind, expires: now + MEDIA_TTL });
        }
        let mut gone = self.media_gone.lk();
        while reg.len() > MEDIA_REG_MAX {
            if let Some(old) = reg.pop_front() {
                gone.push_back(old.id);
            }
        }
        while gone.len() > MEDIA_GONE_MAX {
            gone.pop_front();
        }
    }

    /// Загрузка фото/видео по id из предпросмотра. URL берётся только из реестра, хост проверяется
    /// белым списком, ответ ограничен по типу и размеру; не более 3 загрузок одновременно.
    pub async fn fetch_media(&self, id: &str) -> Result<MediaBlob, MediaError> {
        let (url, kind) = {
            let reg = self.media_reg.lk();
            let Some(e) = reg.iter().find(|e| e.id == id) else {
                drop(reg);
                let was = self.media_gone.lk().iter().any(|g| g == id);
                return Err(if was { MediaError::Expired } else { MediaError::NotFound });
            };
            if e.expires <= Instant::now() {
                return Err(MediaError::Expired);
            }
            (e.url.clone(), e.kind)
        };
        if let Some(b) = self.media_cache.lk().get(id) {
            return Ok(b);
        }
        let paused = self.media_pause.lk().saturating_duration_since(Instant::now());
        if !paused.is_zero() {
            return Err(MediaError::Limited { retry_after_s: paused.as_secs_f64().ceil() as u64 });
        }
        if !is_allowed_media_url(&url) {
            return Err(MediaError::Upstream("адрес медиа не из разрешённых CDN".into()));
        }
        let _permit = self.media_sem.acquire().await.map_err(|_| MediaError::Upstream("прокси остановлен".into()))?;
        if let Some(b) = self.media_cache.lk().get(id) {
            return Ok(b); // пока ждали очередь, это же медиа загрузил соседний запрос
        }
        let blob = self.download_media(&url, kind).await?;
        self.media_cache.lk().insert(id, blob.clone());
        Ok(blob)
    }

    fn media_net_error(&self, e: reqwest::Error) -> MediaError {
        if e.is_timeout() {
            MediaError::Timeout
        } else {
            MediaError::Upstream(redact(&format!("сетевая ошибка: {}", e.without_url())))
        }
    }

    async fn download_media(&self, url: &str, kind: &'static str) -> Result<MediaBlob, MediaError> {
        let timeout = *self.media_timeout.lk();
        let mut resp = self.media_client.get(url).timeout(timeout).send().await.map_err(|e| self.media_net_error(e))?;
        let status = resp.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let secs = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
                .clamp(MEDIA_PAUSE_MIN, MEDIA_PAUSE_MAX);
            *self.media_pause.lk() = Instant::now().checked_add(Duration::from_secs(secs)).unwrap_or_else(Instant::now);
            self.log("warn", format!("CDN медиа ответил 429 — медиа-запросы приостановлены на {secs}с"));
            return Err(MediaError::Limited { retry_after_s: secs });
        }
        if status.is_redirection() {
            return Err(MediaError::Upstream("CDN ответил редиректом (не поддерживается)".into()));
        }
        if !status.is_success() {
            return Err(MediaError::Upstream(format!("HTTP {}", status.as_u16())));
        }
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
            .unwrap_or_default();
        let content_type = media_content_type(&ct).ok_or(MediaError::Unsupported)?;
        if (kind != "photo") != content_type.starts_with("video/") {
            return Err(MediaError::Unsupported);
        }
        let limit = if kind == "photo" { PHOTO_MAX_BYTES } else { VIDEO_MAX_BYTES };
        if resp.content_length().is_some_and(|l| l > limit as u64) {
            return Err(MediaError::TooLarge);
        }
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| self.media_net_error(e))? {
            if buf.len() + chunk.len() > limit {
                return Err(MediaError::TooLarge); // обрыв: остаток не читаем
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(MediaBlob { content_type, bytes: Arc::new(buf) })
    }

    #[cfg(test)]
    fn set_media_timeout(&self, d: Duration) {
        *self.media_timeout.lk() = d;
    }

    /// Сетевая ошибка: имя не считается проверенным.
    fn on_failed(&self, name: &str) {
        self.counters.failed.fetch_add(1, Relaxed);
        self.store.seen_remove(name);
    }

    async fn deliver(self: Arc<Self>, find: Find) {
        let r = self.sender.send_hit(&find).await;
        self.report_tg(&r);
        if r.is_ok() {
            let _ = self.store.set_sent(&find.name, true);
        }
        self.pending_tg.fetch_sub(1, Relaxed);
    }
}

// ───────────────────── CLI-режим ─────────────────────

/// CLI-режим: тот же вывод, что и до рефакторинга, но поверх Engine и событий.
/// Дозапись TSV в `out` сохраняется; параллельно пишутся finds.jsonl/seen.txt в `data_dir`.
pub async fn run_cli(cfg: AppConfig, out: String, data_dir: String) {
    if let Err(fields) = cfg.validate() {
        for (k, v) in fields {
            eprintln!("{k}: {v}");
        }
        std::process::exit(2);
    }
    let store = match Store::open_with_legacy(&data_dir, Some(Path::new(&out))) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("{data_dir}: {e}");
            std::process::exit(1);
        }
    };
    let sender = TgSender::from_env(build_client());
    if !sender.is_configured() {
        eprintln!("TG_BOT_TOKEN/TG_CHAT_ID не заданы — только консоль и {out}");
    }
    let engine = Engine::new(cfg, store, sender);
    engine.set_legacy_out(Some(out));

    let mut rx = engine.subscribe();
    let mut printer = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(Event::Hit { find: h }) => {
                    let subs = h.subs.unwrap_or(0).to_string(); // нет счётчика = «no subscribers» = 0
                    println!("https://t.me/{}  подписчиков: {subs}  постов на странице: {}  «{}»", h.name, h.posts, h.title);
                }
                Ok(Event::Log(l)) if l.level != "info" || l.msg.starts_with("проверено:") => eprintln!("{}", l.msg),
                Ok(Event::State { state: RunState::Idle }) => break,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    if let Err(e) = engine.start() {
        eprintln!("не удалось запустить: {e:?}");
        std::process::exit(1);
    }
    tokio::select! {
        _ = &mut printer => {}
        _ = tokio::signal::ctrl_c() => {
            eprintln!("остановка");
            let _ = engine.stop();
            let _ = printer.await;
        }
    }
    let st = engine.status();
    eprintln!("итого проверено: {}, найдено: {}", st.checked, st.hits);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        net::TcpListener,
        sync::OnceLock,
    };

    fn mock_hits() -> &'static std::sync::Mutex<std::collections::HashMap<String, usize>> {
        static H: OnceLock<std::sync::Mutex<std::collections::HashMap<String, usize>>> = OnceLock::new();
        H.get_or_init(Default::default)
    }

    fn hits_of(name: &str) -> usize {
        mock_hits().lock().unwrap().get(name).copied().unwrap_or(0)
    }

    fn add_find(e: &Engine, name: &str) {
        let f = Find {
            name: name.into(),
            url: format!("https://t.me/{name}"),
            title: "t".into(),
            subs: Some(1),
            posts: 1,
            last_id: 1,
            snippet: String::new(),
            found_at: 1,
            sent: false,
            source: "scan".into(),
        };
        e.store.add_find(&f).unwrap();
    }

    /// Мок t.me на отдельном потоке: любое /s/<name> — 200 с двумя постами и 3 подписчиками.
    fn mock_base() -> &'static str {
        static BASE: OnceLock<String> = OnceLock::new();
        BASE.get_or_init(|| {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", l.local_addr().unwrap());
            std::thread::spawn(move || {
                for conn in l.incoming().flatten() {
                    std::thread::spawn(move || {
                        let mut s = conn;
                        let mut buf = [0u8; 2048];
                        let n = s.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let name = req.split_whitespace().nth(1).and_then(|p| p.strip_prefix("/s/")).unwrap_or("x").to_string();
                        *mock_hits().lock().unwrap().entry(name.clone()).or_insert(0) += 1;
                        match name.as_str() {
                            "redirchan" => {
                                let _ = write!(s, "HTTP/1.1 302 Found\r\nLocation: /\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                return;
                            }
                            "limitchan" => {
                                let _ = write!(s, "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                return;
                            }
                            "hugechan" => {
                                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 3000000\r\nConnection: close\r\n\r\n");
                                let chunk = vec![b'x'; 65536];
                                for _ in 0..46 {
                                    if s.write_all(&chunk).is_err() {
                                        break;
                                    }
                                }
                                return;
                            }
                            _ => {}
                        }
                        let body = format!(
                            r#"<div class="tgme_channel_info_header_title"><span>T</span></div><span class="counter_value">3</span> <span class="counter_type">subscribers</span><div class="tgme_widget_message" data-post="{name}/1"><a class="tgme_widget_message_photo_wrap" style="background-image:url('https://cdn4.telesco.pe/file/p.jpg?token=Z')"></a><div class="tgme_widget_message_text">hi</div></div><div class="tgme_widget_message" data-post="{name}/2"><div class="tgme_widget_message_text">yo</div></div>"#
                        );
                        let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    });
                }
            });
            std::env::set_var("TSC_TME_BASE", &base);
            base
        })
    }

    fn engine(cfg: AppConfig, tag: &str) -> (Arc<Engine>, std::path::PathBuf) {
        mock_base();
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("tsc_eng_{tag}_{}_{n}", std::process::id()));
        let store = Arc::new(Store::open(&dir).unwrap());
        (Engine::new(cfg, store, TgSender::new(build_client(), None, None)), dir)
    }

    async fn wait_idle(e: &Engine) {
        for _ in 0..200 {
            if e.status().state == RunState::Idle {
                return;
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("engine did not become idle: {:?}", e.status());
    }

    #[tokio::test]
    async fn state_transitions_follow_the_machine() {
        let (e, dir) = engine(AppConfig::default(), "st");
        assert_eq!(e.status().state, RunState::Idle);
        assert_eq!(e.pause().unwrap_err(), EngineError::InvalidState);
        assert_eq!(e.resume().unwrap_err(), EngineError::InvalidState);
        assert_eq!(e.stop().unwrap_err(), EngineError::InvalidState);

        assert_eq!(e.start().unwrap().state, RunState::Running);
        assert_eq!(e.start().unwrap_err(), EngineError::InvalidState);
        assert_eq!(e.set_config(AppConfig::default()).unwrap_err(), EngineError::InvalidState);
        assert_eq!(e.resume().unwrap_err(), EngineError::InvalidState);

        assert_eq!(e.pause().unwrap().state, RunState::Paused);
        assert_eq!(e.pause().unwrap_err(), EngineError::InvalidState);
        let mut c = e.config();
        c.limits.delay_ms = 400;
        e.set_config(c).unwrap();
        assert_eq!(e.config().limits.delay_ms, 400);

        assert_eq!(e.resume().unwrap().state, RunState::Running);
        assert_eq!(e.stop().unwrap().state, RunState::Stopping);
        assert_eq!(e.stop().unwrap_err(), EngineError::InvalidState);
        wait_idle(&e).await;

        // повторный запуск после остановки
        assert_eq!(e.start().unwrap().state, RunState::Running);
        e.stop().unwrap();
        wait_idle(&e).await;
        assert!(e.log_tail(0).iter().any(|l| l.msg.contains("запуск")));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn invalid_config_is_rejected_on_start() {
        let mut cfg = AppConfig::default();
        cfg.limits.concurrency = 0;
        let (e, dir) = engine(cfg, "inv");
        assert!(matches!(e.start(), Err(EngineError::Validation(f)) if f.contains_key("limits.concurrency")));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn limit_is_exact_hits_are_stored_and_events_emitted() {
        let mut cfg = AppConfig::default();
        cfg.limits.limit = 5;
        cfg.limits.delay_ms = 300;
        let (e, dir) = engine(cfg, "lim");
        let mut rx = e.subscribe();
        e.start().unwrap();
        wait_idle(&e).await;
        let st = e.status();
        assert_eq!((st.checked, st.hits, st.misses), (5, 5, 0), "{st:?}");
        assert_eq!(e.store.list_finds(&crate::store::FindQuery { q: String::new(), sort: "name".into(), desc: false, offset: 0, limit: 50 }).total, 5);
        let mut hit_events = 0;
        while let Ok(ev) = rx.try_recv() {
            hit_events += matches!(ev, Event::Hit { .. }) as u32;
        }
        assert_eq!(hit_events, 5);
        assert!(e.history().iter().map(|b| b.hits).sum::<u64>() == 5);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn min_posts_filters_hits() {
        let mut cfg = AppConfig::default();
        cfg.limits.limit = 3;
        cfg.limits.delay_ms = 300;
        cfg.filter.min_posts = 5; // мок отдаёт 2 поста
        let (e, dir) = engine(cfg, "mp");
        e.start().unwrap();
        wait_idle(&e).await;
        let st = e.status();
        assert_eq!((st.checked, st.hits, st.misses), (3, 0, 3), "{st:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn log_ring_keeps_last_1000_and_redacts() {
        let store = Arc::new(Store::open(std::env::temp_dir().join(format!("tsc_ring_{}", std::process::id()))).unwrap());
        let e = Engine::new(AppConfig::default(), store.clone(), TgSender::new(build_client(), None, None));
        for i in 0..1200 {
            e.log("info", format!("m{i} bot1234567:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));
        }
        let all = e.log_tail(0);
        assert_eq!(all.len(), 1000);
        assert_eq!(all[0].seq, 201);
        assert!(all.iter().all(|l| !l.msg.contains("AAAA")));
        assert_eq!(e.log_tail(1190).len(), 10);
        let _ = fs::remove_dir_all(&store.dir);
    }

    #[tokio::test]
    async fn exhausted_namespace_ends_the_run_instead_of_spinning() {
        let mut cfg = AppConfig::default();
        cfg.generator.min_len = 7;
        cfg.generator.max_len = 7;
        cfg.generator.prefix = "abcd".into();
        cfg.generator.universal.digits = false;
        cfg.generator.universal.underscore = false;
        let (e, dir) = engine(cfg, "exh");
        // все 26^3 вариантов уже «виденные»
        for a in 'a'..='z' {
            for b in 'a'..='z' {
                for c in 'a'..='z' {
                    e.store.seen_insert(&format!("abcd{a}{b}{c}"));
                }
            }
        }
        e.start().unwrap();
        wait_idle(&e).await;
        assert!(e.log_tail(0).iter().any(|l| l.msg.contains("пространство имён исчерпано")));
        assert_eq!(e.status().checked, 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn tick_survives_counter_reset_without_overflow() {
        let (e, dir) = engine(AppConfig::default(), "tick");
        e.state_tx.send_replace(RunState::Running);
        // отсчёт от прошлого прогона: счётчик больше текущего (раньше `checked - c0` паниковал)
        e.samples.lk().push_back((Instant::now() - Duration::from_secs(5), 100));
        e.tick();
        e.tick();
        e.state_tx.send_replace(RunState::Idle);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn failed_request_forgets_the_name() {
        let (e, dir) = engine(AppConfig::default(), "fail");
        assert!(e.store.seen_insert("failname1"));
        *e.inflight.lk() = 1;
        e.on_failed("failname1");
        assert!(!e.store.seen_contains("failname1"));
        assert_eq!(e.status().failed, 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cli_tsv_is_written_by_the_worker() {
        let mut cfg = AppConfig::default();
        cfg.limits.limit = 3;
        cfg.limits.delay_ms = 300;
        let (e, dir) = engine(cfg, "tsv");
        let out = dir.join("out.tsv");
        e.set_legacy_out(Some(out.to_string_lossy().to_string()));
        e.start().unwrap();
        wait_idle(&e).await;
        let text = fs::read_to_string(&out).unwrap();
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(text.lines().all(|l| l.split('\t').count() == 5));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn set_telegram_applies_while_running_and_persists_without_token() {
        let (e, dir) = engine(AppConfig::default(), "tg");
        e.start().unwrap();
        e.set_telegram(false, Some("777".into())).unwrap();
        let c = e.config();
        assert!(!c.telegram.enabled && c.telegram.chat_id == "777");
        assert_eq!(e.sender.chat_id().as_deref(), Some("777"));
        e.set_telegram(true, None).unwrap();
        assert!(e.config().telegram.enabled && e.config().telegram.chat_id == "777");
        let saved = fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(saved.contains("777") && !saved.contains("token\""), "{saved}");
        e.stop().unwrap();
        wait_idle(&e).await;
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn set_config_keeps_current_telegram_part() {
        let (e, dir) = engine(AppConfig::default(), "n2");
        e.set_telegram(false, Some("777".into())).unwrap();
        let mut c = AppConfig::default();
        c.telegram.chat_id = "other".into();
        c.telegram.enabled = true;
        e.set_config(c).unwrap();
        assert!(!e.config().telegram.enabled && e.config().telegram.chat_id == "777");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn set_telegram_reports_config_write_failure() {
        let (e, dir) = engine(AppConfig::default(), "n3");
        fs::create_dir(dir.join("config.json")).unwrap(); // rename поверх каталога падает
        assert!(e.set_telegram(true, Some("1".into())).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn poisoned_locks_do_not_break_status() {
        let (e, dir) = engine(AppConfig::default(), "n4");
        let e2 = e.clone();
        let _ = std::thread::spawn(move || {
            let _a = e2.cfg.lock().unwrap();
            let _b = e2.run_info.lock().unwrap();
            let _c = e2.rate.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert_eq!(e.status().state, RunState::Idle);
        assert_eq!(e.config().limits.concurrency, 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn find_write_failure_is_logged_and_name_not_committed() {
        let mut cfg = AppConfig::default();
        cfg.limits.limit = 1;
        cfg.limits.delay_ms = 300;
        let (e, dir) = engine(cfg, "n5");
        fs::create_dir(dir.join("finds.jsonl")).unwrap(); // добавление в файл-каталог падает
        e.start().unwrap();
        wait_idle(&e).await;
        e.store.flush_seen().unwrap();
        assert!(e.log_tail(0).iter().any(|l| l.level == "error" && l.msg.contains("finds.jsonl")));
        let seen = fs::read_to_string(dir.join("seen.txt")).unwrap_or_default();
        assert!(seen.trim().is_empty(), "имя не должно попасть в seen.txt: {seen}");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn tick_computes_rate_instead_of_resetting_samples() {
        let (e, dir) = engine(AppConfig::default(), "rate");
        e.state_tx.send_replace(RunState::Running);
        e.counters.checked.store(10, Relaxed);
        e.samples.lk().push_back((Instant::now() - Duration::from_secs(5), 0));
        e.tick();
        let r = *e.rate.lk();
        assert!((100.0..=140.0).contains(&r), "rate {r}");
        e.state_tx.send_replace(RunState::Idle);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn slot_guard_releases_inflight_after_panic() {
        let (e, dir) = {
            mock_base();
            let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("tsc_eng_slot_{}_{n}", std::process::id()));
            let store = Arc::new(Store::open(&dir).unwrap());
            (Engine::new(AppConfig::default(), store, TgSender::new(build_client(), None, None)), dir)
        };
        assert!(matches!(e.try_reserve(1), Reserve::Go));
        let e2 = e.clone();
        let _ = std::thread::spawn(move || {
            let _slot = SlotGuard(&e2);
            panic!("worker panic");
        })
        .join();
        // слот №1 вернулся: без Drop-guard здесь было бы Wait
        e.release(); // первый Go выше (без guard)
        assert!(matches!(e.try_reserve(1), Reserve::Go));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn set_config_persists_config_json_keeping_telegram() {
        let (e, dir) = engine(AppConfig::default(), "la");
        e.set_telegram(false, Some("777".into())).unwrap();
        let mut c = AppConfig::default();
        c.limits.delay_ms = 400;
        e.set_config(c).unwrap();
        let saved: AppConfig = serde_json::from_str(&fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
        assert_eq!(saved.limits.delay_ms, 400);
        assert!(!saved.telegram.enabled && saved.telegram.chat_id == "777");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tick_and_start_stop_do_not_deadlock() {
        let (e, dir) = engine(AppConfig::default(), "dl");
        let handle = tokio::runtime::Handle::current();
        let (tx, rx) = std::sync::mpsc::channel();
        let (e1, tx1) = (e.clone(), tx.clone());
        std::thread::spawn(move || {
            for _ in 0..3000 {
                e1.tick();
            }
            let _ = tx1.send("tick");
        });
        let e2 = e.clone();
        std::thread::spawn(move || {
            let _g = handle.enter();
            for _ in 0..3000 {
                let _ = e2.start();
                let _ = e2.stop();
                let _ = e2.status();
            }
            let _ = tx.send("start");
        });
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(20)).expect("дедлок: tick/start не завершились за 20 с");
        }
        let _ = e.stop();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn preview_channel_parses_caches_and_clamps_limit() {
        let (e, dir) = engine(AppConfig::default(), "pv1");
        add_find(&e, "okchan");
        assert_eq!(e.preview_channel("neverfound", 10).await.unwrap_err(), PreviewError::NotFound);
        assert_eq!(e.preview_channel("bad name!", 10).await.unwrap_err(), PreviewError::NotFound);
        assert_eq!(hits_of("neverfound"), 0, "для имени не из finds запроса быть не должно");

        let p = e.preview_channel("okchan", 1).await.unwrap();
        assert_eq!((p.name.as_str(), p.title.as_str(), p.subs, p.posts.len()), ("okchan", "T", Some(3), 1));
        assert_eq!(p.posts[0].id, 2, "новые первыми");
        let again = e.preview_channel("okchan", 20).await.unwrap();
        assert_eq!(again.posts.len(), 2);
        assert_eq!(hits_of("okchan"), 1, "второй вызов обслужен из кэша");
        // фото зарегистрировано, id одинаковы в кэшированном ответе, сырого URL в JSON нет
        let photo = p.posts.iter().chain(again.posts.iter()).flat_map(|x| x.media_items.iter()).find(|m| m.kind == "photo").unwrap().clone();
        assert!(again.posts.iter().flat_map(|x| x.media_items.iter()).any(|m| m.id == photo.id));
        assert!(e.media_reg.lk().iter().any(|m| m.id == photo.id && m.url.contains("p.jpg")));
        assert!(!serde_json::to_string(&again).unwrap().contains("telesco.pe"));
        assert_eq!(e.preview_channel("okchan", 0).await.unwrap().posts.len(), 1, "limit 0 -> 1");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn preview_channel_redirect_is_unavailable_and_huge_body_is_upstream() {
        let (e, dir) = engine(AppConfig::default(), "pv2");
        add_find(&e, "redirchan");
        add_find(&e, "hugechan");
        assert_eq!(e.preview_channel("redirchan", 5).await.unwrap_err(), PreviewError::Unavailable);
        assert!(matches!(e.preview_channel("hugechan", 5).await.unwrap_err(), PreviewError::Upstream(m) if !m.contains("http")));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn preview_channel_429_sets_global_pause_and_blocks_further_requests() {
        let (e, dir) = engine(AppConfig::default(), "pv3");
        add_find(&e, "limitchan");
        add_find(&e, "okchan");
        let err = e.preview_channel("limitchan", 5).await.unwrap_err();
        assert!(matches!(err, PreviewError::Limited { retry_after_s } if retry_after_s >= 2), "{err:?}");
        assert_eq!(e.status().limited, 1);
        assert_eq!(hits_of("limitchan"), 1);
        // идёт общая пауза: ни повтор, ни другое имя не делают запрос
        assert!(matches!(e.preview_channel("limitchan", 5).await, Err(PreviewError::Limited { .. })));
        assert!(matches!(e.preview_channel("okchan", 5).await, Err(PreviewError::Limited { .. })));
        assert_eq!(hits_of("limitchan"), 1);
        let _ = fs::remove_dir_all(dir);
    }

    // ───────────── медиа-прокси ─────────────

    fn cdn_hits() -> &'static std::sync::Mutex<std::collections::HashMap<String, usize>> {
        static H: OnceLock<std::sync::Mutex<std::collections::HashMap<String, usize>>> = OnceLock::new();
        H.get_or_init(Default::default)
    }

    static CDN_ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static CDN_MAX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Мок CDN: http://127.0.0.1:порт; разрешён тестовым хуком TSC_ALLOW_TEST_MEDIA_HOST.
    fn cdn_base() -> &'static str {
        static BASE: OnceLock<String> = OnceLock::new();
        BASE.get_or_init(|| {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = l.local_addr().unwrap();
            std::thread::spawn(move || {
                for conn in l.incoming().flatten() {
                    std::thread::spawn(move || {
                        let mut s = conn;
                        let mut buf = [0u8; 2048];
                        let n = s.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let path = req.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
                        *cdn_hits().lock().unwrap().entry(path.clone()).or_insert(0) += 1;
                        let ok = |s: &mut std::net::TcpStream, ct: &str, body: &[u8]| {
                            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = s.write_all(body);
                        };
                        match path.as_str() {
                            "/ok.jpg" => ok(&mut s, "image/jpeg", b"JPEGDATA"),            "/okcache.jpg" | "/solo.jpg" => ok(&mut s, "image/jpeg", b"JPEGDATA"),

                            "/ok2.jpg" => ok(&mut s, "image/jpeg; charset=binary", b"JPEG2"),
                            "/ok.mp4" => ok(&mut s, "video/mp4", b"MP4DATA"),
                            "/page.html" => ok(&mut s, "text/html", b"<html>"),
                            "/x.svg" => ok(&mut s, "image/svg+xml", b"<svg/>"),
                            "/big" => {
                                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nConnection: close\r\n\r\n");
                                let chunk = vec![b'x'; 65536];
                                for _ in 0..150 {
                                    if s.write_all(&chunk).is_err() {
                                        break;
                                    }
                                }
                            }
                            "/cl" => {
                                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: 9000000\r\nConnection: close\r\n\r\nabc");
                            }
                            "/r429" => {
                                let _ = write!(s, "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            }
                            "/r429big" => {
                                let _ = write!(s, "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 18446744073709551615\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            }
                            "/redir" => {
                                let _ = write!(s, "HTTP/1.1 302 Found\r\nLocation: /ok.jpg\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            }
                            "/slow" => {
                                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: 10\r\nConnection: close\r\n\r\n");
                                std::thread::sleep(Duration::from_secs(3));
                            }
                            "/conc" => {
                                let now = CDN_ACTIVE.fetch_add(1, Relaxed) + 1;
                                CDN_MAX.fetch_max(now, Relaxed);
                                std::thread::sleep(Duration::from_millis(300));
                                CDN_ACTIVE.fetch_sub(1, Relaxed);
                                ok(&mut s, "image/png", b"PNG");
                            }
                            _ => {
                                let _ = write!(s, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            }
                        }
                    });
                }
            });
            let base = format!("http://{addr}");
            std::env::set_var("TSC_ALLOW_TEST_MEDIA_HOST", addr.to_string());
            base
        })
    }

    fn cdn_count(path: &str) -> usize {
        cdn_hits().lock().unwrap().get(path).copied().unwrap_or(0)
    }

    fn reg(e: &Engine, id: &str, path: &str, kind: &'static str) {
        e.register_media(vec![MediaRef { id: id.into(), url: format!("{}{path}?token=SECRETTOKEN", cdn_base()), kind }]);
    }

    #[tokio::test]
    async fn media_registry_ttl_cap_and_unknown_ids() {
        let (e, dir) = engine(AppConfig::default(), "mreg");
        assert_eq!(e.fetch_media("unknown").await.unwrap_err(), MediaError::NotFound);
        reg(&e, "aaaa", "/ok.jpg", "photo");
        e.media_reg.lk().iter_mut().for_each(|m| m.expires = Instant::now() - Duration::from_secs(1));
        assert_eq!(e.fetch_media("aaaa").await.unwrap_err(), MediaError::Expired);
        for i in 0..450 {
            reg(&e, &format!("id{i}"), "/ok.jpg", "photo");
        }
        assert_eq!(e.media_reg.lk().len(), 400);
        assert_eq!(e.fetch_media("id0").await.unwrap_err(), MediaError::Expired, "вытесненный id — Expired, не NotFound");
        assert_eq!(e.fetch_media("never-existed").await.unwrap_err(), MediaError::NotFound);
        assert!(e.media_reg.lk().iter().any(|m| m.id == "id449"));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn media_fetch_ok_types_cache_and_secret_never_leaks() {
        let (e, dir) = engine(AppConfig::default(), "mok");
        reg(&e, "p1", "/okcache.jpg", "photo");
        reg(&e, "p2", "/ok2.jpg", "photo");
        reg(&e, "v1", "/ok.mp4", "video");
        reg(&e, "r1", "/ok.mp4", "roundvideo");
        let b = e.fetch_media("p1").await.unwrap();
        assert_eq!((b.content_type, &b.bytes[..]), ("image/jpeg", &b"JPEGDATA"[..]));
        assert_eq!(e.fetch_media("p2").await.unwrap().content_type, "image/jpeg", "charset в Content-Type отбрасывается");
        assert_eq!(e.fetch_media("v1").await.unwrap().content_type, "video/mp4");
        assert_eq!(e.fetch_media("r1").await.unwrap().content_type, "video/mp4");
        e.fetch_media("p1").await.unwrap();
        assert_eq!(cdn_count("/okcache.jpg"), 1, "второй запрос из кэша тел");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn media_rejects_wrong_types_and_oversize() {
        let (e, dir) = engine(AppConfig::default(), "mbad");
        reg(&e, "h", "/page.html", "photo");
        reg(&e, "s", "/x.svg", "photo");
        reg(&e, "vp", "/ok.mp4", "photo"); // видео под видом фото
        reg(&e, "pv", "/ok.jpg", "video"); // картинка под видом видео
        reg(&e, "big", "/big", "photo");
        reg(&e, "cl", "/cl", "photo");
        for id in ["h", "s", "vp", "pv"] {
            assert_eq!(e.fetch_media(id).await.unwrap_err(), MediaError::Unsupported, "{id}");
        }
        assert_eq!(e.fetch_media("big").await.unwrap_err(), MediaError::TooLarge, "без Content-Length, >8 МБ");
        assert_eq!(e.fetch_media("cl").await.unwrap_err(), MediaError::TooLarge, "по Content-Length");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn media_redirect_not_followed_and_host_whitelist_enforced() {
        let (e, dir) = engine(AppConfig::default(), "mred");
        reg(&e, "rd", "/redir", "photo");
        let err = e.fetch_media("rd").await.unwrap_err();
        assert!(matches!(&err, MediaError::Upstream(m) if !m.contains("SECRET") && !m.contains("127.0.0.1")), "{err:?}");
        e.register_media(vec![MediaRef { id: "evil".into(), url: "https://telesco.pe@evil.example/x.jpg".into(), kind: "photo" }]);
        assert!(matches!(e.fetch_media("evil").await.unwrap_err(), MediaError::Upstream(_)));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn media_429_pauses_media_requests_and_slow_response_times_out() {
        let (e, dir) = engine(AppConfig::default(), "m429");
        reg(&e, "lim", "/r429", "photo");
        reg(&e, "other", "/solo.jpg", "photo");
        let err = e.fetch_media("lim").await.unwrap_err();
        assert!(matches!(err, MediaError::Limited { retry_after_s } if retry_after_s >= 30), "{err:?}");
        let before = cdn_count("/solo.jpg");
        assert!(matches!(e.fetch_media("other").await, Err(MediaError::Limited { .. })));
        assert_eq!(cdn_count("/solo.jpg"), before, "во время паузы запросов к CDN нет");
        assert_eq!(e.status().limited, 0, "429 CDN не затрагивает глобальный Limiter t.me");
        assert_eq!(e.limiter().strikes(), 0);

        let (e2, dir2) = engine(AppConfig::default(), "mslow");
        e2.set_media_timeout(Duration::from_millis(300));
        reg(&e2, "slow", "/slow", "photo");
        assert_eq!(e2.fetch_media("slow").await.unwrap_err(), MediaError::Timeout);
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(dir2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn media_downloads_are_limited_to_three_at_once() {
        let (e, dir) = engine(AppConfig::default(), "mconc");
        for i in 0..8 {
            e.register_media(vec![MediaRef { id: format!("c{i}"), url: format!("{}/conc?n={i}", cdn_base()), kind: "photo" }]);
        }
        let mut tasks = Vec::new();
        for i in 0..8 {
            let e = e.clone();
            tasks.push(tokio::spawn(async move { e.fetch_media(&format!("c{i}")).await }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap().unwrap().content_type, "image/png");
        }
        let max = CDN_MAX.load(Relaxed);
        assert!((2..=3).contains(&max), "одновременных загрузок: {max}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn media_cache_is_lru_and_bounded() {
        let blob = |n: usize| MediaBlob { content_type: "image/png", bytes: Arc::new(vec![0u8; n]) };
        let mut c = MediaCache::default();
        c.insert("a", blob(20 * 1024 * 1024));
        c.insert("b", blob(10 * 1024 * 1024));
        assert!(c.get("a").is_some()); // a теперь самый свежий
        c.insert("c", blob(10 * 1024 * 1024)); // 40 МБ > 32: вытесняется b
        assert!(c.get("b").is_none() && c.get("a").is_some() && c.get("c").is_some());
        assert!(c.total <= MEDIA_CACHE_MAX_BYTES);
        c.insert("huge", blob(MEDIA_CACHE_MAX_BYTES + 1));
        assert!(c.get("huge").is_none());
    }

    #[tokio::test]
    async fn media_huge_retry_after_is_clamped_without_panic() {
        let (e, dir) = engine(AppConfig::default(), "mhuge");
        reg(&e, "h", "/r429big", "photo");
        let err = e.fetch_media("h").await.unwrap_err();
        assert!(matches!(err, MediaError::Limited { retry_after_s } if (30..=3600).contains(&retry_after_s)), "{err:?}");
        assert!(matches!(e.fetch_media("h").await, Err(MediaError::Limited { retry_after_s }) if retry_after_s <= 3600));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn media_from_foreign_hosts_is_not_exposed() {
        let p = Parsers::new();
        let photo = |host: &str| format!(r#"<a class="tgme_widget_message_photo_wrap" style="background-image:url('https://{host}/file/a.jpg')"></a>"#);
        let video = r#"<i class="tgme_widget_message_video_thumb" style="background-image:url('https://evil.example/t.jpg')"></i><video src="https://cdn4.telesco.pe/file/v.mp4"></video>"#;
        let post = |id: u64, inner: String| format!(r#"<div class="tgme_widget_message js-widget_message" data-post="mychan/{id}">{inner}</div>"#);
        let html = post(1, photo("evil.example")) + &post(2, photo("cdn4.telesco.pe")) + &post(3, video.to_string());
        let (mut v, mut refs) = parse_preview_with_media(&p, "mychan", &html, 20, 0);
        sanitize_media(&mut v, &mut refs);
        let by = |id: u64| v.posts.iter().find(|x| x.id == id).unwrap();
        assert!(by(1).media_items.is_empty(), "фото с чужого хоста не отдаётся");
        assert_eq!(by(2).media_items.len(), 1);
        let vid = &by(3).media_items[0];
        assert!(vid.thumb_id.is_none(), "кадр с чужого хоста убран, видео осталось");
        assert!(refs.iter().all(|r| is_allowed_media_url(&r.url)) && refs.len() == 2);
        // каждый id в items есть в реестре
        for m in v.posts.iter().flat_map(|x| &x.media_items) {
            assert!(refs.iter().any(|r| r.id == m.id));
        }
    }
}
