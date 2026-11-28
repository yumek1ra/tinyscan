//! Генерация имён. Правила username: 5–32 символа, a-z 0-9 _, начинается с буквы,
//! не кончается на «_», без «__».

use crate::config::GenConfig;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// полностью случайно по всему алфавиту a-z 0-9 _ (с учётом правил username)
    Universal,
    Pronounceable,
    Random,
}

/// Как словарь участвует в именах.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WordsMode {
    /// слово — основа, дальше [«_»] и случайный хвост: arhiv23djsa
    #[default]
    Seed,
    /// целые слова: «слово» или «слово_слово»
    Compose,
}

/// Фильтр слов словаря: a-z 0-9, с буквы, длина >= 2.
pub fn load_words(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|w| {
            w.len() >= 2
                && w.as_bytes()[0].is_ascii_lowercase()
                && w.len() <= 32
                && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        .collect()
}

/// Правила username Telegram: 5–32 символа, a-z 0-9 _, первая буква, не «_» в конце, без «__».
pub fn is_valid_username(n: &str) -> bool {
    (5..=32).contains(&n.len())
        && n.as_bytes()[0].is_ascii_lowercase()
        && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !n.ends_with('_')
        && !n.contains("__")
}

/// Кусок имени из `len` символов (только буквы/цифры, первый символ — буква).
pub fn gen_part(mode: Mode, len: usize, r: &mut impl Rng) -> String {
    const C: &[u8] = b"bcdfghjklmnprstvwxz";
    const V: &[u8] = b"aeiouy";
    const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";

    let mut s = String::with_capacity(len);
    match mode {
        // Universal обрабатывается в gen_name раньше; здесь — как Random
        Mode::Random | Mode::Universal => {
            s.push(LETTERS[r.gen_range(0..LETTERS.len())] as char);
            while s.len() < len {
                s.push(ALNUM[r.gen_range(0..ALNUM.len())] as char);
            }
        }
        Mode::Pronounceable => {
            let mut cons = r.gen_bool(0.7);
            while s.len() < len {
                let set = if cons { C } else { V };
                s.push(set[r.gen_range(0..set.len())] as char);
                cons = !cons;
            }
        }
    }
    s
}

/// `len` символов универсального алфавита с учётом соседей: `prev` — символ перед куском
/// (None = начало имени, тогда первая буква), `end_not_underscore` — последний символ куска
/// не может быть «_» (за куском конец имени или суффикс на «_»).
fn fill(len: usize, prev: Option<u8>, end_not_underscore: bool, digits: bool, underscore: bool, r: &mut impl Rng) -> String {
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
    const DIGITS: &[u8] = b"0123456789";
    let mut s = String::with_capacity(len);
    let mut last = prev;
    for i in 0..len {
        let mut set = [0u8; 37];
        let mut n = 0;
        for &b in LETTERS {
            set[n] = b;
            n += 1;
        }
        if last.is_some() && digits {
            for &b in DIGITS {
                set[n] = b;
                n += 1;
            }
        }
        if underscore && last.is_some_and(|p| p != b'_') && !(i == len - 1 && end_not_underscore) {
            set[n] = b'_';
            n += 1;
        }
        let c = set[r.gen_range(0..n)];
        s.push(c as char);
        last = Some(c);
    }
    s
}

pub fn pick<'a>(words: &'a [String], r: &mut impl Rng) -> &'a str {
    &words[r.gen_range(0..words.len())]
}

fn len_range(cfg: &GenConfig) -> (usize, usize) {
    let min = cfg.min_len.clamp(5, 32);
    (min, cfg.max_len.clamp(5, 32).max(min))
}

fn try_gen(cfg: &GenConfig, r: &mut impl Rng) -> String {
    let (prefix, suffix) = (cfg.prefix.as_str(), cfg.suffix.as_str());
    let (min, max) = len_range(cfg);

    // режим seed: слово + [«_»] + случайный хвост
    if cfg.words_mode == WordsMode::Seed && !cfg.words.is_empty() && r.gen_bool(cfg.words_share.clamp(0.0, 1.0)) {
        let (tmin, tmax) = (cfg.tail.min.clamp(1, 26), cfg.tail.max.clamp(1, 26).max(cfg.tail.min.clamp(1, 26)));
        for _ in 0..50 {
            let w = pick(&cfg.words, r);
            let us = r.gen_bool(cfg.underscore.clamp(0.0, 1.0)) as usize;
            let fixed = prefix.len() + suffix.len() + w.len() + us;
            if fixed + tmin > max {
                continue; // не помещается даже с минимальным хвостом
            }
            // хвост ужимаем до влезающего в max; если слишком короткий для min_len — слово пропускаем
            let t = r.gen_range(tmin..=tmax).min(max - fixed);
            if fixed + t < min {
                continue;
            }
            let alphabet: &[u8] = if cfg.universal.digits { b"abcdefghijklmnopqrstuvwxyz0123456789" } else { b"abcdefghijklmnopqrstuvwxyz" };
            let tail: String = (0..t).map(|_| alphabet[r.gen_range(0..alphabet.len())] as char).collect();
            let name = format!("{prefix}{w}{}{tail}{suffix}", if us == 1 { "_" } else { "" });
            if is_valid_username(&name) {
                return name;
            }
        }
    }

    // режим compose: «слово» или «слово_слово», подходящее по длине
    if cfg.words_mode == WordsMode::Compose && !cfg.words.is_empty() && r.gen_bool(cfg.words_share.clamp(0.0, 1.0)) {
        for _ in 0..50 {
            let core = if r.gen_bool(cfg.underscore.clamp(0.0, 1.0)) {
                let (a, b) = (pick(&cfg.words, r), pick(&cfg.words, r));
                if a.len() + b.len() + 1 + prefix.len() + suffix.len() > max {
                    continue; // слишком длинное: не тратим время на сборку строки
                }
                format!("{a}_{b}")
            } else {
                let a = pick(&cfg.words, r);
                if a.len() + prefix.len() + suffix.len() > max {
                    continue;
                }
                a.to_string()
            };
            let name = format!("{prefix}{core}{suffix}");
            if (min..=max).contains(&name.len()) && is_valid_username(&name) {
                return name;
            }
        }
    }

    let len = r.gen_range(min..=max);
    let body_len = len.saturating_sub(prefix.len() + suffix.len()).max(1);

    let body = if cfg.mode == Mode::Universal {
        let end_not_us = suffix.is_empty() || suffix.starts_with('_');
        fill(body_len, prefix.bytes().last(), end_not_us, cfg.universal.digits, cfg.universal.underscore, r)
    } else if body_len >= 5 && r.gen_bool(cfg.underscore.clamp(0.0, 1.0)) {
        // «слово_слово»: одно подчёркивание строго внутри, каждая часть >= 2 символов
        let a = r.gen_range(2..=body_len - 3);
        let left = gen_part(cfg.mode, a, r);
        let right = gen_part(cfg.mode, body_len - 1 - a, r);
        format!("{left}_{right}")
    } else {
        let mut s = gen_part(cfg.mode, body_len, r);
        if cfg.mode == Mode::Pronounceable && body_len > 5 && r.gen_bool(0.15) {
            s.pop();
            s.push(char::from(b'0' + r.gen_range(0..10u8)));
        }
        s
    };
    format!("{prefix}{body}{suffix}")
}

/// Всегда возвращает валидное имя длиной в [min_len, max_len]. Если prefix/suffix заданы
/// некорректно (конфиг не прошёл validate), они отбрасываются.
pub fn gen_name(cfg: &GenConfig, r: &mut impl Rng) -> String {
    let (min, max) = len_range(cfg);
    for _ in 0..8 {
        let n = try_gen(cfg, r);
        if (min..=max).contains(&n.len()) && is_valid_username(&n) {
            return n;
        }
    }
    let len = r.gen_range(min..=max);
    fill(len, None, true, cfg.universal.digits, cfg.universal.underscore, r)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct PreviewStats {
    pub avg_len: f64,
    pub underscore_share: f64,
    pub digit_share: f64,
    pub words_share: f64,
}

/// Предпросмотр генератора: `count` имён и их статистика (конфиг не сохраняется).
pub fn preview(cfg: &GenConfig, count: usize) -> (Vec<String>, PreviewStats) {
    let mut r = rand::thread_rng();
    let names: Vec<String> = (0..count).map(|_| gen_name(cfg, &mut r)).collect();
    if names.is_empty() {
        return (names, PreviewStats::default());
    }
    let words: HashSet<&str> = cfg.words.iter().map(String::as_str).collect();
    let n = names.len() as f64;
    let share = |f: &dyn Fn(&str) -> bool| names.iter().filter(|s| f(s)).count() as f64 / n;
    let from_words = |s: &str| {
        let core = s.strip_prefix(cfg.prefix.as_str()).and_then(|s| s.strip_suffix(cfg.suffix.as_str())).unwrap_or(s);
        if words.is_empty() || core.is_empty() {
            return false;
        }
        match cfg.words_mode {
            WordsMode::Compose => core.split('_').all(|p| words.contains(p)),
            // seed: имя начинается со слова словаря
            WordsMode::Seed => (2..=core.len().min(32)).any(|l| core.get(..l).is_some_and(|p| words.contains(p))),
        }
    };
    let stats = PreviewStats {
        avg_len: names.iter().map(String::len).sum::<usize>() as f64 / n,
        underscore_share: share(&|s| s.contains('_')),
        digit_share: share(&|s| s.bytes().any(|b| b.is_ascii_digit())),
        words_share: share(&from_words),
    };
    (names, stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_mode_builds_names_from_dictionary_within_length() {
        let words: Vec<String> = ["koshkina", "radost", "luna", "zvezda"].map(String::from).to_vec();
        let cfg = GenConfig { min_len: 8, max_len: 32, mode: Mode::Random, underscore: 0.7, words: words.clone(), words_share: 1.0, words_mode: WordsMode::Compose, ..GenConfig::default() };
        let mut r = rand::thread_rng();
        let mut seen_underscore = false;
        for _ in 0..500 {
            let n = gen_name(&cfg, &mut r);
            assert!((8..=32).contains(&n.len()), "{n}");
            assert!(n.split('_').all(|part| words.iter().any(|w| w == part)), "{n}");
            seen_underscore |= n.contains('_');
        }
        assert!(seen_underscore);
    }

    #[test]
    fn generated_names_are_valid_usernames() {
        let mut r = rand::thread_rng();
        for mode in [Mode::Universal, Mode::Random, Mode::Pronounceable] {
            let cfg = GenConfig { min_len: 5, max_len: 32, mode, underscore: 0.5, words: Vec::new(), words_share: 0.0, ..GenConfig::default() };
            let mut with_underscore = 0;
            for _ in 0..4000 {
                let n = gen_name(&cfg, &mut r);
                assert!((5..=32).contains(&n.len()), "{n}");
                assert!(n.as_bytes()[0].is_ascii_lowercase(), "{n}");
                assert!(n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'), "{n}");
                assert!(!n.ends_with('_') && !n.contains("__"), "{n}");
                with_underscore += n.contains('_') as u32;
            }
            match mode {
                // Pronounceable/Random используют --underscore (0.5 → около половины)
                Mode::Pronounceable | Mode::Random => assert!(with_underscore > 1000, "underscore names: {with_underscore}"),
                // Universal: «_» выпадает сам из алфавита
                Mode::Universal => assert!(with_underscore > 100, "underscore names: {with_underscore}"),
            }
        }
    }

    #[test]
    fn names_are_valid_for_any_alphabet_prefix_suffix_combo() {
        let mut r = rand::thread_rng();
        for mode in [Mode::Universal, Mode::Pronounceable, Mode::Random] {
            for (digits, underscore) in [(true, true), (true, false), (false, true), (false, false)] {
                for prefix in ["", "ab", "ab_", "a1"] {
                    for suffix in ["", "x", "_x", "9", "_9z"] {
                        let cfg = GenConfig {
                            mode,
                            min_len: 5,
                            max_len: 9,
                            universal: crate::config::UniversalAlphabet { digits, underscore },
                            underscore: 0.5,
                            prefix: prefix.into(),
                            suffix: suffix.into(),
                            ..GenConfig::default()
                        };
                        for _ in 0..4000 {
                            let n = gen_name(&cfg, &mut r);
                            assert!(is_valid_username(&n) && (5..=9).contains(&n.len()), "{n} {cfg:?}");
                            assert!(n.starts_with(prefix) && n.ends_with(suffix), "{n} {prefix} {suffix}");
                            if mode == Mode::Universal {
                                let body = &n[prefix.len()..n.len() - suffix.len()];
                                assert!(underscore || !body.contains('_'), "{n}");
                                assert!(digits || !body.bytes().any(|b| b.is_ascii_digit()), "{n}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn preview_returns_requested_count_and_sane_stats() {
        let (names, st) = preview(&GenConfig::default(), 30);
        assert_eq!(names.len(), 30);
        assert!((5.0..=32.0).contains(&st.avg_len));
        assert!((0.0..=1.0).contains(&st.digit_share));
    }

    #[test]
    fn huge_words_do_not_hang_or_leak_into_names() {
        let cfg = GenConfig { words: vec!["a".repeat(2_000_000), "ok".into()], words_share: 1.0, ..GenConfig::default() };
        let t = std::time::Instant::now();
        let mut r = rand::thread_rng();
        for _ in 0..200 {
            assert!(is_valid_username(&gen_name(&cfg, &mut r)));
        }
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
        assert!(load_words(&"a".repeat(100)).is_empty());
    }

    #[test]
    fn seed_mode_names_start_with_word_and_have_valid_tail() {
        let words: Vec<String> = ["arhiv", "koshkina", "luna"].map(String::from).to_vec();
        let mut r = rand::thread_rng();
        for digits in [true, false] {
            for us in [0.0, 0.5, 1.0] {
                for prefix in ["", "ab_"] {
                    for suffix in ["", "_x"] {
                        let cfg = GenConfig {
                            min_len: 5,
                            max_len: 20,
                            words: words.clone(),
                            words_share: 1.0,
                            underscore: us,
                            universal: crate::config::UniversalAlphabet { digits, underscore: true },
                            prefix: prefix.into(),
                            suffix: suffix.into(),
                            tail: crate::config::TailConfig { min: 2, max: 5 },
                            ..GenConfig::default()
                        };
                        assert_eq!(cfg.words_mode, WordsMode::Seed);
                        for _ in 0..4000 {
                            let n = gen_name(&cfg, &mut r);
                            assert!(is_valid_username(&n) && (5..=20).contains(&n.len()), "{n}");
                            let core = &n[prefix.len()..n.len() - suffix.len()];
                            let w = words.iter().find(|w| core.starts_with(w.as_str())).unwrap_or_else(|| panic!("{n}"));
                            let rest = &core[w.len()..];
                            let tail = rest.strip_prefix('_').unwrap_or(rest);
                            assert!((2..=5).contains(&tail.len()), "{n}");
                            assert!(tail.bytes().all(|b| b.is_ascii_lowercase() || (digits && b.is_ascii_digit())), "{n}");
                            assert!(us > 0.0 || !rest.starts_with('_'), "{n}");
                            assert!(us < 1.0 || rest.starts_with('_'), "{n}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn seed_mode_skips_words_that_do_not_fit() {
        let cfg = GenConfig {
            min_len: 5,
            max_len: 8,
            words: vec!["arhiv".into(), "toolongwordforthislimit".into(), "ab".into()],
            words_share: 1.0,
            underscore: 0.0,
            tail: crate::config::TailConfig { min: 1, max: 6 },
            ..GenConfig::default()
        };
        let mut r = rand::thread_rng();
        for _ in 0..2000 {
            let n = gen_name(&cfg, &mut r);
            assert!(is_valid_username(&n) && n.len() <= 8 && !n.starts_with("toolong"), "{n}");
        }
        // preview: доля имён со словом считается по началу имени
        let (_, st) = preview(&cfg, 100);
        assert!(st.words_share > 0.9, "{st:?}");
    }
}
