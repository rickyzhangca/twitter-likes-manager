//! Drives the user's Google Chrome (persistent profile) over CDP, scrolls the
//! Likes timeline, and saves every Likes GraphQL response to JSON Lines.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use chromiumoxide::cdp::browser_protocol::network::{
    CookieParam, CookieSameSite, EventLoadingFinished, EventResponseReceived,
    GetResponseBodyParams, RequestId, TimeSinceEpoch,
};
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures::StreamExt as _;

use crate::parse::{self, CapturedResponse};

/// How many already-archived likes in a row mean an incremental sync has caught up.
const KNOWN_STREAK_TO_STOP: usize = 40;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const CHROME_PATH: &str = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

pub struct CaptureOptions {
    pub profile_dir: PathBuf,
    pub captures_dir: PathBuf,
    pub max_likes: Option<usize>,
    pub incremental: bool,
    pub known_ids: HashSet<String>,
    /// X handle this archive belongs to; a sync signed in as anyone else is refused.
    pub expected_account: Option<String>,
    /// `auth_token` cookie copied from a browser that is already signed in.
    pub auth_token: Option<String>,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Limit,
    CaughtUp,
    EndOfTimeline,
    Cancelled,
    Interrupted,
}

impl StopReason {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Limit => "reached the sync limit",
            Self::CaughtUp => "caught up with likes already archived",
            Self::EndOfTimeline => "reached the end of the Likes timeline",
            Self::Cancelled => "was cancelled",
            Self::Interrupted => "was interrupted",
        }
    }
}

pub struct CaptureResult {
    pub file: Option<PathBuf>,
    pub account: Option<String>,
    pub captured: usize,
    pub stop: StopReason,
    pub error: Option<String>,
}

#[derive(Default)]
struct Shared {
    file: Option<PathBuf>,
    responses: usize,
    ids: HashSet<String>,
    new: usize,
    known_streak: usize,
}

/// Chrome on the archive's own profile, driven over CDP.
pub(crate) struct Session {
    pub browser: Browser,
    handler: tokio::task::JoinHandle<()>,
}

impl Session {
    pub(crate) async fn launch(profile_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(profile_dir)?;
        let mut builder = BrowserConfig::builder()
            .with_head()
            .user_data_dir(profile_dir)
            .disable_default_args()
            .viewport(None)
            .window_size(1440, 960)
            .launch_timeout(Duration::from_secs(60))
            .request_timeout(Duration::from_secs(60))
            .args([
                // Cookies in the profile were encrypted with Chromium's mock keychain key.
                "--use-mock-keychain",
                "--disable-blink-features=AutomationControlled",
                "--no-first-run",
                "--no-default-browser-check",
            ]);
        if Path::new(CHROME_PATH).exists() {
            builder = builder.chrome_executable(CHROME_PATH);
        }
        let config = builder.build().map_err(|error| anyhow!(error))?;
        let (browser, mut handler) = Browser::launch(config).await.context(
            "Could not start Google Chrome (is it installed and closed for this profile?)",
        )?;
        let handler = tokio::spawn(async move { while handler.next().await.is_some() {} });
        Ok(Self { browser, handler })
    }

    pub(crate) async fn page(&self) -> Result<Page> {
        Ok(match self.browser.pages().await?.into_iter().next() {
            Some(page) => page,
            None => self.browser.new_page("about:blank").await?,
        })
    }

    pub(crate) async fn close(mut self) {
        let _ = self.browser.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), self.browser.wait()).await;
        self.handler.abort();
    }
}

/// Makes sure the page is signed in to X (applying a copied `auth_token` first,
/// else waiting for the user to sign in) and returns the account's handle.
/// `None` means the user cancelled while signing in.
pub(crate) async fn sign_in(
    page: &Page,
    auth_token: Option<&str>,
    cancel: &AtomicBool,
    progress: &impl Fn(String, usize),
) -> Result<Option<String>> {
    if let Some(token) = auth_token {
        progress("Applying the copied X login…".into(), 0);
        page.goto("https://x.com/robots.txt").await?;
        let expires = chrono::Utc::now().timestamp() as f64 + 365.0 * 24.0 * 3600.0;
        let cookie = CookieParam::builder()
            .name("auth_token")
            .value(token.trim())
            .domain(".x.com")
            .path("/")
            .secure(true)
            .http_only(true)
            .same_site(CookieSameSite::None)
            .expires(TimeSinceEpoch::new(expires))
            .build()
            .map_err(|error| anyhow!(error))?;
        page.set_cookie(cookie).await?;
    }

    progress("Checking the X session…".into(), 0);
    page.goto("https://x.com/home").await?;
    if !has_session(page).await {
        page.goto("https://x.com/login").await?;
        progress(
            "Sign in to X in the Chrome window. This continues on its own afterwards.".into(),
            0,
        );
        let deadline = Instant::now() + LOGIN_TIMEOUT;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if Instant::now() > deadline {
                return Err(anyhow!("Timed out waiting for X sign-in."));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            if has_session(page).await {
                break;
            }
        }
        page.goto("https://x.com/home").await?;
    }
    resolve_account(page).await.map(Some)
}

pub async fn capture_likes(
    options: CaptureOptions,
    progress: impl Fn(String, usize),
) -> Result<CaptureResult> {
    progress("Opening Chrome with the archive's X profile…".into(), 0);
    let session = Session::launch(&options.profile_dir).await?;
    let result = run(&session, &options, &progress).await;
    session.close().await;
    result
}

async fn run(
    session: &Session,
    options: &CaptureOptions,
    progress: &impl Fn(String, usize),
) -> Result<CaptureResult> {
    let page = session.page().await?;
    let Some(account) = sign_in(
        &page,
        options.auth_token.as_deref(),
        &options.cancel,
        progress,
    )
    .await?
    else {
        return Ok(empty_result(StopReason::Cancelled));
    };

    if let Some(expected) = &options.expected_account
        && !expected.eq_ignore_ascii_case(&account)
    {
        return Err(anyhow!(
            "Chrome for this profile is signed in as @{account}, but this archive belongs to @{expected}. \
             Sign out there and sign in as @{expected}, or create a separate profile."
        ));
    }
    progress(format!("Signed in as @{account}."), 0);
    let likes_url = format!("https://x.com/{account}/likes");
    let shared = Arc::new(Mutex::new(Shared::default()));
    let listener = tokio::spawn(listen(
        page.clone(),
        shared.clone(),
        options.captures_dir.clone(),
        options.known_ids.clone(),
    ));

    let scroll = scroll_timeline(&page, &likes_url, options, &shared, progress).await;
    // Let in-flight bodies land before closing the browser.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    listener.abort();

    let state = shared.lock().unwrap();
    let (stop, error) = match scroll {
        Ok(stop) => (stop, None),
        Err(error) if state.file.is_some() => (StopReason::Interrupted, Some(format!("{error:#}"))),
        Err(error) => return Err(error),
    };
    Ok(CaptureResult {
        account: Some(account),
        file: state.file.clone(),
        captured: state.ids.len(),
        stop,
        error,
    })
}

async fn scroll_timeline(
    page: &Page,
    likes_url: &str,
    options: &CaptureOptions,
    shared: &Mutex<Shared>,
    progress: &impl Fn(String, usize),
) -> Result<StopReason> {
    page.goto(likes_url).await?;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    progress("Capturing likes…".into(), 0);

    let max = options.max_likes.unwrap_or(usize::MAX);
    let mut idle_rounds = 0;
    let mut last = (0, 0);

    loop {
        let (responses, captured, new, streak) = {
            let state = shared.lock().unwrap();
            (
                state.responses,
                state.ids.len(),
                state.new,
                state.known_streak,
            )
        };

        if (responses, captured) != last {
            idle_rounds = 0;
            last = (responses, captured);
            let message = if options.incremental {
                format!("Captured {captured} likes ({new} new)…")
            } else {
                format!("Captured {captured} likes…")
            };
            progress(message, captured);
        } else if responses > 0 || idle_rounds > 0 {
            idle_rounds += 1;
        }

        if options.cancel.load(Ordering::Relaxed) {
            return Ok(StopReason::Cancelled);
        }
        if captured >= max {
            return Ok(StopReason::Limit);
        }
        if options.incremental && streak >= KNOWN_STREAK_TO_STOP {
            return Ok(StopReason::CaughtUp);
        }
        if idle_rounds >= 6 {
            return Ok(StopReason::EndOfTimeline);
        }

        page.evaluate(
            "(() => { const a = document.querySelectorAll('article[data-testid=\"tweet\"]');
                      a[a.length - 1]?.scrollIntoView({ block: 'end' });
                      window.scrollBy(0, 2400); })()",
        )
        .await
        .context("The Chrome window was closed")?;
        tokio::time::sleep(Duration::from_millis(2500)).await;
    }
}

async fn listen(
    page: Page,
    shared: Arc<Mutex<Shared>>,
    captures_dir: PathBuf,
    known: HashSet<String>,
) -> Result<()> {
    let mut responses = page.event_listener::<EventResponseReceived>().await?;
    let mut finished = page.event_listener::<EventLoadingFinished>().await?;
    let mut pending: HashMap<RequestId, (String, u16)> = HashMap::new();
    let captured_at = parse::now_iso();
    let mut seen_keys = HashSet::new();
    let mut writer: Option<std::fs::File> = None;

    loop {
        tokio::select! {
            Some(event) = responses.next() => {
                let response = &event.response;
                if parse::is_likes_timeline_url(&response.url) && response.mime_type.contains("json") {
                    pending.insert(event.request_id.clone(), (response.url.clone(), response.status as u16));
                }
            }
            Some(event) = finished.next() => {
                let Some((url, status)) = pending.remove(&event.request_id) else { continue };
                let body = match page.execute(GetResponseBodyParams::new(event.request_id.clone())).await {
                    Ok(body) if !body.base64_encoded => body.result.body.clone(),
                    Ok(_) => continue,
                    Err(error) => {
                        eprintln!("[capture] could not read {url}: {error}");
                        continue;
                    }
                };
                if !seen_keys.insert(format!("{url}::{status}::{}", body.len())) {
                    continue;
                }

                if writer.is_none() {
                    let dir = captures_dir.join(captured_at.replace(':', "-"));
                    std::fs::create_dir_all(&dir)?;
                    let path = dir.join("likes-responses.jsonl");
                    writer = Some(std::fs::OpenOptions::new().create(true).append(true).open(&path)?);
                    shared.lock().unwrap().file = Some(path);
                }
                // One response per line, flushed immediately: a crash loses at most this one.
                let line = serde_json::to_string(&CapturedResponse {
                    url,
                    status,
                    body: body.clone(),
                    captured_at: Some(captured_at.clone()),
                })?;
                if let Some(file) = writer.as_mut() {
                    writeln!(file, "{line}")?;
                    file.flush()?;
                }

                let mut state = shared.lock().unwrap();
                state.responses += 1;
                for id in parse::liked_tweet_ids(&body) {
                    if !state.ids.insert(id.clone()) {
                        continue;
                    }
                    if known.contains(&id) {
                        state.known_streak += 1;
                    } else {
                        state.known_streak = 0;
                        state.new += 1;
                    }
                }
            }
            else => break,
        }
    }
    Ok(())
}

pub(crate) async fn has_session(page: &Page) -> bool {
    page.get_cookies()
        .await
        .map(|cookies| cookies.iter().any(|cookie| cookie.name == "auth_token"))
        .unwrap_or(false)
}

/// Screen name of the signed-in account, from the profile link on x.com/home.
async fn resolve_account(page: &Page) -> Result<String> {
    for _ in 0..40 {
        let href: Option<String> = page
            .evaluate("document.querySelector('a[data-testid=\"AppTabBar_Profile_Link\"]')?.getAttribute('href') ?? null")
            .await
            .ok()
            .and_then(|result| result.into_value().ok());
        if let Some(handle) = href
            .as_deref()
            .and_then(|href| href.strip_prefix('/'))
            .filter(|h| !h.is_empty())
        {
            return Ok(handle.to_owned());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(anyhow!("Could not find your profile link on x.com/home."))
}

fn empty_result(stop: StopReason) -> CaptureResult {
    CaptureResult {
        account: None,
        file: None,
        captured: 0,
        stop,
        error: None,
    }
}
