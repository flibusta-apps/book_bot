use crate::bots::approved_bot::services::positive_env;
use futures::TryStreamExt;
use std::{sync::LazyLock, time::Duration};
use teloxide::{
    adaptors::{CacheMe, Throttle},
    prelude::*,
    types::{InputFile, MaybeInaccessibleMessage, MessageId},
};
use tokio::io::AsyncWriteExt;
use tracing::log;

use crate::{
    bots::{
        approved_bot::{
            modules::utils::telegram_utils::{
                safe_copy_message, safe_delete_message, safe_send_document, safe_send_message,
            },
            services::{
                book_cache::{
                    download_file, get_cached_message,
                    types::{CachedMessage, DownloadFile},
                },
                donation_notifications::send_donation_notification,
                rate_limit::CacheRateLimited,
            },
        },
        BotHandlerInternal,
    },
    bots_manager::BotCache,
};

use super::callback_data::DownloadQueryData;

async fn _send_cached(
    message: &MaybeInaccessibleMessage,
    bot: &CacheMe<Throttle<Bot>>,
    cached_message: CachedMessage,
) -> BotHandlerInternal {
    safe_copy_message(
        bot,
        ChatId(cached_message.chat_id),
        message.chat().id,
        MessageId(cached_message.message_id),
    )
    .await
}

pub async fn send_cached_message(
    message: MaybeInaccessibleMessage,
    bot: CacheMe<Throttle<Bot>>,
    download_data: DownloadQueryData,
    need_delete_message: bool,
    cache: BotCache,
    user_id: Option<u64>,
) -> BotHandlerInternal {
    'cached: {
        let result = get_cached_message(&download_data, cache, user_id).await;
        if let Err(err) = &result {
            if let Some(limit) = err.downcast_ref::<CacheRateLimited>() {
                notify_cache_rate_limit(&bot, &message, limit).await;
                return Ok(());
            }
        }
        if let Ok(v) = result {
            let cached = match v {
                Some(v) => v,
                None => break 'cached,
            };

            if _send_cached(&message, &bot, cached).await.is_ok() {
                if need_delete_message {
                    if let MaybeInaccessibleMessage::Regular(message) = &message {
                        let _ = safe_delete_message(&bot, message.chat.id, message.id).await;
                    }
                }

                match send_donation_notification(&bot, &message).await {
                    Ok(_) => (),
                    Err(err) => log::error!("{err:?}"),
                }

                return Ok(());
            }
        };
    }

    send_with_download_from_channel(message, bot, download_data, need_delete_message, user_id)
        .await?;

    Ok(())
}

pub(super) async fn send_downloaded_file(
    message: &MaybeInaccessibleMessage,
    bot: &CacheMe<Throttle<Bot>>,
    downloaded_data: DownloadFile,
    permit: tokio::sync::SemaphorePermit<'_>,
) -> BotHandlerInternal {
    let DownloadFile {
        response,
        filename,
        caption,
    } = downloaded_data;

    // Stream into a temp file (bounded by an overall deadline) and send it
    // via `InputFile::file`, so Throttle retries re-open the file instead of
    // depending on a one-shot stream or buffering the whole body in memory.
    let result = async {
        let temp = tempfile::NamedTempFile::new_in(temp_directory()?)?.into_temp_path();
        let path: &std::path::Path = temp.as_ref();
        tokio::time::timeout(
            FILE_DOWNLOAD_DEADLINE,
            save_response_to_file(response, path),
        )
        .await
        .map_err(|_| anyhow::anyhow!("file download deadline exceeded"))??;

        let document = InputFile::file(path.to_path_buf()).file_name(filename);
        safe_send_document(bot, message.chat().id, document, caption).await
    }
    .await;

    drop(permit);

    if let Err(err) = result {
        notify_user(
            bot,
            message,
            if err.downcast_ref::<FileTooLarge>().is_some() {
                "Файл слишком большой для отправки в Telegram. Выбери другой формат."
            } else {
                BOOK_SEND_FAILED
            },
        )
        .await;
        return Err(err);
    }

    if let Err(err) = send_donation_notification(bot, message).await {
        log::warn!("Donation notification failed after document delivery: {err:?}");
    }

    Ok(())
}

const BOOK_SEND_FAILED: &str =
    "Не удалось отправить файл, попробуй позже или выбери другой формат.";

const FILE_DOWNLOAD_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

async fn save_response_to_file(
    response: reqwest::Response,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    save_response_to_file_with_limit(response, path, max_file_bytes()).await
}

async fn save_response_to_file_with_limit(
    response: reqwest::Response,
    path: &std::path::Path,
    limit: u64,
) -> anyhow::Result<()> {
    if response.content_length().is_some_and(|size| size > limit) {
        return Err(FileTooLarge.into());
    }
    let mut written = 0u64;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .await?;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.try_next().await? {
        written = written
            .checked_add(chunk.len() as u64)
            .ok_or(FileTooLarge)?;
        if written > limit {
            return Err(FileTooLarge.into());
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(())
}

const BOOK_UNAVAILABLE_IN_FORMAT: &str =
    "Книга в этом формате сейчас недоступна. Попробуй другой формат.";
const BOOK_DOWNLOAD_FAILED: &str =
    "Не удалось скачать книгу, попробуй позже или выбери другой формат.";

/// Best-effort notice to the user; a failure here must not mask the original error.
async fn notify_user(bot: &CacheMe<Throttle<Bot>>, message: &MaybeInaccessibleMessage, text: &str) {
    if let Err(err) = safe_send_message(bot, message.chat().id, text, None).await {
        log::warn!("Failed to send download failure notice: {err:?}");
    }
}

async fn notify_cache_rate_limit(
    bot: &CacheMe<Throttle<Bot>>,
    message: &MaybeInaccessibleMessage,
    limit: &CacheRateLimited,
) {
    notify_user(
        bot,
        message,
        &format!(
            "Сервис скачивания перегружен. Попробуйте через {} сек.",
            limit.retry_after_secs
        ),
    )
    .await;
}

pub async fn send_with_download_from_channel(
    message: MaybeInaccessibleMessage,
    bot: CacheMe<Throttle<Bot>>,
    download_data: DownloadQueryData,
    need_delete_message: bool,
    user_id: Option<u64>,
) -> BotHandlerInternal {
    let permit = match acquire_download_permit().await {
        Ok(permit) => permit,
        Err(err) => {
            notify_user(&bot, &message, BOOK_DOWNLOAD_FAILED).await;
            return Err(err);
        }
    };
    let downloaded_file = match download_file(&download_data, user_id).await {
        Ok(Some(v)) => v,
        Ok(None) => {
            drop(permit);
            notify_user(&bot, &message, BOOK_UNAVAILABLE_IN_FORMAT).await;
            return Ok(());
        }
        Err(err) => {
            drop(permit);
            if let Some(limit) = err.downcast_ref::<CacheRateLimited>() {
                notify_cache_rate_limit(&bot, &message, limit).await;
                return Ok(());
            }
            notify_user(&bot, &message, BOOK_DOWNLOAD_FAILED).await;
            return Err(err);
        }
    };

    send_downloaded_file(&message, &bot, downloaded_file, permit).await?;

    if need_delete_message {
        if let MaybeInaccessibleMessage::Regular(message) = message {
            let _ = safe_delete_message(&bot, message.chat.id, message.id).await;
        };
    }

    Ok(())
}

pub async fn download_handler(
    message: MaybeInaccessibleMessage,
    bot: CacheMe<Throttle<Bot>>,
    cache: BotCache,
    download_data: DownloadQueryData,
    need_delete_message: bool,
    user_id: Option<u64>,
) -> BotHandlerInternal {
    match cache {
        BotCache::Original | BotCache::Cache => {
            send_cached_message(
                message,
                bot,
                download_data,
                need_delete_message,
                cache,
                user_id,
            )
            .await
        }
        BotCache::NoCache => {
            send_with_download_from_channel(
                message,
                bot,
                download_data,
                need_delete_message,
                user_id,
            )
            .await
        }
    }
}

// Local Bot API documentation specifies uploads up to 2000 MB, not 2 GiB.
fn max_file_bytes() -> u64 {
    positive_env("MAX_DOWNLOAD_FILE_BYTES", 2_000_000_000).min(2_000_000_000)
}

static DOWNLOAD_SEMAPHORE: LazyLock<tokio::sync::Semaphore> = LazyLock::new(|| {
    tokio::sync::Semaphore::new(positive_env("MAX_CONCURRENT_DOWNLOADS", 8).min(1024) as usize)
});

pub(super) async fn acquire_download_permit(
) -> anyhow::Result<tokio::sync::SemaphorePermit<'static>> {
    Ok(
        tokio::time::timeout(Duration::from_secs(30), DOWNLOAD_SEMAPHORE.acquire())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for a download permit"))??,
    )
}

#[derive(Debug)]
struct FileTooLarge;
impl std::fmt::Display for FileTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("file exceeds download byte limit")
    }
}
impl std::error::Error for FileTooLarge {}

const INSTANCE_PREFIX: &str = "book_bot_instance_";
const INSTANCE_LOCK: &str = "owner.lock";
const STALE_TEMP_AGE: Duration = Duration::from_secs(24 * 60 * 60);

struct InstanceDirectory {
    dir: tempfile::TempDir,
    _lock: std::fs::File,
}

fn clean_stale_dirs(root: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(INSTANCE_PREFIX)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || !entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age >= STALE_TEMP_AGE)
        {
            continue;
        }
        let path = entry.path();
        let Ok(lock) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.join(INSTANCE_LOCK))
        else {
            continue;
        };
        if lock.try_lock().is_ok() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn temp_directory() -> anyhow::Result<&'static std::path::Path> {
    static DIRECTORY: LazyLock<std::io::Result<InstanceDirectory>> = LazyLock::new(|| {
        let root = std::env::temp_dir().join("book_bot_downloads");
        std::fs::create_dir_all(&root)?;
        clean_stale_dirs(&root);
        let dir = tempfile::Builder::new()
            .prefix(INSTANCE_PREFIX)
            .tempdir_in(root)?;
        let lock = std::fs::File::create_new(dir.path().join(INSTANCE_LOCK))?;
        lock.try_lock().map_err(std::io::Error::from)?;
        Ok(InstanceDirectory { dir, _lock: lock })
    });
    DIRECTORY
        .as_ref()
        .map(|instance| instance.dir.path())
        .map_err(|err| anyhow::anyhow!("Cannot create download temp directory: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_cleanup_does_not_touch_locked_or_legacy_downloads() {
        let root = tempfile::tempdir().unwrap();
        for (name, locked) in [
            ("book_bot_instance_active", true),
            ("book_bot_instance_stale", false),
        ] {
            let path = root.path().join(name);
            std::fs::create_dir(&path).unwrap();
            let lock = std::fs::File::create_new(path.join(INSTANCE_LOCK)).unwrap();
            if locked {
                lock.try_lock().unwrap();
            }
            std::fs::File::open(&path)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new()
                        .set_modified(std::time::SystemTime::now() - STALE_TEMP_AGE * 2),
                )
                .unwrap();
            let legacy = root.path().join("book_bot_1_0.tmp");
            std::fs::write(&legacy, b"legacy").unwrap();
            clean_stale_dirs(root.path());
            assert_eq!(path.exists(), locked);
            assert!(legacy.exists());
        }
    }

    #[test]
    fn temp_guard_removes_file() {
        let temp = tempfile::NamedTempFile::new_in(temp_directory().unwrap()).unwrap();
        let path = temp.path().to_owned();
        drop(temp);
        assert!(!path.exists());
    }
    #[tokio::test]
    async fn oversized_stream_is_rejected_before_writing_excess_bytes() {
        let response =
            reqwest::Response::from(http::Response::builder().body(vec![0u8; 11]).unwrap());
        let temp = tempfile::NamedTempFile::new_in(temp_directory().unwrap()).unwrap();
        assert!(save_response_to_file_with_limit(response, temp.path(), 10)
            .await
            .unwrap_err()
            .is::<FileTooLarge>());
        // Known response lengths may reject before creating the file; unknown
        // lengths reject before writing the first over-budget chunk.
        assert_eq!(temp.as_file().metadata().unwrap().len(), 0);
    }
}
