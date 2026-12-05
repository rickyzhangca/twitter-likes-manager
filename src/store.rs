//! SQLite archive: schema, migration from the Electron-era database, queries.
//!
//! Local file paths are stored relative to the data directory so the whole
//! folder can be moved or restored from an export.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use rusqlite::{Connection, OptionalExtension as _, Row, params};
use serde_json::json;

use crate::parse::{self, Card, MediaKind, ParsedCapture, ParsedTweet};

const SCHEMA_VERSION: i64 = 4;
const X_ARCHIVE_AUTHOR_ID: &str = "x-data-archive-unknown";

pub struct Store {
    conn: Connection,
    data_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    /// When you liked it (Likes timeline order).
    #[default]
    Liked,
    /// When the tweet was posted.
    Posted,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TweetQuery {
    pub search: String,
    pub tag: Option<String>,
    pub media_only: bool,
    pub chinese_only: bool,
    pub sort: SortKey,
    pub newest_first: bool,
}

impl Default for TweetQuery {
    fn default() -> Self {
        Self {
            search: String::new(),
            tag: None,
            media_only: false,
            chinese_only: false,
            sort: SortKey::Liked,
            newest_first: true,
        }
    }
}

impl TweetQuery {
    fn order_sql(&self) -> &'static str {
        match (self.sort, self.newest_first) {
            (SortKey::Liked, true) => "t.like_sort_index DESC, t.imported_at DESC, t.rowid ASC",
            (SortKey::Liked, false) => "t.like_sort_index ASC, t.imported_at ASC, t.rowid DESC",
            (SortKey::Posted, true) => "t.created_at DESC, t.id DESC",
            (SortKey::Posted, false) => "t.created_at ASC, t.id ASC",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AuthorView {
    pub username: String,
    pub display_name: String,
    pub avatar: Option<PathBuf>,
}

/// Picture ratio of a tweet's first media item, plus how many it has.
#[derive(Debug, Clone)]
pub struct CoverMedia {
    pub aspect: Option<f32>,
    pub count: usize,
}

fn aspect_of(width: Option<i64>, height: Option<i64>) -> Option<f32> {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(w as f32 / h as f32),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct MediaView {
    pub kind: MediaKind,
    pub remote_url: String,
    pub local: Option<PathBuf>,
    pub poster: Option<PathBuf>,
    /// Width / height of the downloaded picture (photo, or video poster).
    pub aspect: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct TweetView {
    pub id: String,
    pub url: String,
    pub text: String,
    pub created_at: String,
    pub state: String,
    pub like_count: i64,
    pub reply_count: i64,
    pub author: AuthorView,
    pub reply_to: Option<(String, Option<String>)>,
    pub card: Option<Card>,
    pub card_image: Option<PathBuf>,
    pub media: Vec<MediaView>,
    pub tags: Vec<String>,
    pub quoted: Option<Box<TweetView>>,
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub likes: i64,
    pub authors: i64,
    pub media: i64,
    pub media_local: i64,
    pub pending_downloads: i64,
    pub last_seen_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TagCount {
    pub name: String,
    pub count: i64,
}

#[derive(Debug, Clone)]
pub struct DownloadTarget {
    /// Media id, or `poster:` / `avatar:` / `card:` + owner id.
    pub id: String,
    pub remote_url: String,
}

#[derive(Debug, Clone, Default)]
pub struct ImportResult {
    pub likes: usize,
    pub new_likes: usize,
    pub skipped_deleted: usize,
}

#[derive(Debug, Clone)]
pub struct SyncLogEntry {
    pub started_at: String,
    pub status: String,
    pub message: String,
    pub likes_seen: i64,
    pub likes_new: i64,
}

impl Store {
    pub fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let conn = Connection::open(data_dir.join("archive.db"))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;

        let store = Self {
            conn,
            data_dir: data_dir.to_owned(),
        };
        store.ensure_schema()?;
        store.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_tweets_author ON tweets (author_id, like_sort_index);",
        )?;
        Ok(store)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn captures_dir(&self) -> PathBuf {
        self.data_dir.join("sync-captures")
    }

    fn abs(&self, relative: Option<String>) -> Option<PathBuf> {
        relative.map(|path| self.data_dir.join(path))
    }

    // ---- schema -----------------------------------------------------------

    /// Returns true when the like order must be recovered from saved captures
    /// (databases written by the Electron app before `like_sort_index`).
    pub fn needs_rebuild(&self) -> Result<bool> {
        Ok(self.meta("needs_rebuild")?.as_deref() == Some("1"))
    }

    fn ensure_schema(&self) -> Result<()> {
        let version: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version >= SCHEMA_VERSION {
            return Ok(());
        }

        let has_tweets = self.table_exists("tweets")?;
        let tx = self.conn.unchecked_transaction()?;

        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT) STRICT;
            CREATE TABLE IF NOT EXISTS authors (
              id TEXT PRIMARY KEY,
              username TEXT NOT NULL,
              display_name TEXT NOT NULL,
              avatar_url TEXT
            ) STRICT;
            CREATE TABLE IF NOT EXISTS tweets (
              id TEXT PRIMARY KEY,
              author_id TEXT NOT NULL REFERENCES authors(id) ON DELETE CASCADE,
              url TEXT NOT NULL,
              text TEXT NOT NULL,
              imported_at TEXT NOT NULL,
              created_at TEXT NOT NULL,
              state TEXT NOT NULL,
              like_count INTEGER NOT NULL DEFAULT 0,
              reply_count INTEGER NOT NULL DEFAULT 0,
              source TEXT NOT NULL DEFAULT 'like',
              quoted_tweet_id TEXT
            ) STRICT;
            CREATE TABLE IF NOT EXISTS media (
              id TEXT PRIMARY KEY,
              tweet_id TEXT NOT NULL REFERENCES tweets(id) ON DELETE CASCADE,
              kind TEXT NOT NULL,
              remote_url TEXT NOT NULL,
              local_path TEXT
            ) STRICT;
            CREATE TABLE IF NOT EXISTS tags (name TEXT PRIMARY KEY) STRICT;
            CREATE TABLE IF NOT EXISTS tweet_tags (
              tweet_id TEXT NOT NULL REFERENCES tweets(id) ON DELETE CASCADE,
              tag_name TEXT NOT NULL REFERENCES tags(name) ON DELETE CASCADE,
              PRIMARY KEY (tweet_id, tag_name)
            ) STRICT;
            CREATE TABLE IF NOT EXISTS deleted_tweets (
              id TEXT PRIMARY KEY,
              deleted_at TEXT NOT NULL
            ) STRICT;
            CREATE TABLE IF NOT EXISTS unavailable_downloads (
              target_id TEXT PRIMARY KEY,
              remote_url TEXT NOT NULL,
              checked_at TEXT NOT NULL
            ) STRICT;
            CREATE TABLE IF NOT EXISTS sync_log (
              id INTEGER PRIMARY KEY,
              started_at TEXT NOT NULL,
              finished_at TEXT,
              status TEXT NOT NULL,
              message TEXT NOT NULL DEFAULT '',
              likes_seen INTEGER NOT NULL DEFAULT 0,
              likes_new INTEGER NOT NULL DEFAULT 0
            ) STRICT;

            -- Electron-era bookkeeping that the new sync does not use.
            DROP VIEW IF EXISTS media_download_job_stats;
            DROP TABLE IF EXISTS media_download_jobs;
            DROP TABLE IF EXISTS sync_run_checkpoints;
            DROP TABLE IF EXISTS sync_runs;
            ",
        )?;

        let tweet_columns = column_names(&tx, "tweets")?;
        if tweet_columns.contains("liked_at") {
            tx.execute_batch("ALTER TABLE tweets RENAME COLUMN liked_at TO imported_at")?;
        }
        let had_sort_index = tweet_columns.contains("like_sort_index");

        add_missing_columns(
            &tx,
            "tweets",
            &[
                ("source", "TEXT NOT NULL DEFAULT 'like'"),
                ("quoted_tweet_id", "TEXT"),
                ("like_sort_index", "TEXT"),
                ("last_seen_at", "TEXT"),
                ("in_reply_to_status_id", "TEXT"),
                ("in_reply_to_username", "TEXT"),
                ("card_json", "TEXT"),
                ("card_image_local_path", "TEXT"),
                ("raw_json", "TEXT"),
                ("lang", "TEXT"),
            ],
        )?;
        add_missing_columns(
            &tx,
            "authors",
            &[("avatar_local_path", "TEXT"), ("avatar_local_url", "TEXT")],
        )?;
        add_missing_columns(
            &tx,
            "media",
            &[
                ("position", "INTEGER NOT NULL DEFAULT 0"),
                ("poster_url", "TEXT"),
                ("poster_local_path", "TEXT"),
                // Pixel size of the downloaded picture (photo, or video poster).
                ("width", "INTEGER"),
                ("height", "INTEGER"),
            ],
        )?;

        tx.execute_batch(
            "
            DELETE FROM media WHERE id LIKE 'media-%';
            CREATE INDEX IF NOT EXISTS idx_tweets_source_sort ON tweets (source, like_sort_index);
            CREATE INDEX IF NOT EXISTS idx_tweets_created ON tweets (source, created_at);
            CREATE INDEX IF NOT EXISTS idx_tweets_quoted ON tweets (quoted_tweet_id);
            CREATE INDEX IF NOT EXISTS idx_media_tweet_id ON media (tweet_id, position);
            CREATE INDEX IF NOT EXISTS idx_tweet_tags_tag_name ON tweet_tags (tag_name, tweet_id);
            ",
        )?;

        relativize_paths(&tx, "media", "id", "local_path")?;
        relativize_paths(&tx, "media", "id", "poster_local_path")?;
        relativize_paths(&tx, "authors", "id", "avatar_local_path")?;
        relativize_paths(&tx, "tweets", "id", "card_image_local_path")?;

        ensure_fts(&tx)?;
        fill_lang(&tx)?;
        fill_media_sizes(&tx, &self.data_dir)?;

        if has_tweets && !had_sort_index {
            let count: i64 = tx.query_row("SELECT COUNT(*) FROM tweets", [], |row| row.get(0))?;
            if count > 0 {
                set_meta(&tx, "needs_rebuild", "1")?;
            }
        }

        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    fn table_exists(&self, name: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
                [name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// X handle this archive belongs to (set by the first sync).
    pub fn account(&self) -> Result<Option<String>> {
        self.meta("account")
    }

    pub fn set_account(&self, handle: &str) -> Result<()> {
        set_meta(&self.conn, "account", handle)
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    // ---- reads ------------------------------------------------------------

    pub fn query_ids(&self, query: &TweetQuery) -> Result<Vec<String>> {
        let mut sql = String::from(
            "SELECT t.id FROM tweets t JOIN authors a ON a.id = t.author_id WHERE t.source = 'like'",
        );
        let mut args: Vec<String> = Vec::new();
        let search = query.search.trim();

        if !search.is_empty() {
            let like = format!(
                "%{}%",
                search
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            let author_match = "a.username LIKE ? ESCAPE '\\' OR a.display_name LIKE ? ESCAPE '\\'";
            // Trigram FTS needs at least three characters.
            if search.chars().count() >= 3 {
                sql.push_str(&format!(
                    " AND (CAST(t.id AS INTEGER) IN (SELECT rowid FROM tweets_fts WHERE tweets_fts MATCH ?) \
                     OR {author_match} \
                     OR t.quoted_tweet_id IN (SELECT CAST(rowid AS TEXT) FROM tweets_fts WHERE tweets_fts MATCH ?))"
                ));
                let phrase = format!("\"{}\"", search.replace('"', "\"\""));
                args.extend([phrase.clone(), like.clone(), like, phrase]);
            } else {
                sql.push_str(&format!(
                    " AND (t.text LIKE ? ESCAPE '\\' OR {author_match})"
                ));
                args.extend([like.clone(), like.clone(), like]);
            }
        }

        if let Some(tag) = &query.tag {
            sql.push_str(" AND t.id IN (SELECT tweet_id FROM tweet_tags WHERE tag_name = ?)");
            args.push(tag.clone());
        }

        if query.chinese_only {
            sql.push_str(" AND t.lang = 'zh'");
        }

        if query.media_only {
            sql.push_str(
                " AND EXISTS (SELECT 1 FROM media m WHERE m.tweet_id IN (t.id, t.quoted_tweet_id))",
            );
        }

        sql.push_str(" ORDER BY ");
        sql.push_str(query.order_sql());

        let mut stmt = self.conn.prepare(&sql)?;
        let ids = stmt
            .query_map(rusqlite::params_from_iter(args), |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(ids)
    }

    pub fn load_tweet(&self, id: &str) -> Result<Option<TweetView>> {
        self.load_tweet_inner(id, true)
    }

    fn load_tweet_inner(&self, id: &str, with_quote: bool) -> Result<Option<TweetView>> {
        let row = self
            .conn
            .prepare_cached(
                "SELECT t.id, t.url, t.text, t.created_at, t.state, t.like_count, t.reply_count,
                        t.in_reply_to_status_id, t.in_reply_to_username, t.card_json,
                        t.card_image_local_path, t.quoted_tweet_id,
                        a.username, a.display_name, a.avatar_local_path
                 FROM tweets t JOIN authors a ON a.id = t.author_id
                 WHERE t.id = ?",
            )?
            .query_row([id], |row: &Row| {
                Ok((
                    TweetView {
                        id: row.get(0)?,
                        url: row.get(1)?,
                        text: row.get(2)?,
                        created_at: row.get(3)?,
                        state: row.get(4)?,
                        like_count: row.get(5)?,
                        reply_count: row.get(6)?,
                        reply_to: row
                            .get::<_, Option<String>>(7)?
                            .map(|status| (status, row.get::<_, Option<String>>(8).ok().flatten())),
                        card: row
                            .get::<_, Option<String>>(9)?
                            .and_then(|json| serde_json::from_str(&json).ok()),
                        card_image: None,
                        author: AuthorView {
                            username: row.get(12)?,
                            display_name: row.get(13)?,
                            avatar: None,
                        },
                        media: Vec::new(),
                        tags: Vec::new(),
                        quoted: None,
                    },
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, Option<String>>(14)?,
                ))
            })
            .optional()?;

        let Some((mut tweet, card_image, quoted_id, avatar)) = row else {
            return Ok(None);
        };

        tweet.card_image = self.abs(card_image);
        tweet.author.avatar = self.abs(avatar);
        tweet.media = self
            .conn
            .prepare_cached(
                "SELECT kind, remote_url, local_path, poster_local_path, width, height FROM media
                 WHERE tweet_id = ? ORDER BY position, id",
            )?
            .query_map([id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    aspect_of(row.get(4)?, row.get(5)?),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(kind, remote_url, local, poster, aspect)| {
                let kind = MediaKind::from_db(&kind);
                let local = self.abs(local);
                let poster = self.abs(poster);
                MediaView {
                    kind,
                    remote_url,
                    local,
                    poster,
                    aspect,
                }
            })
            .collect();
        tweet.tags = self
            .conn
            .prepare_cached("SELECT tag_name FROM tweet_tags WHERE tweet_id = ? ORDER BY tag_name")?
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;

        if with_quote && let Some(quoted_id) = quoted_id {
            tweet.quoted = self.load_tweet_inner(&quoted_id, false)?.map(Box::new);
        }

        Ok(Some(tweet))
    }

    pub fn stats(&self) -> Result<Stats> {
        let (likes, last_seen_at) = self.conn.query_row(
            "SELECT COUNT(*), MAX(last_seen_at) FROM tweets WHERE source = 'like'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (media, media_local) =
            self.conn
                .query_row("SELECT COUNT(*), COUNT(local_path) FROM media", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
        Ok(Stats {
            likes,
            last_seen_at,
            media,
            media_local,
            authors: self
                .conn
                .query_row("SELECT COUNT(*) FROM authors", [], |row| row.get(0))?,
            pending_downloads: self.conn.query_row(
                &format!("SELECT COUNT(*) FROM ({PENDING_DOWNLOADS_SQL})"),
                [],
                |row| row.get(0),
            )?,
        })
    }

    pub fn tags(&self) -> Result<Vec<TagCount>> {
        let mut stmt = self.conn.prepare(
            "SELECT tags.name, COUNT(tt.tweet_id) FROM tags
             LEFT JOIN tweet_tags tt ON tt.tag_name = tags.name
             GROUP BY tags.name ORDER BY tags.name COLLATE NOCASE",
        )?;
        let tags = stmt
            .query_map([], |row| {
                Ok(TagCount {
                    name: row.get(0)?,
                    count: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tags)
    }

    pub fn known_like_ids(&self) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM tweets WHERE source = 'like' UNION SELECT id FROM deleted_tweets",
        )?;
        let ids = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<HashSet<String>>>()?;
        Ok(ids)
    }

    pub fn sync_log(&self, limit: usize) -> Result<Vec<SyncLogEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT started_at, finished_at, status, message, likes_seen, likes_new
             FROM sync_log ORDER BY id DESC LIMIT ?",
        )?;
        let entries = stmt
            .query_map([limit as i64], |row| {
                Ok(SyncLogEntry {
                    started_at: row.get(0)?,
                    status: row.get(2)?,
                    message: row.get(3)?,
                    likes_seen: row.get(4)?,
                    likes_new: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(entries)
    }

    // ---- edits ------------------------------------------------------------

    pub fn set_tags(&self, tweet_id: &str, tags: &[String]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM tweet_tags WHERE tweet_id = ?", [tweet_id])?;
        for tag in tags
            .iter()
            .map(|tag| tag.trim())
            .filter(|tag| !tag.is_empty())
        {
            tx.execute(
                "INSERT INTO tags (name) VALUES (?) ON CONFLICT DO NOTHING",
                [tag],
            )?;
            tx.execute(
                "INSERT INTO tweet_tags (tweet_id, tag_name) VALUES (?, ?) ON CONFLICT DO NOTHING",
                [tweet_id, tag],
            )?;
        }
        tx.execute(
            "DELETE FROM tags WHERE name NOT IN (SELECT tag_name FROM tweet_tags)",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Deletes liked tweets (and quoted tweets nothing else references), their
    /// local files, and remembers the ids so syncs don't bring them back.
    pub fn delete_tweets(&self, ids: &[String]) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let mut doomed: Vec<String> = ids.to_vec();

        for id in ids {
            let quoted: Option<String> = tx
                .query_row(
                    "SELECT quoted_tweet_id FROM tweets WHERE id = ?",
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            if let Some(quoted) = quoted {
                let other_refs: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM tweets WHERE quoted_tweet_id = ?1 AND id <> ?2",
                    [&quoted, id],
                    |row| row.get(0),
                )?;
                let is_quote_only: bool = tx
                    .query_row(
                        "SELECT source = 'quoted' FROM tweets WHERE id = ?",
                        [&quoted],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(false);
                if other_refs == 0 && is_quote_only {
                    doomed.push(quoted);
                }
            }
        }

        let mut files: Vec<String> = Vec::new();
        let now = parse::now_iso();
        for id in &doomed {
            let mut stmt = tx.prepare_cached(
                "SELECT local_path FROM media WHERE tweet_id = ?1 AND local_path IS NOT NULL
                 UNION ALL SELECT poster_local_path FROM media WHERE tweet_id = ?1 AND poster_local_path IS NOT NULL
                 UNION ALL SELECT card_image_local_path FROM tweets WHERE id = ?1 AND card_image_local_path IS NOT NULL",
            )?;
            files.extend(
                stmt.query_map([id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?,
            );
            tx.execute("DELETE FROM tweets WHERE id = ?", [id])?;
        }
        for id in ids {
            tx.execute(
                "INSERT INTO deleted_tweets (id, deleted_at) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET deleted_at = excluded.deleted_at",
                [id, &now],
            )?;
        }

        {
            let mut stmt = tx.prepare(
                "SELECT avatar_local_path FROM authors
                 WHERE avatar_local_path IS NOT NULL AND id NOT IN (SELECT author_id FROM tweets)",
            )?;
            files.extend(
                stmt.query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?,
            );
        }
        tx.execute_batch(
            "DELETE FROM authors WHERE id NOT IN (SELECT author_id FROM tweets);
             DELETE FROM tags WHERE name NOT IN (SELECT tag_name FROM tweet_tags);",
        )?;
        tx.commit()?;

        for file in files {
            let _ = std::fs::remove_file(self.data_dir.join(file));
        }
        Ok(ids.len())
    }

    // ---- import -----------------------------------------------------------

    pub fn import_capture(&self, capture: &ParsedCapture) -> Result<ImportResult> {
        let tombstones: HashSet<String> = {
            let mut stmt = self.conn.prepare("SELECT id FROM deleted_tweets")?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let known = self.known_like_ids()?;
        let mut result = ImportResult::default();
        let tx = self.conn.unchecked_transaction()?;

        for like in &capture.likes {
            if tombstones.contains(&like.tweet.id) {
                result.skipped_deleted += 1;
                continue;
            }

            upsert_tweet(
                &tx,
                &like.tweet,
                "like",
                like.like_sort_index.as_deref(),
                &capture.captured_at,
            )?;
            if let Some(quoted) = &like.tweet.quoted_tweet {
                upsert_tweet(&tx, quoted, "quoted", None, &capture.captured_at)?;
            }

            result.likes += 1;
            if !known.contains(&like.tweet.id) {
                result.new_likes += 1;
            }
        }

        tx.commit()?;
        Ok(result)
    }

    /// Re-imports every saved capture (oldest first), then re-parses stored
    /// raw JSON so parser fixes reach every archived tweet.
    pub fn rebuild_from_captures(&self, progress: &dyn Fn(String)) -> Result<(usize, usize)> {
        let mut capture_count = 0;
        let mut touched = HashSet::new();

        for path in list_capture_files(&self.captures_dir()) {
            progress(format!(
                "Re-importing {}",
                path.parent()
                    .and_then(Path::file_name)
                    .unwrap_or_default()
                    .to_string_lossy()
            ));
            match parse::parse_capture_file(&path, None) {
                Ok(capture) => {
                    self.import_capture(&capture)?;
                    for like in &capture.likes {
                        touched.insert(like.tweet.id.clone());
                        if let Some(quoted) = &like.tweet.quoted_tweet {
                            touched.insert(quoted.id.clone());
                        }
                    }
                    capture_count += 1;
                }
                Err(error) => eprintln!("[archive] skipped capture {}: {error:#}", path.display()),
            }
        }

        progress("Re-parsing stored tweets".into());
        self.reparse_raw_json(&touched)?;
        self.conn
            .execute("DELETE FROM meta WHERE key = 'needs_rebuild'", [])?;
        Ok((capture_count, touched.len()))
    }

    fn reparse_raw_json(&self, skip: &HashSet<String>) -> Result<usize> {
        let rows: Vec<(String, String, Option<String>, String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, source, like_sort_index, COALESCE(last_seen_at, imported_at), raw_json
                 FROM tweets WHERE raw_json IS NOT NULL",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let tx = self.conn.unchecked_transaction()?;
        let mut count = 0;

        for (id, source, sort_index, seen_at, raw) in rows {
            if skip.contains(&id) {
                continue;
            }
            let Ok(value) = serde_json::from_str(&raw) else {
                continue;
            };
            let Some(mut tweet) = parse::parse_tweet_result(&value, 1) else {
                continue;
            };
            tweet.quoted_tweet = None;
            upsert_tweet(&tx, &tweet, &source, sort_index.as_deref(), &seen_at)?;
            count += 1;
        }

        tx.commit()?;
        Ok(count)
    }

    /// Imports `like.js` from X's "Download an archive of your data". Adds
    /// only likes that aren't archived yet, without author or media.
    pub fn import_x_archive_likes(&self, content: &str) -> Result<(usize, usize)> {
        let Some(start) = content.find('[') else {
            bail!("This file does not look like like.js from an X data archive.");
        };
        let entries: Vec<serde_json::Value> = serde_json::from_str(&content[start..])
            .context("This file does not look like like.js from an X data archive.")?;
        let likes: Vec<(&str, &str)> = entries
            .iter()
            .filter_map(|entry| {
                let id = entry["like"]["tweetId"].as_str()?;
                id.bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| (id, entry["like"]["fullText"].as_str().unwrap_or("")))
            })
            .collect();

        let existing: HashSet<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM tweets UNION SELECT id FROM deleted_tweets")?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let now = parse::now_iso();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO authors (id, username, display_name) VALUES (?, 'unknown', 'Unknown author')
             ON CONFLICT DO NOTHING",
            [X_ARCHIVE_AUTHOR_ID],
        )?;
        let mut added = 0;
        let total = likes.len();

        for (index, (id, text)) in likes.into_iter().enumerate() {
            if existing.contains(id) {
                continue;
            }
            // like.js is newest first with no like time: keep its order, below synced likes.
            let sort_index = format!("{:0>20}", total - index);
            tx.execute(
                "INSERT INTO tweets (id, author_id, url, text, imported_at, created_at, state, source, like_sort_index, lang)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'archive-only', 'like', ?7, ?8)",
                params![
                    id,
                    X_ARCHIVE_AUTHOR_ID,
                    format!("https://x.com/i/web/status/{id}"),
                    parse::decode_html_entities(text),
                    now,
                    parse::snowflake_time(id).unwrap_or_else(|| now.clone()),
                    sort_index,
                    effective_lang(None, text)
                ],
            )?;
            added += 1;
        }

        tx.commit()?;
        Ok((total, added))
    }

    /// First picture of every tweet that has media, for the masonry layout.
    pub fn cover_media(&self) -> Result<HashMap<String, CoverMedia>> {
        let mut stmt = self
            .conn
            .prepare("SELECT tweet_id, width, height FROM media ORDER BY tweet_id, position, id")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                aspect_of(row.get(1)?, row.get(2)?),
            ))
        })?;
        let mut covers: HashMap<String, CoverMedia> = HashMap::new();
        for row in rows {
            let (tweet_id, aspect) = row?;
            covers
                .entry(tweet_id)
                .and_modify(|cover| cover.count += 1)
                .or_insert(CoverMedia { aspect, count: 1 });
        }
        Ok(covers)
    }

    /// Every tweet's text (first 500 characters), for sizing grid tiles.
    pub fn tweet_texts(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, substr(text, 1, 500) FROM tweets")?;
        let texts = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok(texts)
    }

    // ---- downloads --------------------------------------------------------

    pub fn pending_downloads(&self, limit: usize) -> Result<Vec<DownloadTarget>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, remote_url FROM ({PENDING_DOWNLOADS_SQL}) ORDER BY sort_key DESC LIMIT ?"
        ))?;
        let targets = stmt
            .query_map([limit as i64], |row| {
                Ok(DownloadTarget {
                    id: row.get(0)?,
                    remote_url: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(targets)
    }

    pub fn mark_downloaded(&self, target: &DownloadTarget, relative_path: &str) -> Result<()> {
        let (sql, owner) = match target.id.split_once(':') {
            Some(("poster", id)) => ("UPDATE media SET poster_local_path = ?1 WHERE id = ?2", id),
            Some(("card", id)) => (
                "UPDATE tweets SET card_image_local_path = ?1 WHERE id = ?2",
                id,
            ),
            Some(("avatar", id)) => (
                "UPDATE authors SET avatar_local_path = ?1, avatar_local_url = ?3 WHERE id = ?2",
                id,
            ),
            _ => (
                "UPDATE media SET local_path = ?1 WHERE id = ?2",
                target.id.as_str(),
            ),
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        if sql.contains("?3") {
            stmt.execute(params![relative_path, owner, target.remote_url])?;
        } else {
            stmt.execute(params![relative_path, owner])?;
        }
        // Remember picture sizes for layout (a video's poster stands in for the video).
        if sql.starts_with("UPDATE media")
            && let Some((width, height)) = picture_size(&self.data_dir.join(relative_path))
        {
            self.conn
                .prepare_cached("UPDATE media SET width = ?1, height = ?2 WHERE id = ?3")?
                .execute(params![width, height, owner])?;
        }
        Ok(())
    }

    pub fn mark_unavailable(&self, target: &DownloadTarget) -> Result<()> {
        self.conn.execute(
            "INSERT INTO unavailable_downloads (target_id, remote_url, checked_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(target_id) DO UPDATE SET remote_url = excluded.remote_url, checked_at = excluded.checked_at",
            params![target.id, target.remote_url, parse::now_iso()],
        )?;
        Ok(())
    }

    // ---- sync log ---------------------------------------------------------

    pub fn begin_sync_log(&self) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO sync_log (started_at, status) VALUES (?, 'running')",
            [parse::now_iso()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_sync_log(
        &self,
        id: i64,
        status: &str,
        message: &str,
        seen: usize,
        new: usize,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE sync_log SET finished_at = ?2, status = ?3, message = ?4, likes_seen = ?5, likes_new = ?6
             WHERE id = ?1",
            params![id, parse::now_iso(), status, message, seen as i64, new as i64],
        )?;
        Ok(())
    }

    /// Runs left "running" by a crash or force quit.
    pub fn close_stale_sync_logs(&self) -> Result<()> {
        self.conn.execute(
            "UPDATE sync_log SET status = 'interrupted', finished_at = COALESCE(finished_at, started_at)
             WHERE status = 'running'",
            [],
        )?;
        Ok(())
    }

    // ---- export -----------------------------------------------------------

    /// Writes `archive.db` (consistent copy) and `likes.json` to a new folder
    /// inside `parent`. Media paths in the JSON are relative to the data dir.
    pub fn export_to(&self, parent: &Path) -> Result<PathBuf> {
        let stamp = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%S");
        let dir = parent.join(format!("twitter-likes-export-{stamp}"));
        std::fs::create_dir_all(&dir)?;
        self.conn
            .execute("VACUUM INTO ?", [dir.join("archive.db").to_string_lossy()])?;

        let ids = self.query_ids(&TweetQuery::default())?;
        let mut likes = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(tweet) = self.load_tweet(&id)? {
                likes.push(self.tweet_json(&tweet));
            }
        }
        std::fs::write(
            dir.join("likes.json"),
            serde_json::to_vec_pretty(&json!({
                "exportedAt": parse::now_iso(),
                "dataDirectory": self.data_dir,
                "likes": likes,
            }))?,
        )?;
        Ok(dir)
    }

    fn tweet_json(&self, tweet: &TweetView) -> serde_json::Value {
        let rel = |path: &Option<PathBuf>| {
            path.as_ref()
                .and_then(|path| path.strip_prefix(&self.data_dir).ok())
                .map(|path| path.to_string_lossy().into_owned())
        };
        json!({
            "id": tweet.id,
            "url": tweet.url,
            "text": tweet.text,
            "createdAt": tweet.created_at,
            "state": tweet.state,
            "author": { "username": tweet.author.username, "displayName": tweet.author.display_name },
            "replyTo": tweet.reply_to.as_ref().map(|(id, user)| json!({ "statusId": id, "username": user })),
            "card": tweet.card,
            "tags": tweet.tags,
            "media": tweet.media.iter().map(|media| json!({
                "kind": media.kind.as_str(),
                "remoteUrl": media.remote_url,
                "localPath": rel(&media.local),
            })).collect::<Vec<_>>(),
            "quotedTweet": tweet.quoted.as_ref().map(|quoted| self.tweet_json(quoted)),
        })
    }
}

const PENDING_DOWNLOADS_SQL: &str = "
  SELECT * FROM (
    SELECT m.id AS id, m.remote_url AS remote_url, COALESCE(t.like_sort_index, '') AS sort_key
    FROM media m JOIN tweets t ON t.id = m.tweet_id
    WHERE m.local_path IS NULL
    UNION ALL
    SELECT 'poster:' || m.id, m.poster_url, COALESCE(t.like_sort_index, '')
    FROM media m JOIN tweets t ON t.id = m.tweet_id
    WHERE m.poster_url IS NOT NULL AND m.poster_local_path IS NULL
    UNION ALL
    SELECT 'avatar:' || a.id, a.avatar_url,
      COALESCE((SELECT MAX(like_sort_index) FROM tweets WHERE author_id = a.id), '')
    FROM authors a
    WHERE a.avatar_url IS NOT NULL AND a.avatar_local_url IS NOT a.avatar_url
    UNION ALL
    SELECT 'card:' || t.id, json_extract(t.card_json, '$.imageUrl'), COALESCE(t.like_sort_index, '')
    FROM tweets t
    WHERE t.card_image_local_path IS NULL AND json_extract(t.card_json, '$.imageUrl') IS NOT NULL
  ) AS pending
  WHERE NOT EXISTS (
    SELECT 1 FROM unavailable_downloads u
    WHERE u.target_id = pending.id AND u.remote_url = pending.remote_url
  )";

fn upsert_tweet(
    conn: &Connection,
    tweet: &ParsedTweet,
    source: &str,
    sort_index: Option<&str>,
    seen_at: &str,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO authors (id, username, display_name, avatar_url) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET
           username = excluded.username,
           display_name = excluded.display_name,
           avatar_url = COALESCE(excluded.avatar_url, authors.avatar_url)",
    )?
    .execute(params![
        tweet.author_id,
        tweet.username,
        tweet.display_name,
        tweet.avatar_url
    ])?;

    conn.prepare_cached(
        "INSERT INTO tweets (
           id, author_id, url, text, imported_at, created_at, state, like_count, reply_count, source,
           quoted_tweet_id, like_sort_index, last_seen_at, in_reply_to_status_id, in_reply_to_username,
           card_json, raw_json, lang
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT(id) DO UPDATE SET
           author_id = excluded.author_id,
           url = excluded.url,
           text = excluded.text,
           created_at = excluded.created_at,
           state = excluded.state,
           like_count = excluded.like_count,
           reply_count = excluded.reply_count,
           source = CASE WHEN tweets.source = 'like' THEN 'like' ELSE excluded.source END,
           quoted_tweet_id = COALESCE(excluded.quoted_tweet_id, tweets.quoted_tweet_id),
           like_sort_index = COALESCE(excluded.like_sort_index, tweets.like_sort_index),
           last_seen_at = COALESCE(excluded.last_seen_at, tweets.last_seen_at),
           in_reply_to_status_id = excluded.in_reply_to_status_id,
           in_reply_to_username = excluded.in_reply_to_username,
           card_json = excluded.card_json,
           raw_json = excluded.raw_json,
           lang = excluded.lang",
    )?
    .execute(params![
        tweet.id,
        tweet.author_id,
        tweet.url,
        tweet.text,
        seen_at,
        tweet.created_at.as_deref().unwrap_or(seen_at),
        if tweet.protected { "protected" } else { "available" },
        tweet.like_count,
        tweet.reply_count,
        source,
        tweet.quoted_tweet.as_ref().map(|quoted| quoted.id.as_str()),
        sort_index,
        (source == "like").then_some(seen_at),
        tweet.in_reply_to_status_id,
        tweet.in_reply_to_username,
        tweet.card.as_ref().map(|card| serde_json::to_string(card).unwrap_or_default()),
        tweet.raw_json,
        effective_lang(tweet.lang.as_deref(), &tweet.text),
    ])?;

    // Never delete or reset media rows: the local copy may be the only one left.
    let mut media_stmt = conn.prepare_cached(
        "INSERT INTO media (id, tweet_id, kind, remote_url, local_path, position, poster_url)
         VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
           tweet_id = excluded.tweet_id,
           kind = excluded.kind,
           remote_url = excluded.remote_url,
           position = excluded.position,
           poster_url = COALESCE(excluded.poster_url, media.poster_url)",
    )?;
    for media in &tweet.media {
        media_stmt.execute(params![
            media.id,
            tweet.id,
            media.kind.as_str(),
            media.remote_url,
            media.position,
            media.poster_url
        ])?;
    }
    Ok(())
}

/// X's language tag, or a guess from the text when X had none
/// (`und`, hashtag/emoji-only `qme`, archive-only rows without raw JSON).
pub fn effective_lang(x_lang: Option<&str>, text: &str) -> Option<String> {
    const NO_LANGUAGE: [&str; 8] = ["und", "qme", "qam", "qct", "qht", "qst", "zxx", "art"];
    if let Some(lang) = x_lang.filter(|lang| !NO_LANGUAGE.contains(lang)) {
        return Some(lang.to_owned());
    }
    let (mut han, mut kana, mut hangul) = (0, 0, 0);
    for c in text.chars() {
        match c as u32 {
            0x4E00..=0x9FFF | 0x3400..=0x4DBF => han += 1,
            0x3040..=0x30FF => kana += 1,
            0xAC00..=0xD7AF => hangul += 1,
            _ => {}
        }
    }
    if han >= 2 && kana == 0 && hangul == 0 {
        return Some("zh".into());
    }
    x_lang.map(str::to_owned)
}

/// Fills `tweets.lang` for rows written before the column existed.
/// Pixel size of a picture file, from its header only.
fn picture_size(path: &Path) -> Option<(i64, i64)> {
    imagesize::size(path)
        .ok()
        .filter(|size| size.width > 0 && size.height > 0)
        .map(|size| (size.width as i64, size.height as i64))
}

fn fill_media_sizes(conn: &Connection, data_dir: &Path) -> Result<()> {
    let rows: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, CASE WHEN kind = 'photo' THEN local_path ELSE poster_local_path END AS picture
             FROM media WHERE width IS NULL AND picture IS NOT NULL",
        )?;
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut update = conn.prepare("UPDATE media SET width = ?1, height = ?2 WHERE id = ?3")?;
    for (id, picture) in rows {
        if let Some((width, height)) = picture_size(&data_dir.join(picture)) {
            update.execute(params![width, height, id])?;
        }
    }
    Ok(())
}

fn fill_lang(conn: &Connection) -> Result<()> {
    let rows: Vec<(String, String, Option<String>)> = {
        let mut stmt = conn.prepare("SELECT id, text, json_extract(raw_json, '$.legacy.lang') FROM tweets WHERE lang IS NULL")?;
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut update = conn.prepare("UPDATE tweets SET lang = ?1 WHERE id = ?2")?;
    for (id, text, x_lang) in rows {
        update.execute(params![effective_lang(x_lang.as_deref(), &text), id])?;
    }
    Ok(())
}

fn column_names(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(names)
}

fn add_missing_columns(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<()> {
    let existing = column_names(conn, table)?;
    for (name, definition) in columns {
        if !existing.contains(*name) {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {name} {definition}"
            ))?;
        }
    }
    Ok(())
}

/// Electron stored absolute paths; keep only the part from `media/` on.
fn relativize_paths(conn: &Connection, table: &str, key: &str, column: &str) -> Result<()> {
    let rows: Vec<(String, String)> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {key}, {column} FROM {table} WHERE {column} LIKE '/%'"
        ))?;
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut update = conn.prepare(&format!(
        "UPDATE {table} SET {column} = ?1 WHERE {key} = ?2"
    ))?;
    for (id, path) in rows {
        let relative = path
            .rfind("/media/")
            .map(|index| path[index + 1..].to_owned());
        update.execute(params![relative, id])?;
    }
    Ok(())
}

fn ensure_fts(conn: &Connection) -> Result<()> {
    let exists = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE name = 'tweets_fts'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !exists {
        conn.execute_batch(
            "CREATE VIRTUAL TABLE tweets_fts USING fts5(text, tokenize = 'trigram');
             INSERT INTO tweets_fts (rowid, text)
               SELECT CAST(id AS INTEGER), text FROM tweets WHERE id <> '' AND id NOT GLOB '*[^0-9]*';",
        )?;
    }
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS tweets_fts_after_insert AFTER INSERT ON tweets
         WHEN new.id <> '' AND new.id NOT GLOB '*[^0-9]*'
         BEGIN INSERT INTO tweets_fts (rowid, text) VALUES (CAST(new.id AS INTEGER), new.text); END;
         CREATE TRIGGER IF NOT EXISTS tweets_fts_after_delete AFTER DELETE ON tweets
         WHEN old.id <> '' AND old.id NOT GLOB '*[^0-9]*'
         BEGIN DELETE FROM tweets_fts WHERE rowid = CAST(old.id AS INTEGER); END;
         CREATE TRIGGER IF NOT EXISTS tweets_fts_after_update AFTER UPDATE OF text ON tweets
         WHEN new.id <> '' AND new.id NOT GLOB '*[^0-9]*'
         BEGIN
           DELETE FROM tweets_fts WHERE rowid = CAST(old.id AS INTEGER);
           INSERT INTO tweets_fts (rowid, text) VALUES (CAST(new.id AS INTEGER), new.text);
         END;",
    )?;
    Ok(())
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}

/// Capture files, oldest first (folder names are ISO timestamps).
pub fn list_capture_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .filter_map(|dir| {
            ["likes-responses.jsonl", "likes-responses.json"]
                .iter()
                .map(|name| dir.join(name))
                .find(|path| path.is_file())
        })
        .collect()
}
