pub mod callback_data;
pub mod utils;

use book_bot_macros::log_handler;

use super::utils::constants::*;

use compact_str::CompactString as SmartString;
use core::fmt::Debug;

use smallvec::SmallVec;
use teloxide::{
    adaptors::{CacheMe, Throttle},
    dispatching::dialogue::GetChatId,
    prelude::*,
    types::{InlineKeyboardButton, InlineKeyboardMarkup, ReplyParameters},
};

use crate::bots::{
    approved_bot::{
        modules::utils::telegram_utils::{safe_send_message, safe_send_message_with_reply},
        services::{
            book_library::{
                formatters::{Format, FormatTitle},
                search_author, search_book, search_sequence, search_translator,
                types::{Empty, Page},
            },
            user_settings::{get_user_default_search, get_user_or_default_lang_codes},
        },
        tools::filter_callback_query,
    },
    BotHandlerInternal,
};

use self::{
    callback_data::{default_search_to_callback_data, SearchCallbackData},
    utils::get_query,
};

use super::utils::pagination::{generic_get_pagination_keyboard, paginate, PaginationTexts};
use crate::bots::registration::utils::get_token;

const TOKEN_SEARCH_REFUSED: &str = "Токены ботов нельзя отправлять в поиск. Для регистрации лучше использовать личный чат этого бота.";

#[log_handler("search")]
async fn generic_search_pagination_handler<T, P, Fut>(
    cq: CallbackQuery,
    bot: CacheMe<Throttle<Bot>>,
    search_data: SearchCallbackData,
    items_getter: fn(query: String, page: u32, allowed_langs: SmallVec<[SmartString; 3]>) -> Fut,
) -> BotHandlerInternal
where
    T: Format + Clone + Debug,
    P: FormatTitle + Clone + Debug,
    Fut: std::future::Future<Output = anyhow::Result<Option<Page<T, P>>>>,
{
    let chat_id = cq.chat_id();
    let user_id = cq.from.id;
    let message_id = cq.message.as_ref().map(|message| message.id());
    let query = get_query(&cq);

    let (chat_id, query, message_id) = match (chat_id, query, message_id) {
        (Some(chat_id), Some(query), Some(message_id)) => (chat_id, query, message_id),
        (Some(chat_id), _, _) => {
            safe_send_message(&bot, chat_id, REPEAT_SEARCH, None).await?;
            return Ok(());
        }
        _ => {
            return Ok(());
        }
    };

    if get_token(&query).is_some() {
        return safe_send_message(&bot, chat_id, TOKEN_SEARCH_REFUSED, None).await;
    }

    let allowed_langs = get_user_or_default_lang_codes(user_id).await;

    let page = match search_data {
        SearchCallbackData::Book { page } => page,
        SearchCallbackData::Authors { page } => page,
        SearchCallbackData::Sequences { page } => page,
        SearchCallbackData::Translators { page } => page,
    };

    let not_found_text = match search_data {
        SearchCallbackData::Book { .. } => BOOKS_NOT_FOUND,
        SearchCallbackData::Authors { .. } => AUTHORS_NOT_FOUND,
        SearchCallbackData::Sequences { .. } => SEQUENCES_NOT_FOUND,
        SearchCallbackData::Translators { .. } => TRANSLATORS_NOT_FOUND,
    };

    paginate(
        &bot,
        chat_id,
        message_id,
        cq.message,
        page,
        "",
        |p| items_getter(query.clone(), p, allowed_langs.clone()),
        search_data,
        PaginationTexts {
            not_found: not_found_text,
            no_items: not_found_text,
            error_try_later: Some(ERROR_TRY_LATER),
        },
    )
    .await
}

async fn search_first_page<T, Fut>(
    query: String,
    allowed_langs: SmallVec<[SmartString; 3]>,
    search_fn: fn(String, u32, SmallVec<[SmartString; 3]>) -> Fut,
) -> anyhow::Result<Option<(String, u32)>>
where
    T: Format + Clone + Debug,
    Fut: std::future::Future<Output = anyhow::Result<Option<Page<T, Empty>>>>,
{
    match search_fn(query, 1, allowed_langs).await {
        Ok(None) => Ok(None),
        Ok(Some(p)) if p.pages == 0 => Ok(None),
        Ok(Some(p)) => Ok(Some((p.format(1, TELEGRAM_MESSAGE_MAX_LENGTH), p.pages))),
        Err(err) => Err(err),
    }
}

#[log_handler("search")]
pub async fn message_handler(message: Message, bot: CacheMe<Throttle<Bot>>) -> BotHandlerInternal {
    let query = message.text().map(|t| t.trim()).filter(|t| !t.is_empty());
    let user_id = message.from.as_ref().map(|u| u.id);

    if query.is_some_and(|query| get_token(query).is_some()) {
        if message.chat.is_private() && user_id.is_some() {
            return crate::bots::registration::message_handler(message, bot).await;
        }
        return safe_send_message(&bot, message.chat.id, TOKEN_SEARCH_REFUSED, None).await;
    }

    if let (Some(user_id), Some(query)) = (user_id, query) {
        if let Some(default_type) = get_user_default_search(user_id).await {
            let search_data = default_search_to_callback_data(default_type);
            let allowed_langs = get_user_or_default_lang_codes(user_id).await;
            let query_owned = query.to_string();
            let chat_id = message.chat.id;

            let not_found_text = match &search_data {
                SearchCallbackData::Book { .. } => BOOKS_NOT_FOUND,
                SearchCallbackData::Authors { .. } => AUTHORS_NOT_FOUND,
                SearchCallbackData::Sequences { .. } => SEQUENCES_NOT_FOUND,
                SearchCallbackData::Translators { .. } => TRANSLATORS_NOT_FOUND,
            };

            let result = match &search_data {
                SearchCallbackData::Book { .. } => {
                    search_first_page(query_owned, allowed_langs, search_book).await
                }
                SearchCallbackData::Authors { .. } => {
                    search_first_page(query_owned, allowed_langs, search_author).await
                }
                SearchCallbackData::Sequences { .. } => {
                    search_first_page(query_owned, allowed_langs, search_sequence).await
                }
                SearchCallbackData::Translators { .. } => {
                    search_first_page(query_owned, allowed_langs, search_translator).await
                }
            };

            let (formatted, pages) = match result {
                Ok(Some(v)) => v,
                Ok(None) => {
                    safe_send_message_with_reply(
                        &bot,
                        chat_id,
                        not_found_text,
                        ReplyParameters::new(message.id),
                        None,
                    )
                    .await?;
                    return Ok(());
                }
                Err(err) => {
                    safe_send_message(&bot, chat_id, ERROR_TRY_LATER, None).await?;
                    return Err(err);
                }
            };

            let keyboard = generic_get_pagination_keyboard(1, pages, search_data, true);
            safe_send_message_with_reply(
                &bot,
                chat_id,
                formatted,
                ReplyParameters::new(message.id),
                Some(keyboard),
            )
            .await?;
            return Ok(());
        }
    }

    let message_text = "Что ищем?";
    let keyboard = InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            "Книгу",
            (SearchCallbackData::Book { page: 1 }).to_string(),
        )],
        vec![InlineKeyboardButton::callback(
            "Автора",
            (SearchCallbackData::Authors { page: 1 }).to_string(),
        )],
        vec![InlineKeyboardButton::callback(
            "Серию",
            (SearchCallbackData::Sequences { page: 1 }).to_string(),
        )],
        vec![InlineKeyboardButton::callback(
            "Переводчика",
            (SearchCallbackData::Translators { page: 1 }).to_string(),
        )],
    ]);

    safe_send_message_with_reply(
        &bot,
        message.chat.id,
        message_text,
        ReplyParameters::new(message.id),
        Some(keyboard),
    )
    .await?;

    Ok(())
}

pub fn get_search_handler() -> crate::bots::BotHandler {
    dptree::entry()
        .branch(
            Update::filter_message()
                .filter(|message: Message| message.text().is_some())
                .endpoint(|message, bot| async move { message_handler(message, bot).await }),
        )
        .branch(
            Update::filter_callback_query()
                .chain(filter_callback_query::<SearchCallbackData>())
                .endpoint(
                    |cq: CallbackQuery,
                     callback_data: SearchCallbackData,
                     bot: CacheMe<Throttle<Bot>>| async move {
                        match callback_data {
                            SearchCallbackData::Book { .. } => {
                                generic_search_pagination_handler(
                                    cq,
                                    bot,
                                    callback_data,
                                    search_book,
                                )
                                .await
                            }
                            SearchCallbackData::Authors { .. } => {
                                generic_search_pagination_handler(
                                    cq,
                                    bot,
                                    callback_data,
                                    search_author,
                                )
                                .await
                            }
                            SearchCallbackData::Sequences { .. } => {
                                generic_search_pagination_handler(
                                    cq,
                                    bot,
                                    callback_data,
                                    search_sequence,
                                )
                                .await
                            }
                            SearchCallbackData::Translators { .. } => {
                                generic_search_pagination_handler(
                                    cq,
                                    bot,
                                    callback_data,
                                    search_translator,
                                )
                                .await
                            }
                        }
                    },
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::search_first_page;
    use crate::bots::approved_bot::services::book_library::types::{Empty, Page, SearchBook};
    use smallvec::smallvec;

    async fn fake_found(
        _query: String,
        _page: u32,
        _allowed_langs: smallvec::SmallVec<[compact_str::CompactString; 3]>,
    ) -> anyhow::Result<Option<Page<SearchBook, Empty>>> {
        Ok(Some(Page {
            items: vec![],
            pages: 2,
            parent_item: None,
        }))
    }

    async fn fake_zero_pages(
        _query: String,
        _page: u32,
        _allowed_langs: smallvec::SmallVec<[compact_str::CompactString; 3]>,
    ) -> anyhow::Result<Option<Page<SearchBook, Empty>>> {
        Ok(Some(Page {
            items: vec![],
            pages: 0,
            parent_item: None,
        }))
    }

    async fn fake_not_found(
        _query: String,
        _page: u32,
        _allowed_langs: smallvec::SmallVec<[compact_str::CompactString; 3]>,
    ) -> anyhow::Result<Option<Page<SearchBook, Empty>>> {
        Ok(None)
    }

    #[tokio::test]
    async fn returns_formatted_page_and_pages_on_success() {
        let result = search_first_page("q".to_string(), smallvec!["ru".into()], fake_found)
            .await
            .unwrap();
        let (_, pages) = result.expect("expected Some");
        assert_eq!(pages, 2);
    }

    #[tokio::test]
    async fn returns_none_on_zero_pages() {
        let result = search_first_page("q".to_string(), smallvec!["ru".into()], fake_zero_pages)
            .await
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn returns_none_when_search_fn_returns_none() {
        let result = search_first_page("q".to_string(), smallvec!["ru".into()], fake_not_found)
            .await
            .unwrap();
        assert!(result.is_none());
    }
}
