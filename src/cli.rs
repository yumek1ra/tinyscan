//! Разбор аргументов командной строки и USAGE.

use crate::config::AppConfig;
use crate::generator::{load_words, Mode};
use std::fs;

pub const USAGE: &str = "\
Tinyscan — поиск маленьких открытых Telegram-каналов

  --concurrency N   параллельных воркеров (по умолчанию 2; больше — риск 429)
  --delay-ms N      пауза воркера между запросами, мс (по умолчанию 1000)
  --min-len N       мин. длина имени, 5..=32 (по умолчанию 5)
  --max-len N       макс. длина имени, до 32 (по умолчанию 32); длина считается вместе с «_».
                    Работает и для рандома, и для словаря. Длина выбирается равномерно
                    из диапазона min..max
  --underscore P    доля имён вида слово_слово, 0..1 (по умолчанию 0.3; 0 — без подчёркиваний)
  --max-subs N      макс. подписчиков (по умолчанию 10)
  --words FILE      ДОПОЛНИТЕЛЬНО: словарь-сэмплы (по слову в строке, латиницей:
                    koshkina, radost...). Часть имён собирается из слов («слово» и
                    «слово_слово»), остальные — полный рандом. Случайные символы почти
                    не попадают в реальные слова вроде koshkina_radost — для них нужен словарь
  --words-share P   доля имён из словаря, 0..1 (по умолчанию 0.3; нужен --words)
  --mode M         universal | pronounceable | random (по умолчанию universal:
                    всё случайно по a-z 0-9 _, «_» выпадает сам; --underscore там не
                    нужен. pronounceable — читаемые слоги, hit-rate заметно выше)
  --limit N         остановиться после N проверок (0 = бесконечно)
  --out FILE        файл с находками, он же список «уже виденных» (found.txt)
  --version, -V     показать версию и выйти

Отправка в Telegram: TG_BOT_TOKEN и TG_CHAT_ID (из окружения или из ./.env).
Без них находки идут только в консоль и в файл.";

/// `--version` / `-V` среди аргументов: обрабатывается раньше всего остального.
pub fn wants_version(args: impl IntoIterator<Item = String>) -> bool {
    args.into_iter().any(|a| a == "--version" || a == "-V")
}

/// Параметры, не входящие в AppConfig.
pub struct CliOpts {
    pub out: String,
    pub ui: bool,
    pub port: u16,
    /// принимается и игнорируется (совместимость): браузер сами не открываем
    pub no_open: bool,
    pub data_dir: String,
}

fn next_val(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    it.next().ok_or_else(|| format!("{flag} требует значение"))
}

pub fn parse_args() -> Result<(AppConfig, CliOpts), String> {
    let mut c = AppConfig::default();
    let mut o = CliOpts { out: "found.txt".into(), ui: false, port: 8787, no_open: false, data_dir: ".".into() };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" => return Err(USAGE.into()),
            "--concurrency" => c.limits.concurrency = next_val(&mut it, &a)?.parse().map_err(|e| format!("{a}: {e}"))?,
            "--delay-ms" => c.limits.delay_ms = next_val(&mut it, &a)?.parse().map_err(|e| format!("{a}: {e}"))?,
            "--min-len" => c.generator.min_len = next_val(&mut it, &a)?.parse().map_err(|e| format!("{a}: {e}"))?,
            "--max-len" => c.generator.max_len = next_val(&mut it, &a)?.parse().map_err(|e| format!("{a}: {e}"))?,
            "--max-subs" => c.filter.max_subs = next_val(&mut it, &a)?.parse().map_err(|e| format!("{a}: {e}"))?,
            "--limit" => c.limits.limit = next_val(&mut it, &a)?.parse().map_err(|e| format!("{a}: {e}"))?,
            "--underscore" => c.generator.underscore = next_val(&mut it, &a)?.parse().map_err(|e| format!("{a}: {e}"))?,
            "--words-share" => c.generator.words_share = next_val(&mut it, &a)?.parse().map_err(|e| format!("{a}: {e}"))?,
            "--words" => {
                let path = next_val(&mut it, &a)?;
                let text = fs::read_to_string(&path).map_err(|e| format!("--words {path}: {e}"))?;
                c.generator.words = load_words(&text);
                if c.generator.words.is_empty() {
                    return Err(format!("--words {path}: нет подходящих слов (a-z, 0-9, с буквы)"));
                }
            }
            "--out" => o.out = next_val(&mut it, &a)?,
            "--mode" => {
                c.generator.mode = match next_val(&mut it, &a)?.as_str() {
                    "universal" => Mode::Universal,
                    "pronounceable" => Mode::Pronounceable,
                    "random" => Mode::Random,
                    other => return Err(format!("неизвестный --mode: {other}")),
                }
            }
            "--ui" => o.ui = true,
            "--no-open" => o.no_open = true,
            "--port" => o.port = next_val(&mut it, &a)?.parse().map_err(|e| format!("{a}: {e}"))?,
            "--data-dir" => o.data_dir = next_val(&mut it, &a)?,
            other => return Err(format!("неизвестный аргумент: {other}\n\n{USAGE}")),
        }
    }
    c.limits.concurrency = c.limits.concurrency.max(1);
    c.generator.min_len = c.generator.min_len.clamp(5, 32); // правило Telegram: 5..=32 символов
    c.generator.max_len = c.generator.max_len.clamp(c.generator.min_len, 32);
    Ok((c, o))
}

/// Разбор `.env` (KEY=VALUE, `#` комментарии, кавычки, BOM). Ключи `TSC_*` НЕ возвращаются:
/// служебные/тестовые переменные (TSC_UI_TOKEN, TSC_TME_BASE, TSC_BOT_API_BASE,
/// TSC_ALLOW_TEST_MEDIA_HOST) читаются только из реального окружения процесса, чтобы
/// случайная строка в `.env` не подменила базовые URL или не открыла тестовый хук.
pub fn parse_dotenv(text: &str) -> Vec<(String, String)> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|line| {
            let line = line.trim().trim_start_matches("export ");
            if line.starts_with('#') {
                return None;
            }
            let (k, v) = line.split_once('=')?;
            let k = k.trim();
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
            (!k.is_empty() && !k.starts_with("TSC_")).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod dotenv_tests {
    use super::parse_dotenv;

    #[test]
    fn tsc_keys_are_not_loaded_from_dotenv_but_telegram_keys_are() {
        let env = parse_dotenv("\u{feff}# c\nTSC_TME_BASE=http://evil\nexport TSC_ALLOW_TEST_MEDIA_HOST=1.2.3.4:5\nTG_BOT_TOKEN=\"123:abc\"\nTG_CHAT_ID = 77\n");
        assert_eq!(env, vec![("TG_BOT_TOKEN".to_string(), "123:abc".to_string()), ("TG_CHAT_ID".to_string(), "77".to_string())]);
    }
}

#[cfg(test)]
mod version_tests {
    use super::wants_version;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn version_flags_are_recognised() {
        assert!(wants_version(args(&["--version"])));
        assert!(wants_version(args(&["--ui", "-V"])));
        assert!(!wants_version(args(&["--ui", "--port", "0"])));
        assert!(!wants_version(args(&[])));
    }
}
