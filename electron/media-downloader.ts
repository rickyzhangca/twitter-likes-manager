import { createWriteStream } from "node:fs"
import { mkdir, rename, rm } from "node:fs/promises"
import path from "node:path"
import { Readable } from "node:stream"
import { pipeline } from "node:stream/promises"
import { setTimeout as delay } from "node:timers/promises"
import type { ReadableStream as WebReadableStream } from "node:stream/web"

import type { ArchiveMedia } from "../src/types/desktop"

type MediaDownloadItem = {
  /** Media id, or `poster:<mediaId>`, `avatar:<authorId>`, `card:<tweetId>`. */
  id: string
  kind: ArchiveMedia["kind"]
  remoteUrl: string
}

type DownloadedMedia = {
  id: string
  localPath: string | null
  attemptCount: number
  unavailable: boolean
}

type MediaDownloadSummary = {
  downloadedCount: number
  failedCount: number
  unavailableCount: number
  results: DownloadedMedia[]
}

type MediaDownloadHooks = {
  onAttemptStart?: (
    item: MediaDownloadItem,
    attemptCount: number,
  ) => Promise<void> | void
  onAttemptFailure?: (
    item: MediaDownloadItem,
    attemptCount: number,
    errorMessage: string,
  ) => Promise<void> | void
  onUnavailable?: (
    item: MediaDownloadItem,
    errorMessage: string,
  ) => Promise<void> | void
  onDownloadSuccess?: (
    item: MediaDownloadItem,
    download: DownloadedMedia,
  ) => Promise<void> | void
  /** Called once per item after its last attempt, whatever the outcome. */
  onItemFinished?: (item: MediaDownloadItem) => Promise<void> | void
}

const mediaDownloadConcurrency = 4
const maxAttempts = 4
const backoffDelaysMs = [1_000, 4_000, 15_000]
const maxRetryAfterMs = 5 * 60_000
const requestTimeoutMs = 5 * 60_000

class DownloadError extends Error {
  readonly permanent: boolean
  readonly retryAfterMs: number | null

  constructor(message: string, permanent: boolean, retryAfterMs: number | null = null) {
    super(message)
    this.permanent = permanent
    this.retryAfterMs = retryAfterMs
  }
}

export class MediaDownloader {
  private readonly mediaDirectory: string

  constructor(mediaDirectory: string) {
    this.mediaDirectory = mediaDirectory
  }

  async downloadAll(
    items: MediaDownloadItem[],
    hooks?: MediaDownloadHooks,
  ): Promise<MediaDownloadSummary> {
    if (items.length === 0) {
      return {
        downloadedCount: 0,
        failedCount: 0,
        unavailableCount: 0,
        results: [],
      }
    }

    await mkdir(this.mediaDirectory, { recursive: true })

    const results: DownloadedMedia[] = new Array(items.length)
    let nextItemIndex = 0

    await Promise.all(
      Array.from({ length: Math.min(mediaDownloadConcurrency, items.length) }, async () => {
        while (nextItemIndex < items.length) {
          const currentIndex = nextItemIndex
          nextItemIndex += 1
          results[currentIndex] = await this.downloadWithRetry(items[currentIndex], hooks)
          await hooks?.onItemFinished?.(items[currentIndex])
        }
      })
    )

    return {
      downloadedCount: results.filter((result) => result.localPath).length,
      failedCount: results.filter((result) => !result.localPath && !result.unavailable).length,
      unavailableCount: results.filter((result) => result.unavailable).length,
      results,
    }
  }

  private async downloadWithRetry(
    item: MediaDownloadItem,
    hooks?: MediaDownloadHooks,
  ): Promise<DownloadedMedia> {
    let attemptCount = 0

    while (attemptCount < maxAttempts) {
      attemptCount += 1

      await hooks?.onAttemptStart?.(item, attemptCount)

      try {
        const localPath = await this.downloadOnce(item)
        const download = {
          id: item.id,
          localPath,
          attemptCount,
          unavailable: false,
        }

        await hooks?.onDownloadSuccess?.(item, download)

        return download
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        console.warn(
          `[sync] media download failed for ${item.remoteUrl} on attempt ${attemptCount}: ${message}`,
        )

        if (error instanceof DownloadError && error.permanent) {
          await hooks?.onUnavailable?.(item, message)
          return { id: item.id, localPath: null, attemptCount, unavailable: true }
        }

        await hooks?.onAttemptFailure?.(item, attemptCount, message)

        if (attemptCount < maxAttempts) {
          const backoffMs =
            error instanceof DownloadError && error.retryAfterMs !== null
              ? error.retryAfterMs
              : backoffDelaysMs[attemptCount - 1]
          await delay(backoffMs)
        }
      }
    }

    return {
      id: item.id,
      localPath: null,
      attemptCount,
      unavailable: false,
    }
  }

  /** Streams to a `.part` file and renames it, so a crash never leaves a truncated file in place. */
  private async downloadOnce(item: MediaDownloadItem) {
    const response = await fetch(item.remoteUrl, {
      redirect: "follow",
      headers: {
        Accept: "image/*,video/*,*/*;q=0.8",
      },
      signal: AbortSignal.timeout(requestTimeoutMs),
    })

    if (response.status === 404 || response.status === 410) {
      throw new DownloadError(`Remote file is gone (${response.status})`, true)
    }

    if (response.status === 429 || response.status === 503) {
      throw new DownloadError(
        `Rate limited (${response.status})`,
        false,
        parseRetryAfter(response.headers.get("retry-after")),
      )
    }

    if (!response.ok || !response.body) {
      throw new DownloadError(`Unexpected ${response.status} response`, false)
    }

    const fileExtension = resolveFileExtension(
      item,
      response.headers.get("content-type"),
    )
    const filePath = path.join(
      this.mediaDirectory,
      `${downloadTargetFileStem(item.id)}${fileExtension}`,
    )
    const partialPath = `${filePath}.part`

    await mkdir(path.dirname(filePath), { recursive: true })

    try {
      await pipeline(
        Readable.fromWeb(response.body as unknown as WebReadableStream),
        createWriteStream(partialPath),
      )
      await rename(partialPath, filePath)
    } catch (error) {
      await rm(partialPath, { force: true })
      throw error
    }

    return filePath
  }
}

/** Where a download target lives inside the media directory (without extension). */
export function downloadTargetFileStem(targetId: string) {
  const separatorIndex = targetId.indexOf(":")

  if (separatorIndex === -1) {
    return sanitizeFileName(targetId)
  }

  const prefix = targetId.slice(0, separatorIndex)
  const ownerId = sanitizeFileName(targetId.slice(separatorIndex + 1))

  switch (prefix) {
    case "avatar":
      return path.join("avatars", ownerId)
    case "poster":
      return path.join("posters", ownerId)
    case "card":
      return path.join("cards", ownerId)
    default:
      return sanitizeFileName(targetId)
  }
}

function sanitizeFileName(value: string) {
  return value.replace(/[^A-Za-z0-9_-]/g, "_")
}

function parseRetryAfter(value: string | null) {
  if (!value) {
    return null
  }

  const seconds = Number(value)
  const delayMs = Number.isFinite(seconds)
    ? seconds * 1000
    : Date.parse(value) - Date.now()

  return Number.isFinite(delayMs) && delayMs > 0
    ? Math.min(delayMs, maxRetryAfterMs)
    : null
}

function resolveFileExtension(
  item: MediaDownloadItem,
  contentType: string | null,
) {
  const urlPathname = safeUrlPathname(item.remoteUrl)
  const pathnameExtension = path.extname(urlPathname).toLowerCase()

  if (pathnameExtension && pathnameExtension.length <= 5) {
    return pathnameExtension
  }

  if (contentType?.includes("image/jpeg")) {
    return ".jpg"
  }

  if (contentType?.includes("image/png")) {
    return ".png"
  }

  if (contentType?.includes("image/webp")) {
    return ".webp"
  }

  if (contentType?.includes("image/gif")) {
    return ".gif"
  }

  if (contentType?.includes("video/mp4")) {
    return ".mp4"
  }

  return item.kind === "photo" ? ".jpg" : ".mp4"
}

function safeUrlPathname(remoteUrl: string) {
  try {
    return new URL(remoteUrl).pathname
  } catch {
    return remoteUrl
  }
}
