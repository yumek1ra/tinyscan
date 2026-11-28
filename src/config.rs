//! Конфиг приложения: serde-структуры, которыми обмениваются API, файл config.json и CLI.

use crate::generator::{Mode, WordsMode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UniversalAlphabet {
    pub digits: bool,
    pub underscore: bool,
}

impl Default for UniversalAlphabet {
    fn default() -> Self {
        Self { digits: true, underscore: true }
    }
}

/// Длина случайного хвоста в режиме seed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TailConfig {
    pub min: usize,
    pub max: usize,
}

impl Default for TailConfig {
    fn default() -> Self {
        Self { min: 1, max: 6 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GenConfig {
    pub mode: Mode,
    pub min_len: usize,
    pub max_len: usize,
    pub universal: UniversalAlphabet,
    pub underscore: f64,
    pub prefix: String,
    pub suffix: String,
    pub words: Vec<String>,
    pub words_share: f64,
    /// seed (слово + хвост) | compose (слово / слово_слово)
    pub words_mode: WordsMode,
    pub tail: TailConfig,
}

impl Default for GenConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Universal,
            min_len: 5,
            max_len: 32,
            universal: UniversalAlphabet::default(),
            underscore: 0.3,
            prefix: String::new(),
            suffix: String::new(),
            words: Vec::new(),
            words_share: 0.3,
            words_mode: WordsMode::Seed,
            tail: TailConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterConfig {
    pub max_subs: u64,
    pub min_posts: u64,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self { max_subs: 10, min_posts: 1 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LimitsConfig {
    pub concurrency: usize,
    pub delay_ms: u64,
    pub jitter_pct: u64,
    pub max_backoff_s: u64,
    pub limit: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self { concurrency: 2, delay_ms: 1000, jitter_pct: 50, max_backoff_s: 600, limit: 0 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub persist_misses: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self { persist_misses: true }
    }
}

/// Токена здесь нет никогда: `token_set` только для чтения.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramConfig {
    pub enabled: bool,
    pub chat_id: String,
    pub token_set: bool,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self { enabled: true, chat_id: String::new(), token_set: false }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub generator: GenConfig,
    pub filter: FilterConfig,
    pub limits: LimitsConfig,
    pub storage: StorageConfig,
    pub telegram: TelegramConfig,
}

/// Слово словаря: `^[a-z][a-z0-9]{1,31}$`.
fn valid_word(w: &str) -> bool {
    (2..=32).contains(&w.len()) && w.as_bytes()[0].is_ascii_lowercase() && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

impl AppConfig {
    /// Валидация с картой полей (`generator.min_len` → сообщение), как `fields` в ответе 422.
    pub fn validate(&self) -> Result<(), BTreeMap<String, String>> {
        let mut f = BTreeMap::new();
        let g = &self.generator;
        if !(5..=32).contains(&g.min_len) {
            f.insert("generator.min_len".into(), "5..=32".into());
        }
        if g.max_len > 32 || g.max_len < 5 {
            f.insert("generator.max_len".into(), "5..=32".into());
        } else if g.max_len < g.min_len {
            f.insert("generator.max_len".into(), ">= min_len".into());
        }
        if !(g.underscore.is_finite() && (0.0..=1.0).contains(&g.underscore)) {
            f.insert("generator.underscore".into(), "0..=1".into());
        }
        if !(g.words_share.is_finite() && (0.0..=1.0).contains(&g.words_share)) {
            f.insert("generator.words_share".into(), "0..=1".into());
        }
        if g.tail.min < 1 || g.tail.min > 26 {
            f.insert("generator.tail.min".into(), "1..=26".into());
        }
        if g.tail.max > 26 || g.tail.max < 1 {
            f.insert("generator.tail.max".into(), "1..=26".into());
        } else if g.tail.max < g.tail.min {
            f.insert("generator.tail.max".into(), ">= tail.min".into());
        }
        if g.words.len() > 50_000 {
            f.insert("generator.words".into(), "не более 50000 слов".into());
        } else if g.words.iter().any(|w| !valid_word(w)) {
            f.insert("generator.words".into(), "слова: ^[a-z][a-z0-9]{1,31}$ (отфильтруйте через load_words)".into());
        }
        let alphabet = |s: &str| s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !alphabet(&g.prefix) || g.prefix.contains("__") {
            f.insert("generator.prefix".into(), "только a-z 0-9 _, без «__»".into());
        } else if !g.prefix.is_empty() && !g.prefix.as_bytes()[0].is_ascii_lowercase() {
            f.insert("generator.prefix".into(), "должен начинаться с буквы".into());
        }
        if !alphabet(&g.suffix) || g.suffix.contains("__") {
            f.insert("generator.suffix".into(), "только a-z 0-9 _, без «__»".into());
        } else if g.suffix.ends_with('_') {
            f.insert("generator.suffix".into(), "не должен заканчиваться на «_»".into());
        }
        if !f.contains_key("generator.prefix")
            && !f.contains_key("generator.suffix")
            && !f.contains_key("generator.max_len")
            && g.prefix.len() + g.suffix.len() + 3 > g.max_len
        {
            f.insert("generator.prefix".into(), "prefix+suffix оставляют меньше 3 символов под имя в max_len".into());
        }

        if self.filter.min_posts < 1 {
            f.insert("filter.min_posts".into(), ">= 1".into());
        }
        let l = &self.limits;
        if !(1..=8).contains(&l.concurrency) {
            f.insert("limits.concurrency".into(), "1..=8".into());
        }
        if !(300..=600_000).contains(&l.delay_ms) {
            f.insert("limits.delay_ms".into(), "300..=600000".into());
        }
        if l.jitter_pct > 100 {
            f.insert("limits.jitter_pct".into(), "0..=100".into());
        }
        if !(15..=3600).contains(&l.max_backoff_s) {
            f.insert("limits.max_backoff_s".into(), "15..=3600".into());
        }
        if self.telegram.chat_id.chars().any(char::is_control) || self.telegram.chat_id.len() > 64 {
            f.insert("telegram.chat_id".into(), "некорректный chat_id".into());
        }
        if f.is_empty() {
            Ok(())
        } else {
            Err(f)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bad(edit: impl FnOnce(&mut AppConfig)) -> BTreeMap<String, String> {
        let mut c = AppConfig::default();
        edit(&mut c);
        c.validate().unwrap_err()
    }

    #[test]
    fn old_config_without_new_fields_loads_with_seed_defaults() {
        let c: AppConfig = serde_json::from_str(r#"{"generator":{"min_len":6,"words":["koshkina"]}}"#).unwrap();
        assert_eq!(c.generator.words_mode, WordsMode::Seed);
        assert_eq!((c.generator.tail.min, c.generator.tail.max), (1, 6));
        let c: AppConfig = serde_json::from_str(r#"{"generator":{"words_mode":"compose","tail":{"min":2}}}"#).unwrap();
        assert_eq!(c.generator.words_mode, WordsMode::Compose);
        assert_eq!((c.generator.tail.min, c.generator.tail.max), (2, 6));
    }

    #[test]
    fn default_is_valid() {
        assert!(AppConfig::default().validate().is_ok());
    }

    #[test]
    fn validate_rejects_out_of_range_values() {
        assert!(bad(|c| c.generator.min_len = 4).contains_key("generator.min_len"));
        assert!(bad(|c| c.generator.max_len = 33).contains_key("generator.max_len"));
        assert!(bad(|c| c.generator.tail.min = 0).contains_key("generator.tail.min"));
        assert!(bad(|c| c.generator.tail.max = 27).contains_key("generator.tail.max"));
        assert!(bad(|c| {
            c.generator.tail.min = 5;
            c.generator.tail.max = 3;
        })
        .contains_key("generator.tail.max"));
        assert!(bad(|c| c.limits.concurrency = 0).contains_key("limits.concurrency"));
        assert!(bad(|c| c.limits.delay_ms = 100).contains_key("limits.delay_ms"));
        assert!(bad(|c| c.filter.min_posts = 0).contains_key("filter.min_posts"));
        assert!(bad(|c| c.generator.prefix = "1ab".into()).contains_key("generator.prefix"));
        assert!(bad(|c| c.generator.words = vec!["Bad-Word".into()]).contains_key("generator.words"));
        assert!(bad(|c| c.generator.words = vec!["a".repeat(100_000)]).contains_key("generator.words"));
        assert!(bad(|c| {
            c.generator.max_len = 8;
            c.generator.prefix = "abcd".into();
            c.generator.suffix = "xy".into();
        })
        .contains_key("generator.prefix"));
        assert!(bad(|c| c.generator.suffix = "ab_".into()).contains_key("generator.suffix"));
        assert!(bad(|c| {
            c.generator.max_len = 6;
            c.generator.prefix = "abc".into();
            c.generator.suffix = "xyz".into();
        })
        .contains_key("generator.prefix"));
    }
}
