import { existsSync, mkdirSync, readdirSync, rmSync, writeFileSync } from "node:fs"
import path from "node:path"
import { DatabaseSync, type StatementSync } from "node:sqlite"

import type {
  ArchiveMedia,
  ArchiveQueryOptions,
  ArchiveSnapshot,
  ArchiveTag,
  ArchiveExportResult,
  ArchiveRebuildResult,
  ArchiveTweetCard,
  ArchiveTweetPreview,
  DesktopAppState,
  SyncDownloadProgress,
  SyncPhase,
  SyncRun,
  SyncRunStatus,
  XArchiveImportResult,
} from "../src/types/desktop"
import {
  decodeHtmlEntities,
  decodeSnowflakeTimestamp,
  type ParsedLikesCapture,
  type ParsedTweet,
  parseLikesCaptureArtifact,
  parseTweetResult,
} from "./likes-import.ts"

type ArchiveStoreOptions = {
  dataDirectory: string
}

type TweetRow = {
  id: string
  url: string
  text: string
  imported_at: string
  created_at: string
  state: ArchiveTweetPreview["state"]
  like_count: number
  reply_count: number
  quoted_tweet_id: string | null
  in_reply_to_status_id: string | null
  in_reply_to_username: string | null
  card_json: string | null
  card_image_local_path: string | null
  author_id: string
  username: string
  display_name: string
  avatar_url: string | null
  avatar_local_path: string | null
  qt_id: string | null
  qt_url: string | null
  qt_text: string | null
  qt_created_at: string | null
  qt_state: string | null
  qt_like_count: number | null
  qt_reply_count: number | null
  qt_author_id: string | null
  qt_username: string | null
  qt_display_name: string | null
  qt_avatar_url: string | null
  qt_avatar_local_path: string | null
  qt_card_json: string | null
  qt_card_image_local_path: string | null
}

type TweetTagRow = {
  tweet_id: string
  tag_name: string
}

type ArchiveTagRow = {
  name: string
  tweet_count: number | null
}

type SyncRunRow = {
  id: string
  status: SyncRunStatus
  phase: SyncPhase
  source: SyncRun["source"]
  started_at: string
  finished_at: string | null
  scanned_count: number
  imported_count: number
  message: string
  resumable_from_phase: SyncPhase | null
  failed_media_count: number
  retryable_media_count: number
  pending_media_count: number
  completed_media_count: number
  total_media_count: number
}

type SyncCheckpointRow = {
  run_id: string
  max_tweets: number
  capture_artifact_path: string | null
  capture_completed_at: string | null
  import_completed_at: string | null
  download_completed_at: string | null
  resumable_from_phase: SyncPhase | null
  updated_at: string
}

type SyncCheckpoint = {
  runId: string
  maxTweets: number
  captureArtifactPath: string | null
  captureCompletedAt: string | null
  importCompletedAt: string | null
  downloadCompletedAt: string | null
  resumableFromPhase: SyncPhase | null
  updatedAt: string
}

type MediaDownloadRow = {
  id: string
  kind: ArchiveMedia["kind"]
  remote_url: string
}

export type DownloadTarget = {
  /** Media id, or `poster:<mediaId>`, `avatar:<authorId>`, `card:<tweetId>`. */
  id: string
  kind: ArchiveMedia["kind"]
  remoteUrl: string
}

type MediaDownloadJobStatus =
  | "pending"
  | "downloading"
  | "downloaded"
  | "failed"
  | "unavailable"

type MediaDownloadJobRow = {
  run_id: string
  media_id: string
  kind: ArchiveMedia["kind"]
  remote_url: string
  status: MediaDownloadJobStatus
  attempt_count: number
  last_error: string | null
  last_attempted_at: string | null
  downloaded_at: string | null
}

type MediaDownloadJob = {
  runId: string
  mediaId: string
  kind: ArchiveMedia["kind"]
  remoteUrl: string
  status: MediaDownloadJobStatus
  attemptCount: number
  lastError: string | null
  lastAttemptedAt: string | null
  downloadedAt: string | null
}

export class ArchiveStore {
  readonly dataDirectory: string
  readonly databasePath: string
  readonly mediaDirectory: string

  private readonly database: DatabaseSync
  private readonly statementCache = new Map<string, StatementSync>()
  private hasFullTextSearch = false
  /** Set when the schema upgrade needs saved captures re-imported once. */
  needsCaptureRebuild = false

  constructor({ dataDirectory }: ArchiveStoreOptions) {
    this.dataDirectory = dataDirectory
    this.databasePath = path.join(this.dataDirectory, "archive.db")
    this.mediaDirectory = path.join(this.dataDirectory, "media")

    mkdirSync(this.dataDirectory, { recursive: true })
    mkdirSync(this.mediaDirectory, { recursive: true })

    this.database = new DatabaseSync(this.databasePath)
    this.database.exec("PRAGMA journal_mode = WAL")
    this.database.exec("PRAGMA foreign_keys = ON")

    this.ensureSchema()
    this.migrateSchema()
  }

  getAppState(): Pick<DesktopAppState, "dataDirectory" | "services"> {
    return {
      dataDirectory: this.dataDirectory,
      services: [
        {
          id: "electron-shell",
          label: "Electron shell",
          status: "ready",
        },
        {
          id: "storage-layer",
          label: "Local storage",
          status: "ready",
        },
        {
          id: "capture-worker",
          label: "Capture worker",
          status: "ready",
        },
      ],
    }
  }

  importLikesCapture(artifactPath: string, maxTweets?: number) {
    const parsedCapture = parseLikesCaptureArtifact(artifactPath, maxTweets)
    return this.importParsedLikes(parsedCapture)
  }

  /**
   * Upserts parsed likes. Existing downloads (local paths), the first-archived
   * time and user tags are always preserved; tweets the user deleted from the
   * archive are never re-added as likes.
   */
  private importParsedLikes(parsedCapture: ParsedLikesCapture) {
    const tombstones = this.listTombstonedTweetIds()
    const importedIds = new Set<string>()
    let likedCount = 0
    let skippedCount = 0
    let mediaCount = 0

    this.database.exec("BEGIN")

    try {
      this.removeSeedData()

      for (const like of parsedCapture.likes) {
        const tweet = like.tweet

        if (tombstones.has(tweet.id)) {
          skippedCount += 1
          continue
        }

        this.upsertParsedTweet(tweet, {
          source: "like",
          likeSortIndex: like.likeSortIndex,
          seenAt: parsedCapture.capturedAt,
        })
        importedIds.add(tweet.id)
        likedCount += 1
        mediaCount += tweet.media.length

        if (tweet.quotedTweet) {
          this.upsertParsedTweet(tweet.quotedTweet, {
            source: "quoted",
            likeSortIndex: null,
            seenAt: parsedCapture.capturedAt,
          })
          importedIds.add(tweet.quotedTweet.id)
          mediaCount += tweet.quotedTweet.media.length
        }
      }

      this.database.exec("COMMIT")
    } catch (error) {
      this.database.exec("ROLLBACK")
      throw error
    }

    return {
      scannedCount: likedCount,
      importedCount: importedIds.size,
      skippedCount,
      mediaCount,
      likesResponseCount: parsedCapture.likesResponseCount,
      importedIds,
    }
  }

  private upsertParsedTweet(
    tweet: ParsedTweet,
    options: {
      source: "like" | "quoted"
      likeSortIndex: string | null
      seenAt: string
    },
  ) {
    this.cached(
      `
        INSERT INTO authors (id, username, display_name, avatar_url)
        VALUES (?, ?, ?, ?)
        ON CONFLICT(id) DO UPDATE SET
          username = excluded.username,
          display_name = excluded.display_name,
          avatar_url = COALESCE(excluded.avatar_url, authors.avatar_url)
      `
    ).run(tweet.authorId, tweet.username, tweet.displayName, tweet.avatarUrl)

    this.cached(
        `
          INSERT INTO tweets (
            id,
            author_id,
            url,
            text,
            imported_at,
            created_at,
            state,
            like_count,
            reply_count,
            source,
            quoted_tweet_id,
            like_sort_index,
            last_seen_at,
            in_reply_to_status_id,
            in_reply_to_username,
            card_json,
            raw_json
          ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
          ON CONFLICT(id) DO UPDATE SET
            author_id = excluded.author_id,
            url = excluded.url,
            text = excluded.text,
            created_at = excluded.created_at,
            state = excluded.state,
            like_count = excluded.like_count,
            reply_count = excluded.reply_count,
            source = CASE
              WHEN tweets.source = 'like' THEN tweets.source
              ELSE excluded.source
            END,
            quoted_tweet_id = COALESCE(excluded.quoted_tweet_id, tweets.quoted_tweet_id),
            like_sort_index = COALESCE(excluded.like_sort_index, tweets.like_sort_index),
            last_seen_at = COALESCE(excluded.last_seen_at, tweets.last_seen_at),
            in_reply_to_status_id = excluded.in_reply_to_status_id,
            in_reply_to_username = excluded.in_reply_to_username,
            card_json = excluded.card_json,
            raw_json = excluded.raw_json
        `
      ).run(
        tweet.id,
        tweet.authorId,
        tweet.url,
        tweet.text,
        options.seenAt,
        tweet.createdAt ?? options.seenAt,
        tweet.state,
        tweet.likeCount,
        tweet.replyCount,
        options.source,
        tweet.quotedTweet?.id ?? null,
        options.likeSortIndex,
        options.source === "like" ? options.seenAt : null,
        tweet.inReplyToStatusId,
        tweet.inReplyToUsername,
        tweet.card ? JSON.stringify(tweet.card) : null,
        tweet.rawJson,
      )

    const upsertMedia = this.cached(
      `
        INSERT INTO media (id, tweet_id, kind, remote_url, local_path, position, poster_url)
        VALUES (?, ?, ?, ?, NULL, ?, ?)
        ON CONFLICT(id) DO UPDATE SET
          tweet_id = excluded.tweet_id,
          kind = excluded.kind,
          remote_url = excluded.remote_url,
          position = excluded.position,
          poster_url = COALESCE(excluded.poster_url, media.poster_url)
      `
    )

    // Never delete or reset media rows here: a local copy may be the only one
    // left once the original tweet is gone.
    for (const media of tweet.media) {
      upsertMedia.run(
        media.id,
        tweet.id,
        media.kind,
        media.remoteUrl,
        media.position,
        media.posterUrl,
      )
    }
  }

  /** Ids that count as "already archived" for incremental sync. */
  listKnownLikeIds() {
    const rows = this.database
      .prepare(
        `
          SELECT id FROM tweets WHERE source = 'like'
          UNION
          SELECT id FROM deleted_tweets
        `
      )
      .all() as Array<{ id: string }>

    return new Set(rows.map((row) => row.id))
  }

  private listTombstonedTweetIds() {
    const rows = this.database
      .prepare("SELECT id FROM deleted_tweets")
      .all() as Array<{ id: string }>

    return new Set(rows.map((row) => row.id))
  }

  /**
   * Re-imports every saved capture (oldest first) and re-parses stored raw
   * JSON, so parser improvements reach tweets that were archived earlier.
   */
  rebuildFromCaptures(captureDirectory: string): ArchiveRebuildResult {
    const artifactPaths = listCaptureArtifacts(captureDirectory)
    const touchedIds = new Set<string>()
    let captureCount = 0

    for (const artifactPath of artifactPaths) {
      let parsedCapture: ParsedLikesCapture

      try {
        parsedCapture = parseLikesCaptureArtifact(artifactPath)
      } catch (error) {
        console.warn(
          `[archive] skipped unreadable capture ${artifactPath}: ${error instanceof Error ? error.message : String(error)}`,
        )
        continue
      }

      const result = this.importParsedLikes(parsedCapture)

      for (const id of result.importedIds) {
        touchedIds.add(id)
      }

      captureCount += 1
    }

    const reparsedCount = this.reparseStoredRawJson(touchedIds)

    return {
      captureCount,
      importedCount: touchedIds.size,
      reparsedCount,
    }
  }

  private reparseStoredRawJson(skipIds: Set<string>) {
    const rows = this.database
      .prepare(
        `
          SELECT id, source, like_sort_index, last_seen_at, imported_at, raw_json
          FROM tweets
          WHERE raw_json IS NOT NULL
        `
      )
      .all() as Array<{
      id: string
      source: "like" | "quoted"
      like_sort_index: string | null
      last_seen_at: string | null
      imported_at: string
      raw_json: string
    }>
    let reparsedCount = 0

    this.database.exec("BEGIN")

    try {
      for (const row of rows) {
        if (skipIds.has(row.id)) {
          continue
        }

        let raw: unknown

        try {
          raw = JSON.parse(row.raw_json)
        } catch {
          continue
        }

        const tweet = parseTweetResult(raw)

        if (!tweet) {
          continue
        }

        this.upsertParsedTweet(
          { ...tweet, quotedTweet: null },
          {
            source: row.source,
            likeSortIndex: row.like_sort_index,
            seenAt: row.last_seen_at ?? row.imported_at,
          },
        )
        reparsedCount += 1
      }

      this.database.exec("COMMIT")
    } catch (error) {
      this.database.exec("ROLLBACK")
      throw error
    }

    return reparsedCount
  }

  /**
   * Imports `like.js` from X's official "Download an archive of your data".
   * Only likes that are not archived yet are added; they carry the text and
   * id but no author or media until a later sync sees them again.
   */
  importXArchiveLikes(fileContent: string): XArchiveImportResult {
    const jsonStart = fileContent.indexOf("[")

    if (jsonStart === -1) {
      throw new Error("This file does not look like like.js from an X data archive.")
    }

    const entries = JSON.parse(fileContent.slice(jsonStart)) as Array<{
      like?: { tweetId?: string; fullText?: string; expandedUrl?: string }
    }>

    if (!Array.isArray(entries)) {
      throw new Error("This file does not look like like.js from an X data archive.")
    }

    const likes = entries
      .map((entry) => entry.like)
      .filter(
        (like): like is { tweetId: string; fullText?: string; expandedUrl?: string } =>
          typeof like?.tweetId === "string" && /^\d+$/.test(like.tweetId),
      )
    const existingIds = new Set(
      (
        this.database.prepare("SELECT id FROM tweets").all() as Array<{ id: string }>
      ).map((row) => row.id),
    )
    const tombstones = this.listTombstonedTweetIds()
    const importedAt = new Date().toISOString()
    const insertTweet = this.database.prepare(
      `
        INSERT INTO tweets (
          id, author_id, url, text, imported_at, created_at, state,
          like_count, reply_count, source, like_sort_index
        ) VALUES (?, ?, ?, ?, ?, ?, 'archive-only', 0, 0, 'like', ?)
      `
    )
    let addedCount = 0

    this.database.exec("BEGIN")

    try {
      this.database
        .prepare(
          `
            INSERT INTO authors (id, username, display_name, avatar_url)
            VALUES (?, 'unknown', 'Unknown author', NULL)
            ON CONFLICT(id) DO NOTHING
          `
        )
        .run(xArchiveAuthorId)

      likes.forEach((like, index) => {
        if (existingIds.has(like.tweetId) || tombstones.has(like.tweetId)) {
          return
        }

        // like.js lists newest first but has no like time. Keep that order and
        // sort these below every like the timeline sync has seen.
        const likeSortIndex = String(likes.length - index).padStart(20, "0")

        insertTweet.run(
          like.tweetId,
          xArchiveAuthorId,
          `https://x.com/i/web/status/${like.tweetId}`,
          decodeHtmlEntities(like.fullText ?? ""),
          importedAt,
          decodeSnowflakeTimestamp(like.tweetId) ?? importedAt,
          likeSortIndex,
        )
        existingIds.add(like.tweetId)
        addedCount += 1
      })

      this.database.exec("COMMIT")
    } catch (error) {
      this.database.exec("ROLLBACK")
      throw error
    }

    return {
      totalCount: likes.length,
      addedCount,
      skippedCount: likes.length - addedCount,
    }
  }

  /**
   * Writes a consistent SQLite copy plus a portable likes.json into a new
   * folder inside `parentDirectory`. Media stays in the data directory; the
   * JSON references it by path relative to that directory.
   */
  exportTo(parentDirectory: string): ArchiveExportResult {
    const stamp = new Date().toISOString().replaceAll(":", "-").replace(/\..+$/, "")
    const directory = path.join(parentDirectory, `twitter-likes-export-${stamp}`)

    mkdirSync(directory, { recursive: true })
    this.database
      .prepare("VACUUM INTO ?")
      .run(path.join(directory, "archive.db"))

    const tweets = this.mapTweetRows(
      this.database
        .prepare(
          `
            ${tweetSelectSql}
            WHERE tweets.source = 'like'
            ORDER BY ${tweetOrderSql("DESC")}
          `
        )
        .all() as TweetRow[],
    )
    const relativize = (localPath: string | null) =>
      localPath ? path.relative(this.dataDirectory, localPath) : null
    const portableTweet = (tweet: ArchiveTweetPreview): ArchiveTweetPreview => ({
      ...tweet,
      author: {
        ...tweet.author,
        avatarLocalPath: relativize(tweet.author.avatarLocalPath),
      },
      card:
        tweet.card?.kind === "link"
          ? { ...tweet.card, imageLocalPath: relativize(tweet.card.imageLocalPath) }
          : tweet.card,
      media: tweet.media.map((media) => ({
        ...media,
        localPath: relativize(media.localPath),
        posterLocalPath: relativize(media.posterLocalPath),
      })),
      quotedTweet: tweet.quotedTweet ? portableTweet(tweet.quotedTweet) : null,
    })

    writeFileSync(
      path.join(directory, "likes.json"),
      JSON.stringify(
        {
          exportedAt: new Date().toISOString(),
          mediaBaseDirectory: this.dataDirectory,
          tweetCount: tweets.length,
          tweets: tweets.map(portableTweet),
        },
        null,
        2,
      ),
      "utf8",
    )
    writeFileSync(
      path.join(directory, "README.txt"),
      [
        "Twitter Likes Manager export",
        "",
        "archive.db  - full SQLite copy of the archive (tweets, raw JSON, tags, sync history).",
        "likes.json  - every liked tweet in like order, newest first.",
        "",
        `Media paths in likes.json are relative to: ${this.dataDirectory}`,
        "Copy the media/ folder from there as well if you want a fully self-contained backup.",
        "",
      ].join("\n"),
      "utf8",
    )

    return { directory, tweetCount: tweets.length }
  }

  getArchiveSnapshot(options?: ArchiveQueryOptions): ArchiveSnapshot {
    const limit = normalizeArchiveLimit(options?.limit)
    const offset = normalizeArchiveOffset(options?.offset)
    const searchTerm = normalizeArchiveSearch(options?.search)
    const selectedTags = normalizeArchiveTags(options?.tags)
    const sortOrder = options?.sortOrder === "asc" ? "ASC" : "DESC"
    const archiveFilters = buildArchiveFilters({
      searchTerm,
      selectedTags,
      useFullTextSearch: this.hasFullTextSearch,
    })

    const stats = this.cached(
      `
        SELECT
          (SELECT COUNT(*) FROM tweets WHERE source = 'like') AS tweet_count,
          (SELECT COUNT(*) FROM authors) AS author_count,
          (SELECT COUNT(*) FROM media) AS media_count,
          (SELECT MAX(imported_at) FROM tweets WHERE source = 'like') AS latest_imported_at
      `
    ).get() as {
      tweet_count: number
      author_count: number
      media_count: number
      latest_imported_at: string | null
    }

    const filteredTweetCount = archiveFilters.hasFilters
      ? (
          this.database
            .prepare(
              `
                SELECT COUNT(DISTINCT tweets.id) AS cnt
                FROM tweets
                JOIN authors ON authors.id = tweets.author_id
                WHERE ${archiveFilters.whereClause}
              `
            )
            .get(...archiveFilters.params) as {
            cnt: number
          }
        ).cnt
      : stats.tweet_count

    const tweetRows = this.database
      .prepare(
        `
          ${tweetSelectSql}
          WHERE ${archiveFilters.whereClause}
          ORDER BY ${tweetOrderSql(sortOrder)}
          LIMIT ?
          OFFSET ?
        `
      )
      .all(...archiveFilters.params, limit, offset) as TweetRow[]

    const availableTags = this.cached(
      `
        SELECT
          tags.name,
          COUNT(DISTINCT CASE WHEN tweets.source = 'like' THEN tweet_tags.tweet_id END) AS tweet_count
        FROM tags
        LEFT JOIN tweet_tags ON tweet_tags.tag_name = tags.name
        LEFT JOIN tweets ON tweets.id = tweet_tags.tweet_id
        GROUP BY tags.name
        ORDER BY lower(tags.name) ASC
      `
    ).all() as ArchiveTagRow[]

    return {
      databasePath: this.databasePath,
      dataDirectory: this.dataDirectory,
      stats: {
        tweetCount: stats.tweet_count,
        filteredTweetCount,
        authorCount: stats.author_count,
        mediaCount: stats.media_count,
        latestImportedAt: stats.latest_imported_at,
        pendingMediaCount: this.countPendingDownloads(),
      },
      tags: availableTags.map((tag): ArchiveTag => ({
        name: tag.name,
        tweetCount: tag.tweet_count ?? 0,
      })),
      tweets: this.mapTweetRows(tweetRows),
    }
  }

  private mapTweetRows(tweetRows: TweetRow[]): ArchiveTweetPreview[] {
    const tweetTagsById = this.listTagsForTweetIds(tweetRows.map((tweet) => tweet.id))
    const mediaStatement = this.cached(
      `
        SELECT id, kind, remote_url, local_path, poster_url, poster_local_path
        FROM media
        WHERE tweet_id = ?
        ORDER BY position ASC, id ASC
      `
    )
    const listMedia = (tweetId: string): ArchiveMedia[] =>
      (
        mediaStatement.all(tweetId) as Array<{
          id: string
          kind: ArchiveMedia["kind"]
          remote_url: string
          local_path: string | null
          poster_url: string | null
          poster_local_path: string | null
        }>
      ).map((media) => ({
        id: media.id,
        kind: media.kind,
        remoteUrl: media.remote_url,
        localPath: media.local_path,
        posterUrl: media.poster_url,
        posterLocalPath: media.poster_local_path,
      }))

    return tweetRows.map((tweet) => {
      const media = listMedia(tweet.id)
      const quotedMedia = tweet.qt_id ? listMedia(tweet.qt_id) : []

      return {
        id: tweet.id,
        url: tweet.url,
        text: tweet.text,
        importedAt: tweet.imported_at,
        createdAt: tweet.created_at,
        state: tweet.state,
        metrics: {
          likes: tweet.like_count,
          replies: tweet.reply_count,
          mediaCount: media.length,
        },
        author: {
          id: tweet.author_id,
          username: tweet.username,
          displayName: tweet.display_name,
          avatarUrl: tweet.avatar_url,
          avatarLocalPath: tweet.avatar_local_path,
        },
        replyTo: tweet.in_reply_to_status_id
          ? {
              statusId: tweet.in_reply_to_status_id,
              username: tweet.in_reply_to_username,
            }
          : null,
        card: parseStoredCard(tweet.card_json, tweet.card_image_local_path),
        tags: tweetTagsById.get(tweet.id) ?? [],
        media,
        quotedTweet: tweet.qt_id
          ? {
              id: tweet.qt_id,
              url: tweet.qt_url ?? "",
              text: tweet.qt_text ?? "",
              importedAt: tweet.imported_at,
              createdAt: tweet.qt_created_at ?? tweet.imported_at,
              state: (tweet.qt_state as ArchiveTweetPreview["state"]) ?? "available",
              metrics: {
                likes: tweet.qt_like_count ?? 0,
                replies: tweet.qt_reply_count ?? 0,
                mediaCount: quotedMedia.length,
              },
              author: {
                id: tweet.qt_author_id ?? "",
                username: tweet.qt_username ?? "",
                displayName: tweet.qt_display_name ?? "",
                avatarUrl: tweet.qt_avatar_url,
                avatarLocalPath: tweet.qt_avatar_local_path,
              },
              replyTo: null,
              card: parseStoredCard(tweet.qt_card_json, tweet.qt_card_image_local_path),
              tags: [],
              media: quotedMedia,
              quotedTweet: null,
            }
          : null,
      }
    })
  }

  saveTweetTags(tweetId: string, tagNames: string[]) {
    const normalizedTagNames = normalizeArchiveTags(tagNames)
    const tweetExists = this.database
      .prepare("SELECT 1 AS exists_flag FROM tweets WHERE id = ?")
      .get(tweetId) as { exists_flag: number } | undefined

    if (!tweetExists) {
      throw new Error(`Tweet ${tweetId} does not exist`)
    }

    const insertTag = this.database.prepare(
      `
        INSERT INTO tags (name)
        VALUES (?)
        ON CONFLICT(name) DO NOTHING
      `
    )
    const deleteTagsForTweet = this.database.prepare(
      `
        DELETE FROM tweet_tags
        WHERE tweet_id = ?
      `
    )
    const insertTweetTag = this.database.prepare(
      `
        INSERT INTO tweet_tags (tweet_id, tag_name)
        VALUES (?, ?)
        ON CONFLICT(tweet_id, tag_name) DO NOTHING
      `
    )

    this.database.exec("BEGIN")

    try {
      deleteTagsForTweet.run(tweetId)

      for (const tagName of normalizedTagNames) {
        insertTag.run(tagName)
        insertTweetTag.run(tweetId, tagName)
      }

      this.database.exec("COMMIT")
    } catch (error) {
      this.database.exec("ROLLBACK")
      throw error
    }
  }

  deleteTweets(tweetIds: string[]) {
    const normalizedTweetIds = [...new Set(tweetIds.map((tweetId) => tweetId.trim()).filter(Boolean))]

    if (normalizedTweetIds.length === 0) {
      return
    }

    const selectedTweetRows = this.database
      .prepare(
        `
          SELECT id, quoted_tweet_id
          FROM tweets
          WHERE source = 'like'
            AND id IN (${normalizedTweetIds.map(() => "?").join(", ")})
        `
      )
      .all(...normalizedTweetIds) as Array<{
      id: string
      quoted_tweet_id: string | null
    }>

    if (selectedTweetRows.length === 0) {
      return
    }

    const selectedTweetIds = selectedTweetRows.map((row) => row.id)
    const quotedTweetIds = [
      ...new Set(
        selectedTweetRows
          .map((row) => row.quoted_tweet_id)
          .filter((tweetId): tweetId is string => Boolean(tweetId))
      ),
    ]

    const orphanedQuotedTweetIds =
      quotedTweetIds.length === 0
        ? []
        : (
            this.database
              .prepare(
                `
                  SELECT quoted.id
                  FROM tweets AS quoted
                  WHERE quoted.source = 'quoted'
                    AND quoted.id IN (${quotedTweetIds.map(() => "?").join(", ")})
                    AND NOT EXISTS (
                      SELECT 1
                      FROM tweets AS refs
                      WHERE refs.quoted_tweet_id = quoted.id
                        AND refs.id NOT IN (${selectedTweetIds.map(() => "?").join(", ")})
                    )
                `
              )
              .all(...quotedTweetIds, ...selectedTweetIds) as Array<{ id: string }>
          ).map((row) => row.id)

    const allTweetIdsToDelete = [...new Set([...selectedTweetIds, ...orphanedQuotedTweetIds])]
    const localMediaPaths = this.listLocalMediaPathsForTweetIds(allTweetIdsToDelete)
    const deletedAt = new Date().toISOString()

    this.database.exec("BEGIN")

    try {
      this.database
        .prepare(
          `
            DELETE FROM tweets
            WHERE id IN (${allTweetIdsToDelete.map(() => "?").join(", ")})
          `
        )
        .run(...allTweetIdsToDelete)

      // Remember removed likes so later syncs and rebuilds don't bring them back.
      const insertTombstone = this.database.prepare(
        `
          INSERT INTO deleted_tweets (id, deleted_at)
          VALUES (?, ?)
          ON CONFLICT(id) DO UPDATE SET deleted_at = excluded.deleted_at
        `
      )

      for (const tweetId of selectedTweetIds) {
        insertTombstone.run(tweetId, deletedAt)
      }

      const orphanedAvatarRows = this.database
        .prepare(
          `
            SELECT avatar_local_path
            FROM authors
            WHERE avatar_local_path IS NOT NULL
              AND id NOT IN (SELECT DISTINCT author_id FROM tweets)
          `
        )
        .all() as Array<{ avatar_local_path: string }>

      localMediaPaths.push(...orphanedAvatarRows.map((row) => row.avatar_local_path))

      this.database.exec(`
        DELETE FROM authors
        WHERE id NOT IN (SELECT DISTINCT author_id FROM tweets);

        DELETE FROM tags
        WHERE name NOT IN (SELECT DISTINCT tag_name FROM tweet_tags);
      `)

      this.database.exec("COMMIT")
    } catch (error) {
      this.database.exec("ROLLBACK")
      throw error
    }

    for (const localMediaPath of localMediaPaths) {
      this.removeLocalMediaFile(localMediaPath)
    }
  }

  deleteTag(tagName: string) {
    const normalizedName = tagName.trim().toLowerCase()
    this.database
      .prepare("DELETE FROM tags WHERE name = ?")
      .run(normalizedName)
  }

  /**
   * Everything that still needs a local copy: tweet media, video posters,
   * avatars (re-fetched when the URL changes) and link-card images. Targets
   * that answered 404/410 for the same URL are left out.
   */
  listMediaPendingDownload(limit?: number): DownloadTarget[] {
    const normalizedLimit =
      typeof limit === "number" && Number.isFinite(limit) && limit > 0
        ? Math.trunc(limit)
        : null

    const rows = this.database
      .prepare(
        `
          ${pendingDownloadsSql}
          ORDER BY sort_key DESC, id ASC
          ${normalizedLimit ? "LIMIT ?" : ""}
        `
      )
      .all(...(normalizedLimit ? [normalizedLimit] : [])) as MediaDownloadRow[]

    return rows.map((row) => ({
      id: row.id,
      kind: row.kind,
      remoteUrl: row.remote_url,
    }))
  }

  private countPendingDownloads() {
    return (
      this.cached(`SELECT COUNT(*) AS cnt FROM (${pendingDownloadsSql})`).get() as {
        cnt: number
      }
    ).cnt
  }

  listSyncRuns(limit = 8): SyncRun[] {
    const rows = this.database
      .prepare(
        `
          SELECT
            ${syncRunSelectColumns}
          FROM sync_runs
          LEFT JOIN sync_run_checkpoints
            ON sync_run_checkpoints.run_id = sync_runs.id
          LEFT JOIN media_download_job_stats
            ON media_download_job_stats.run_id = sync_runs.id
          ORDER BY started_at DESC
          LIMIT ?
        `
      )
      .all(limit) as SyncRunRow[]

    return rows.map((row) => this.mapSyncRun(row))
  }

  getSyncRun(id: string): SyncRun | null {
    const row = this.database
      .prepare(
        `
          SELECT
            ${syncRunSelectColumns}
          FROM sync_runs
          LEFT JOIN sync_run_checkpoints
            ON sync_run_checkpoints.run_id = sync_runs.id
          LEFT JOIN media_download_job_stats
            ON media_download_job_stats.run_id = sync_runs.id
          WHERE id = ?
        `
      )
      .get(id) as SyncRunRow | undefined

    return row ? this.mapSyncRun(row) : null
  }

  createSyncRun(run: SyncRun): SyncRun {
    this.database
      .prepare(
        `
          INSERT INTO sync_runs (
            id,
            status,
            phase,
            source,
            started_at,
            finished_at,
            scanned_count,
            imported_count,
            message
          ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
        `
      )
      .run(
        run.id,
        run.status,
        run.phase,
        run.source,
        run.startedAt,
        run.finishedAt,
        run.scannedCount,
        run.importedCount,
        run.message
      )

    return this.getSyncRun(run.id) ?? run
  }

  createSyncCheckpoint(runId: string, maxTweets: number) {
    const now = new Date().toISOString()
    const storedMaxTweets = maxTweets === Infinity ? -1 : maxTweets

    this.database
      .prepare(
        `
          INSERT INTO sync_run_checkpoints (
            run_id,
            max_tweets,
            capture_artifact_path,
            capture_completed_at,
            import_completed_at,
            download_completed_at,
            resumable_from_phase,
            updated_at
          ) VALUES (?, ?, NULL, NULL, NULL, NULL, NULL, ?)
          ON CONFLICT(run_id) DO UPDATE SET
            max_tweets = excluded.max_tweets,
            updated_at = excluded.updated_at
        `
      )
      .run(runId, storedMaxTweets, now)

    return this.getSyncCheckpoint(runId)
  }

  getSyncCheckpoint(runId: string): SyncCheckpoint | null {
    const row = this.database
      .prepare(
        `
          SELECT
            run_id,
            max_tweets,
            capture_artifact_path,
            capture_completed_at,
            import_completed_at,
            download_completed_at,
            resumable_from_phase,
            updated_at
          FROM sync_run_checkpoints
          WHERE run_id = ?
        `
      )
      .get(runId) as SyncCheckpointRow | undefined

    return row ? this.mapSyncCheckpoint(row) : null
  }

  updateSyncCheckpoint(
    runId: string,
    updates: {
      maxTweets?: number
      captureArtifactPath?: string | null
      captureCompletedAt?: string | null
      importCompletedAt?: string | null
      downloadCompletedAt?: string | null
      resumableFromPhase?: SyncPhase | null
    }
  ) {
    const currentCheckpoint = this.getSyncCheckpoint(runId)

    if (!currentCheckpoint) {
      throw new Error(`Sync checkpoint for run ${runId} does not exist`)
    }

    const updatedAt = new Date().toISOString()

    this.database
      .prepare(
        `
          UPDATE sync_run_checkpoints
          SET
            max_tweets = ?,
            capture_artifact_path = ?,
            capture_completed_at = ?,
            import_completed_at = ?,
            download_completed_at = ?,
            resumable_from_phase = ?,
            updated_at = ?
          WHERE run_id = ?
        `
      )
      .run(
        (updates.maxTweets ?? currentCheckpoint.maxTweets) === Infinity
          ? -1
          : (updates.maxTweets ?? currentCheckpoint.maxTweets),
        updates.captureArtifactPath === undefined
          ? currentCheckpoint.captureArtifactPath
          : updates.captureArtifactPath,
        updates.captureCompletedAt === undefined
          ? currentCheckpoint.captureCompletedAt
          : updates.captureCompletedAt,
        updates.importCompletedAt === undefined
          ? currentCheckpoint.importCompletedAt
          : updates.importCompletedAt,
        updates.downloadCompletedAt === undefined
          ? currentCheckpoint.downloadCompletedAt
          : updates.downloadCompletedAt,
        updates.resumableFromPhase === undefined
          ? currentCheckpoint.resumableFromPhase
          : updates.resumableFromPhase,
        updatedAt,
        runId
      )

    return this.getSyncCheckpoint(runId)
  }

  getLatestResumableRun(): SyncRun | null {
    const row = this.database
      .prepare(
        `
          SELECT
            ${syncRunSelectColumns}
          FROM sync_runs
          LEFT JOIN sync_run_checkpoints
            ON sync_run_checkpoints.run_id = sync_runs.id
          LEFT JOIN media_download_job_stats
            ON media_download_job_stats.run_id = sync_runs.id
          WHERE sync_run_checkpoints.resumable_from_phase IS NOT NULL
          ORDER BY sync_runs.started_at DESC
          LIMIT 1
        `
      )
      .get() as SyncRunRow | undefined

    return row ? this.mapSyncRun(row) : null
  }

  createOrRefreshMediaDownloadJobs(
    runId: string,
    items: Array<{
      id: string
      kind: ArchiveMedia["kind"]
      remoteUrl: string
    }>
  ) {
    const statement = this.database.prepare(
      `
        INSERT INTO media_download_jobs (
          run_id,
          media_id,
          kind,
          remote_url,
          status,
          attempt_count,
          last_error,
          last_attempted_at,
          downloaded_at
        ) VALUES (?, ?, ?, ?, 'pending', 0, NULL, NULL, NULL)
        ON CONFLICT(run_id, media_id) DO UPDATE SET
          kind = excluded.kind,
          remote_url = excluded.remote_url,
          status = CASE
            WHEN media_download_jobs.status = 'downloaded' THEN media_download_jobs.status
            ELSE 'pending'
          END,
          last_error = CASE
            WHEN media_download_jobs.status = 'downloaded' THEN media_download_jobs.last_error
            ELSE NULL
          END,
          last_attempted_at = CASE
            WHEN media_download_jobs.status = 'downloaded' THEN media_download_jobs.last_attempted_at
            ELSE NULL
          END,
          downloaded_at = CASE
            WHEN media_download_jobs.status = 'downloaded' THEN media_download_jobs.downloaded_at
            ELSE NULL
          END
      `
    )

    this.database.exec("BEGIN")

    try {
      for (const item of items) {
        statement.run(runId, item.id, item.kind, item.remoteUrl)
      }

      this.database.exec("COMMIT")
    } catch (error) {
      this.database.exec("ROLLBACK")
      throw error
    }
  }

  listMediaDownloadJobs(
    runId: string,
    statuses?: MediaDownloadJobStatus[]
  ): MediaDownloadJob[] {
    const filters = statuses ?? []
    const rows = this.database
      .prepare(
        `
          SELECT
            run_id,
            media_id,
            kind,
            remote_url,
            status,
            attempt_count,
            last_error,
            last_attempted_at,
            downloaded_at
          FROM media_download_jobs
          WHERE run_id = ?
            ${
              filters.length > 0
                ? `AND status IN (${filters.map(() => "?").join(", ")})`
                : ""
            }
          ORDER BY media_id ASC
        `
      )
      .all(runId, ...filters) as MediaDownloadJobRow[]

    return rows.map((row) => this.mapMediaDownloadJob(row))
  }

  markMediaDownloadStarted(runId: string, mediaId: string) {
    const lastAttemptedAt = new Date().toISOString()

    this.database
      .prepare(
        `
          UPDATE media_download_jobs
          SET
            status = 'downloading',
            attempt_count = attempt_count + 1,
            last_attempted_at = ?
          WHERE run_id = ?
            AND media_id = ?
        `
      )
      .run(lastAttemptedAt, runId, mediaId)
  }

  markMediaDownloadFailed(runId: string, mediaId: string, lastError: string) {
    const lastAttemptedAt = new Date().toISOString()

    this.database
      .prepare(
        `
          UPDATE media_download_jobs
          SET
            status = 'failed',
            last_error = ?,
            last_attempted_at = ?
          WHERE run_id = ?
            AND media_id = ?
        `
      )
      .run(lastError, lastAttemptedAt, runId, mediaId)
  }

  markMediaDownloaded(
    runId: string,
    targetId: string,
    localPath: string,
    remoteUrl: string,
  ) {
    const completedAt = new Date().toISOString()
    const [prefix, ...rest] = targetId.split(":")
    const ownerId = rest.length > 0 ? rest.join(":") : prefix

    this.database.exec("BEGIN")

    try {
      this.database
        .prepare(
          `
            UPDATE media_download_jobs
            SET
              status = 'downloaded',
              last_error = NULL,
              downloaded_at = ?,
              last_attempted_at = COALESCE(last_attempted_at, ?)
            WHERE run_id = ?
              AND media_id = ?
          `
        )
        .run(completedAt, completedAt, runId, targetId)

      if (rest.length > 0 && prefix === "avatar") {
        this.database
          .prepare(
            "UPDATE authors SET avatar_local_path = ?, avatar_local_url = ? WHERE id = ?"
          )
          .run(localPath, remoteUrl, ownerId)
      } else if (rest.length > 0 && prefix === "poster") {
        this.database
          .prepare("UPDATE media SET poster_local_path = ? WHERE id = ?")
          .run(localPath, ownerId)
      } else if (rest.length > 0 && prefix === "card") {
        this.database
          .prepare("UPDATE tweets SET card_image_local_path = ? WHERE id = ?")
          .run(localPath, ownerId)
      } else {
        this.database
          .prepare("UPDATE media SET local_path = ? WHERE id = ?")
          .run(localPath, targetId)
      }

      this.database.exec("COMMIT")
    } catch (error) {
      this.database.exec("ROLLBACK")
      throw error
    }
  }

  /** The remote file is gone (404/410); stop retrying it until its URL changes. */
  markMediaDownloadUnavailable(
    runId: string,
    targetId: string,
    remoteUrl: string,
    lastError: string,
  ) {
    const checkedAt = new Date().toISOString()

    this.database
      .prepare(
        `
          UPDATE media_download_jobs
          SET status = 'unavailable', last_error = ?, last_attempted_at = ?
          WHERE run_id = ? AND media_id = ?
        `
      )
      .run(lastError, checkedAt, runId, targetId)
    this.database
      .prepare(
        `
          INSERT INTO unavailable_downloads (target_id, remote_url, checked_at)
          VALUES (?, ?, ?)
          ON CONFLICT(target_id) DO UPDATE SET
            remote_url = excluded.remote_url,
            checked_at = excluded.checked_at
        `
      )
      .run(targetId, remoteUrl, checkedAt)
  }

  summarizeMediaDownloadJobs(runId: string): SyncDownloadProgress | null {
    const row = this.database
      .prepare(
        `
          SELECT
            COUNT(*) AS total_media_count,
            SUM(CASE WHEN status = 'downloaded' THEN 1 ELSE 0 END) AS completed_media_count,
            SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END) AS failed_media_count,
            SUM(CASE WHEN status IN ('pending', 'downloading') THEN 1 ELSE 0 END) AS pending_media_count
          FROM media_download_jobs
          WHERE run_id = ?
        `
      )
      .get(runId) as {
      total_media_count: number
      completed_media_count: number | null
      failed_media_count: number | null
      pending_media_count: number | null
    }

    if (!row || row.total_media_count === 0) {
      return null
    }

    return {
      completedCount: row.completed_media_count ?? 0,
      failedCount: row.failed_media_count ?? 0,
      pendingCount: row.pending_media_count ?? 0,
      totalCount: row.total_media_count,
    }
  }

  /** Runs still marked "running" at startup were cut off by a quit or crash. */
  markInterruptedRuns() {
    this.database
      .prepare(
        `
          UPDATE sync_runs
          SET
            status = 'failed',
            phase = 'failed',
            finished_at = COALESCE(finished_at, ?),
            message = 'Interrupted because the app was closed. Resume to continue from the saved checkpoint.'
          WHERE status = 'running'
        `
      )
      .run(new Date().toISOString())
  }

  updateSyncRun(
    id: string,
    updates: {
      status?: SyncRunStatus
      phase?: SyncPhase
      finishedAt?: string | null
      scannedCount?: number
      importedCount?: number
      message?: string
    }
  ): SyncRun {
    const currentRun = this.getSyncRun(id)

    if (!currentRun) {
      throw new Error(`Sync run ${id} does not exist`)
    }

    this.database
      .prepare(
        `
          UPDATE sync_runs
          SET
            status = ?,
            phase = ?,
            finished_at = ?,
            scanned_count = ?,
            imported_count = ?,
            message = ?
          WHERE id = ?
        `
      )
      .run(
        updates.status ?? currentRun.status,
        updates.phase ?? currentRun.phase,
        updates.finishedAt === undefined
          ? currentRun.finishedAt
          : updates.finishedAt,
        updates.scannedCount ?? currentRun.scannedCount,
        updates.importedCount ?? currentRun.importedCount,
        updates.message ?? currentRun.message,
        id
      )

    const nextRun = this.getSyncRun(id)

    if (!nextRun) {
      throw new Error(`Sync run ${id} disappeared after update`)
    }

    return nextRun
  }

  private migrateSchema() {
    const columns = this.database
      .prepare("PRAGMA table_info(tweets)")
      .all() as Array<{ name: string }>

    if (columns.some((col) => col.name === "liked_at")) {
      this.database.exec(
        "ALTER TABLE tweets RENAME COLUMN liked_at TO imported_at"
      )
    }

    const columnNames = new Set(columns.map((col) => col.name))

    if (!columnNames.has("source")) {
      this.database.exec(
        "ALTER TABLE tweets ADD COLUMN source TEXT NOT NULL DEFAULT 'like'"
      )
    }

    if (!columnNames.has("quoted_tweet_id")) {
      this.database.exec(
        "ALTER TABLE tweets ADD COLUMN quoted_tweet_id TEXT"
      )
    }

    this.database.exec(`
      CREATE TABLE IF NOT EXISTS tags (
        name TEXT PRIMARY KEY
      ) STRICT;

      CREATE TABLE IF NOT EXISTS tweet_tags (
        tweet_id TEXT NOT NULL REFERENCES tweets(id) ON DELETE CASCADE,
        tag_name TEXT NOT NULL REFERENCES tags(name) ON DELETE CASCADE,
        PRIMARY KEY (tweet_id, tag_name)
      ) STRICT;

      CREATE INDEX IF NOT EXISTS idx_tweet_tags_tag_name
      ON tweet_tags (tag_name, tweet_id);
    `)

    this.addMissingColumns("tweets", {
      like_sort_index: "TEXT",
      last_seen_at: "TEXT",
      in_reply_to_status_id: "TEXT",
      in_reply_to_username: "TEXT",
      card_json: "TEXT",
      card_image_local_path: "TEXT",
      raw_json: "TEXT",
    })
    this.addMissingColumns("authors", {
      avatar_local_path: "TEXT",
      avatar_local_url: "TEXT",
    })
    this.addMissingColumns("media", {
      position: "INTEGER NOT NULL DEFAULT 0",
      poster_url: "TEXT",
      poster_local_path: "TEXT",
    })

    if (!columnNames.has("like_sort_index")) {
      const tweetCount = (
        this.database.prepare("SELECT COUNT(*) AS cnt FROM tweets").get() as {
          cnt: number
        }
      ).cnt
      // Older imports stored the same timestamp for every like, so the real
      // order has to be recovered from the saved captures once.
      this.needsCaptureRebuild = tweetCount > 0
    }

    this.database.exec(`
      CREATE TABLE IF NOT EXISTS deleted_tweets (
        id TEXT PRIMARY KEY,
        deleted_at TEXT NOT NULL
      ) STRICT;

      CREATE TABLE IF NOT EXISTS unavailable_downloads (
        target_id TEXT PRIMARY KEY,
        remote_url TEXT NOT NULL,
        checked_at TEXT NOT NULL
      ) STRICT;

      CREATE INDEX IF NOT EXISTS idx_tweets_source_sort
      ON tweets (source, like_sort_index);

      CREATE INDEX IF NOT EXISTS idx_media_tweet_id
      ON media (tweet_id, position);

      DROP VIEW IF EXISTS media_download_job_stats;

      CREATE VIEW media_download_job_stats AS
      SELECT
        run_id,
        COUNT(*) AS total_media_count,
        SUM(CASE WHEN status = 'downloaded' THEN 1 ELSE 0 END) AS completed_media_count,
        SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END) AS failed_media_count,
        SUM(CASE WHEN status IN ('pending', 'downloading') THEN 1 ELSE 0 END) AS pending_media_count,
        SUM(CASE WHEN status IN ('pending', 'downloading', 'failed') THEN 1 ELSE 0 END) AS retryable_media_count
      FROM media_download_jobs
      GROUP BY run_id;
    `)

    this.ensureFullTextSearch()
  }

  private addMissingColumns(table: string, columns: Record<string, string>) {
    const existing = new Set(
      (
        this.database.prepare(`PRAGMA table_info(${table})`).all() as Array<{
          name: string
        }>
      ).map((column) => column.name),
    )

    for (const [name, definition] of Object.entries(columns)) {
      if (!existing.has(name)) {
        this.database.exec(`ALTER TABLE ${table} ADD COLUMN ${name} ${definition}`)
      }
    }
  }

  /**
   * Trigram FTS5 index over tweet text (works for CJK and substrings). The FTS
   * rowid is the numeric tweet id, which stays stable across VACUUM.
   */
  private ensureFullTextSearch() {
    try {
      const exists = this.database
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'tweets_fts'")
        .get()

      if (!exists) {
        this.database.exec(`
          CREATE VIRTUAL TABLE tweets_fts USING fts5(text, tokenize = 'trigram');
          INSERT INTO tweets_fts (rowid, text)
          SELECT CAST(id AS INTEGER), text FROM tweets
          WHERE id <> '' AND id NOT GLOB '*[^0-9]*';
        `)
      }

      this.database.exec(`
        CREATE TRIGGER IF NOT EXISTS tweets_fts_after_insert AFTER INSERT ON tweets
        WHEN new.id <> '' AND new.id NOT GLOB '*[^0-9]*'
        BEGIN
          INSERT INTO tweets_fts (rowid, text) VALUES (CAST(new.id AS INTEGER), new.text);
        END;

        CREATE TRIGGER IF NOT EXISTS tweets_fts_after_delete AFTER DELETE ON tweets
        WHEN old.id <> '' AND old.id NOT GLOB '*[^0-9]*'
        BEGIN
          DELETE FROM tweets_fts WHERE rowid = CAST(old.id AS INTEGER);
        END;

        CREATE TRIGGER IF NOT EXISTS tweets_fts_after_update AFTER UPDATE OF text ON tweets
        WHEN new.id <> '' AND new.id NOT GLOB '*[^0-9]*'
        BEGIN
          DELETE FROM tweets_fts WHERE rowid = CAST(old.id AS INTEGER);
          INSERT INTO tweets_fts (rowid, text) VALUES (CAST(new.id AS INTEGER), new.text);
        END;
      `)
      this.hasFullTextSearch = true
    } catch (error) {
      console.warn(
        `[archive] full-text search unavailable, falling back to LIKE: ${error instanceof Error ? error.message : String(error)}`,
      )
      this.hasFullTextSearch = false
    }
  }

  private cached(sql: string) {
    let statement = this.statementCache.get(sql)

    if (!statement) {
      statement = this.database.prepare(sql)
      this.statementCache.set(sql, statement)
    }

    return statement
  }

  private ensureSchema() {
    this.database.exec(`
      CREATE TABLE IF NOT EXISTS sync_runs (
        id TEXT PRIMARY KEY,
        status TEXT NOT NULL,
        phase TEXT NOT NULL,
        source TEXT NOT NULL,
        started_at TEXT NOT NULL,
        finished_at TEXT,
        scanned_count INTEGER NOT NULL DEFAULT 0,
        imported_count INTEGER NOT NULL DEFAULT 0,
        message TEXT NOT NULL
      ) STRICT;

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

      CREATE TABLE IF NOT EXISTS tags (
        name TEXT PRIMARY KEY
      ) STRICT;

      CREATE TABLE IF NOT EXISTS tweet_tags (
        tweet_id TEXT NOT NULL REFERENCES tweets(id) ON DELETE CASCADE,
        tag_name TEXT NOT NULL REFERENCES tags(name) ON DELETE CASCADE,
        PRIMARY KEY (tweet_id, tag_name)
      ) STRICT;

      CREATE TABLE IF NOT EXISTS sync_run_checkpoints (
        run_id TEXT PRIMARY KEY REFERENCES sync_runs(id) ON DELETE CASCADE,
        max_tweets INTEGER NOT NULL DEFAULT 200,
        capture_artifact_path TEXT,
        capture_completed_at TEXT,
        import_completed_at TEXT,
        download_completed_at TEXT,
        resumable_from_phase TEXT,
        updated_at TEXT NOT NULL
      ) STRICT;

      CREATE TABLE IF NOT EXISTS media_download_jobs (
        run_id TEXT NOT NULL REFERENCES sync_runs(id) ON DELETE CASCADE,
        media_id TEXT NOT NULL,
        kind TEXT NOT NULL,
        remote_url TEXT NOT NULL,
        status TEXT NOT NULL,
        attempt_count INTEGER NOT NULL DEFAULT 0,
        last_error TEXT,
        last_attempted_at TEXT,
        downloaded_at TEXT,
        PRIMARY KEY (run_id, media_id)
      ) STRICT;

      CREATE VIEW IF NOT EXISTS media_download_job_stats AS
      SELECT
        run_id,
        COUNT(*) AS total_media_count,
        SUM(CASE WHEN status = 'downloaded' THEN 1 ELSE 0 END) AS completed_media_count,
        SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END) AS failed_media_count,
        SUM(CASE WHEN status IN ('pending', 'downloading') THEN 1 ELSE 0 END) AS pending_media_count,
        SUM(CASE WHEN status != 'downloaded' THEN 1 ELSE 0 END) AS retryable_media_count
      FROM media_download_jobs
      GROUP BY run_id;

      CREATE INDEX IF NOT EXISTS idx_sync_run_checkpoints_resumable_phase
      ON sync_run_checkpoints (resumable_from_phase, updated_at DESC);

      CREATE INDEX IF NOT EXISTS idx_media_download_jobs_run_status
      ON media_download_jobs (run_id, status);

      CREATE INDEX IF NOT EXISTS idx_tweet_tags_tag_name
      ON tweet_tags (tag_name, tweet_id);
    `)
  }

  private removeSeedData() {
    this.database.exec(`
      DELETE FROM media WHERE id LIKE 'media-%';
      DELETE FROM tweets WHERE id LIKE 'tweet-%';
      DELETE FROM authors WHERE id LIKE 'author-%';
    `)
  }

  private listTagsForTweetIds(tweetIds: string[]) {
    const tagsByTweetId = new Map<string, string[]>()

    if (tweetIds.length === 0) {
      return tagsByTweetId
    }

    const rows = this.database
      .prepare(
        `
          SELECT tweet_id, tag_name
          FROM tweet_tags
          WHERE tweet_id IN (${tweetIds.map(() => "?").join(", ")})
          ORDER BY lower(tag_name) ASC
        `
      )
      .all(...tweetIds) as TweetTagRow[]

    for (const row of rows) {
      const existingTags = tagsByTweetId.get(row.tweet_id)

      if (existingTags) {
        existingTags.push(row.tag_name)
        continue
      }

      tagsByTweetId.set(row.tweet_id, [row.tag_name])
    }

    return tagsByTweetId
  }

  private mapSyncRun(row: SyncRunRow): SyncRun {
    const totalCount = row.total_media_count ?? 0

    return {
      id: row.id,
      status: row.status,
      phase: row.phase,
      source: row.source,
      startedAt: row.started_at,
      finishedAt: row.finished_at,
      scannedCount: row.scanned_count,
      importedCount: row.imported_count,
      message: row.message,
      hasResumableCheckpoint: Boolean(row.resumable_from_phase),
      resumableFromPhase: row.resumable_from_phase,
      failedMediaCount: row.failed_media_count ?? 0,
      retryableMediaCount: row.retryable_media_count ?? 0,
      downloadProgress:
        totalCount > 0
          ? {
              completedCount: row.completed_media_count ?? 0,
              failedCount: row.failed_media_count ?? 0,
              pendingCount: row.pending_media_count ?? 0,
              totalCount,
            }
          : null,
    }
  }

  private mapSyncCheckpoint(row: SyncCheckpointRow): SyncCheckpoint {
    return {
      runId: row.run_id,
      maxTweets: row.max_tweets === -1 ? Infinity : row.max_tweets,
      captureArtifactPath: row.capture_artifact_path,
      captureCompletedAt: row.capture_completed_at,
      importCompletedAt: row.import_completed_at,
      downloadCompletedAt: row.download_completed_at,
      resumableFromPhase: row.resumable_from_phase,
      updatedAt: row.updated_at,
    }
  }

  private mapMediaDownloadJob(row: MediaDownloadJobRow): MediaDownloadJob {
    return {
      runId: row.run_id,
      mediaId: row.media_id,
      kind: row.kind,
      remoteUrl: row.remote_url,
      status: row.status,
      attemptCount: row.attempt_count,
      lastError: row.last_error,
      lastAttemptedAt: row.last_attempted_at,
      downloadedAt: row.downloaded_at,
    }
  }

  private listLocalMediaPathsForTweetIds(tweetIds: string[]) {
    if (tweetIds.length === 0) {
      return []
    }

    const placeholders = tweetIds.map(() => "?").join(", ")
    const rows = this.database
      .prepare(
        `
          SELECT local_path FROM media
          WHERE tweet_id IN (${placeholders}) AND local_path IS NOT NULL
          UNION
          SELECT poster_local_path FROM media
          WHERE tweet_id IN (${placeholders}) AND poster_local_path IS NOT NULL
          UNION
          SELECT card_image_local_path FROM tweets
          WHERE id IN (${placeholders}) AND card_image_local_path IS NOT NULL
        `
      )
      .all(...tweetIds, ...tweetIds, ...tweetIds) as Array<{ local_path: string | null }>

    return [...new Set(rows.map((row) => row.local_path).filter((localPath): localPath is string => Boolean(localPath)))]
  }

  private removeLocalMediaFile(localPath: string) {
    const resolvedMediaRoot = path.resolve(this.mediaDirectory)
    const resolvedMediaPath = path.resolve(localPath)
    const relativePath = path.relative(resolvedMediaRoot, resolvedMediaPath)

    if (relativePath.startsWith("..") || path.isAbsolute(relativePath)) {
      return
    }

    rmSync(resolvedMediaPath, { force: true })
  }
}

const syncRunSelectColumns = `
  sync_runs.id,
  sync_runs.status,
  sync_runs.phase,
  sync_runs.source,
  sync_runs.started_at,
  sync_runs.finished_at,
  sync_runs.scanned_count,
  sync_runs.imported_count,
  sync_runs.message,
  sync_run_checkpoints.resumable_from_phase,
  COALESCE(media_download_job_stats.failed_media_count, 0) AS failed_media_count,
  COALESCE(media_download_job_stats.retryable_media_count, 0) AS retryable_media_count,
  COALESCE(media_download_job_stats.pending_media_count, 0) AS pending_media_count,
  COALESCE(media_download_job_stats.completed_media_count, 0) AS completed_media_count,
  COALESCE(media_download_job_stats.total_media_count, 0) AS total_media_count
`

const xArchiveAuthorId = "x-data-archive-unknown"

const tweetSelectSql = `
  SELECT
    tweets.id,
    tweets.url,
    tweets.text,
    tweets.imported_at,
    tweets.created_at,
    tweets.state,
    tweets.like_count,
    tweets.reply_count,
    tweets.quoted_tweet_id,
    tweets.in_reply_to_status_id,
    tweets.in_reply_to_username,
    tweets.card_json,
    tweets.card_image_local_path,
    authors.id AS author_id,
    authors.username,
    authors.display_name,
    authors.avatar_url,
    authors.avatar_local_path,
    qt.id AS qt_id,
    qt.url AS qt_url,
    qt.text AS qt_text,
    qt.created_at AS qt_created_at,
    qt.state AS qt_state,
    qt.like_count AS qt_like_count,
    qt.reply_count AS qt_reply_count,
    qt.card_json AS qt_card_json,
    qt.card_image_local_path AS qt_card_image_local_path,
    qta.id AS qt_author_id,
    qta.username AS qt_username,
    qta.display_name AS qt_display_name,
    qta.avatar_url AS qt_avatar_url,
    qta.avatar_local_path AS qt_avatar_local_path
  FROM tweets
  JOIN authors ON authors.id = tweets.author_id
  LEFT JOIN tweets qt ON qt.id = tweets.quoted_tweet_id
  LEFT JOIN authors qta ON qta.id = qt.author_id
`

/** Like order comes from the Likes timeline sortIndex; imported_at is only a fallback. */
function tweetOrderSql(order: "ASC" | "DESC") {
  return `tweets.like_sort_index ${order}, tweets.imported_at ${order}, tweets.rowid ${order === "DESC" ? "ASC" : "DESC"}`
}

const pendingDownloadsSql = `
  SELECT * FROM (
    SELECT media.id AS id, media.kind AS kind, media.remote_url AS remote_url,
      COALESCE(tweets.like_sort_index, '') AS sort_key
    FROM media
    JOIN tweets ON tweets.id = media.tweet_id
    WHERE media.local_path IS NULL

    UNION ALL

    SELECT 'poster:' || media.id, 'photo', media.poster_url,
      COALESCE(tweets.like_sort_index, '')
    FROM media
    JOIN tweets ON tweets.id = media.tweet_id
    WHERE media.poster_url IS NOT NULL AND media.poster_local_path IS NULL

    UNION ALL

    SELECT 'avatar:' || authors.id, 'photo', authors.avatar_url, ''
    FROM authors
    WHERE authors.avatar_url IS NOT NULL
      AND authors.avatar_local_url IS NOT authors.avatar_url

    UNION ALL

    SELECT 'card:' || tweets.id, 'photo', json_extract(tweets.card_json, '$.imageUrl'),
      COALESCE(tweets.like_sort_index, '')
    FROM tweets
    WHERE tweets.card_image_local_path IS NULL
      AND json_extract(tweets.card_json, '$.imageUrl') IS NOT NULL
  ) AS pending
  WHERE NOT EXISTS (
    SELECT 1 FROM unavailable_downloads
    WHERE unavailable_downloads.target_id = pending.id
      AND unavailable_downloads.remote_url = pending.remote_url
  )
`

function parseStoredCard(
  cardJson: string | null,
  imageLocalPath: string | null,
): ArchiveTweetCard | null {
  if (!cardJson) {
    return null
  }

  try {
    const card = JSON.parse(cardJson) as ArchiveTweetCard
    return card.kind === "link" ? { ...card, imageLocalPath } : card
  } catch {
    return null
  }
}

/** Capture artifacts, oldest first (folder names are ISO timestamps). */
function listCaptureArtifacts(captureDirectory: string) {
  if (!existsSync(captureDirectory)) {
    return []
  }

  return readdirSync(captureDirectory, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name)
    .sort()
    .map((name) => {
      const jsonl = path.join(captureDirectory, name, "likes-responses.jsonl")
      const json = path.join(captureDirectory, name, "likes-responses.json")
      return existsSync(jsonl) ? jsonl : existsSync(json) ? json : null
    })
    .filter((artifactPath): artifactPath is string => artifactPath !== null)
}

function buildArchiveFilters({
  searchTerm,
  selectedTags,
  useFullTextSearch,
}: {
  searchTerm: string
  selectedTags: string[]
  useFullTextSearch: boolean
}) {
  const conditions = ["tweets.source = 'like'"]
  const params: Array<number | string> = []

  if (searchTerm) {
    const escapedSearchTerm = `%${escapeSqlLikePattern(searchTerm)}%`

    // Trigram matching needs at least three characters; shorter terms
    // (common for two-character CJK words) fall back to LIKE.
    if (useFullTextSearch && [...searchTerm].length >= 3) {
      conditions.push(`(
        CAST(tweets.id AS INTEGER) IN (
          SELECT rowid FROM tweets_fts WHERE tweets_fts MATCH ?
        )
        OR tweets.author_id IN (
          SELECT authors.id FROM authors
          WHERE lower(authors.username) LIKE ? ESCAPE '\\'
            OR lower(authors.display_name) LIKE ? ESCAPE '\\'
        )
      )`)
      params.push(`"${searchTerm.replaceAll('"', '""')}"`, escapedSearchTerm, escapedSearchTerm)
    } else {
      conditions.push(`(
        lower(tweets.text) LIKE ? ESCAPE '\\'
        OR lower(authors.username) LIKE ? ESCAPE '\\'
        OR lower(authors.display_name) LIKE ? ESCAPE '\\'
      )`)
      params.push(escapedSearchTerm, escapedSearchTerm, escapedSearchTerm)
    }
  }

  if (selectedTags.length > 0) {
    conditions.push(`tweets.id IN (
      SELECT tweet_tags.tweet_id
      FROM tweet_tags
      JOIN tweets tagged_tweets ON tagged_tweets.id = tweet_tags.tweet_id
      WHERE tagged_tweets.source = 'like'
        AND tweet_tags.tag_name IN (${selectedTags.map(() => "?").join(", ")})
      GROUP BY tweet_tags.tweet_id
      HAVING COUNT(DISTINCT tweet_tags.tag_name) = ?
    )`)
    params.push(...selectedTags, selectedTags.length)
  }

  return {
    hasFilters: Boolean(searchTerm) || selectedTags.length > 0,
    params,
    whereClause: conditions.join("\n                  AND "),
  }
}

function normalizeArchiveLimit(limit: number | undefined) {
  if (typeof limit !== "number" || !Number.isFinite(limit)) {
    return 24
  }

  return Math.min(200, Math.max(1, Math.trunc(limit)))
}

function normalizeArchiveOffset(offset: number | undefined) {
  if (typeof offset !== "number" || !Number.isFinite(offset)) {
    return 0
  }

  return Math.max(0, Math.trunc(offset))
}

function normalizeArchiveSearch(search: string | undefined) {
  if (typeof search !== "string") {
    return ""
  }

  return search.trim().toLowerCase()
}

function normalizeArchiveTags(tags: string[] | undefined) {
  if (!tags) {
    return []
  }

  return [...new Set(tags.map((tag) => tag.trim().toLowerCase()).filter(Boolean))]
}

function escapeSqlLikePattern(value: string) {
  return value.replaceAll("\\", "\\\\").replaceAll("%", "\\%").replaceAll("_", "\\_")
}