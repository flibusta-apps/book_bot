pub mod callback_data;
pub mod commands;
pub mod keyboards;

use book_bot_macros::log_handler;

use std::collections::HashSet;

use compact_str::CompactString as SmartString;

use crate::bots::{
    approved_bot::{
        modules::utils::telegram_utils::{
            safe_answer_callback_query, safe_answer_callback_query_with_text,
            safe_edit_message_reply_markup, safe_edit_message_text, safe_send_message,
        },
        services::user_settings::{
            default_lang_codes, ensure_user_settings, get_langs, get_user_settings,
            patch_user_settings, set_user_language, DefaultSearchType, FileNameLang,
            LastUserLanguage, UserSettingsPatch,
        },
        tools::filter_callback_query,
    },
    BotHandlerInternal,
};

use teloxide::{
    adaptors::{CacheMe, Throttle},
    prelude::*,
    types::{CallbackQueryId, MessageId},
};

use self::{
    callback_data::SettingsCallbackData,
    commands::SettingsCommand,
    keyboards::{
        get_default_search_keyboard, get_file_name_lang_keyboard, get_lang_keyboard,
        get_main_settings_keyboard,
    },
};

#[log_handler("settings")]
async fn settings_handler(message: Message, bot: CacheMe<Throttle<Bot>>) -> BotHandlerInternal {
    safe_send_message(
        &bot,
        message.chat.id,
        "Настройки",
        Some(get_main_settings_keyboard()),
    )
    .await?;

    Ok(())
}

async fn show_main_menu(
    bot: &CacheMe<Throttle<Bot>>,
    chat_id: ChatId,
    message_id: MessageId,
    cq_id: CallbackQueryId,
) -> BotHandlerInternal {
    safe_edit_message_text(
        bot,
        chat_id,
        message_id,
        "Настройки",
        Some(get_main_settings_keyboard()),
    )
    .await?;
    safe_answer_callback_query(bot, cq_id).await?;
    Ok(())
}

async fn show_default_search_menu(
    bot: &CacheMe<Throttle<Bot>>,
    chat_id: ChatId,
    message_id: MessageId,
    cq_id: CallbackQueryId,
    user_id: UserId,
) -> BotHandlerInternal {
    let current = get_user_settings(user_id).await.ok().flatten();
    let current_default = current.as_ref().and_then(|s| s.default_search);
    let keyboard = get_default_search_keyboard(current_default);
    safe_edit_message_text(
        bot,
        chat_id,
        message_id,
        "Поиск по умолчанию",
        Some(keyboard),
    )
    .await?;
    safe_answer_callback_query(bot, cq_id).await?;
    Ok(())
}

async fn show_file_name_lang_menu(
    bot: &CacheMe<Throttle<Bot>>,
    chat_id: ChatId,
    message_id: MessageId,
    cq_id: CallbackQueryId,
    user_id: UserId,
) -> BotHandlerInternal {
    let current = get_user_settings(user_id).await.ok().flatten();
    let current_value = current
        .as_ref()
        .map(|s| s.file_name_lang)
        .unwrap_or_default();
    let keyboard = get_file_name_lang_keyboard(current_value);
    safe_edit_message_text(bot, chat_id, message_id, "Имена файлов", Some(keyboard)).await?;
    safe_answer_callback_query(bot, cq_id).await?;
    Ok(())
}

async fn handle_default_search(
    bot: &CacheMe<Throttle<Bot>>,
    chat_id: ChatId,
    message_id: MessageId,
    cq_id: CallbackQueryId,
    user: &teloxide::types::User,
    value: &str,
) -> BotHandlerInternal {
    let default_search = if value == "none" {
        None
    } else if let Some(t) = DefaultSearchType::from_api_str(value) {
        Some(t)
    } else {
        safe_answer_callback_query(bot, cq_id).await?;
        return Ok(());
    };
    if patch_user_settings(user.id, UserSettingsPatch::DefaultSearch { default_search })
        .await
        .is_err()
    {
        safe_answer_callback_query_with_text(bot, cq_id, "Ошибка! Попробуйте заново(", true)
            .await?;
        return Ok(());
    }

    safe_edit_message_text(
        bot,
        chat_id,
        message_id,
        "Настройки",
        Some(get_main_settings_keyboard()),
    )
    .await?;
    safe_answer_callback_query_with_text(bot, cq_id, "Готово", false).await?;
    Ok(())
}

async fn handle_file_name_lang(
    bot: &CacheMe<Throttle<Bot>>,
    chat_id: ChatId,
    message_id: MessageId,
    cq_id: CallbackQueryId,
    user: &teloxide::types::User,
    value: &str,
) -> BotHandlerInternal {
    let file_name_lang = match FileNameLang::from_api_str(value) {
        Some(v) => v,
        None => {
            safe_answer_callback_query(bot, cq_id).await?;
            return Ok(());
        }
    };
    if patch_user_settings(user.id, UserSettingsPatch::FileNameLang { file_name_lang })
        .await
        .is_err()
    {
        safe_answer_callback_query_with_text(bot, cq_id, "Ошибка! Попробуйте заново(", true)
            .await?;
        return Ok(());
    }

    safe_edit_message_text(
        bot,
        chat_id,
        message_id,
        "Настройки",
        Some(get_main_settings_keyboard()),
    )
    .await?;
    safe_answer_callback_query_with_text(bot, cq_id, "Готово", false).await?;
    Ok(())
}

async fn handle_lang_toggle(
    bot: &CacheMe<Throttle<Bot>>,
    chat_id: ChatId,
    message_id: MessageId,
    cq_id: CallbackQueryId,
    user: &teloxide::types::User,
    callback_data: &SettingsCallbackData,
) -> BotHandlerInternal {
    let current = match get_user_settings(user.id).await {
        Ok(v) => v,
        Err(err) => {
            safe_answer_callback_query_with_text(bot, cq_id, "Ошибка! Попробуйте заново(", true)
                .await?;
            return Err(err);
        }
    };
    let toggle = match callback_data {
        SettingsCallbackData::Settings => None,
        SettingsCallbackData::On { code } => Some((code, true)),
        SettingsCallbackData::Off { code } => Some((code, false)),
        _ => unreachable!("handle_lang_toggle is only called for Settings/On/Off"),
    };

    let allowed_langs_set: HashSet<SmartString> = if let Some((code, enabled)) = toggle {
        let result = async {
            let current = match current {
                Some(settings) => settings,
                None => ensure_user_settings(user, &bot.get_me().await?).await?,
            };
            if !enabled && !current.allowed_langs.iter().any(|lang| lang.code != *code) {
                return Ok(None);
            }
            match set_user_language(user.id, code, enabled).await {
                Err(err) if err.is::<LastUserLanguage>() => Ok(None),
                result => result.map(Some),
            }
        }
        .await;

        match result {
            Ok(Some(settings)) => settings
                .allowed_langs
                .into_iter()
                .map(|lang| lang.code)
                .collect(),
            Ok(None) => {
                safe_answer_callback_query_with_text(
                    bot,
                    cq_id,
                    "Должен быть активен хотя бы один язык!",
                    true,
                )
                .await?;
                return Ok(());
            }
            Err(err) => {
                safe_send_message(bot, chat_id, "Ошибка! Попробуйте заново(", None).await?;
                return Err(err);
            }
        }
    } else {
        match current {
            Some(settings) => settings
                .allowed_langs
                .into_iter()
                .map(|lang| lang.code)
                .collect(),
            None => default_lang_codes().into_iter().collect(),
        }
    };

    let all_langs = match get_langs().await {
        Ok(v) => v,
        Err(err) => {
            safe_send_message(bot, chat_id, "Ошибка! Попробуйте заново(", None).await?;
            return Err(err);
        }
    };

    let keyboard = get_lang_keyboard(all_langs, allowed_langs_set);

    safe_edit_message_reply_markup(bot, chat_id, message_id, keyboard).await?;

    Ok(())
}

#[log_handler("settings")]
async fn settings_callback_handler(
    cq: CallbackQuery,
    bot: CacheMe<Throttle<Bot>>,
    callback_data: SettingsCallbackData,
) -> BotHandlerInternal {
    let message = match cq.message {
        Some(v) => v,
        None => {
            safe_send_message(&bot, cq.from.id.into(), "Ошибка! Попробуйте заново(", None).await?;
            return Ok(());
        }
    };

    let user = cq.from;
    let chat_id = message.chat().id;
    let message_id = message.id();

    match &callback_data {
        SettingsCallbackData::DefaultSearchMenu => {
            show_default_search_menu(&bot, chat_id, message_id, cq.id, user.id).await
        }
        SettingsCallbackData::DefaultSearchBack
        | SettingsCallbackData::FileNameLangBack
        | SettingsCallbackData::LangSettingsBack => {
            show_main_menu(&bot, chat_id, message_id, cq.id).await
        }
        SettingsCallbackData::FileNameLangMenu => {
            show_file_name_lang_menu(&bot, chat_id, message_id, cq.id, user.id).await
        }
        SettingsCallbackData::DefaultSearch { value } => {
            handle_default_search(&bot, chat_id, message_id, cq.id, &user, value).await
        }
        SettingsCallbackData::FileNameLang { value } => {
            handle_file_name_lang(&bot, chat_id, message_id, cq.id, &user, value).await
        }
        SettingsCallbackData::Settings
        | SettingsCallbackData::On { .. }
        | SettingsCallbackData::Off { .. } => {
            handle_lang_toggle(&bot, chat_id, message_id, cq.id, &user, &callback_data).await
        }
    }
}

pub fn get_settings_handler() -> crate::bots::BotHandler {
    dptree::entry()
        .branch(
            Update::filter_message().branch(
                dptree::entry()
                    .filter_command::<SettingsCommand>()
                    .endpoint(settings_handler),
            ),
        )
        .branch(
            Update::filter_callback_query()
                .chain(filter_callback_query::<SettingsCallbackData>())
                .endpoint(settings_callback_handler),
        )
}
