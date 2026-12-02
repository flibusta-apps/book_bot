use super::custom_error_handler::CustomErrorHandler;
use super::error_classification::is_expected_telegram_error;
use teloxide::adaptors::throttle::{Limits, Settings};
use teloxide::adaptors::Throttle;
use teloxide::dispatching::Dispatcher;

use teloxide::payloads::SetWebhookSetters;
use teloxide::requests::{Request, Requester, RequesterExt};
use teloxide::stop::StopToken;
use teloxide::stop::{mk_stop_token, StopFlag};
use teloxide::types::{BotCommand, Update};
use teloxide::update_listeners::{StatefulListener, UpdateListener};
use teloxide::{dptree, Bot};

use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

use tracing::log;
use url::Url;

use std::convert::Infallible;
use std::sync::Arc;

use crate::bots_manager::{BOTS_STATE_LOCK, BOTS_VERSIONS, COMMANDS_SET_BOT_TOKENS};
use crate::config;

use super::closable_sender::ClosableSender;
use super::BotData;

pub const UPDATE_CHANNEL_CAPACITY: usize = 1024;

pub(super) fn telegram_bot(token: &str) -> Bot {
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        teloxide::net::default_reqwest_settings()
            .timeout(std::time::Duration::from_secs(
                config::CONFIG.telegram_request_timeout_secs,
            ))
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("Failed to build Telegram HTTP client")
    });
    Bot::with_client(token, CLIENT.clone()).set_api_url(config::CONFIG.telegram_bot_api.clone())
}

type UpdateSender = mpsc::Sender<Result<Update, std::convert::Infallible>>;

fn get_listener(
    ready: oneshot::Sender<()>,
) -> (
    StopToken,
    StopFlag,
    UpdateSender,
    impl UpdateListener<Err = Infallible>,
) {
    let (tx, rx): (UpdateSender, _) = mpsc::channel(UPDATE_CHANNEL_CAPACITY);

    let (stop_token, stop_flag) = mk_stop_token();

    let stream = ReceiverStream::new(rx);

    let listener = StatefulListener::new(
        (stream, stop_token.clone(), Some(ready)),
        listener_stream,
        |state: &mut (_, StopToken, _)| state.1.clone(),
    );

    (stop_token, stop_flag, tx, listener)
}

type ListenerState = (
    ReceiverStream<Result<Update, Infallible>>,
    StopToken,
    Option<oneshot::Sender<()>>,
);

fn listener_stream(state: &mut ListenerState) -> &mut ReceiverStream<Result<Update, Infallible>> {
    if let Some(ready) = state.2.take() {
        let _ = ready.send(());
    }
    &mut state.0
}

pub(super) async fn confirm_invalid_token(bot_data: &BotData, version: u64) {
    // teloxide maps both 404 and 401 to InvalidToken. Only an actual HTTP
    // 401 from a fresh getMe against the configured API justifies quarantine.
    let bot = telegram_bot(&bot_data.token);
    let mut url = bot.api_url();
    {
        let Ok(mut segments) = url.path_segments_mut() else {
            return;
        };
        segments
            .push(&format!("bot{}", bot_data.token))
            .push("GetMe");
    }
    let response = bot
        .client()
        .post(url.clone())
        .json(&serde_json::json!({}))
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await;
    if response.is_ok_and(|r| r.url() == &url && r.status() == reqwest::StatusCode::UNAUTHORIZED) {
        super::quarantine_bot(bot_data, version).await;
    } else {
        log::warn!(
            "Invalid token not confirmed by getMe for Bot(id={})",
            bot_data.id
        );
    }
}

pub(super) fn expected_webhook_url(token: &str) -> Url {
    let mut base =
        Url::parse(&config::CONFIG.webhook_base_url).expect("Can't parse webhook base URL");
    base.path_segments_mut()
        .expect("Can't build webhook URL")
        .pop_if_empty()
        .push(token)
        .push("");
    base
}

pub(super) async fn set_webhook(bot_data: &BotData, version: u64) -> bool {
    let max_retries = 3;
    log::info!("Set webhook Bot(id={})!", bot_data.id);

    let bot = telegram_bot(&bot_data.token);

    let url = expected_webhook_url(&bot_data.token);

    let mut attempt: u32 = 0;

    loop {
        match bot
            .set_webhook(url.clone())
            .secret_token(config::CONFIG.webhook_secret_token.clone())
            .await
        {
            Ok(_) => return true,
            Err(err) => {
                if let teloxide::RequestError::Api(ref api_err) = err {
                    if api_err == &teloxide::ApiError::InvalidToken {
                        confirm_invalid_token(bot_data, version).await;
                        return false;
                    }
                    // Non-retryable API error
                    let err_str = format!("{err}");
                    if is_expected_telegram_error(&err_str) {
                        log::warn!(
                            "Webhook set error (non-retryable, expected) for Bot(id={}): {err}",
                            bot_data.id
                        );
                    } else {
                        log::error!(
                            "Webhook set error (non-retryable) for Bot(id={}): {err}",
                            bot_data.id
                        );
                    }
                    return false;
                }

                attempt += 1;

                if attempt > max_retries {
                    let err_str = format!("{err}");
                    if is_expected_telegram_error(&err_str) {
                        log::warn!(
                            "Webhook set error for Bot(id={}) after {max_retries} retries (expected): {err}",
                            bot_data.id
                        );
                    } else {
                        log::error!(
                            "Webhook set error for Bot(id={}) after {max_retries} retries: {err}",
                            bot_data.id
                        );
                    }
                    return false;
                }

                let delay = std::time::Duration::from_secs(2) * 2u32.pow(attempt - 1);

                log::warn!(
                    "Webhook set error for Bot(id={}) attempt {attempt}/{max_retries}: {err}. \
                     Retrying in {}s...",
                    bot_data.id,
                    delay.as_secs(),
                );

                tokio::time::sleep(delay).await;
            }
        }
    }
}

pub(super) async fn start_bot(
    bot_data: &BotData,
    version: u64,
) -> Option<super::StopTokenWithSender> {
    // `check_slow_mode` makes Throttle look up the chat's slow mode delay on a
    // `RetryAfter` error. When slow mode is the cause (e.g. SLOWMODE_WAIT_899 in a
    // group), only that chat is delayed instead of freezing the whole bot for
    // every user.
    let bot = Throttle::spawn_with_settings(
        telegram_bot(&bot_data.token),
        Settings::default()
            .limits(Limits::default())
            .check_slow_mode(),
    )
    .cache_me();

    log::info!("Start Bot(id={})!", bot_data.id);

    // Dispatcher uses a clone of this exact CacheMe. Its getMe is therefore
    // already resolved before any update can be acknowledged by the route.
    match tokio::time::timeout(std::time::Duration::from_secs(5), bot.get_me().send()).await {
        Ok(Ok(_)) => {}
        Ok(Err(teloxide::RequestError::Api(teloxide::ApiError::InvalidToken))) => {
            confirm_invalid_token(bot_data, version).await;
            return None;
        }
        _ => {
            log::warn!("getMe failed during startup for Bot(id={})", bot_data.id);
            return None;
        }
    }

    let (handler, commands) = crate::bots::get_bot_handler();

    if !COMMANDS_SET_BOT_TOKENS.contains_key(&bot_data.token) {
        let bot = bot.clone();
        let token = bot_data.token.clone();
        tokio::spawn(async move {
            let set_command_result = match commands {
                Some(v) => bot.set_my_commands::<Vec<BotCommand>>(v).send().await,
                None => bot.delete_my_commands().send().await,
            };

            match set_command_result {
                Ok(_) => {
                    let _guard = BOTS_STATE_LOCK.lock().await;
                    if BOTS_VERSIONS.get(&token).await == Some(version) {
                        COMMANDS_SET_BOT_TOKENS.insert(token, ()).await;
                    }
                }
                Err(err) => log::error!("{err:?}"),
            }
        });
    }

    let mut dispatcher = Dispatcher::builder(bot.clone(), handler)
        .dependencies(dptree::deps![bot_data.cache])
        // Updates no handler wants (e.g. group chatter) are expected; drop them
        // quietly without logging their payload.
        .default_handler(|upd| async move {
            log::debug!("Ignored update id={}", upd.id.0);
        })
        .error_handler(CustomErrorHandler::with_custom_text("Handler error"))
        .build();

    let (ready_tx, ready_rx) = oneshot::channel();
    let (stop_token, stop_flag, tx, listener) = get_listener(ready_tx);

    let failure_stop_token = stop_token.clone();
    let bot_id = bot_data.id;
    let dispatcher_handle = Arc::new(tokio::spawn(async move {
        let result = dispatcher
            .try_dispatch_with_listener(
                listener,
                CustomErrorHandler::with_custom_text("An error from the update listener"),
            )
            .await;

        if let Err(err) = result {
            log::error!("Failed to start dispatcher for Bot(id={bot_id}): {err}");
            // Mark the route as stopped; the webhook handler drops stopped
            // routes and will try to start the bot again on the next update.
            failure_stop_token.stop();
        }
    }));

    // The listener exposes its stream only after dispatcher initialization.
    if !matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), ready_rx).await,
        Ok(Ok(()))
    ) {
        log::warn!("Dispatcher did not become ready for Bot(id={bot_id})");
        stop_token.stop();
        dispatcher_handle.abort();
        return None;
    }

    Some((
        stop_token,
        stop_flag,
        ClosableSender::new(tx),
        dispatcher_handle,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn commands_set_bot_tokens_tracks_membership() {
        let token = "commands-membership-test-token";
        assert!(!COMMANDS_SET_BOT_TOKENS.contains_key(token));

        COMMANDS_SET_BOT_TOKENS.insert(token.to_string(), ()).await;

        assert!(COMMANDS_SET_BOT_TOKENS.contains_key(token));
    }
}
