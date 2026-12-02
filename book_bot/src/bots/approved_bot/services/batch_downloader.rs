use compact_str::CompactString as SmartString;
use smallvec::SmallVec;

use serde::{Deserialize, Serialize};

use crate::{
    bots::approved_bot::services::{build_url, check_response, HTTP_CLIENT},
    config,
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskObjectType {
    Sequence,
    Author,
    Translator,
}

#[derive(Deserialize, PartialEq, Clone)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    InProgress,
    Archiving,
    Complete,
    Failed,
}

#[derive(Serialize)]
pub struct CreateTaskData {
    pub object_id: u32,
    pub object_type: TaskObjectType,
    pub file_format: String,
    pub allowed_langs: SmallVec<[SmartString; 3]>,
    /// When `true`, archive members have transliterated (GOST 7.79B) names.
    /// Set to `false` to keep Cyrillic names. Mirrors the cache server's
    /// `?normalized=` parameter.
    pub normalized: bool,
}

#[derive(Deserialize, Clone)]
pub struct Task {
    pub id: String,
    pub status: TaskStatus,
    pub status_description: String,
    pub error_message: Option<String>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    pub result_filename: Option<String>,
    pub content_size: Option<u64>,
}

impl Task {
    pub fn is_rate_limited(&self) -> bool {
        match self.error_code.as_deref() {
            Some(code) => code == "rate_limited",
            None => self
                .error_message
                .as_deref()
                .is_some_and(|msg| msg.to_ascii_lowercase().contains("rate limit")),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Temporary error checking archive status: {0}")]
pub struct TaskStatusUnavailable(#[source] reqwest::Error);

const DEFAULT_QUEUE_FULL_RETRY_SECS: u64 = 30;

/// batch-downloader's task queue is full (`503` + `Retry-After`).
#[derive(Debug)]
pub struct QueueFull {
    pub retry_after_secs: u64,
}

impl std::fmt::Display for QueueFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "batch-downloader queue is full, retry after {} s",
            self.retry_after_secs
        )
    }
}

impl std::error::Error for QueueFull {}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> u64 {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_QUEUE_FULL_RETRY_SECS)
}

pub async fn create_task(data: CreateTaskData, user_id: Option<u64>) -> anyhow::Result<Task> {
    let url = build_url(&config::CONFIG.batch_downloader_url, ["api", ""])?;

    let mut request = HTTP_CLIENT
        .post(url)
        .json(&data)
        .header("Authorization", &config::CONFIG.batch_downloader_api_key);

    if let Some(uid) = user_id {
        request = request.header("X-User-Id", uid.to_string());
    }

    let response = request.send().await?;

    if response.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE {
        let retry_after_secs = parse_retry_after(response.headers());
        return Err(QueueFull { retry_after_secs }.into());
    }

    check_response(response, &[])
        .await?
        .ok_or_else(|| anyhow::anyhow!("batch-downloader service returned an empty response"))
}

pub async fn get_task(task_id: &str) -> anyhow::Result<Task> {
    let url = build_url(
        &config::CONFIG.batch_downloader_url,
        ["api", "check_archive", task_id],
    )?;

    let response = HTTP_CLIENT
        .get(url)
        .header("Authorization", &config::CONFIG.batch_downloader_api_key)
        .send()
        .await
        .map_err(TaskStatusUnavailable)?;

    if response.status().is_server_error() {
        return Err(TaskStatusUnavailable(response.error_for_status().unwrap_err()).into());
    }

    let task = response.error_for_status()?.json().await.map_err(|err| {
        if err.is_body() || err.is_timeout() {
            TaskStatusUnavailable(err).into()
        } else {
            anyhow::Error::from(err)
        }
    })?;
    Ok(task)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_error_code_but_accepts_legacy_error_messages() {
        let mut task: Task = serde_json::from_str(r#"{"id":"1","status":"failed","status_description":"error","error_message":"Rate limit reached"}"#).unwrap();
        assert!(task.is_rate_limited());
        assert_eq!(task.retry_after_secs, None);
        task.error_code = Some("other".into());
        assert!(!task.is_rate_limited());
        task.error_code = Some("rate_limited".into());
        task.error_message = None;
        assert!(task.is_rate_limited());
    }
}
