pub mod axum_server;
pub mod bot_manager_client;
pub mod closable_sender;
pub mod custom_error_handler;
pub mod error_classification;
pub mod internal;
pub mod utils;

use std::sync::LazyLock;
use teloxide::adaptors::throttle::Limits;
use teloxide::stop::{StopFlag, StopToken};
use tokio::task::JoinSet;
use tracing::log;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::watch;

use tokio::sync::Semaphore;
use tokio::time::{interval, sleep, Duration};

use teloxide::prelude::*;

use moka::future::Cache;

use crate::bots_manager::error_classification::is_expected_telegram_error;
use crate::config;

use self::axum_server::start_axum_server;
use self::bot_manager_client::get_bots;
pub use self::bot_manager_client::{BotCache, BotData};
use self::closable_sender::ClosableSender;
use self::internal::set_webhook;

pub static USER_ACTIVITY_CACHE: LazyLock<Cache<UserId, ()>> = LazyLock::new(|| {
    Cache::builder()
        .time_to_idle(Duration::from_secs(30 * 60))
        .max_capacity(4096)
        .build()
});

pub static CHAT_DONATION_NOTIFICATIONS_CACHE: LazyLock<Cache<ChatId, ()>> = LazyLock::new(|| {
    Cache::builder()
        .time_to_live(Duration::from_secs(24 * 60 * 60))
        .max_capacity(4096)
        .build()
});

pub static WEBHOOK_CHECK_ERRORS_COUNT: LazyLock<Cache<u32, u32>> = LazyLock::new(|| {
    Cache::builder()
        .max_capacity(10_000)
        .time_to_live(Duration::from_secs(60 * 60))
        .build()
});

type StopTokenWithSender = (
    StopToken,
    StopFlag,
    ClosableSender<Result<Update, std::convert::Infallible>>,
    Arc<tokio::task::JoinHandle<()>>,
);

pub static BOTS_ROUTES: LazyLock<Cache<String, StopTokenWithSender>> = LazyLock::new(|| {
    Cache::builder()
        .time_to_idle(Duration::from_secs(60 * 60))
        .eviction_listener(|token: Arc<String>, value: StopTokenWithSender, cause| {
            log::info!(
                "Stop Bot(token={}), cause={cause:?}!",
                crate::bots_manager::utils::mask_token(&token)
            );

            let (stop_token, _stop_flag, mut sender, _dispatcher_handle) = value;

            stop_token.stop();
            sender.close();
        })
        .build()
});

pub static BOTS_DATA: LazyLock<Cache<String, BotData>> = LazyLock::new(|| Cache::builder().build());
// Only protects local state transitions, never Telegram HTTP requests.
pub(super) static BOTS_STATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static BOTS_VERSIONS: LazyLock<Cache<String, u64>> = LazyLock::new(|| Cache::builder().build());
static NEXT_BOT_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static QUARANTINED: LazyLock<Cache<String, ()>> = LazyLock::new(|| {
    Cache::builder()
        .time_to_live(Duration::from_secs(300))
        .build()
});
pub static INITED_BOT_TOKENS: LazyLock<Cache<String, ()>> =
    LazyLock::new(|| Cache::builder().build());
pub static COMMANDS_SET_BOT_TOKENS: LazyLock<Cache<String, ()>> =
    LazyLock::new(|| Cache::builder().build());

async fn remove_bot_state(token: &str) {
    BOTS_DATA.invalidate(token).await;
    BOTS_VERSIONS.invalidate(token).await;
    INITED_BOT_TOKENS.invalidate(token).await;
    COMMANDS_SET_BOT_TOKENS.invalidate(token).await;
    QUARANTINED.invalidate(token).await;
    BOTS_ROUTES.remove(token).await;
}

async fn quarantine_bot(data: &BotData, version: u64) {
    let _guard = BOTS_STATE_LOCK.lock().await;
    if BOTS_VERSIONS.get(&data.token).await == Some(version) {
        log::warn!(
            "getMe returned HTTP 401 for Bot(id={}); quarantining for five minutes",
            data.id
        );
        QUARANTINED.insert(data.token.clone(), ()).await;
        INITED_BOT_TOKENS.invalidate(&data.token).await;
        BOTS_ROUTES.remove(&data.token).await;
    }
}

async fn publish_started_bot(token: String, version: u64, route: StopTokenWithSender) -> bool {
    let _guard = BOTS_STATE_LOCK.lock().await;
    if BOTS_DATA.contains_key(&token)
        && !QUARANTINED.contains_key(&token)
        && BOTS_VERSIONS.get(&token).await == Some(version)
    {
        BOTS_ROUTES.insert(token, route).await;
        true
    } else {
        let (stop_token, _, mut sender, _) = route;
        stop_token.stop();
        sender.close();
        false
    }
}

async fn record_webhook_check_success(bot_id: u32) {
    WEBHOOK_CHECK_ERRORS_COUNT.insert(bot_id, 0).await;
}

async fn record_webhook_check_failure(bot_id: u32) -> u32 {
    let error_count = WEBHOOK_CHECK_ERRORS_COUNT.get(&bot_id).await.unwrap_or(0) + 1;
    WEBHOOK_CHECK_ERRORS_COUNT.insert(bot_id, error_count).await;
    error_count
}

async fn webhook_check_breaker_tripped(bot_id: u32) -> bool {
    WEBHOOK_CHECK_ERRORS_COUNT.get(&bot_id).await.unwrap_or(0) >= 3
}

enum WebhookAction {
    NoAction,
    ReSet { url_mismatch: bool },
}

fn decide_webhook_action(
    webhook_info: &teloxide::types::WebhookInfo,
    expected: &reqwest::Url,
) -> WebhookAction {
    if webhook_info.url.as_ref() != Some(expected) {
        return WebhookAction::ReSet { url_mismatch: true };
    }
    if webhook_info.pending_update_count == 0 {
        return WebhookAction::NoAction;
    }

    if let Some(ref err_msg) = webhook_info.last_error_message {
        if is_expected_telegram_error(err_msg) {
            log::warn!("Webhook last error (expected): {err_msg}");
        } else {
            log::error!("Webhook last error: {err_msg}");
        }
        return WebhookAction::ReSet {
            url_mismatch: false,
        };
    }

    WebhookAction::NoAction
}

fn record_manager_fetch_failure() {
    metrics::counter!("bots_manager_fetch_failures_total").increment(1);
}

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

static CHECK_RUNNING: AtomicBool = AtomicBool::new(false);
static PENDING_CHECK_RUNNING: AtomicBool = AtomicBool::new(false);

async fn wait_for_handles(
    handles: Vec<Arc<tokio::task::JoinHandle<()>>>,
    timeout: Duration,
) -> usize {
    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        let remaining = handles.iter().filter(|h| !h.is_finished()).count();
        if remaining == 0 || tokio::time::Instant::now() >= deadline {
            return remaining;
        }
        sleep(Duration::from_millis(100)).await;
    }
}

pub struct BotsManager;

impl BotsManager {
    async fn check_bots_data(bots: &[BotData]) {
        let _guard = BOTS_STATE_LOCK.lock().await;
        let fresh_tokens: std::collections::HashSet<&str> = bots
            .iter()
            .map(|bot_data| bot_data.token.as_str())
            .collect();

        for bot_data in bots.iter() {
            // Token is the cache key, so a token change shows up as stale
            // below; a cache-mode change needs the route (dispatcher deps)
            // to be recreated.
            if BOTS_DATA.get(&bot_data.token).await.as_ref() != Some(bot_data) {
                remove_bot_state(&bot_data.token).await;
                BOTS_VERSIONS
                    .insert(
                        bot_data.token.clone(),
                        NEXT_BOT_VERSION.fetch_add(1, Ordering::Relaxed),
                    )
                    .await;
            }

            BOTS_DATA
                .insert(bot_data.token.clone(), bot_data.clone())
                .await;
        }

        let stale_tokens: Vec<String> = BOTS_DATA
            .iter()
            .filter(|(token, _)| !fresh_tokens.contains(token.as_str()))
            .map(|(token, _)| token.as_str().to_string())
            .collect();

        for token in stale_tokens {
            remove_bot_state(&token).await;
        }
    }

    async fn check_uninited(bots_data: &[BotData]) {
        let semaphore = Arc::new(Semaphore::const_new(5));
        let mut set_webhook_tasks = JoinSet::new();

        for bot_data in bots_data.iter() {
            if INITED_BOT_TOKENS.contains_key(&bot_data.token)
                || QUARANTINED.contains_key(&bot_data.token)
            {
                continue;
            }

            let bot_data: BotData = bot_data.clone();

            let semaphore = semaphore.clone();
            set_webhook_tasks.spawn(async move {
                let _permit = semaphore.acquire().await.unwrap();
                let version = {
                    let _guard = BOTS_STATE_LOCK.lock().await;
                    if BOTS_DATA.get(&bot_data.token).await.as_ref() != Some(&bot_data)
                        || QUARANTINED.contains_key(&bot_data.token)
                    {
                        return;
                    }
                    let Some(version) = BOTS_VERSIONS.get(&bot_data.token).await else {
                        return;
                    };
                    version
                };

                let webhook_status = set_webhook(&bot_data, version).await;

                if webhook_status {
                    let _guard = BOTS_STATE_LOCK.lock().await;
                    if BOTS_VERSIONS.get(&bot_data.token).await == Some(version)
                        && !QUARANTINED.contains_key(&bot_data.token)
                    {
                        INITED_BOT_TOKENS.insert(bot_data.token.clone(), ()).await;
                    }
                }

                drop(_permit);
            });
        }

        while let Some(res) = set_webhook_tasks.join_next().await {
            if let Err(join_err) = res {
                log::error!("set_webhook task panicked: {join_err:?}");
            }
        }
    }

    async fn check(only_bot_data: bool) {
        let bots_data = get_bots().await;

        let bots_data = match bots_data {
            Ok(v) => v,
            Err(err) => {
                log::error!("Failed to fetch bots from the manager API: {err:?}");
                record_manager_fetch_failure();
                return;
            }
        };

        let _ = BotsManager::check_bots_data(&bots_data).await;

        if !only_bot_data {
            let _ = BotsManager::check_uninited(&bots_data).await;
        }
    }

    pub async fn stop_all() {
        let handles: Vec<Arc<tokio::task::JoinHandle<()>>> = BOTS_ROUTES
            .iter()
            .map(|(_, (stop_token, _, sender, handle))| {
                stop_token.stop();
                // Dropping the last sender ends the update stream so the
                // dispatcher can finish without waiting for the timeout.
                let mut sender = sender.clone();
                sender.close();
                handle
            })
            .collect();

        BOTS_ROUTES.invalidate_all();
        BOTS_ROUTES.run_pending_tasks().await;

        let total = handles.len();
        let remaining = wait_for_handles(handles, SHUTDOWN_TIMEOUT).await;

        if remaining == 0 {
            log::info!("All {total} bot dispatcher(s) shut down cleanly");
        } else {
            log::warn!(
                "Timed out after {}s waiting for {remaining}/{total} bot dispatcher(s) to shut down",
                SHUTDOWN_TIMEOUT.as_secs()
            );
        }
    }

    pub async fn check_pending_updates() {
        for (token, bot_data) in BOTS_DATA.iter() {
            if QUARANTINED.contains_key(token.as_str())
                || webhook_check_breaker_tripped(bot_data.id).await
            {
                continue;
            }
            let Some(version) = BOTS_VERSIONS.get(token.as_str()).await else {
                continue;
            };

            let bot = internal::telegram_bot(token.as_str()).throttle(Limits::default());

            let result = bot.get_webhook_info().send().await;

            match result {
                Ok(webhook_info) => {
                    record_webhook_check_success(bot_data.id).await;

                    let expected = internal::expected_webhook_url(&token);
                    match decide_webhook_action(&webhook_info, &expected) {
                        WebhookAction::NoAction => continue,
                        WebhookAction::ReSet { url_mismatch } => {
                            if url_mismatch {
                                log::warn!(
                                    "Webhook URL differs for Bot(id={}); re-setting",
                                    bot_data.id
                                );
                            }

                            if BOTS_VERSIONS.get(token.as_str()).await == Some(version)
                                && !QUARANTINED.contains_key(token.as_str())
                                && !set_webhook(&bot_data, version).await
                            {
                                log::error!("Failed to re-set webhook for Bot(id={})", bot_data.id);
                            }
                        }
                    }
                }
                Err(err) => {
                    if matches!(
                        err,
                        teloxide::RequestError::Api(teloxide::ApiError::InvalidToken)
                    ) {
                        internal::confirm_invalid_token(&bot_data, version).await;
                        continue;
                    }
                    let error_message = err.to_string();

                    if is_expected_telegram_error(&error_message) {
                        log::warn!("Error getting webhook info (expected): {error_message}");
                    } else {
                        log::error!("Error getting webhook info: {error_message}");
                    }

                    record_webhook_check_failure(bot_data.id).await;
                }
            }
        }
    }

    async fn wait_for_telegram_api(shutdown_rx: &mut watch::Receiver<()>) -> bool {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("Failed to build HTTP client for readiness check");

        // Local Bot API roots commonly return 404. Only an explicitly
        // configured health endpoint is expected to return a success status.
        let readiness_url = config::CONFIG.telegram_readiness_url.as_ref();
        let url = readiness_url.unwrap_or(&config::CONFIG.telegram_bot_api);

        log::info!("Waiting for Telegram Bot API at {url} to become ready...");

        let mut attempt: u32 = 0;

        loop {
            let result = tokio::select! {
                _ = shutdown_rx.changed() => return false,
                r = client.get(url.clone()).send() => r.map_err(|err| err.without_url().to_string()).and_then(|response| {
                    if readiness_url.is_none() || response.status().is_success() { Ok(()) }
                    else { Err(format!("HTTP {}", response.status())) }
                }),
            };
            match result {
                Ok(_) => {
                    log::info!("Telegram Bot API is ready");
                    return true;
                }
                Err(err) => {
                    attempt = attempt.saturating_add(1);
                    let exp = (attempt - 1).min(10) as i32;
                    let delay = Duration::from_secs(2)
                        .mul_f64(1.5_f64.powi(exp))
                        .min(Duration::from_secs(30));

                    log::warn!(
                        "Telegram Bot API not ready yet (attempt {attempt}): {err}. \
                         Retrying in {}s...",
                        delay.as_secs(),
                    );

                    tokio::select! {
                        _ = shutdown_rx.changed() => return false,
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    }

    pub async fn start(mut shutdown_rx: watch::Receiver<()>) {
        if !BotsManager::wait_for_telegram_api(&mut shutdown_rx).await {
            log::info!("Shutdown requested while waiting for Telegram Bot API");
            return;
        }

        BotsManager::check(true).await;

        let server_handle = match start_axum_server(shutdown_rx.clone()).await {
            Ok(handle) => handle,
            Err(err) => {
                log::error!("Failed to start webhook server: {err}");
                std::process::exit(1);
            }
        };

        let mut tick_number: i32 = 0;
        let mut ticker = interval(Duration::from_secs(1));

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    BotsManager::stop_all().await;
                    return;
                }
                _ = ticker.tick() => {}
            }

            if server_handle.is_finished() {
                log::error!("Webhook server task exited unexpectedly; shutting down");
                std::process::exit(1);
            }

            if BotsManager::should_run_bots_data_check(tick_number)
                && !CHECK_RUNNING.swap(true, Ordering::AcqRel)
            {
                tokio::spawn(async {
                    BotsManager::check(false).await;
                    CHECK_RUNNING.store(false, Ordering::Release);
                });
            }

            if BotsManager::should_run_pending_updates_check(tick_number)
                && !PENDING_CHECK_RUNNING.swap(true, Ordering::AcqRel)
            {
                tokio::spawn(async {
                    BotsManager::check_pending_updates().await;
                    PENDING_CHECK_RUNNING.store(false, Ordering::Release);
                });
            }

            tick_number = (tick_number + 1) % 1800;
        }
    }

    fn should_run_bots_data_check(tick_number: i32) -> bool {
        tick_number % 30 == 0
    }

    fn should_run_pending_updates_check(tick_number: i32) -> bool {
        tick_number % 1800 == 600
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teloxide::stop::mk_stop_token;

    #[tokio::test]
    async fn invalidating_a_route_stops_its_token_and_closes_its_sender() {
        let (stop_token, stop_flag) = mk_stop_token();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Result<Update, std::convert::Infallible>>(1);
        let closable = ClosableSender::new(tx);
        let handle = Arc::new(tokio::spawn(async {}));

        let test_token = "test-route-invalidation-token".to_string();
        BOTS_ROUTES
            .insert(
                test_token.clone(),
                (stop_token, stop_flag.clone(), closable.clone(), handle),
            )
            .await;

        BOTS_ROUTES.invalidate(&test_token).await;
        BOTS_ROUTES.run_pending_tasks().await;

        assert!(stop_flag.is_stopped());
        assert!(closable.get().is_none());
    }

    fn fake_route() -> StopTokenWithSender {
        let (stop_token, stop_flag) = mk_stop_token();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Result<Update, std::convert::Infallible>>(1);
        let handle = Arc::new(tokio::spawn(async {}));
        (stop_token, stop_flag, ClosableSender::new(tx), handle)
    }

    #[tokio::test]
    async fn sync_upserts_changes_and_removes_bots_absent_from_the_fresh_list() {
        let kept_token = "sync-test-kept-token".to_string();
        let removed_token = "sync-test-removed-token".to_string();

        BOTS_DATA
            .insert(
                kept_token.clone(),
                BotData {
                    id: 101,
                    token: kept_token.clone(),
                    cache: BotCache::Cache,
                },
            )
            .await;
        BOTS_DATA
            .insert(
                removed_token.clone(),
                BotData {
                    id: 102,
                    token: removed_token.clone(),
                    cache: BotCache::Cache,
                },
            )
            .await;
        BOTS_ROUTES
            .insert(removed_token.clone(), fake_route())
            .await;

        let fresh = vec![BotData {
            id: 101,
            token: kept_token.clone(),
            cache: BotCache::NoCache,
        }];
        BotsManager::check_bots_data(&fresh).await;
        BOTS_DATA.run_pending_tasks().await;
        BOTS_ROUTES.run_pending_tasks().await;

        assert!(!BOTS_DATA.contains_key(&removed_token));
        assert!(!BOTS_ROUTES.contains_key(&removed_token));

        let kept = BOTS_DATA
            .get(&kept_token)
            .await
            .expect("kept bot should remain");
        assert_eq!(kept.cache, BotCache::NoCache);

        let old_version = BOTS_VERSIONS.get(&kept_token).await.unwrap();
        INITED_BOT_TOKENS.insert(kept_token.clone(), ()).await;
        let rotated = BotData {
            id: kept.id,
            token: "sync-test-rotated-token".to_string(),
            cache: kept.cache,
        };
        BotsManager::check_bots_data(std::slice::from_ref(&rotated)).await;
        assert!(!INITED_BOT_TOKENS.contains_key(&kept_token));
        assert!(!INITED_BOT_TOKENS.contains_key(&rotated.token));
        let stale_route = fake_route();
        let stale_flag = stale_route.1.clone();
        let stale_sender = stale_route.2.clone();
        assert!(!publish_started_bot(kept_token.clone(), old_version, stale_route).await);
        assert!(stale_flag.is_stopped());
        assert!(stale_sender.get().is_none());
        assert!(!BOTS_ROUTES.contains_key(&kept_token));

        // Removing then re-adding identical data must not revive an in-flight
        // startup from the previous generation (ABA).
        BotsManager::check_bots_data(&fresh).await;
        assert_ne!(BOTS_VERSIONS.get(&kept_token).await, Some(old_version));
        assert!(!publish_started_bot(kept_token, old_version, fake_route()).await);
    }

    #[tokio::test]
    async fn breaker_trips_after_three_failures_and_resets_on_success() {
        let bot_id = 900_001;

        assert!(!webhook_check_breaker_tripped(bot_id).await);

        record_webhook_check_failure(bot_id).await;
        record_webhook_check_failure(bot_id).await;
        assert!(!webhook_check_breaker_tripped(bot_id).await);

        record_webhook_check_failure(bot_id).await;
        assert!(webhook_check_breaker_tripped(bot_id).await);

        record_webhook_check_success(bot_id).await;
        assert!(!webhook_check_breaker_tripped(bot_id).await);
    }

    fn webhook_info(
        url: Option<&str>,
        pending: u32,
        last_error: Option<&str>,
    ) -> teloxide::types::WebhookInfo {
        teloxide::types::WebhookInfo {
            url: url.map(|u| reqwest::Url::parse(u).unwrap()),
            has_custom_certificate: false,
            pending_update_count: pending,
            ip_address: None,
            last_error_date: None,
            last_error_message: last_error.map(String::from),
            last_synchronization_error_date: None,
            max_connections: None,
            allowed_updates: None,
        }
    }

    #[test]
    fn no_action_when_no_pending_updates() {
        let info = webhook_info(Some("https://example.com/token/"), 0, Some("boom"));
        assert!(matches!(
            decide_webhook_action(&info, info.url.as_ref().unwrap()),
            WebhookAction::NoAction
        ));
    }

    #[test]
    fn reset_when_url_is_wrong_even_without_pending_updates() {
        let expected = reqwest::Url::parse("https://example.com/token/").unwrap();
        for url in [None, Some("https://example.com:8443/token/")] {
            let info = webhook_info(url, 0, None);
            assert!(matches!(
                decide_webhook_action(&info, &expected),
                WebhookAction::ReSet { url_mismatch: true }
            ));
        }
    }

    #[test]
    fn reset_when_last_error_present() {
        let info = webhook_info(Some("https://example.com/token/"), 5, Some("boom"));
        assert!(matches!(
            decide_webhook_action(&info, info.url.as_ref().unwrap()),
            WebhookAction::ReSet {
                url_mismatch: false
            }
        ));
    }

    #[test]
    fn no_action_when_pending_but_no_error_and_url_present() {
        let info = webhook_info(Some("https://example.com/token/"), 5, None);
        assert!(matches!(
            decide_webhook_action(&info, info.url.as_ref().unwrap()),
            WebhookAction::NoAction
        ));
    }

    #[test]
    fn manager_fetch_failure_increments_metric() {
        use metrics::{
            Counter, CounterFn, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString,
            Unit,
        };
        use std::sync::Mutex as StdMutex;

        #[derive(Default)]
        struct CountingRecorder {
            count: Arc<StdMutex<u64>>,
        }

        struct SharedCounter(Arc<StdMutex<u64>>);

        impl CounterFn for SharedCounter {
            fn increment(&self, value: u64) {
                *self.0.lock().unwrap() += value;
            }
            fn absolute(&self, value: u64) {
                *self.0.lock().unwrap() = value;
            }
        }

        impl Recorder for CountingRecorder {
            fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
            fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
            fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

            fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
                if key.name() == "bots_manager_fetch_failures_total" {
                    Counter::from_arc(Arc::new(SharedCounter(self.count.clone())))
                } else {
                    Counter::noop()
                }
            }

            fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
                Gauge::noop()
            }

            fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
                Histogram::noop()
            }
        }

        let recorder = CountingRecorder::default();
        let count = recorder.count.clone();

        metrics::with_local_recorder(&recorder, || {
            record_manager_fetch_failure();
            record_manager_fetch_failure();
        });

        assert_eq!(*count.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn drains_all_set_webhook_tasks_including_ones_that_panic() {
        let mut set: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
        set.spawn(async {});
        set.spawn(async { panic!("boom") });
        set.spawn(async {});

        let mut panicked = 0;
        while let Some(res) = set.join_next().await {
            if res.is_err() {
                panicked += 1;
            }
        }

        assert_eq!(panicked, 1);
    }

    #[test]
    fn bots_data_check_runs_every_30_ticks_starting_at_zero() {
        assert!(BotsManager::should_run_bots_data_check(0));
        assert!(!BotsManager::should_run_bots_data_check(1));
        assert!(BotsManager::should_run_bots_data_check(30));
        assert!(BotsManager::should_run_bots_data_check(60));
    }

    #[test]
    fn pending_updates_check_runs_once_per_1800_tick_cycle() {
        assert!(!BotsManager::should_run_pending_updates_check(0));
        assert!(BotsManager::should_run_pending_updates_check(600));
        assert!(!BotsManager::should_run_pending_updates_check(601));
        assert!(!BotsManager::should_run_pending_updates_check(1799));
    }

    #[tokio::test]
    async fn wait_for_handles_returns_zero_once_all_tasks_finish() {
        let handles = vec![
            Arc::new(tokio::spawn(async {})),
            Arc::new(tokio::spawn(async {})),
        ];

        let remaining = wait_for_handles(handles, Duration::from_secs(1)).await;
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn wait_for_handles_gives_up_after_timeout() {
        let handles = vec![Arc::new(tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }))];

        let remaining = wait_for_handles(handles, Duration::from_millis(200)).await;
        assert_eq!(remaining, 1);
    }
}
