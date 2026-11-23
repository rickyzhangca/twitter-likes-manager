//! Parses X GraphQL "Likes" timeline responses into archive records.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Photo,
    Video,
    Gif,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Video => "video",
            Self::Gif => "gif",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "video" => Self::Video,
            "gif" => Self::Gif,
            _ => Self::Photo,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Card {
    Link {
        url: Option<String>,
        title: Option<String>,
        description: Option<String>,
        domain: Option<String>,
        #[serde(rename = "imageUrl")]
        image_url: Option<String>,
    },
    Poll {
        choices: Vec<PollChoice>,
        #[serde(rename = "endsAt")]
        ends_at: Option<String>,
        #[serde(rename = "isFinal")]
        is_final: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PollChoice {
    pub label: String,
    pub count: i64,
}

#[derive(Debug, Clone)]
pub struct ParsedMedia {
    pub id: String,
    pub kind: MediaKind,
    pub remote_url: String,
    pub poster_url: Option<String>,
    pub position: i64,
}

#[derive(Debug, Clone)]
pub struct ParsedTweet {
    pub id: String,
    pub author_id: String,
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub url: String,
    pub text: String,
    pub created_at: Option<String>,
    pub protected: bool,
    pub like_count: i64,
    pub reply_count: i64,
    pub in_reply_to_status_id: Option<String>,
    pub in_reply_to_username: Option<String>,
    pub card: Option<Card>,
    pub media: Vec<ParsedMedia>,
    pub quoted_tweet: Option<Box<ParsedTweet>>,
    /// Language X detected (`legacy.lang`), e.g. "zh", "en", "und".
    pub lang: Option<String>,
    pub raw_json: String,
}

#[derive(Debug, Clone)]
pub struct ParsedLike {
    pub tweet: ParsedTweet,
    /// Zero-padded Likes timeline sortIndex. Comparable within a capture and
    /// across captures because every capture starts at the top of the timeline.
    pub like_sort_index: Option<String>,
}

#[derive(Debug)]
pub struct ParsedCapture {
    pub captured_at: String,
    pub likes: Vec<ParsedLike>,
}

/// One captured HTTP response, as stored per line in `likes-responses.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedResponse {
    pub url: String,
    #[serde(default)]
    pub status: u16,
    pub body: String,
    #[serde(default, rename = "capturedAt")]
    pub captured_at: Option<String>,
}

#[derive(Deserialize)]
struct LegacyArtifact {
    #[serde(rename = "capturedAt")]
    captured_at: String,
    responses: Vec<CapturedResponse>,
}

pub fn is_likes_timeline_url(url: &str) -> bool {
    url.contains("/i/api/graphql/") && url.contains("/Likes?")
}

/// Reads a capture file: JSON Lines (current) or one JSON document (older captures).
pub fn read_capture(path: &Path) -> Result<(String, Vec<CapturedResponse>)> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("reading capture {}", path.display()))?;

    if path.extension().is_some_and(|ext| ext == "jsonl") {
        // A crash can leave a truncated last line; skip anything unparsable.
        let responses: Vec<CapturedResponse> = content
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let captured_at = responses
            .first()
            .and_then(|response| response.captured_at.clone())
            .unwrap_or_else(now_iso);
        return Ok((captured_at, responses));
    }

    let artifact: LegacyArtifact = serde_json::from_str(&content)
        .with_context(|| format!("parsing capture {}", path.display()))?;
    Ok((artifact.captured_at, artifact.responses))
}

pub fn parse_capture_file(path: &Path, max_likes: Option<usize>) -> Result<ParsedCapture> {
    let (captured_at, responses) = read_capture(path)?;
    Ok(parse_likes_responses(&responses, captured_at, max_likes))
}

pub fn parse_likes_responses(
    responses: &[CapturedResponse],
    captured_at: String,
    max_likes: Option<usize>,
) -> ParsedCapture {
    let limit = max_likes.unwrap_or(usize::MAX);
    let mut likes = Vec::new();
    let mut seen = HashSet::new();

    for response in responses.iter().filter(|r| is_likes_timeline_url(&r.url)) {
        for entry in timeline_entries(&response.body) {
            if likes.len() >= limit {
                break;
            }

            let Some(tweet) = parse_tweet_result(
                &entry["content"]["itemContent"]["tweet_results"]["result"],
                0,
            ) else {
                continue;
            };

            if !seen.insert(tweet.id.clone()) {
                continue;
            }

            likes.push(ParsedLike {
                like_sort_index: entry["sortIndex"].as_str().and_then(normalize_sort_index),
                tweet,
            });
        }
    }

    ParsedCapture { captured_at, likes }
}

/// Liked tweet ids in timeline order for one Likes response body.
pub fn liked_tweet_ids(body: &str) -> Vec<String> {
    timeline_entries(body)
        .iter()
        .filter_map(|entry| entry["entryId"].as_str())
        .filter_map(|entry_id| entry_id.strip_prefix("tweet-"))
        .map(str::to_owned)
        .collect()
}

fn timeline_entries(body: &str) -> Vec<Value> {
    let Ok(parsed) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };

    parsed["data"]["user"]["result"]["timeline"]["timeline"]["instructions"]
        .as_array()
        .map(|instructions| {
            instructions
                .iter()
                .filter_map(|instruction| instruction["entries"].as_array())
                .flatten()
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Parses a raw GraphQL tweet result, as captured or as stored in `raw_json`.
pub fn parse_tweet_result(result: &Value, depth: usize) -> Option<ParsedTweet> {
    let tweet = unwrap_typed(result, "Tweet", "tweet")?;
    let id = tweet["rest_id"].as_str()?.to_owned();
    let legacy = &tweet["legacy"];

    if !legacy.is_object() {
        return None;
    }

    let user = unwrap_typed(&tweet["core"]["user_results"]["result"], "User", "user")?;
    let author_id = user["rest_id"].as_str()?.to_owned();
    let username = user["core"]["screen_name"]
        .as_str()
        .or_else(|| user["legacy"]["screen_name"].as_str())?
        .to_owned();
    let display_name = user["core"]["name"]
        .as_str()
        .or_else(|| user["legacy"]["name"].as_str())
        .unwrap_or(&username)
        .to_owned();
    let avatar_url = user["avatar"]["image_url"]
        .as_str()
        .or_else(|| user["legacy"]["profile_image_url_https"].as_str())
        .map(upgrade_avatar_url);
    let protected = user["privacy"]["protected"]
        .as_bool()
        .or_else(|| user["legacy"]["protected"].as_bool())
        .unwrap_or(false);

    let quoted_tweet = if depth == 0 {
        parse_tweet_result(&tweet["quoted_status_result"]["result"], depth + 1).map(Box::new)
    } else {
        None
    };
    let quoted_id = quoted_tweet
        .as_ref()
        .map(|quoted| quoted.id.clone())
        .or_else(|| legacy["quoted_status_id_str"].as_str().map(str::to_owned));

    Some(ParsedTweet {
        url: format!("https://x.com/{username}/status/{id}"),
        text: build_text(tweet, quoted_id.as_deref()),
        created_at: legacy["created_at"].as_str().and_then(parse_twitter_date),
        like_count: legacy["favorite_count"].as_i64().unwrap_or(0),
        reply_count: legacy["reply_count"].as_i64().unwrap_or(0),
        in_reply_to_status_id: legacy["in_reply_to_status_id_str"]
            .as_str()
            .map(str::to_owned),
        in_reply_to_username: legacy["in_reply_to_screen_name"]
            .as_str()
            .map(str::to_owned),
        card: parse_card(tweet),
        media: extract_media(legacy, &id),
        lang: legacy["lang"].as_str().map(str::to_owned),
        raw_json: tweet.to_string(),
        id,
        author_id,
        username,
        display_name,
        avatar_url,
        protected,
        quoted_tweet,
    })
}

/// Follows `TweetWithVisibilityResults`-style wrappers down to the typed object.
fn unwrap_typed<'a>(value: &'a Value, typename: &str, inner_key: &str) -> Option<&'a Value> {
    if !value.is_object() {
        return None;
    }

    if value["__typename"].as_str() == Some(typename) {
        return Some(value);
    }

    if value[inner_key].is_object() {
        return unwrap_typed(&value[inner_key], typename, inner_key);
    }

    if value["result"].is_object() {
        return unwrap_typed(&value["result"], typename, inner_key);
    }

    // Stored raw JSON of very old rows may lack __typename.
    if value["__typename"].is_null() && value["rest_id"].is_string() && value["legacy"].is_object()
    {
        return Some(value);
    }

    None
}

fn build_text(tweet: &Value, quoted_id: Option<&str>) -> String {
    let note = &tweet["note_tweet"]["note_tweet_results"]["result"];
    let note_text = note["text"]
        .as_str()
        .or_else(|| note["richtext"]["plain_text"].as_str())
        .filter(|text| !text.trim().is_empty());
    let legacy = &tweet["legacy"];
    let mut text = note_text
        .or_else(|| legacy["full_text"].as_str())
        .unwrap_or_default()
        .to_owned();

    // Media links point back at the tweet itself; X hides them.
    for media in media_items(legacy) {
        if let Some(short_url) = media["url"].as_str() {
            text = text.replace(short_url, "");
        }
    }

    let status_re = status_id_regex();
    let url_entities = note_text
        .and(note["entity_set"]["urls"].as_array())
        .into_iter()
        .flatten()
        .chain(legacy["entities"]["urls"].as_array().into_iter().flatten());

    for entity in url_entities {
        let Some(short_url) = entity["url"].as_str() else {
            continue;
        };
        let expanded = entity["expanded_url"].as_str().unwrap_or(short_url);
        let points_at_quote = quoted_id.is_some_and(|quoted_id| {
            status_re
                .captures(expanded)
                .and_then(|captures| captures.get(1))
                .is_some_and(|m| m.as_str() == quoted_id)
        });
        text = text.replace(short_url, if points_at_quote { "" } else { expanded });
    }

    decode_html_entities(&text).trim().to_owned()
}

fn status_id_regex() -> Regex {
    Regex::new(r"/status(?:es)?/(\d+)").expect("valid regex")
}

pub fn decode_html_entities(text: &str) -> String {
    let re = Regex::new(r"(?i)&(#x[0-9a-f]+|#\d+|[a-z]+);").expect("valid regex");
    re.replace_all(text, |captures: &regex::Captures| {
        let entity = &captures[1];
        let decoded = if let Some(hex) = entity
            .strip_prefix("#x")
            .or_else(|| entity.strip_prefix("#X"))
        {
            u32::from_str_radix(hex, 16)
                .ok()
                .and_then(char::from_u32)
                .map(String::from)
        } else if let Some(dec) = entity.strip_prefix('#') {
            dec.parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .map(String::from)
        } else {
            match entity.to_ascii_lowercase().as_str() {
                "amp" => Some("&".into()),
                "lt" => Some("<".into()),
                "gt" => Some(">".into()),
                "quot" => Some("\"".into()),
                "apos" => Some("'".into()),
                "nbsp" => Some("\u{a0}".into()),
                _ => None,
            }
        };
        decoded.unwrap_or_else(|| captures[0].to_owned())
    })
    .into_owned()
}

fn parse_card(tweet: &Value) -> Option<Card> {
    let legacy = &tweet["card"]["legacy"];
    let name = legacy["name"].as_str()?;
    let bindings: Vec<(&str, &Value)> = legacy["binding_values"]
        .as_array()?
        .iter()
        .filter_map(|binding| Some((binding["key"].as_str()?, &binding["value"])))
        .collect();
    let get = |key: &str| bindings.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    let string_value = |key: &str| {
        get(key)
            .and_then(|value| value["string_value"].as_str())
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    };

    if Regex::new(r"^poll\dchoice")
        .expect("valid regex")
        .is_match(name)
    {
        let choices: Vec<PollChoice> = (1..=4)
            .filter_map(|index| {
                Some(PollChoice {
                    label: string_value(&format!("choice{index}_label"))?,
                    count: string_value(&format!("choice{index}_count"))
                        .and_then(|count| count.parse().ok())
                        .unwrap_or(0),
                })
            })
            .collect();

        return (!choices.is_empty()).then(|| Card::Poll {
            choices,
            ends_at: string_value("end_datetime_utc"),
            is_final: get("counts_are_final").and_then(|v| v["boolean_value"].as_bool())
                == Some(true),
        });
    }

    if name == "unified_card" {
        return None;
    }

    let short_url = string_value("card_url");
    let expanded_url = short_url.as_ref().and_then(|short| {
        tweet["legacy"]["entities"]["urls"]
            .as_array()?
            .iter()
            .find(|entity| entity["url"].as_str() == Some(short))?["expanded_url"]
            .as_str()
            .map(str::to_owned)
    });
    let url = expanded_url.or(short_url);
    let image_url = [
        "photo_image_full_size_original",
        "summary_photo_image_original",
        "thumbnail_image_original",
        "player_image_original",
        "photo_image_full_size_large",
        "summary_photo_image_large",
        "thumbnail_image_large",
        "player_image_large",
    ]
    .iter()
    .find_map(|key| get(key)?["image_value"]["url"].as_str().map(str::to_owned));
    let title = string_value("title").map(|title| decode_html_entities(&title));

    if title.is_none() && url.is_none() {
        return None;
    }

    Some(Card::Link {
        url,
        title,
        description: string_value("description"),
        domain: string_value("vanity_url").or_else(|| string_value("domain")),
        image_url,
    })
}

fn media_items(legacy: &Value) -> Vec<&Value> {
    legacy["extended_entities"]["media"]
        .as_array()
        .or_else(|| legacy["entities"]["media"].as_array())
        .map(|items| items.iter().collect())
        .unwrap_or_default()
}

fn extract_media(legacy: &Value, tweet_id: &str) -> Vec<ParsedMedia> {
    media_items(legacy)
        .into_iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let kind = match item["type"].as_str() {
                Some("video") => MediaKind::Video,
                Some("animated_gif") => MediaKind::Gif,
                _ => MediaKind::Photo,
            };
            let thumbnail = item["media_url_https"].as_str();
            let remote_url = match kind {
                MediaKind::Photo => thumbnail.map(original_photo_url),
                MediaKind::Video | MediaKind::Gif => {
                    best_mp4(item).or_else(|| thumbnail.map(str::to_owned))
                }
            }?;

            Some(ParsedMedia {
                id: item["id_str"]
                    .as_str()
                    .or_else(|| item["media_key"].as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{tweet_id}-media-{index}")),
                kind,
                remote_url,
                poster_url: (kind != MediaKind::Photo)
                    .then(|| thumbnail.map(str::to_owned))
                    .flatten(),
                position: index as i64,
            })
        })
        .collect()
}

fn best_mp4(item: &Value) -> Option<String> {
    item["video_info"]["variants"]
        .as_array()?
        .iter()
        .filter(|variant| variant["content_type"].as_str() == Some("video/mp4"))
        .max_by_key(|variant| variant["bitrate"].as_i64().unwrap_or(0))?["url"]
        .as_str()
        .map(str::to_owned)
}

/// pbs.twimg.com serves a resized copy by default; `name=orig` is the uploaded original.
pub fn original_photo_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed)
            if parsed.host_str() == Some("pbs.twimg.com")
                && parsed.path().starts_with("/media/") =>
        {
            let pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .filter(|(key, _)| key != "name")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            parsed
                .query_pairs_mut()
                .clear()
                .extend_pairs(pairs)
                .append_pair("name", "orig");
            parsed.to_string()
        }
        _ => url.to_owned(),
    }
}

fn upgrade_avatar_url(url: &str) -> String {
    Regex::new(r"(?i)_normal(\.[a-z]+)$")
        .expect("valid regex")
        .replace(url, "_400x400$1")
        .into_owned()
}

fn parse_twitter_date(value: &str) -> Option<String> {
    chrono::DateTime::parse_from_str(value, "%a %b %d %H:%M:%S %z %Y")
        .ok()
        .map(|date| {
            date.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
}

fn normalize_sort_index(value: &str) -> Option<String> {
    (!value.is_empty() && value.len() <= 20 && value.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("{value:0>20}"))
}

/// Creation time embedded in a snowflake tweet id (ids since late 2010).
pub fn snowflake_time(id: &str) -> Option<String> {
    let value: u64 = id.parse().ok()?;
    let millis = (value >> 22) as i64 + 1_288_834_974_657;
    let earliest = chrono::NaiveDate::from_ymd_opt(2010, 11, 1)?
        .and_hms_opt(0, 0, 0)?
        .and_utc()
        .timestamp_millis();

    (millis > earliest && millis < chrono::Utc::now().timestamp_millis() + 86_400_000)
        .then(|| chrono::DateTime::from_timestamp_millis(millis))
        .flatten()
        .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_entities() {
        assert_eq!(
            decode_html_entities("a &amp; b &lt;3 &#x1F600; &#39;"),
            "a & b <3 😀 '"
        );
        assert_eq!(decode_html_entities("&unknown;"), "&unknown;");
    }

    #[test]
    fn upgrades_photo_and_avatar_urls() {
        assert_eq!(
            original_photo_url("https://pbs.twimg.com/media/abc.jpg"),
            "https://pbs.twimg.com/media/abc.jpg?name=orig"
        );
        assert_eq!(
            upgrade_avatar_url("https://pbs.twimg.com/profile_images/1/x_normal.jpg"),
            "https://pbs.twimg.com/profile_images/1/x_400x400.jpg"
        );
    }

    #[test]
    fn parses_dates_and_snowflakes() {
        assert_eq!(
            parse_twitter_date("Wed Oct 10 20:19:24 +0000 2018").as_deref(),
            Some("2018-10-10T20:19:24.000Z")
        );
        assert_eq!(
            snowflake_time("1300000000000000000").as_deref(),
            Some("2020-08-30T09:18:47.489Z")
        );
        assert_eq!(
            normalize_sort_index("123").as_deref(),
            Some("00000000000000000123")
        );
    }
}
