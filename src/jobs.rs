//! Long-running work (sync, downloads, rebuild, export, import) on a worker
//! thread with its own database connection. The UI polls `JobStatus`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;

use crate::capture::{self, CaptureOptions, StopReason};
use crate::download::{self, Outcome};
use crate::parse;
use crate::store::Store;

#[derive(Debug, Clone)]
pub enum Job {
    Sync {
        incremental: bool,
        max_likes: Option<usize>,
        /// Copied `auth_token` cookie, for accounts that can't sign in again.
        auth_token: Option<String>,
    },
    /// Own profile, posts and following list, saved for rebuilding the account.
    BackupAccount {
        auth_token: Option<String>,
    },
    DownloadMissing,
    Rebuild,
    Export(PathBuf),
    ImportLikeJs(PathBuf),
}

impl Job {
    fn title(&self) -> &'static str {
        match self {
            Self::Sync { .. } => "Sync",
            Self::BackupAccount { .. } => "Account backup",
            Self::DownloadMissing => "Download",
            Self::Rebuild => "Rebuild",
            Self::Export(_) => "Export",
            Self::ImportLikeJs(_) => "Import",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct JobStatus {
    pub running: Option<&'static str>,
    pub message: String,
    pub captured: usize,
    pub downloads_done: usize,
    pub downloads_total: usize,
    pub downloads_failed: usize,
    /// Outcome of the last finished job: (success, message). Taken by the UI.
    pub finished: Option<(bool, String)>,
    /// Bumped whenever the archive contents change.
    pub archive_version: u64,
}

#[derive(Clone)]
pub struct Jobs {
    data_dir: PathBuf,
    status: Arc<Mutex<JobStatus>>,
    cancel: Arc<AtomicBool>,
}

impl Jobs {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            status: Arc::default(),
            cancel: Arc::default(),
        }
    }

    pub fn status(&self) -> JobStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn take_finished(&self) -> Option<(bool, String)> {
        self.status.lock().unwrap().finished.take()
    }

    pub fn is_running(&self) -> bool {
        self.status.lock().unwrap().running.is_some()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.update(|status| status.message = "Stopping…".into());
    }

    /// Returns false when another job is still running.
    pub fn start(&self, job: Job) -> bool {
        {
            let mut status = self.status.lock().unwrap();
            if status.running.is_some() {
                return false;
            }
            status.running = Some(job.title());
            status.message = "Starting…".into();
            status.captured = 0;
            status.downloads_done = 0;
            status.downloads_total = 0;
            status.downloads_failed = 0;
        }
        self.cancel.store(false, Ordering::Relaxed);

        let this = self.clone();
        std::thread::spawn(move || {
            let outcome = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|runtime| runtime.block_on(this.run(job)));
            let mut status = this.status.lock().unwrap();
            status.running = None;
            status.archive_version += 1;
            status.finished = Some(match outcome {
                Ok(message) => (true, message),
                Err(error) => (false, format!("{error:#}")),
            });
            status.message.clear();
        });
        true
    }

    fn update(&self, change: impl FnOnce(&mut JobStatus)) {
        change(&mut self.status.lock().unwrap());
    }

    fn bump(&self) {
        self.update(|status| status.archive_version += 1);
    }

    async fn run(&self, job: Job) -> Result<String> {
        let store = Store::open(&self.data_dir)?;
        match job {
            Job::Sync {
                incremental,
                max_likes,
                auth_token,
            } => self.sync(&store, incremental, max_likes, auth_token).await,
            Job::BackupAccount { auth_token } => {
                // Logged with the syncs so the outcome shows under "Recent runs".
                let log_id = store.begin_sync_log()?;
                let result = crate::backup::backup_account(
                    &self.data_dir,
                    store.account()?,
                    auth_token,
                    self.cancel.clone(),
                    |message| {
                        eprintln!("[backup] {message}");
                        self.update(|s| s.message = message)
                    },
                )
                .await
                .map(|outcome| {
                    let _ = std::process::Command::new("open").arg(&outcome.dir).spawn();
                    format!(
                        "Account backup: {} posts, {} following and {} media files ({} failed) in {}",
                        outcome.posts,
                        outcome.following,
                        outcome.media_saved,
                        outcome.media_failed,
                        outcome.dir.display()
                    )
                });
                let (status, message) = match &result {
                    Ok(message) => ("completed", message.clone()),
                    Err(error) => ("failed", format!("Account backup failed: {error:#}")),
                };
                store.finish_sync_log(log_id, status, &message, 0, 0)?;
                result.map_err(|error| anyhow::anyhow!("Account backup failed: {error:#}"))
            }
            Job::DownloadMissing => {
                let (saved, failed, gone) = self.download_missing(&store).await?;
                Ok(format!(
                    "Downloaded {saved} files ({failed} failed, {gone} no longer on X)."
                ))
            }
            Job::Rebuild => {
                let (captures, tweets) =
                    store.rebuild_from_captures(&|message| self.update(|s| s.message = message))?;
                Ok(format!(
                    "Rebuilt from {captures} captures ({tweets} tweets re-imported)."
                ))
            }
            Job::Export(parent) => {
                self.update(|s| s.message = "Writing export…".into());
                let dir = store.export_to(&parent)?;
                Ok(format!("Exported to {}", dir.display()))
            }
            Job::ImportLikeJs(path) => {
                let content = std::fs::read_to_string(&path)?;
                let (total, added) = store.import_x_archive_likes(&content)?;
                Ok(format!("Imported like.js: {added} new of {total} likes."))
            }
        }
    }

    async fn sync(
        &self,
        store: &Store,
        incremental: bool,
        max_likes: Option<usize>,
        auth_token: Option<String>,
    ) -> Result<String> {
        let log_id = store.begin_sync_log()?;
        let result = self
            .sync_inner(store, incremental, max_likes, auth_token)
            .await;
        let (status, message, seen, new) = match &result {
            Ok((message, seen, new)) => ("completed", message.clone(), *seen, *new),
            Err(error) => ("failed", format!("{error:#}"), 0, 0),
        };
        store.finish_sync_log(log_id, status, &message, seen, new)?;
        result.map(|(message, _, _)| message)
    }

    async fn sync_inner(
        &self,
        store: &Store,
        incremental: bool,
        max_likes: Option<usize>,
        auth_token: Option<String>,
    ) -> Result<(String, usize, usize)> {
        let capture = capture::capture_likes(
            CaptureOptions {
                profile_dir: self.data_dir.join("playwright-profile"),
                captures_dir: store.captures_dir(),
                max_likes,
                incremental,
                known_ids: store.known_like_ids()?,
                expected_account: store.account()?,
                auth_token,
                cancel: self.cancel.clone(),
            },
            |message, captured| {
                self.update(|status| {
                    status.message = message;
                    status.captured = captured;
                })
            },
        )
        .await?;

        let Some(file) = &capture.file else {
            if capture.stop == StopReason::Cancelled {
                return Ok(("Sync cancelled before anything was captured.".into(), 0, 0));
            }
            anyhow::bail!("No Likes responses were captured.");
        };

        self.update(|s| s.message = "Importing captured likes…".into());
        let parsed = parse::parse_capture_file(file, max_likes)?;

        if store.account()?.is_none() {
            // Older archives don't know their account. If none of what Chrome
            // captured is already archived, it is probably someone else's likes.
            let known = store.known_like_ids()?;
            let overlap = parsed
                .likes
                .iter()
                .filter(|like| known.contains(&like.tweet.id))
                .count();
            if !known.is_empty() && parsed.likes.len() >= 20 && overlap == 0 {
                // Don't leave it where "Rebuild from captures" would import it.
                if let Some(dir) = file.parent() {
                    let _ = std::fs::remove_dir_all(dir);
                }
                anyhow::bail!(
                    "None of the {} captured likes are in this archive, so Chrome is probably signed in to a \
                     different account (@{}). Nothing was imported. Create a separate profile for that account.",
                    parsed.likes.len(),
                    capture.account.as_deref().unwrap_or("?")
                );
            }
            if let Some(account) = &capture.account {
                store.set_account(account)?;
            }
        }
        let imported = store.import_capture(&parsed)?;
        self.bump();

        let mut message = format!(
            "Captured {} likes ({} new) and {}.",
            capture.captured,
            imported.new_likes,
            capture.stop.describe()
        );
        if let Some(error) = &capture.error {
            message.push_str(&format!(" ({error})"));
        }

        if !self.cancel.load(Ordering::Relaxed) {
            let (saved, failed, _) = self.download_missing(store).await?;
            if saved + failed > 0 {
                message.push_str(&format!(" Downloaded {saved} files"));
                message.push_str(&if failed > 0 {
                    format!(", {failed} failed.")
                } else {
                    ".".into()
                });
            }
        }

        Ok((message, imported.likes, imported.new_likes))
    }

    async fn download_missing(&self, store: &Store) -> Result<(usize, usize, usize)> {
        let targets = store.pending_downloads(usize::MAX >> 1)?;
        let total = targets.len();
        self.update(|status| {
            status.downloads_total = total;
            status.message = format!("Downloading {total} files…");
        });

        let client = download::client()?;
        let (mut saved, mut failed, mut gone) = (0, 0, 0);
        let mut write_error = None;

        download::download_all(
            &client,
            store.data_dir(),
            targets,
            self.cancel.clone(),
            |target, outcome| {
                let result = match outcome {
                    Outcome::Saved(path) => {
                        saved += 1;
                        store.mark_downloaded(target, &path)
                    }
                    Outcome::Unavailable => {
                        gone += 1;
                        store.mark_unavailable(target)
                    }
                    Outcome::Failed(message) => {
                        failed += 1;
                        eprintln!("[download] {} failed: {message}", target.remote_url);
                        Ok(())
                    }
                    Outcome::Cancelled => Ok(()),
                };
                if let Err(error) = result {
                    write_error.get_or_insert(error);
                }
                let done = saved + failed + gone;
                self.update(|status| {
                    status.downloads_done = done;
                    status.downloads_failed = failed;
                    status.message = format!("Downloaded {done} of {total} files…");
                    if done % 50 == 0 {
                        status.archive_version += 1;
                    }
                });
            },
        )
        .await;

        if let Some(error) = write_error {
            return Err(error);
        }
        Ok((saved, failed, gone))
    }
}
