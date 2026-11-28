//! Хранилище в `--data-dir`: finds.jsonl, seen.txt, config.json, presets.json,
//! миграция found.txt и безопасная правка .env.

use crate::config::AppConfig;
use crate::generator::Mode;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Find {
    pub name: String,
    pub url: String,
    pub title: String,
    /// None — счётчика на странице нет (трактуется как 0)
    pub subs: Option<u64>,
    pub posts: u64,
    pub last_id: u64,
    pub snippet: String,
    pub found_at: u64,
    pub sent: bool,
    /// "scan" | "import"
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    pub builtin: bool,
    pub config: AppConfig,
}

#[derive(Clone, Debug)]
pub struct FindQuery {
    pub q: String,
    /// found_at | subs | posts | name
    pub sort: String,
    pub desc: bool,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FindPage {
    pub total: usize,
    pub items: Vec<Find>,
}

#[derive(Debug)]
pub enum PresetError {
    /// встроенный пресет нельзя менять и удалять (-> 409)
    Builtin,
    /// имя вне `[a-z0-9_-]{1,40}` (-> 422)
    InvalidName,
    /// конфиг не прошёл validate (-> 422, карта полей)
    Invalid(BTreeMap<String, String>),
    Io(io::Error),
}

impl From<io::Error> for PresetError {
    fn from(e: io::Error) -> Self {
        PresetError::Io(e)
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Default)]
struct Inner {
    seen: HashSet<String>,
    /// имена, ещё не дописанные в seen.txt
    seen_buf: Vec<String>,
    finds: Vec<Find>,
    /// нераспознанные строки finds.jsonl: при перезаписи возвращаются как есть
    unknown_lines: Vec<Vec<u8>>,
    warnings: Vec<String>,
}

pub struct Store {
    pub dir: PathBuf,
    inner: Mutex<Inner>,
}

/// Общий замок записи config.json / presets.json / .env (read-modify-write без гонок).
static FILE_LOCK: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn lock_files() -> std::sync::MutexGuard<'static, ()> {
    FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// tmp + rename с уникальным именем tmp; при любой ошибке tmp удаляется.
fn write_atomic_unlocked(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.{}.tmp", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
    let tmp = PathBuf::from(tmp);
    let res = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let _g = lock_files();
    write_atomic_unlocked(path, data)
}

/// true, если файл непустой и не заканчивается на `\n`.
fn file_lacks_final_newline(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = fs::File::open(path) else { return false };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return false };
    if len == 0 || f.seek(SeekFrom::End(-1)).is_err() {
        return false;
    }
    let mut b = [0u8; 1];
    f.read_exact(&mut b).is_ok() && b[0] != b'\n'
}

/// Срезает UTF-8 BOM (Блокнот, PowerShell 5.1 `-Encoding utf8`).
fn strip_bom(b: &[u8]) -> &[u8] {
    b.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(b)
}

fn finds_to_jsonl(finds: &[Find]) -> String {
    let mut s = String::new();
    for f in finds {
        s.push_str(&serde_json::to_string(f).unwrap_or_default());
        s.push('\n');
    }
    s
}

/// Разбор одной строки legacy found.txt: `name\tsubs(-1=нет)\tposts\tlast_id\ttitle`.
fn parse_legacy_line(line: &str, found_at: u64) -> Option<Find> {
    let mut p = line.splitn(5, '\t');
    let name = p.next()?.trim();
    let subs: i64 = p.next()?.trim().parse().ok()?;
    let posts: u64 = p.next()?.trim().parse().ok()?;
    let last_id: u64 = p.next()?.trim().parse().ok()?;
    let title = p.next().unwrap_or("").trim().to_string();
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    Some(Find {
        name: name.to_string(),
        url: format!("https://t.me/{name}"),
        title,
        subs: u64::try_from(subs).ok(),
        posts,
        last_id,
        snippet: String::new(),
        found_at,
        sent: true,
        source: "import".into(),
    })
}

impl Store {
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Store> {
        Self::open_with_legacy(dir, None)
    }

    /// `legacy_out` — файл `--out` (TSV): его имена входят в seen.
    /// Миграция: если нет finds.jsonl, а `<dir>/found.txt` есть — импорт (сам found.txt не меняется).
    pub fn open_with_legacy(dir: impl Into<PathBuf>, legacy_out: Option<&Path>) -> io::Result<Store> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let mut inner = Inner::default();

        let finds_path = dir.join("finds.jsonl");
        let legacy = dir.join("found.txt");
        let finds_exists = match fs::metadata(&finds_path) {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(io::Error::new(e.kind(), format!("finds.jsonl: {e}"))),
        };
        if !finds_exists && legacy.is_file() {
            let found_at = fs::metadata(&legacy).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or_else(now_secs, |d| d.as_secs());
            let text = String::from_utf8_lossy(strip_bom(&fs::read(&legacy)?)).into_owned();
            let mut names = HashSet::new();
            for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
                match parse_legacy_line(line, found_at) {
                    Some(f) if names.insert(f.name.clone()) => inner.finds.push(f),
                    Some(_) => {}
                    None => inner.warnings.push(format!("found.txt:{}: строка пропущена (неверный формат)", i + 1)),
                }
            }
            write_atomic(&finds_path, finds_to_jsonl(&inner.finds).as_bytes())?;
            inner.warnings.push(format!("импортировано из found.txt: {}", inner.finds.len()));
        } else {
            // ошибка чтения (не NotFound) = Err: иначе первая перезапись затёрла бы файл
            let bytes = match fs::read(&finds_path) {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(io::Error::new(e.kind(), format!("finds.jsonl: {e}"))),
            };
            let bytes = strip_bom(&bytes);
            for (i, line) in bytes.split(|&b| b == b'\n').enumerate().filter(|(_, l)| !l.iter().all(u8::is_ascii_whitespace)) {
                match std::str::from_utf8(line).ok().and_then(|s| serde_json::from_str::<Find>(s).ok()) {
                    Some(f) => inner.finds.push(f),
                    None => {
                        inner.unknown_lines.push(line.to_vec());
                        inner.warnings.push(format!("finds.jsonl:{}: строка не распознана, сохраняется как есть", i + 1));
                    }
                }
            }
        }

        match fs::read(dir.join("seen.txt")) {
            Ok(b) => inner.seen.extend(String::from_utf8_lossy(strip_bom(&b)).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => inner.warnings.push(format!("seen.txt не прочитан ({e}): имена будут проверены повторно")),
        }
        let find_names: Vec<String> = inner.finds.iter().map(|f| f.name.clone()).collect();
        inner.seen.extend(find_names);
        if let Some(Ok(bytes)) = legacy_out.map(fs::read) {
            let text = String::from_utf8_lossy(strip_bom(&bytes));
            inner.seen.extend(text.lines().filter_map(|l| l.split('\t').next()).map(str::trim).filter(|n| !n.is_empty()).map(str::to_string));
        }

        Ok(Store { dir, inner: Mutex::new(inner) })
    }

    /// Предупреждения, накопленные при открытии (пропущенные строки, итог миграции).
    pub fn warnings(&self) -> Vec<String> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).warnings.clone()
    }

    // ───────────── config.json ─────────────

    pub fn load_config(&self) -> Option<AppConfig> {
        let text = fs::read_to_string(self.dir.join("config.json")).ok()?;
        match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
            Ok(c) => Some(c),
            Err(e) => {
                self.inner.lock().unwrap_or_else(|e| e.into_inner()).warnings.push(format!("config.json не разобран ({e}), используются умолчания"));
                None
            }
        }
    }

    /// Атомарно (tmp + rename); токена в AppConfig нет, `token_set` — производное, не хранится.
    pub fn save_config(&self, cfg: &AppConfig) -> io::Result<()> {
        let mut c = cfg.clone();
        c.telegram.token_set = false;
        let json = serde_json::to_string_pretty(&c).map_err(io::Error::other)?;
        write_atomic(&self.dir.join("config.json"), json.as_bytes())
    }

    // ───────────── seen ─────────────

    pub fn seen_len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).seen.len()
    }

    pub fn seen_contains(&self, name: &str) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).seen.contains(name)
    }

    /// true, если имя новое (и теперь помечено виденным в памяти).
    pub fn seen_insert(&self, name: &str) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).seen.insert(name.to_string())
    }

    /// 429 или отмена: имя снова считается непроверенным.
    pub fn seen_remove(&self, name: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.seen.remove(name);
        g.seen_buf.retain(|n| n != name);
    }

    /// Проверка завершилась: поставить имя в очередь на дозапись в seen.txt.
    pub fn seen_commit(&self, name: &str) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).seen_buf.push(name.to_string());
    }

    /// Дописать буфер в seen.txt (вызывается раз в 1 с и при stop).
    pub fn flush_seen(&self) -> io::Result<()> {
        let buf = std::mem::take(&mut self.inner.lock().unwrap_or_else(|e| e.into_inner()).seen_buf);
        if buf.is_empty() {
            return Ok(());
        }
        let mut text = buf.join("\n");
        text.push('\n');
        let res = fs::OpenOptions::new().create(true).append(true).open(self.dir.join("seen.txt")).and_then(|mut f| f.write_all(text.as_bytes()));
        if res.is_err() {
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).seen_buf.extend(buf);
        }
        res
    }

    // ───────────── finds ─────────────

    /// Дописывает в finds.jsonl; повторная находка с тем же именем игнорируется.
    pub fn add_find(&self, find: &Find) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.finds.iter().any(|f| f.name == find.name) {
            return Ok(());
        }
        let path = self.dir.join("finds.jsonl");
        let mut line = serde_json::to_string(find).map_err(io::Error::other)? + "\n";
        if file_lacks_final_newline(&path) {
            line.insert(0, '\n'); // файл оборван/правился в Блокноте: не склеиваем записи
        }
        fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| f.write_all(line.as_bytes()))?;
        g.seen.insert(find.name.clone());
        g.finds.push(find.clone());
        Ok(())
    }

    pub fn get_find(&self, name: &str) -> Option<Find> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).finds.iter().find(|f| f.name == name).cloned()
    }

    fn rewrite_finds(&self, g: &Inner) -> io::Result<()> {
        let mut data = finds_to_jsonl(&g.finds).into_bytes();
        for l in &g.unknown_lines {
            data.extend_from_slice(l);
            data.push(b'\n');
        }
        write_atomic(&self.dir.join("finds.jsonl"), &data)
    }

    /// Ok(true) если запись была удалена; имя остаётся в seen.
    pub fn delete_find(&self, name: &str) -> io::Result<bool> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pos) = g.finds.iter().position(|f| f.name == name) else { return Ok(false) };
        let removed = g.finds.remove(pos);
        if let Err(e) = self.rewrite_finds(&g) {
            g.finds.insert(pos, removed);
            return Err(e);
        }
        Ok(true)
    }

    /// Ok(true) если запись найдена. Перезаписывает finds.jsonl.
    pub fn set_sent(&self, name: &str, sent: bool) -> io::Result<bool> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(idx) = g.finds.iter().position(|f| f.name == name) else { return Ok(false) };
        if g.finds[idx].sent == sent {
            return Ok(true);
        }
        g.finds[idx].sent = sent;
        if let Err(e) = self.rewrite_finds(&g) {
            g.finds[idx].sent = !sent; // откат: память не расходится с диском
            return Err(e);
        }
        Ok(true)
    }

    pub fn list_finds(&self, q: &FindQuery) -> FindPage {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let needle = q.q.to_lowercase();
        let mut items: Vec<&Find> = g
            .finds
            .iter()
            .filter(|f| needle.is_empty() || f.name.to_lowercase().contains(&needle) || f.title.to_lowercase().contains(&needle) || f.snippet.to_lowercase().contains(&needle))
            .collect();
        match q.sort.as_str() {
            "subs" => items.sort_by_key(|f| f.subs.unwrap_or(0)),
            "posts" => items.sort_by_key(|f| f.posts),
            "name" => items.sort_by_key(|f| f.name.to_lowercase()),
            _ => items.sort_by_key(|f| f.found_at),
        }
        if q.desc {
            items.reverse();
        }
        FindPage { total: items.len(), items: items.into_iter().skip(q.offset).take(q.limit).cloned().collect() }
    }

    // ───────────── presets ─────────────

    /// Пользовательские пресеты + нераспознанные элементы массива (их при записи возвращаем как есть).
    /// Нет файла — пусто; файл не разобрался как JSON-массив — ошибка (перезаписывать его нельзя).
    fn read_presets(&self) -> io::Result<(Vec<Preset>, Vec<serde_json::Value>)> {
        let text = match fs::read_to_string(self.dir.join("presets.json")) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
            Err(e) => return Err(e),
        };
        let items: Vec<serde_json::Value> = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("presets.json: {e}")))?;
        let (mut good, mut unknown) = (Vec::new(), Vec::new());
        for v in items {
            match serde_json::from_value::<Preset>(v.clone()) {
                Ok(p) => good.push(p),
                Err(_) => unknown.push(v),
            }
        }
        Ok((good, unknown))
    }

    fn write_presets(&self, list: &[Preset], unknown: Vec<serde_json::Value>) -> io::Result<()> {
        let mut all: Vec<serde_json::Value> = list.iter().filter_map(|p| serde_json::to_value(p).ok()).collect();
        all.extend(unknown);
        let json = serde_json::to_string_pretty(&all).map_err(io::Error::other)?;
        write_atomic_unlocked(&self.dir.join("presets.json"), json.as_bytes())
    }

    fn user_presets(&self) -> Vec<Preset> {
        self.read_presets().map(|(p, _)| p).unwrap_or_default()
    }

    /// Встроенные + пользовательские.
    pub fn presets(&self) -> Vec<Preset> {
        let mut v = builtin_presets();
        v.extend(self.user_presets());
        v
    }

    pub fn get_preset(&self, name: &str) -> Option<Preset> {
        self.presets().into_iter().find(|p| p.name == name)
    }

    /// Сохраняет пользовательский пресет (telegram и storage в пресет не входят).
    pub fn save_preset(&self, name: &str, cfg: &AppConfig) -> Result<(), PresetError> {
        if !valid_preset_name(name) {
            return Err(PresetError::InvalidName);
        }
        if builtin_presets().iter().any(|p| p.name == name) {
            return Err(PresetError::Builtin);
        }
        cfg.validate().map_err(PresetError::Invalid)?;
        let mut config = cfg.clone();
        config.telegram = Default::default();
        config.storage = Default::default();
        let _g = lock_files();
        let (mut list, unknown) = self.read_presets()?;
        list.retain(|p| p.name != name);
        list.push(Preset { name: name.to_string(), builtin: false, config });
        self.write_presets(&list, unknown)?;
        Ok(())
    }

    /// Ok(true) если пресет был удалён; встроенный -> Err(Builtin).
    pub fn delete_preset(&self, name: &str) -> Result<bool, PresetError> {
        if builtin_presets().iter().any(|p| p.name == name) {
            return Err(PresetError::Builtin);
        }
        let _g = lock_files();
        let (mut list, unknown) = self.read_presets()?;
        let before = list.len();
        list.retain(|p| p.name != name);
        if list.len() == before {
            return Ok(false);
        }
        self.write_presets(&list, unknown)?;
        Ok(true)
    }
}

pub fn valid_preset_name(name: &str) -> bool {
    (1..=40).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub fn builtin_presets() -> Vec<Preset> {
    let mk = |name: &str, edit: &dyn Fn(&mut AppConfig)| {
        let mut config = AppConfig::default();
        edit(&mut config);
        Preset { name: name.into(), builtin: true, config }
    };
    vec![
        mk("universal", &|_| {}),
        mk("short-5-6", &|c| {
            c.generator.mode = Mode::Universal;
            c.generator.min_len = 5;
            c.generator.max_len = 6;
        }),
        mk("pronounceable", &|c| c.generator.mode = Mode::Pronounceable),
        mk("words-mix", &|c| {
            c.generator.mode = Mode::Universal;
            c.generator.words_share = 0.3;
            c.generator.words_mode = crate::generator::WordsMode::Seed;
        }),
    ]
}

// ───────────── экспорт ─────────────

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// CSV: UTF-8 с BOM (для Excel), RFC 4180 (CRLF, кавычки), колонки в порядке полей `Find`.
pub fn finds_to_csv(finds: &[Find]) -> Vec<u8> {
    let mut out = String::from("name,url,title,subs,posts,last_id,snippet,found_at,sent,source\r\n");
    for f in finds {
        let row = [
            csv_field(&f.name),
            csv_field(&f.url),
            csv_field(&f.title),
            f.subs.map(|n| n.to_string()).unwrap_or_default(),
            f.posts.to_string(),
            f.last_id.to_string(),
            csv_field(&f.snippet),
            f.found_at.to_string(),
            f.sent.to_string(),
            csv_field(&f.source),
        ];
        out.push_str(&row.join(","));
        out.push_str("\r\n");
    }
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(out.as_bytes());
    bytes
}

pub fn finds_to_json(finds: &[Find]) -> String {
    serde_json::to_string_pretty(finds).unwrap_or_else(|_| "[]".into())
}

// ───────────── .env ─────────────

/// Токен бота: `^\d{5,}:[A-Za-z0-9_-]{30,}$`.
pub fn valid_token(t: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{5,}:[A-Za-z0-9_-]{30,}$").unwrap()).is_match(t)
}

/// chat_id: число (в т.ч. отрицательное) или `@username`.
pub fn valid_chat_id(c: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(-?\d{1,20}|@[A-Za-z0-9_]{5,32})$").unwrap()).is_match(c)
}

/// Атомарно (tmp + rename) обновляет `.env`: `Some(v)` — установить/заменить `KEY=v`,
/// `None` — удалить ключ. Остальные строки (комментарии, чужие ключи) сохраняются как есть.
pub fn update_env_file(path: &Path, updates: &[(&str, Option<&str>)]) -> io::Result<()> {
    if updates.iter().any(|(k, v)| k.is_empty() || k.contains(['=', '\r', '\n']) || v.is_some_and(|v| v.contains(['\r', '\n']))) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "недопустимый ключ или значение .env"));
    }
    let _g = lock_files();
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let text = text.trim_start_matches('\u{feff}').to_string();
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut done: HashSet<&str> = HashSet::new();
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let key = line.trim().trim_start_matches("export ").split_once('=').map(|(k, _)| k.trim());
        match key.and_then(|k| updates.iter().find(|(uk, _)| *uk == k)) {
            Some((k, Some(v))) => {
                if done.insert(k) {
                    lines.push(format!("{k}={v}"));
                }
            }
            Some((_, None)) => {}
            None => lines.push(line.to_string()),
        }
    }
    for (k, v) in updates {
        if let (Some(v), false) = (v, done.contains(k)) {
            lines.push(format!("{k}={v}"));
        }
    }
    let mut out = lines.join(eol);
    if !out.is_empty() {
        out.push_str(eol);
    }
    write_atomic_unlocked(path, out.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("tsc_{tag}_{}_{n}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    const LEGACY: &str = "alpha1\t7\t3\t12\tПервый канал\nbeta22\t-1\t1\t5\tTitle\twith tab\nbroken line\ngamma3\t0\t2\t9\t\n";

    #[test]
    fn found_txt_migration_is_idempotent_and_non_destructive() {
        let d = tmp_dir("mig");
        fs::write(d.join("found.txt"), LEGACY).unwrap();
        let s = Store::open(&d).unwrap();
        let page = s.list_finds(&FindQuery { q: String::new(), sort: "name".into(), desc: false, offset: 0, limit: 100 });
        assert_eq!(page.total, 3);
        let beta = page.items.iter().find(|f| f.name == "beta22").unwrap();
        assert_eq!(beta.subs, None);
        assert_eq!(beta.title, "Title\twith tab");
        assert!(beta.sent && beta.source == "import" && beta.url == "https://t.me/beta22" && beta.found_at > 0);
        assert_eq!(page.items.iter().find(|f| f.name == "alpha1").unwrap().subs, Some(7));
        assert!(s.seen_contains("gamma3") && s.warnings().iter().any(|w| w.contains("found.txt:3")));
        drop(s);

        let lines_after_first = fs::read_to_string(d.join("finds.jsonl")).unwrap().lines().count();
        let s2 = Store::open(&d).unwrap();
        assert_eq!(s2.list_finds(&FindQuery { q: String::new(), sort: "name".into(), desc: false, offset: 0, limit: 100 }).total, 3);
        assert_eq!(fs::read_to_string(d.join("finds.jsonl")).unwrap().lines().count(), lines_after_first);
        assert_eq!(fs::read(d.join("found.txt")).unwrap(), LEGACY.as_bytes());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn finds_crud_search_and_exports() {
        let d = tmp_dir("crud");
        let s = Store::open(&d).unwrap();
        let mk = |n: &str, subs, t: &str| Find {
            name: n.into(),
            url: format!("https://t.me/{n}"),
            title: t.into(),
            subs,
            posts: 1,
            last_id: 1,
            snippet: "sn\"ip".into(),
            found_at: 10,
            sent: false,
            source: "scan".into(),
        };
        s.add_find(&mk("one11", Some(3), "Hello, World")).unwrap();
        s.add_find(&mk("two22", None, "Другой")).unwrap();
        s.add_find(&mk("one11", Some(3), "dup")).unwrap();
        let q = |q: &str| FindQuery { q: q.into(), sort: "subs".into(), desc: true, offset: 0, limit: 10 };
        assert_eq!(s.list_finds(&q("")).total, 2);
        assert_eq!(s.list_finds(&q("HELLO")).items[0].name, "one11");
        assert_eq!(s.list_finds(&q("")).items[0].name, "one11"); // subs desc: 3 > 0
        assert!(s.set_sent("one11", true).unwrap());
        assert!(s.delete_find("two22").unwrap() && !s.delete_find("two22").unwrap());
        assert!(s.seen_contains("two22"));
        drop(s);
        let s = Store::open(&d).unwrap();
        assert_eq!(s.list_finds(&q("")).total, 1);
        assert!(s.get_find("one11").unwrap().sent);

        let csv = finds_to_csv(&[mk("one11", Some(3), "Hello, World"), mk("two22", None, "x")]);
        assert_eq!(&csv[..3], &[0xEF, 0xBB, 0xBF]);
        let text = String::from_utf8(csv[3..].to_vec()).unwrap();
        assert!(text.contains("\"Hello, World\"") && text.contains("\"sn\"\"ip\"") && text.contains("two22,https://t.me/two22,x,,1"), "{text}");
        assert!(finds_to_json(&[mk("a1234", None, "t")]).contains("\"subs\": null"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn seen_buffer_flushes_and_unions_sources() {
        let d = tmp_dir("seen");
        fs::write(d.join("seen.txt"), "aaa11\nbbb22\n").unwrap();
        let out = d.join("legacy.tsv");
        fs::write(&out, "ccc33\t1\t1\t1\tT\n").unwrap();
        let s = Store::open_with_legacy(&d, Some(&out)).unwrap();
        assert_eq!(s.seen_len(), 3);
        assert!(s.seen_insert("ddd44") && !s.seen_insert("ddd44"));
        s.seen_commit("ddd44");
        s.flush_seen().unwrap();
        assert!(fs::read_to_string(d.join("seen.txt")).unwrap().ends_with("ddd44\n"));
        s.seen_remove("ddd44");
        assert!(!s.seen_contains("ddd44"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn presets_builtin_are_protected() {
        let d = tmp_dir("pre");
        let s = Store::open(&d).unwrap();
        assert_eq!(s.presets().iter().filter(|p| p.builtin).count(), 4);
        assert!(matches!(s.save_preset("universal", &AppConfig::default()), Err(PresetError::Builtin)));
        assert!(matches!(s.save_preset("Bad Name", &AppConfig::default()), Err(PresetError::InvalidName)));
        s.save_preset("mine", &AppConfig::default()).unwrap();
        assert!(s.get_preset("mine").is_some());
        assert!(matches!(s.delete_preset("short-5-6"), Err(PresetError::Builtin)));
        assert!(s.delete_preset("mine").unwrap());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn env_update_preserves_other_lines_and_validates() {
        let d = tmp_dir("env");
        let p = d.join(".env");
        fs::write(&p, "# комментарий\nOTHER=1\nTG_BOT_TOKEN=old\nexport TG_CHAT_ID=5\n").unwrap();
        let tok = "1234567:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(valid_token(tok) && !valid_token("123:abc") && valid_chat_id("-100123") && !valid_chat_id("a b"));
        update_env_file(&p, &[("TG_BOT_TOKEN", Some(tok)), ("TG_CHAT_ID", Some("77"))]).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), format!("# комментарий\nOTHER=1\nTG_BOT_TOKEN={tok}\nTG_CHAT_ID=77\n"));
        update_env_file(&p, &[("TG_BOT_TOKEN", None)]).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "# комментарий\nOTHER=1\nTG_CHAT_ID=77\n");
        assert!(update_env_file(&p, &[("K", Some("a\nb"))]).is_err());
        let fresh = d.join("new.env");
        update_env_file(&fresh, &[("TG_CHAT_ID", Some("1"))]).unwrap();
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "TG_CHAT_ID=1\n");
        let _ = fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod safety_tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("tsc_sf_{tag}_{}_{n}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn find(n: &str) -> Find {
        Find { name: n.into(), url: String::new(), title: "t".into(), subs: None, posts: 1, last_id: 1, snippet: String::new(), found_at: 1, sent: false, source: "scan".into() }
    }

    #[test]
    fn unknown_finds_lines_survive_rewrite() {
        let d = tmp_dir("unk");
        let good = serde_json::to_string(&find("abcde")).unwrap();
        fs::write(d.join("finds.jsonl"), format!("{good}\n{{\"future\":1}}\n")).unwrap();
        let s = Store::open(&d).unwrap();
        s.add_find(&find("fghij")).unwrap();
        assert!(s.delete_find("abcde").unwrap()); // перезапись файла
        let text = fs::read_to_string(d.join("finds.jsonl")).unwrap();
        assert!(text.contains("{\"future\":1}") && text.contains("fghij") && !text.contains("abcde"), "{text}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn broken_presets_file_is_never_overwritten_and_unknown_items_kept() {
        let d = tmp_dir("pre");
        fs::write(d.join("presets.json"), "{ not json").unwrap();
        let s = Store::open(&d).unwrap();
        assert!(matches!(s.save_preset("mine", &AppConfig::default()), Err(PresetError::Io(_))));
        assert_eq!(fs::read_to_string(d.join("presets.json")).unwrap(), "{ not json");
        fs::write(d.join("presets.json"), "[{\"x\":42}]").unwrap();
        s.save_preset("mine", &AppConfig::default()).unwrap();
        let text = fs::read_to_string(d.join("presets.json")).unwrap();
        assert!(text.contains("\"x\": 42") && text.contains("mine"), "{text}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn failed_atomic_write_leaves_no_tmp_file() {
        let d = tmp_dir("tmp");
        let target = d.join("target");
        fs::create_dir(&target).unwrap(); // rename файла поверх каталога падает
        assert!(write_atomic(&target, b"TOKEN=secret").is_err());
        let left: Vec<_> = fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert_eq!(left, vec!["target".to_string()], "{left:?}");
        let _ = fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod config_warn_tests {
    use super::*;

    #[test]
    fn unparsable_config_json_leaves_a_warning() {
        let d = std::env::temp_dir().join(format!("tsc_cw_{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("config.json"), "{oops").unwrap();
        let s = Store::open(&d).unwrap();
        assert!(s.load_config().is_none());
        assert!(s.warnings().iter().any(|w| w.contains("config.json не разобран")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn invalid_utf8_finds_file_is_not_wiped_by_rewrite() {
        let d = std::env::temp_dir().join(format!("tsc_n1_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let good = serde_json::to_string(&Find {
            name: "abcde".into(),
            url: String::new(),
            title: "t".into(),
            subs: None,
            posts: 1,
            last_id: 1,
            snippet: String::new(),
            found_at: 1,
            sent: false,
            source: "scan".into(),
        })
        .unwrap();
        let mut data = format!("{good}\n").into_bytes();
        data.extend_from_slice(b"{\"title\":\"\xEF\xF0\xE8\xE2\xE5\xF2\"}\n"); // cp1251, не UTF-8
        fs::write(d.join("finds.jsonl"), &data).unwrap();
        let s = Store::open(&d).unwrap();
        assert!(s.set_sent("abcde", true).unwrap());
        let after = fs::read(d.join("finds.jsonl")).unwrap();
        assert!(after.windows(6).any(|w| w == b"\xEF\xF0\xE8\xE2\xE5\xF2"), "нечитаемая строка потеряна");
        assert!(String::from_utf8_lossy(&after).contains("\"sent\":true"));
        // нечитаемый как файл (каталог) = ошибка открытия, а не пустой список
        let d2 = d.join("sub");
        fs::create_dir_all(d2.join("finds.jsonl")).unwrap();
        assert!(Store::open(&d2).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod append_tests {
    use super::*;

    #[test]
    fn add_find_after_file_without_trailing_newline_keeps_both_records() {
        let d = std::env::temp_dir().join(format!("tsc_nl_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let mk = |n: &str| Find { name: n.into(), url: String::new(), title: "t".into(), subs: None, posts: 1, last_id: 1, snippet: String::new(), found_at: 1, sent: false, source: "scan".into() };
        fs::write(d.join("finds.jsonl"), serde_json::to_string(&mk("first1")).unwrap()).unwrap(); // без \n
        let s = Store::open(&d).unwrap();
        s.add_find(&mk("second")).unwrap();
        drop(s);
        let s = Store::open(&d).unwrap();
        assert!(s.get_find("first1").is_some() && s.get_find("second").is_some());
        assert!(s.warnings().is_empty(), "{:?}", s.warnings());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn non_utf8_found_txt_still_migrates_and_rewrite_failure_rolls_back_sent() {
        let d = std::env::temp_dir().join(format!("tsc_cp_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let mut data = b"alpha1\t3\t2\t7\t".to_vec();
        data.extend_from_slice(b"\xEF\xF0\xE8\xE2\xE5\xF2\n"); // cp1251
        fs::write(d.join("found.txt"), &data).unwrap();
        let s = Store::open(&d).unwrap();
        assert!(s.get_find("alpha1").is_some());
        assert!(s.set_sent("alpha1", false).unwrap()); // sent=true -> false, запись удалась
        // ломаем перезапись: на месте finds.jsonl каталог
        fs::remove_file(d.join("finds.jsonl")).unwrap();
        fs::create_dir(d.join("finds.jsonl")).unwrap();
        assert!(s.set_sent("alpha1", true).is_err());
        assert!(!s.get_find("alpha1").unwrap().sent, "sent должен откатиться");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn utf8_bom_in_data_files_is_ignored() {
        let bom = |s: &str| {
            let mut v = vec![0xEF, 0xBB, 0xBF];
            v.extend_from_slice(s.as_bytes());
            v
        };
        let d = std::env::temp_dir().join(format!("tsc_bom_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let f = Find { name: "bomchan".into(), url: String::new(), title: "t".into(), subs: None, posts: 1, last_id: 1, snippet: String::new(), found_at: 1, sent: false, source: "scan".into() };
        fs::write(d.join("finds.jsonl"), bom(&format!("{}\n", serde_json::to_string(&f).unwrap()))).unwrap();
        fs::write(d.join("seen.txt"), bom("seenone\nseentwo\n")).unwrap();
        fs::write(d.join("config.json"), bom(&serde_json::to_string(&AppConfig::default()).unwrap())).unwrap();
        fs::write(d.join("presets.json"), bom("[]")).unwrap();
        let legacy = d.join("legacy.tsv");
        fs::write(&legacy, bom("legone\t1\t1\t1\tT\n")).unwrap();
        let s = Store::open_with_legacy(&d, Some(&legacy)).unwrap();
        assert!(s.get_find("bomchan").is_some(), "находка с BOM в начале файла должна читаться");
        assert!(s.seen_contains("seenone") && s.seen_contains("legone"));
        assert!(s.load_config().is_some());
        s.save_preset("mine", &AppConfig::default()).unwrap();
        assert!(s.warnings().is_empty(), "{:?}", s.warnings());

        let d2 = d.join("mig");
        fs::create_dir_all(&d2).unwrap();
        fs::write(d2.join("found.txt"), bom("alpha1\t3\t2\t7\tTitle\n")).unwrap();
        let s2 = Store::open(&d2).unwrap();
        assert!(s2.get_find("alpha1").is_some());
        let _ = fs::remove_dir_all(&d);
    }
}
