use std::env;
use std::io::{IsTerminal, Read, stderr, stdin, stdout};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, bail};
use teloxide::error_handlers::IgnoringErrorHandler;
use teloxide::payloads::setters::*;
use teloxide::prelude::*;
use teloxide::types::{AllowedUpdate, BotCommandScope, Recipient};
use teloxide::update_listeners::Polling;
use tracing::{error, info};

use en_ru_le_bot::bot::{self, App};
use en_ru_le_bot::langday::{Lang, checkable_text, detect_en_ru, detect_other_language};
use en_ru_le_bot::lid::{self, Lid};
use en_ru_le_bot::state::Store;
use en_ru_le_bot::{VERSION, alarm, captcha, commands, members};

struct Config {
    token: String,
    chat_id: ChatId,
    state_path: String,
}

impl Config {
    fn from_env() -> anyhow::Result<Self> {
        let chat_id = env::var("CHAT_ID").context("CHAT_ID env variable is required")?;
        Ok(Self {
            token: env::var("TOKEN").context("TOKEN env variable is required")?,
            chat_id: ChatId(
                chat_id
                    .parse()
                    .with_context(|| format!("CHAT_ID {chat_id:?} isn't a valid chat id"))?,
            ),
            state_path: state_path(),
        })
    }
}

/// STATE_PATH, or state.json in the systemd StateDirectory=, or in ./data.
fn state_path() -> String {
    env::var("STATE_PATH")
        .or_else(|_| env::var("STATE_DIRECTORY").map(|dir| format!("{dir}/state.json")))
        .unwrap_or_else(|_| "data/state.json".into())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "detect") {
        return detect(&args[1..]);
    }
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("en_ru_le_bot {VERSION}");
        return Ok(());
    }

    let logs = tracing_subscriber::fmt()
        .with_env_filter(env::var("LOG_LEVEL").unwrap_or_else(|_| "info".into()));
    match env::var("LOG_FORMAT").as_deref() {
        Err(_) | Ok("text") => logs.with_ansi(stdout().is_terminal()).init(),
        Ok("json") => logs.json().with_span_list(false).init(),
        Ok(other) => bail!("LOG_FORMAT {other:?} must be either text or json"),
    }

    info!(version = VERSION, "Starting");
    let config = Config::from_env()?;
    let store = Store::load(&config.state_path)?;

    let started = Instant::now();
    let lid = Lid::embedded()?;
    info!(
        duration_ms = started.elapsed().as_millis() as u64,
        "Language model loaded"
    );

    let bot = Bot::new(config.token);
    let me = bot.get_me().await.context("get bot info")?;
    info!(username = me.username(), "Bot info loaded");
    let app = Arc::new(App::new(store, lid, config.chat_id, me.username().into()));

    set_menus(&bot, config.chat_id).await;
    tokio::spawn(captcha::sweep(bot.clone(), app.clone()));
    tokio::spawn(alarm::run(bot.clone(), app.clone()));

    let listener = Polling::builder(bot.clone())
        .allowed_updates(vec![AllowedUpdate::Message, AllowedUpdate::ChatMember])
        // A webhook left on the token would make Telegram refuse polling
        .delete_webhook()
        .await
        .build();
    let handler = dptree::entry()
        .branch(Update::filter_message().endpoint(bot::on_message))
        .branch(Update::filter_chat_member().endpoint(members::on_chat_member));
    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![app])
        // Handlers log errors inside the update's span, the default handler would log them twice
        .error_handler(IgnoringErrorHandler::new())
        .enable_ctrlc_handler()
        .build()
        .dispatch_with_listener(
            listener,
            LoggingErrorHandler::with_custom_text("Polling error"),
        )
        .await;
    Ok(())
}

/// `detect [-v] [--day en|ru|free]`: language of a message from stdin, as the bot sees it.
///
/// Prints en, ru, other, mixed or too-short; -v logs the intermediate steps to stderr.
/// The day defaults to en, as English days run every check.
fn detect(args: &[String]) -> anyhow::Result<()> {
    let mut verbose = false;
    let mut day = Some(Lang::En);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-v" | "--verbose" => verbose = true,
            "--day" => {
                day = match args.next().map(String::as_str) {
                    Some("en") => Some(Lang::En),
                    Some("ru") => Some(Lang::Ru),
                    Some("free") => None,
                    other => bail!(
                        "--day must be en, ru or free, got {}",
                        other.unwrap_or("nothing")
                    ),
                }
            }
            other => {
                bail!("unknown detect argument {other:?}, usage: detect [-v] [--day en|ru|free]")
            }
        }
    }
    if verbose {
        tracing_subscriber::fmt()
            .with_env_filter("en_ru_le_bot=debug")
            .with_writer(stderr)
            .with_ansi(stderr().is_terminal())
            .without_time()
            .with_target(false)
            .init();
    }

    let mut text = String::new();
    stdin().read_to_string(&mut text).context("read stdin")?;
    let lid = Lid::embedded()?;
    if verbose {
        eprintln!("Model input: {:?}", lid::normalize(&text));
        for detection in lid.predict(&text, 4) {
            eprintln!(
                "  {:<8} {:.3}",
                detection.label.name(),
                detection.confidence
            );
        }
    }

    let verdict = match checkable_text(&text) {
        None => "too-short",
        Some(cleaned) => {
            if verbose {
                eprintln!("Cleaned text: {cleaned:?}");
            }
            if detect_other_language(&lid, &text, &cleaned, day).is_some() {
                "other"
            } else {
                detect_en_ru(&cleaned).map_or("mixed", Lang::code)
            }
        }
    };
    println!("{verdict}");
    Ok(())
}

/// Command menus in the target chat, admins get admin commands as well.
async fn set_menus(bot: &Bot, chat_id: ChatId) {
    let chat_id = Recipient::Id(chat_id);
    let menus = [
        (
            commands::menu(false),
            BotCommandScope::Chat {
                chat_id: chat_id.clone(),
            },
        ),
        (
            commands::menu(true),
            BotCommandScope::ChatAdministrators { chat_id },
        ),
    ];
    for (menu, scope) in menus {
        // Not fatal, the commands work without the menu
        if let Err(err) = bot.set_my_commands(menu).scope(scope).await {
            error!(%err, "Failed to set command menu");
        }
    }
}
