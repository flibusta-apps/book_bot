pub mod commands;

use crate::bots::BotHandlerInternal;
use book_bot_macros::log_handler;

use teloxide::{
    adaptors::{CacheMe, Throttle},
    prelude::*,
};

use self::commands::HelpCommand;
use super::utils::telegram_utils::safe_send_message_html;

#[log_handler("help")]
pub async fn help_handler(message: Message, bot: CacheMe<Throttle<Bot>>) -> BotHandlerInternal {
    let name = message
        .from
        .as_ref()
        .map(|user| teloxide::utils::html::escape(&user.first_name))
        .unwrap_or_else(|| "пользователь".to_string());
    let destination = if message.chat.is_private() {
        "сюда".to_string()
    } else {
        let me = bot.get_me().await?;
        match me.username() {
            Some(username) => {
                format!("в <a href=\"https://t.me/{username}\">личный чат этого бота</a>")
            }
            None => "в личный чат этого бота (не в эту группу)".to_owned(),
        }
    };

    safe_send_message_html(
        &bot,
        message.chat.id,
        format!(
            "
Привет, {name}!

Этот бот поможет тебе загружать книги.

Настройки языков для поиска /settings.

Регистрация своего бота:
1. <a href=\"https://telegra.ph/Registraciya-svoego-bota-01-24\">Зарегистрируй бота</a> в @BotFather.
2. И перешли {destination} сообщение об успешной регистрации.
(Начинается с: Done! Congratulations on your new bot.)
        "
        ),
        None,
    )
    .await
}

pub fn get_help_handler() -> crate::bots::BotHandler {
    dptree::entry().branch(
        Update::filter_message().branch(
            dptree::entry()
                .filter_command::<HelpCommand>()
                .endpoint(help_handler),
        ),
    )
}
