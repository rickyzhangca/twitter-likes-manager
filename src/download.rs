//! Media downloader: streams to `.part` files, retries with backoff, and
//! reports files that are gone for good so they are not retried every sync.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use futures::{StreamExt as _, TryStreamExt as _};
use tokio::io::AsyncWriteExt as _;

use crate::store::DownloadTarget;

const CONCURRENCY: usize = 4;
const MAX_ATTEMPTS: usize = 4;
const BACKOFF: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(15),
];
const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);

pub enum Outcome {
    /// Path relative to the data directory.
    Saved(String),
    Unavailable,
    Failed(String),
    Cancelled,
}

enum Attempt {
    Permanent,
    Retry(String, Option<Duration>),
}

pub fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .connect_timeout(Duration::from_secs(20))
        .build()?)
}

/// Downloads every target; `on_result` runs on the calling task, in completion order.
pub async fn download_all(
    client: &reqwest::Client,
    data_dir: &Path,
    targets: Vec<DownloadTarget>,
    cancel: Arc<AtomicBool>,
    mut on_result: impl FnMut(&DownloadTarget, Outcome),
) {
    let mut results = futures::stream::iter(targets)
        .map(|target| {
            let cancel = cancel.clone();
            async move {
                let outcome = download_with_retry(client, data_dir, &target, &cancel).await;
                (target, outcome)
            }
        })
        .buffer_unordered(CONCURRENCY);

    while let Some((target, outcome)) = results.next().await {
        on_result(&target, outcome);
    }
}

async fn download_with_retry(
    client: &reqwest::Client,
    data_dir: &Path,
    target: &DownloadTarget,
    cancel: &AtomicBool,
) -> Outcome {
    for attempt in 1..=MAX_ATTEMPTS {
        if cancel.load(Ordering::Relaxed) {
            return Outcome::Cancelled;
        }
        match download_once(client, data_dir, target).await {
            Ok(path) => return Outcome::Saved(path),
            Err(Attempt::Permanent) => return Outcome::Unavailable,
            Err(Attempt::Retry(message, retry_after)) => {
                if attempt == MAX_ATTEMPTS {
                    return Outcome::Failed(message);
                }
                let wait = retry_after.unwrap_or(BACKOFF[attempt - 1]);
                tokio::time::sleep(wait).await;
            }
        }
    }
    Outcome::Failed("exhausted retries".into())
}

async fn download_once(
    client: &reqwest::Client,
    data_dir: &Path,
    target: &DownloadTarget,
) -> Result<String, Attempt> {
    let response = client
        .get(&target.remote_url)
        .header("Accept", "image/*,video/*,*/*;q=0.8")
        .send()
        .await
        .map_err(|error| Attempt::Retry(error.to_string(), None))?;
    let status = response.status().as_u16();

    if status == 404 || status == 410 {
        return Err(Attempt::Permanent);
    }
    if status == 429 || status == 503 {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(|seconds| Duration::from_secs(seconds).min(MAX_RETRY_AFTER));
        return Err(Attempt::Retry(
            format!("Rate limited ({status})"),
            retry_after,
        ));
    }
    if !response.status().is_success() {
        return Err(Attempt::Retry(
            format!("Unexpected {status} response"),
            None,
        ));
    }

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let relative = format!(
        "media/{}{}",
        file_stem(&target.id),
        extension(&target.remote_url, content_type.as_deref())
    );
    let path = data_dir.join(&relative);
    let partial = PathBuf::from(format!("{}.part", path.display()));

    let write = async {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = tokio::fs::File::create(&partial).await?;
        let mut body = response.bytes_stream().map_err(std::io::Error::other);
        while let Some(chunk) = body.try_next().await? {
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&partial, &path).await?;
        Ok::<_, std::io::Error>(())
    };

    match write.await {
        Ok(()) => Ok(relative),
        Err(error) => {
            let _ = tokio::fs::remove_file(&partial).await;
            Err(Attempt::Retry(error.to_string(), None))
        }
    }
}

/// Where a target lives inside `media/`, without extension.
pub fn file_stem(target_id: &str) -> String {
    let sanitize = |value: &str| {
        value
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    match target_id.split_once(':') {
        Some(("avatar", id)) => format!("avatars/{}", sanitize(id)),
        Some(("poster", id)) => format!("posters/{}", sanitize(id)),
        Some(("card", id)) => format!("cards/{}", sanitize(id)),
        _ => sanitize(target_id),
    }
}

fn extension(url: &str, content_type: Option<&str>) -> String {
    let parsed = url::Url::parse(url).ok();
    if let Some(ext) = parsed
        .as_ref()
        .and_then(|url| {
            Path::new(url.path())
                .extension()
                .map(|ext| ext.to_string_lossy().to_lowercase())
        })
        .filter(|ext| (1..=4).contains(&ext.len()))
    {
        return format!(".{ext}");
    }
    // pbs card images: `.../card_img/123/abc?format=jpg&name=orig`
    if let Some(format) = parsed.as_ref().and_then(|url| {
        url.query_pairs()
            .find(|(key, _)| key == "format")
            .map(|(_, value)| value.into_owned())
    }) {
        return format!(".{format}");
    }
    match content_type.map(|value| value.split(';').next().unwrap_or("").trim()) {
        Some("image/jpeg") => ".jpg",
        Some("image/png") => ".png",
        Some("image/webp") => ".webp",
        Some("image/gif") => ".gif",
        Some("video/mp4") => ".mp4",
        _ => ".bin",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stems_and_extensions() {
        assert_eq!(file_stem("avatar:12"), "avatars/12");
        assert_eq!(file_stem("poster:3_99"), "posters/3_99");
        assert_eq!(file_stem("a.b"), "a_b");
        assert_eq!(
            extension("https://pbs.twimg.com/media/x.jpg?name=orig", None),
            ".jpg"
        );
        assert_eq!(
            extension(
                "https://pbs.twimg.com/card_img/1/x?format=png&name=orig",
                None
            ),
            ".png"
        );
        assert_eq!(
            extension("https://video.twimg.com/a/b", Some("video/mp4")),
            ".mp4"
        );
    }
}
