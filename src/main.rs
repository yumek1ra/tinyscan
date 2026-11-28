//! Перебирает случайные username, проверяет https://t.me/s/<name> и
//! присылает только каналы, где есть публикации и 0..=max_subs подписчиков.
//!
//! t.me/s/<name> отвечает 200 только для публичного канала с веб-превью;
//! для свободного имени, пользователя, бота, группы и канала без превью — 302.
//! Поэтому на кандидата уходит ровно один запрос, а промахи (302) дешёвые.

use std::{fs, sync::Arc};
use tinyscan::{cli, client, engine, sender, server, store};

/// Загрузчик .env (разбор в `cli::parse_dotenv`: ключи `TSC_*` намеренно пропускаются).
/// Уже заданные переменные окружения не перезаписываются.
fn load_dotenv() {
    let Ok(s) = fs::read_to_string(".env") else { return };
    for (k, v) in cli::parse_dotenv(&s) {
        if std::env::var_os(&k).is_none() {
            std::env::set_var(k, v);
        }
    }
}

#[tokio::main]
async fn main() {
    if cli::wants_version(std::env::args().skip(1)) {
        println!("tinyscan {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    load_dotenv();
    let (cfg, opts) = match cli::parse_args() {
        Ok(c) => c,
        Err(m) => {
            eprintln!("{m}");
            std::process::exit(2);
        }
    };

    if opts.ui {
        let store = match store::Store::open_with_legacy(&opts.data_dir, Some(std::path::Path::new(&opts.out))) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                eprintln!("--data-dir {}: {e}", opts.data_dir);
                std::process::exit(2);
            }
        };
        let cfg = store.load_config().unwrap_or(cfg);
        let sender = sender::TgSender::from_env(client::build_client());
        if sender.chat_id().is_none() && !cfg.telegram.chat_id.is_empty() {
            sender.set_chat_id(Some(cfg.telegram.chat_id.clone()));
        }
        let eng = engine::Engine::new(cfg, store.clone(), sender);
        if let Err(e) = server::serve(eng, store, opts.port).await {
            eprintln!("сервер: {e}");
            std::process::exit(1);
        }
        return;
    }

    engine::run_cli(cfg, opts.out, opts.data_dir).await;
}
