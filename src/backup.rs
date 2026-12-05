//! Account backup: the signed-in account's own profile, posts (with replies)
//! and following list, saved as raw responses plus files a person can use to
//! rebuild the account by hand (`following.csv`, `posts.md`, media).

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::network::{
    EventLoadingFinished, EventResponseReceived, GetResponseBodyParams, RequestId,
};
use futures::StreamExt as _;
use serde::Serialize;
use serde_json::Value;

use crate::capture::{self, Session};
use crate::parse::{self, CapturedResponse};

/// GraphQL operations worth keeping, by the section they belong to.
const OPERATIONS: [(&str, Section); 6] = [
    ("UserByScreenName", Section::Profile),
    ("UserTweets", Section::Posts),
    ("UserTweetsAndReplies", Section::Posts),
    // Names X uses since late 2026 for the Posts and Replies tabs.
    ("UserOriginalsTimeline", Section::Posts),
    ("UserRepliesTimeline", Section::Posts),
    ("Following", Section::Following),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Section {
    Profile,
    Posts,
    Following,
}

fn section_of(url: &str) -> Option<Section> {
    if !url.contains("/i/api/graphql/") {
        return None;
    }
    OPERATIONS
        .iter()
        .find(|(op, _)| url.contains(&format!("/{op}?")))
        .map(|(_, section)| *section)
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ProfileInfo {
    pub id: String,
    pub handle: String,
    pub name: String,
    pub bio: String,
    pub location: String,
    pub website: String,
    pub avatar_url: Option<String>,
    pub banner_url: Option<String>,
    pub joined: Option<String>,
    pub followers: i64,
    pub following: i64,
    pub posts: i64,
    pub protected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FollowedUser {
    pub id: String,
    pub handle: String,
    pub name: String,
    pub bio: String,
    pub followers: i64,
    pub protected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Post {
    pub id: String,
    pub url: String,
    pub created_at: Option<String>,
    /// "post", "reply", "quote" or "repost".
    pub kind: &'static str,
    pub text: String,
    pub in_reply_to: Option<String>,
    /// Quoted or reposted tweet.
    pub refers_to: Option<String>,
    pub likes: i64,
    pub media_urls: Vec<String>,
    /// Paths relative to the backup folder, filled after downloading.
    pub media_files: Vec<String>,
}

// ---- parsing ----------------------------------------------------------------

fn find_instructions(value: &Value) -> Option<&Vec<Value>> {
    match value {
        Value::Object(map) => {
            if let Some(Value::Array(instructions)) = map.get("instructions") {
                return Some(instructions);
            }
            map.values().find_map(find_instructions)
        }
        _ => None,
    }
}

/// Every `itemContent` in a timeline response, including pinned entries and
/// conversation modules.
fn item_contents(body: &str) -> Vec<Value> {
    let Ok(parsed) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(instructions) = find_instructions(&parsed["data"]) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for instruction in instructions {
        let entries = instruction["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .chain(
                instruction["entry"]
                    .is_object()
                    .then(|| instruction["entry"].clone()),
            );
        for entry in entries {
            let content = &entry["content"];
            if content["itemContent"].is_object() {
                items.push(content["itemContent"].clone());
            }
            for item in content["items"].as_array().into_iter().flatten() {
                if item["item"]["itemContent"].is_object() {
                    items.push(item["item"]["itemContent"].clone());
                }
            }
        }
    }
    items
}

fn user_object(result: &Value) -> Option<&Value> {
    let mut value = result;
    for _ in 0..4 {
        if value["__typename"].as_str() == Some("User") {
            return Some(value);
        }
        value = if value["result"].is_object() {
            &value["result"]
        } else {
            &value["user"]
        };
    }
    None
}

fn str_of<'a>(user: &'a Value, paths: &[&[&str]]) -> &'a str {
    paths
        .iter()
        .find_map(|path| {
            path.iter()
                .try_fold(user, |value, key| value.get(*key))
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
}

/// A count from `legacy`, or from where X has kept it since late 2026
/// (`relationship_counts`, `tweet_counts`).
fn int_of(user: &Value, key: &str) -> i64 {
    let moved = match key {
        "followers_count" => &user["relationship_counts"]["followers"],
        "friends_count" => &user["relationship_counts"]["following"],
        "statuses_count" => &user["tweet_counts"]["tweets"],
        _ => &Value::Null,
    };
    moved
        .as_i64()
        .or_else(|| user["legacy"][key].as_i64())
        .unwrap_or(0)
}

pub fn parse_profile(body: &str) -> Option<ProfileInfo> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let user = user_object(&parsed["data"]["user"]["result"])?;
    let legacy = &user["legacy"];
    let website = legacy["entities"]["url"]["urls"][0]["expanded_url"]
        .as_str()
        .or_else(|| legacy["url"].as_str())
        .unwrap_or_default();
    Some(ProfileInfo {
        id: user["rest_id"].as_str()?.to_owned(),
        handle: str_of(
            user,
            &[&["core", "screen_name"], &["legacy", "screen_name"]],
        )
        .to_owned(),
        name: str_of(user, &[&["core", "name"], &["legacy", "name"]]).to_owned(),
        bio: parse::decode_html_entities(str_of(
            user,
            &[&["profile_bio", "description"], &["legacy", "description"]],
        )),
        location: str_of(user, &[&["location", "location"], &["legacy", "location"]]).to_owned(),
        website: website.to_owned(),
        avatar_url: Some(str_of(
            user,
            &[
                &["avatar", "image_url"],
                &["legacy", "profile_image_url_https"],
            ],
        ))
        .filter(|url| !url.is_empty())
        .map(|url| url.replace("_normal.", "_400x400.")),
        banner_url: legacy["profile_banner_url"]
            .as_str()
            .map(|url| format!("{url}/1500x500")),
        joined: Some(str_of(
            user,
            &[&["core", "created_at"], &["legacy", "created_at"]],
        ))
        .filter(|date| !date.is_empty())
        .map(str::to_owned),
        followers: int_of(user, "followers_count"),
        following: int_of(user, "friends_count"),
        posts: int_of(user, "statuses_count"),
        protected: user["privacy"]["protected"]
            .as_bool()
            .or_else(|| legacy["protected"].as_bool())
            .unwrap_or(false),
    })
}

pub fn parse_following(bodies: &[&str]) -> Vec<FollowedUser> {
    let mut seen = HashSet::new();
    let mut users = Vec::new();
    for body in bodies {
        for item in item_contents(body) {
            let Some(user) = user_object(&item["user_results"]["result"]) else {
                continue;
            };
            let Some(id) = user["rest_id"].as_str() else {
                continue;
            };
            if !seen.insert(id.to_owned()) {
                continue;
            }
            users.push(FollowedUser {
                id: id.to_owned(),
                handle: str_of(
                    user,
                    &[&["core", "screen_name"], &["legacy", "screen_name"]],
                )
                .to_owned(),
                name: str_of(user, &[&["core", "name"], &["legacy", "name"]]).to_owned(),
                bio: parse::decode_html_entities(str_of(
                    user,
                    &[&["profile_bio", "description"], &["legacy", "description"]],
                )),
                followers: int_of(user, "followers_count"),
                protected: user["privacy"]["protected"]
                    .as_bool()
                    .or_else(|| user["legacy"]["protected"].as_bool())
                    .unwrap_or(false),
            });
        }
    }
    users
}

fn tweet_object(result: &Value) -> Option<&Value> {
    let mut value = result;
    for _ in 0..4 {
        if value["__typename"].as_str() == Some("Tweet") {
            return Some(value);
        }
        value = if value["tweet"].is_object() {
            &value["tweet"]
        } else {
            &value["result"]
        };
    }
    None
}

/// The account's own posts, newest first. Others' tweets that appear as reply
/// context are skipped; reposts are kept as pointers to the original.
pub fn parse_posts(bodies: &[&str], account_id: &str) -> Vec<Post> {
    let mut seen = HashSet::new();
    let mut posts = Vec::new();
    for body in bodies {
        for item in item_contents(body) {
            let result = &item["tweet_results"]["result"];
            let Some(raw) = tweet_object(result) else {
                continue;
            };
            let Some(tweet) = parse::parse_tweet_result(raw, 0) else {
                continue;
            };
            if tweet.author_id != account_id || !seen.insert(tweet.id.clone()) {
                continue;
            }
            let reposted = tweet_object(&raw["legacy"]["retweeted_status_result"]["result"])
                .and_then(|original| parse::parse_tweet_result(original, 0));
            let post = match reposted {
                Some(original) => Post {
                    id: tweet.id,
                    url: tweet.url,
                    created_at: tweet.created_at,
                    kind: "repost",
                    text: String::new(),
                    in_reply_to: None,
                    refers_to: Some(original.url),
                    likes: 0,
                    media_urls: Vec::new(),
                    media_files: Vec::new(),
                },
                None => Post {
                    kind: if tweet.in_reply_to_status_id.is_some() {
                        "reply"
                    } else if tweet.quoted_tweet.is_some() {
                        "quote"
                    } else {
                        "post"
                    },
                    in_reply_to: tweet.in_reply_to_status_id.as_ref().map(|id| {
                        let user = tweet.in_reply_to_username.as_deref().unwrap_or("i/web");
                        format!("https://x.com/{user}/status/{id}")
                    }),
                    refers_to: tweet.quoted_tweet.as_ref().map(|quoted| quoted.url.clone()),
                    likes: tweet.like_count,
                    media_urls: tweet.media.iter().map(|m| m.remote_url.clone()).collect(),
                    media_files: Vec::new(),
                    id: tweet.id,
                    url: tweet.url,
                    created_at: tweet.created_at,
                    text: tweet.text,
                },
            };
            posts.push(post);
        }
    }
    posts.sort_by(|a, b| b.id.len().cmp(&a.id.len()).then(b.id.cmp(&a.id)));
    posts
}

// ---- output -----------------------------------------------------------------

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

pub fn following_csv(users: &[FollowedUser]) -> String {
    let mut out = String::from("handle,name,profile_url,user_id,followers,protected,bio\n");
    for user in users {
        let row = [
            format!("@{}", user.handle),
            user.name.clone(),
            format!("https://x.com/{}", user.handle),
            user.id.clone(),
            user.followers.to_string(),
            user.protected.to_string(),
            user.bio.replace(['\n', '\r'], " "),
        ];
        out.push_str(
            &row.iter()
                .map(|f| csv_field(f))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push('\n');
    }
    out
}

pub fn posts_markdown(profile: Option<&ProfileInfo>, posts: &[Post]) -> String {
    let mut out = String::new();
    if let Some(p) = profile {
        out.push_str(&format!("# {} (@{})\n\n", p.name, p.handle));
        for (label, value) in [
            ("Bio", p.bio.as_str()),
            ("Location", p.location.as_str()),
            ("Website", p.website.as_str()),
        ] {
            if !value.is_empty() {
                out.push_str(&format!("- **{label}:** {}\n", value.replace('\n', " ")));
            }
        }
        out.push_str(&format!(
            "- {} posts · {} following · {} followers\n\n",
            p.posts, p.following, p.followers
        ));
    }
    out.push_str(&format!("{} posts saved\n\n", posts.len()));
    for post in posts {
        let date = post
            .created_at
            .as_deref()
            .unwrap_or("")
            .get(..10)
            .unwrap_or("");
        out.push_str(&format!(
            "---\n\n**{date}** · {} · <{}>\n\n",
            post.kind, post.url
        ));
        if let Some(reply) = &post.in_reply_to {
            out.push_str(&format!("> Replying to <{reply}>\n\n"));
        }
        if !post.text.is_empty() {
            out.push_str(&post.text);
            out.push_str("\n\n");
        }
        if let Some(target) = &post.refers_to {
            let label = if post.kind == "repost" {
                "Reposted"
            } else {
                "Quoting"
            };
            out.push_str(&format!("{label}: <{target}>\n\n"));
        }
        for file in &post.media_files {
            if file.ends_with(".mp4") {
                out.push_str(&format!("[video]({file})\n\n"));
            } else {
                out.push_str(&format!("![]({file})\n\n"));
            }
        }
    }
    out
}

// ---- capture ----------------------------------------------------------------

#[derive(Default)]
struct Captured {
    bodies: Vec<(Section, String)>,
    counts: HashMap<Section, usize>,
    raw: Option<std::fs::File>,
}

pub struct BackupOutcome {
    pub dir: PathBuf,
    pub posts: usize,
    pub following: usize,
    pub media_saved: usize,
    pub media_failed: usize,
}

pub async fn backup_account(
    data_dir: &Path,
    expected_account: Option<String>,
    auth_token: Option<String>,
    cancel: Arc<AtomicBool>,
    progress: impl Fn(String),
) -> Result<BackupOutcome> {
    // The folder exists from the start and raw responses are appended as they
    // arrive, so a failed or interrupted backup still leaves what it got.
    let stamp = parse::now_iso().replace(':', "-");
    let dir = data_dir.join("account-backup").join(&stamp);
    std::fs::create_dir_all(dir.join("media"))?;
    let raw = std::fs::File::create(dir.join("raw-responses.jsonl"))?;

    progress("Opening Chrome with the archive's X profile…".into());
    let session = Session::launch(&data_dir.join("playwright-profile")).await?;
    let captured = Arc::new(Mutex::new(Captured {
        raw: Some(raw),
        ..Captured::default()
    }));
    let result = run(
        &session,
        expected_account,
        auth_token,
        &cancel,
        &captured,
        &progress,
    )
    .await;
    // Let in-flight bodies land before closing the browser.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    session.close().await;
    let account = result?;

    progress("Writing the backup…".into());
    let captured = std::mem::take(&mut *captured.lock().unwrap());
    let bodies = |section: Section| -> Vec<&str> {
        captured
            .bodies
            .iter()
            .filter(|(s, _)| *s == section)
            .map(|(_, body)| body.as_str())
            .collect()
    };

    let profile = bodies(Section::Profile)
        .into_iter()
        .filter_map(parse_profile)
        .find(|p| p.handle.eq_ignore_ascii_case(&account));
    let account_id = profile.as_ref().map(|p| p.id.clone()).unwrap_or_default();
    let following = parse_following(&bodies(Section::Following));
    let mut posts = if account_id.is_empty() {
        Vec::new()
    } else {
        parse_posts(&bodies(Section::Posts), &account_id)
    };

    // Media: avatar, banner, then every photo/video in the posts.
    let client = crate::download::client()?;
    let (mut saved, mut failed) = (0, 0);
    if let Some(p) = &profile {
        for (url, name) in [(&p.avatar_url, "avatar"), (&p.banner_url, "banner")] {
            if let Some(url) = url {
                match fetch(
                    &client,
                    url,
                    &dir.join(format!("{name}{}", extension(url, "jpg"))),
                )
                .await
                {
                    Ok(()) => saved += 1,
                    Err(_) => failed += 1,
                }
            }
        }
    }
    let total: usize = posts.iter().map(|p| p.media_urls.len()).sum();
    let mut done = 0;
    for post in &mut posts {
        for (index, url) in post.media_urls.clone().iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            done += 1;
            progress(format!("Downloading media {done} of {total}…"));
            let name = format!("media/{}_{index}{}", post.id, extension(url, "jpg"));
            match fetch(&client, url, &dir.join(&name)).await {
                Ok(()) => {
                    saved += 1;
                    post.media_files.push(name);
                }
                Err(error) => {
                    eprintln!("[backup] {url}: {error:#}");
                    failed += 1;
                }
            }
        }
    }

    std::fs::write(dir.join("following.csv"), following_csv(&following))?;
    std::fs::write(
        dir.join("following.json"),
        serde_json::to_vec_pretty(&following)?,
    )?;
    std::fs::write(dir.join("posts.json"), serde_json::to_vec_pretty(&posts)?)?;
    std::fs::write(
        dir.join("posts.md"),
        posts_markdown(profile.as_ref(), &posts),
    )?;
    std::fs::write(
        dir.join("profile.json"),
        serde_json::to_vec_pretty(&profile)?,
    )?;

    if profile.is_none() {
        return Err(anyhow!(
            "Saved {} following and raw responses to {}, but X never returned the profile, so posts \
             could not be picked out. Try again.",
            following.len(),
            dir.display()
        ));
    }

    Ok(BackupOutcome {
        dir,
        posts: posts.len(),
        following: following.len(),
        media_saved: saved,
        media_failed: failed,
    })
}

async fn run(
    session: &Session,
    expected_account: Option<String>,
    auth_token: Option<String>,
    cancel: &AtomicBool,
    captured: &Arc<Mutex<Captured>>,
    progress: &impl Fn(String),
) -> Result<String> {
    let page = session.page().await?;
    let report = |message: String, _: usize| progress(message);
    let Some(account) = capture::sign_in(&page, auth_token.as_deref(), cancel, &report).await?
    else {
        return Err(anyhow!("Backup cancelled."));
    };
    if let Some(expected) = &expected_account
        && !expected.eq_ignore_ascii_case(&account)
    {
        return Err(anyhow!(
            "Chrome for this profile is signed in as @{account}, but this archive belongs to @{expected}."
        ));
    }

    let listener = tokio::spawn(listen(page.clone(), captured.clone()));
    let result = async {
        progress(format!("Backing up @{account}: profile…"));
        // The Posts tab (originals and reposts) and the Replies tab are
        // separate timelines; the profile itself loads with the first.
        scroll(
            &page,
            &format!("https://x.com/{account}"),
            Section::Posts,
            "posts",
            cancel,
            captured,
            progress,
        )
        .await?;
        scroll(
            &page,
            &format!("https://x.com/{account}/with_replies"),
            Section::Posts,
            "replies",
            cancel,
            captured,
            progress,
        )
        .await?;
        scroll(
            &page,
            &format!("https://x.com/{account}/following"),
            Section::Following,
            "following",
            cancel,
            captured,
            progress,
        )
        .await
    }
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    listener.abort();
    result.map(|()| account)
}

async fn scroll(
    page: &Page,
    url: &str,
    section: Section,
    label: &str,
    cancel: &AtomicBool,
    captured: &Mutex<Captured>,
    progress: &impl Fn(String),
) -> Result<()> {
    page.goto(url).await?;
    tokio::time::sleep(Duration::from_millis(3000)).await;
    let mut last = usize::MAX;
    let mut idle = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("Backup cancelled."));
        }
        let count = captured
            .lock()
            .unwrap()
            .counts
            .get(&section)
            .copied()
            .unwrap_or(0);
        if count == last {
            idle += 1;
            if idle >= 10 {
                return Ok(());
            }
        } else {
            idle = 0;
            last = count;
            progress(format!("Backing up {label}: {count} pages loaded…"));
        }
        // X only asks for the next page when the list's end scrolls into
        // view; once it sits at the bottom a stalled load never retries, so
        // back up a little first whenever nothing new arrived.
        if idle > 0 {
            page.evaluate("window.scrollBy(0, -1600)")
                .await
                .context("The Chrome window was closed")?;
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        page.evaluate(
            "(() => { const a = document.querySelectorAll('[data-testid=\"cellInnerDiv\"]');
                      a[a.length - 1]?.scrollIntoView({ block: 'end' });
                      window.scrollBy(0, 2400); })()",
        )
        .await
        .context("The Chrome window was closed")?;
        tokio::time::sleep(Duration::from_millis(2500)).await;
    }
}

async fn listen(page: Page, captured: Arc<Mutex<Captured>>) -> Result<()> {
    let mut responses = page.event_listener::<EventResponseReceived>().await?;
    let mut finished = page.event_listener::<EventLoadingFinished>().await?;
    let mut pending: HashMap<RequestId, (Section, String)> = HashMap::new();
    loop {
        tokio::select! {
            Some(event) = responses.next() => {
                if let Some(section) = section_of(&event.response.url)
                    && event.response.mime_type.contains("json")
                {
                    pending.insert(event.request_id.clone(), (section, event.response.url.clone()));
                }
            }
            Some(event) = finished.next() => {
                let Some((section, url)) = pending.remove(&event.request_id) else { continue };
                let Ok(body) = page.execute(GetResponseBodyParams::new(event.request_id.clone())).await else {
                    continue;
                };
                if body.base64_encoded {
                    continue;
                }
                let mut state = captured.lock().unwrap();
                if let Some(raw) = state.raw.as_mut() {
                    let line = serde_json::to_string(&CapturedResponse {
                        url,
                        status: 200,
                        body: body.result.body.clone(),
                        captured_at: Some(parse::now_iso()),
                    })?;
                    writeln!(raw, "{line}")?;
                    raw.flush()?;
                }
                state.bodies.push((section, body.result.body.clone()));
                *state.counts.entry(section).or_default() += 1;
            }
            else => break,
        }
    }
    Ok(())
}

fn extension(url: &str, fallback: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let from_path = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| ext.len() <= 4 && ext.chars().all(|c| c.is_ascii_alphanumeric()));
    let from_query = url
        .split_once("format=")
        .map(|(_, rest)| rest.split('&').next().unwrap_or("").to_owned())
        .filter(|ext| !ext.is_empty());
    format!(
        ".{}",
        from_path
            .or(from_query)
            .unwrap_or_else(|| fallback.to_owned())
    )
}

async fn fetch(client: &reqwest::Client, url: &str, path: &Path) -> Result<()> {
    let mut last_error = anyhow!("no attempt");
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(2 * attempt)).await;
        }
        match client
            .get(url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
        {
            Ok(response) => match response.bytes().await {
                Ok(bytes) => {
                    std::fs::write(path, &bytes)?;
                    return Ok(());
                }
                Err(error) => last_error = error.into(),
            },
            Err(error) => last_error = error.into(),
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(id: &str, handle: &str) -> Value {
        json!({ "__typename": "User", "rest_id": id,
                "core": { "screen_name": handle, "name": format!("{handle} name") },
                "legacy": { "description": "hi, \"there\"", "followers_count": 5 } })
    }

    fn tweet(id: &str, author: &Value, extra: Value) -> Value {
        let mut legacy = json!({ "full_text": format!("text {id}"), "created_at": "Mon Jan 01 10:00:00 +0000 2024",
                                 "favorite_count": 2 });
        for (k, v) in extra.as_object().unwrap() {
            legacy[k] = v.clone();
        }
        json!({ "__typename": "Tweet", "rest_id": id,
                "core": { "user_results": { "result": author } }, "legacy": legacy })
    }

    fn timeline(items: Vec<Value>) -> String {
        let entries: Vec<Value> = items
            .into_iter()
            .map(|content| json!({ "entryId": "x", "content": { "itemContent": content } }))
            .collect();
        json!({ "data": { "user": { "result": { "timeline": { "timeline": {
            "instructions": [ { "type": "TimelineAddEntries", "entries": entries } ] } } } } } })
        .to_string()
    }

    #[test]
    fn following_and_csv() {
        let body = timeline(vec![
            json!({ "user_results": { "result": user("1", "alice") } }),
            json!({ "user_results": { "result": user("2", "bob") } }),
            json!({ "user_results": { "result": user("1", "alice") } }),
        ]);
        let users = parse_following(&[&body]);
        assert_eq!(users.len(), 2);
        let csv = following_csv(&users);
        assert!(
            csv.contains("@alice,alice name,https://x.com/alice,1,5,false,\"hi, \"\"there\"\"\"")
        );
    }

    #[test]
    fn own_posts_only_with_kinds() {
        let me = user("10", "me");
        let other = user("20", "other");
        let original = tweet("100", &other, json!({}));
        let pinned =
            json!({ "data": { "user": { "result": { "timeline": { "timeline": { "instructions": [
            { "type": "TimelinePinEntry", "entry": { "content": { "itemContent": {
                "tweet_results": { "result": tweet("200", &me, json!({})) } } } } } ] } } } } } })
            .to_string();
        let body = timeline(vec![
            json!({ "tweet_results": { "result": tweet("300", &me,
                json!({ "in_reply_to_status_id_str": "100", "in_reply_to_screen_name": "other" })) } }),
            json!({ "tweet_results": { "result": original.clone() } }),
            json!({ "tweet_results": { "result": tweet("400", &me,
                json!({ "retweeted_status_result": { "result": original } })) } }),
        ]);
        let posts = parse_posts(&[&pinned, &body], "10");
        let kinds: Vec<_> = posts.iter().map(|p| (p.id.as_str(), p.kind)).collect();
        assert_eq!(
            kinds,
            [("400", "repost"), ("300", "reply"), ("200", "post")]
        );
        assert_eq!(
            posts[0].refers_to.as_deref(),
            Some("https://x.com/other/status/100")
        );
        assert_eq!(
            posts[1].in_reply_to.as_deref(),
            Some("https://x.com/other/status/100")
        );
    }

    #[test]
    fn counts_from_new_fields() {
        let mut me = user("10", "me");
        me["relationship_counts"] = json!({ "followers": 3, "following": 1465 });
        me["tweet_counts"] = json!({ "tweets": 180, "media_tweets": 131 });
        assert_eq!(int_of(&me, "followers_count"), 3);
        assert_eq!(int_of(&me, "friends_count"), 1465);
        assert_eq!(int_of(&me, "statuses_count"), 180);
        assert_eq!(int_of(&user("1", "old"), "followers_count"), 5);
        assert!(section_of("https://x.com/i/api/graphql/x/UserOriginalsTimeline?v=1").is_some());
        assert!(section_of("https://x.com/i/api/graphql/x/UserRepliesTimeline?v=1").is_some());
    }

    #[test]
    fn profile_fields() {
        let mut me = user("10", "me");
        me["legacy"]["profile_banner_url"] = json!("https://pbs.twimg.com/profile_banners/10/1");
        me["avatar"] =
            json!({ "image_url": "https://pbs.twimg.com/profile_images/1/a_normal.jpg" });
        let body = json!({ "data": { "user": { "result": me } } }).to_string();
        let profile = parse_profile(&body).unwrap();
        assert_eq!(profile.handle, "me");
        assert_eq!(
            profile.avatar_url.as_deref(),
            Some("https://pbs.twimg.com/profile_images/1/a_400x400.jpg")
        );
        assert_eq!(
            extension(
                "https://pbs.twimg.com/media/abc?format=png&name=orig",
                "jpg"
            ),
            ".png"
        );
        assert_eq!(
            extension("https://video.twimg.com/x/vid/1.mp4?tag=12", "jpg"),
            ".mp4"
        );
    }
}
