import { readFileSync } from "node:fs"

import type {
  ArchiveMedia,
  ArchiveTweetCard,
  ArchiveTweetPreview,
} from "../src/types/desktop"

export type CapturedResponse = {
  url: string
  status: number
  body: string
  capturedAt?: string
}

type LegacyCaptureArtifact = {
  capturedAt: string
  responseCount: number
  responses: CapturedResponse[]
}

type RawLikesBody = {
  data?: {
    user?: {
      result?: {
        timeline?: {
          timeline?: {
            instructions?: RawInstruction[]
          }
        }
      }
    }
  }
}

type RawInstruction = {
  entries?: RawTimelineEntry[]
}

type RawTimelineEntry = {
  entryId?: string
  sortIndex?: string
  content?: {
    itemContent?: {
      tweet_results?: {
        result?: unknown
      }
    }
  }
}

type RawUser = {
  __typename?: string
  rest_id?: string
  core?: {
    screen_name?: string
    name?: string
  }
  avatar?: {
    image_url?: string
  }
  legacy?: {
    screen_name?: string
    name?: string
    profile_image_url_https?: string
    protected?: boolean
  }
  privacy?: {
    protected?: boolean
  }
  user?: unknown
  result?: unknown
}

type RawUrlEntity = {
  url?: string
  expanded_url?: string
  display_url?: string
}

type RawNoteTweet = {
  note_tweet_results?: {
    result?: {
      text?: string
      richtext?: {
        plain_text?: string
      }
      entity_set?: {
        urls?: RawUrlEntity[]
      }
    }
  }
}

type RawMediaVariant = {
  content_type?: string
  url?: string
  bitrate?: number
}

type RawMediaItem = {
  id_str?: string
  media_key?: string
  type?: string
  url?: string
  media_url_https?: string
  video_info?: {
    variants?: RawMediaVariant[]
  }
}

type RawTweetLegacy = {
  created_at?: string
  full_text?: string
  favorite_count?: number
  reply_count?: number
  is_quote_status?: boolean
  quoted_status_id_str?: string
  in_reply_to_status_id_str?: string
  in_reply_to_screen_name?: string
  entities?: {
    media?: RawMediaItem[]
    urls?: RawUrlEntity[]
  }
  extended_entities?: {
    media?: RawMediaItem[]
  }
}

type RawBindingValue = {
  key?: string
  value?: {
    string_value?: string
    boolean_value?: boolean
    image_value?: {
      url?: string
    }
  }
}

type RawCard = {
  legacy?: {
    name?: string
    binding_values?: RawBindingValue[]
  }
}

type RawTweet = {
  __typename?: string
  rest_id?: string
  core?: {
    user_results?: {
      result?: unknown
    }
  }
  legacy?: RawTweetLegacy
  note_tweet?: RawNoteTweet
  card?: RawCard
  quoted_status_result?: { result?: unknown }
  tweet?: unknown
  result?: unknown
}

export type ParsedMedia = {
  id: string
  kind: ArchiveMedia["kind"]
  remoteUrl: string
  posterUrl: string | null
  position: number
}

export type ParsedTweet = {
  id: string
  authorId: string
  username: string
  displayName: string
  avatarUrl: string | null
  url: string
  text: string
  createdAt: string | null
  state: ArchiveTweetPreview["state"]
  likeCount: number
  replyCount: number
  inReplyToStatusId: string | null
  inReplyToUsername: string | null
  card: ArchiveTweetCard | null
  media: ParsedMedia[]
  quotedTweet: ParsedTweet | null
  rawJson: string
}

export type ParsedLike = {
  tweet: ParsedTweet
  /** Zero-padded Likes timeline sortIndex; only comparable within and across prefix captures. */
  likeSortIndex: string | null
}

export type ParsedLikesCapture = {
  capturedAt: string
  likesResponseCount: number
  likes: ParsedLike[]
}

export function isLikesTimelineUrl(url: string) {
  return /\/i\/api\/graphql\/[^/]+\/Likes\?/.test(url)
}

/**
 * Reads a capture artifact. Supports the current JSON Lines format (one
 * response per line, appended while scrolling) and the legacy single JSON
 * document format.
 */
export function readCaptureArtifact(artifactPath: string): {
  capturedAt: string
  responses: CapturedResponse[]
} {
  const content = readFileSync(artifactPath, "utf8")

  if (artifactPath.endsWith(".jsonl")) {
    const responses: CapturedResponse[] = []

    for (const line of content.split("\n")) {
      if (!line.trim()) {
        continue
      }

      try {
        responses.push(JSON.parse(line) as CapturedResponse)
      } catch {
        // A crash can leave a truncated last line; skip it.
      }
    }

    return {
      capturedAt: responses[0]?.capturedAt ?? new Date().toISOString(),
      responses,
    }
  }

  const artifact = JSON.parse(content) as LegacyCaptureArtifact

  return {
    capturedAt: artifact.capturedAt,
    responses: artifact.responses,
  }
}

export function parseLikesCaptureArtifact(
  artifactPath: string,
  maxTweets?: number,
): ParsedLikesCapture {
  const artifact = readCaptureArtifact(artifactPath)
  return parseLikesResponses(artifact.responses, artifact.capturedAt, maxTweets)
}

export function parseLikesResponses(
  responses: CapturedResponse[],
  capturedAt: string,
  maxTweets?: number,
): ParsedLikesCapture {
  const likesResponses = responses.filter((response) =>
    isLikesTimelineUrl(response.url),
  )
  const likes: ParsedLike[] = []
  const seenTweetIds = new Set<string>()
  const limit =
    typeof maxTweets === "number" && Number.isFinite(maxTweets)
      ? Math.max(0, Math.trunc(maxTweets))
      : Infinity

  for (const response of likesResponses) {
    if (likes.length >= limit) {
      break
    }

    for (const entry of extractTimelineEntries(response.body)) {
      if (likes.length >= limit) {
        break
      }

      const tweet = parseTweetResult(
        entry.content?.itemContent?.tweet_results?.result,
      )

      if (!tweet || seenTweetIds.has(tweet.id)) {
        continue
      }

      seenTweetIds.add(tweet.id)
      likes.push({
        tweet,
        likeSortIndex: normalizeSortIndex(entry.sortIndex),
      })
    }
  }

  return {
    capturedAt,
    likesResponseCount: likesResponses.length,
    likes,
  }
}

/** Returns liked tweet ids in timeline order for a single Likes response body. */
export function extractLikedTweetIds(body: string) {
  return extractTimelineEntries(body)
    .map((entry) => entry.entryId ?? "")
    .filter((entryId) => entryId.startsWith("tweet-"))
    .map((entryId) => entryId.slice("tweet-".length))
}

function extractTimelineEntries(body: string): RawTimelineEntry[] {
  try {
    const parsed = JSON.parse(body) as RawLikesBody
    return (
      parsed.data?.user?.result?.timeline?.timeline?.instructions ?? []
    ).flatMap((instruction) => instruction.entries ?? [])
  } catch {
    return []
  }
}

/** Parses a raw GraphQL tweet result (as captured or as stored in raw_json). */
export function parseTweetResult(
  result: unknown,
  depth = 0,
): ParsedTweet | null {
  const tweet = unwrapTweetResult(result)

  if (!tweet?.rest_id || !tweet.legacy) {
    return null
  }

  const user = unwrapUserResult(tweet.core?.user_results?.result)
  const username = user?.core?.screen_name ?? user?.legacy?.screen_name

  if (!user?.rest_id || !username) {
    return null
  }

  const quotedTweet =
    depth === 0 && tweet.quoted_status_result?.result
      ? parseTweetResult(tweet.quoted_status_result.result, depth + 1)
      : null
  const quotedTweetId =
    quotedTweet?.id ?? tweet.legacy.quoted_status_id_str ?? null
  const isProtected = Boolean(
    user.privacy?.protected ?? user.legacy?.protected,
  )

  return {
    id: tweet.rest_id,
    authorId: user.rest_id,
    username,
    displayName: user.core?.name ?? user.legacy?.name ?? username,
    avatarUrl: upgradeAvatarUrl(
      user.avatar?.image_url ?? user.legacy?.profile_image_url_https ?? null,
    ),
    url: `https://x.com/${username}/status/${tweet.rest_id}`,
    text: buildTweetText(tweet, quotedTweetId),
    createdAt: parseTwitterDate(tweet.legacy.created_at),
    state: isProtected ? "protected" : "available",
    likeCount: toNumber(tweet.legacy.favorite_count),
    replyCount: toNumber(tweet.legacy.reply_count),
    inReplyToStatusId: tweet.legacy.in_reply_to_status_id_str ?? null,
    inReplyToUsername: tweet.legacy.in_reply_to_screen_name ?? null,
    card: parseCard(tweet),
    media: extractMedia(tweet.legacy, tweet.rest_id),
    quotedTweet,
    rawJson: JSON.stringify(tweet),
  }
}

function unwrapTweetResult(result: unknown): RawTweet | null {
  if (!result || typeof result !== "object") {
    return null
  }

  const candidate = result as RawTweet

  if (candidate.__typename === "Tweet") {
    return candidate
  }

  if (candidate.tweet && typeof candidate.tweet === "object") {
    return unwrapTweetResult(candidate.tweet)
  }

  if (candidate.result && typeof candidate.result === "object") {
    return unwrapTweetResult(candidate.result)
  }

  // Stored raw_json is already unwrapped but may lack __typename on old data.
  if (candidate.rest_id && candidate.legacy && !candidate.__typename) {
    return candidate
  }

  return null
}

function unwrapUserResult(result: unknown): RawUser | null {
  if (!result || typeof result !== "object") {
    return null
  }

  const candidate = result as RawUser

  if (candidate.__typename === "User") {
    return candidate
  }

  if (candidate.user && typeof candidate.user === "object") {
    return unwrapUserResult(candidate.user)
  }

  if (candidate.result && typeof candidate.result === "object") {
    return unwrapUserResult(candidate.result)
  }

  return null
}

function buildTweetText(tweet: RawTweet, quotedTweetId: string | null) {
  const note = tweet.note_tweet?.note_tweet_results?.result
  const noteText = note?.text ?? note?.richtext?.plain_text
  const isNote = typeof noteText === "string" && noteText.trim().length > 0
  let text = isNote
    ? (noteText as string)
    : typeof tweet.legacy?.full_text === "string"
      ? tweet.legacy.full_text
      : ""
  const urlEntities = [
    ...(isNote ? (note?.entity_set?.urls ?? []) : []),
    ...(tweet.legacy?.entities?.urls ?? []),
  ]
  const mediaShortUrls = new Set(
    [
      ...(tweet.legacy?.extended_entities?.media ?? []),
      ...(tweet.legacy?.entities?.media ?? []),
    ]
      .map((media) => media.url)
      .filter((url): url is string => typeof url === "string"),
  )

  // Media links point back at the tweet itself; X hides them in the text.
  for (const shortUrl of mediaShortUrls) {
    text = text.replaceAll(shortUrl, "")
  }

  for (const entity of urlEntities) {
    if (!entity.url) {
      continue
    }

    const expandedUrl = entity.expanded_url ?? entity.url
    const pointsAtQuotedTweet =
      quotedTweetId !== null &&
      /\/status(es)?\/(\d+)/.exec(expandedUrl)?.[2] === quotedTweetId

    text = text.replaceAll(entity.url, pointsAtQuotedTweet ? "" : expandedUrl)
  }

  return decodeHtmlEntities(text).trim()
}

const namedHtmlEntities: Record<string, string> = {
  amp: "&",
  lt: "<",
  gt: ">",
  quot: '"',
  apos: "'",
  nbsp: " ",
}

export function decodeHtmlEntities(text: string) {
  return text.replace(/&(#x[0-9a-f]+|#\d+|[a-z]+);/gi, (match, entity: string) => {
    if (entity[0] === "#") {
      const codePoint =
        entity[1] === "x" || entity[1] === "X"
          ? Number.parseInt(entity.slice(2), 16)
          : Number.parseInt(entity.slice(1), 10)

      try {
        return Number.isFinite(codePoint) ? String.fromCodePoint(codePoint) : match
      } catch {
        return match
      }
    }

    return namedHtmlEntities[entity.toLowerCase()] ?? match
  })
}

function parseCard(tweet: RawTweet): ArchiveTweetCard | null {
  const name = tweet.card?.legacy?.name
  const bindings = new Map<string, NonNullable<RawBindingValue["value"]>>()

  for (const binding of tweet.card?.legacy?.binding_values ?? []) {
    if (binding.key && binding.value) {
      bindings.set(binding.key, binding.value)
    }
  }

  if (!name || bindings.size === 0) {
    return null
  }

  const stringValue = (key: string) => {
    const value = bindings.get(key)?.string_value
    return typeof value === "string" && value.trim() ? value : null
  }

  if (/^poll\dchoice/.test(name)) {
    const choices: Array<{ label: string; count: number }> = []

    for (let index = 1; index <= 4; index += 1) {
      const label = stringValue(`choice${index}_label`)

      if (label) {
        choices.push({
          label,
          count: Number.parseInt(stringValue(`choice${index}_count`) ?? "0", 10) || 0,
        })
      }
    }

    return choices.length > 0
      ? {
          kind: "poll",
          choices,
          endsAt: stringValue("end_datetime_utc"),
          isFinal: bindings.get("counts_are_final")?.boolean_value === true,
        }
      : null
  }

  if (name === "unified_card") {
    return null
  }

  const shortCardUrl = stringValue("card_url")
  const expandedCardUrl =
    (shortCardUrl &&
      (tweet.legacy?.entities?.urls ?? []).find((url) => url.url === shortCardUrl)
        ?.expanded_url) ||
    shortCardUrl
  const imageUrl =
    [
      "photo_image_full_size_original",
      "summary_photo_image_original",
      "thumbnail_image_original",
      "player_image_original",
      "photo_image_full_size_large",
      "summary_photo_image_large",
      "thumbnail_image_large",
      "player_image_large",
    ]
      .map((key) => bindings.get(key)?.image_value?.url)
      .find((url): url is string => typeof url === "string") ?? null
  const title = stringValue("title")

  if (!title && !expandedCardUrl) {
    return null
  }

  return {
    kind: "link",
    url: expandedCardUrl,
    title: title ? decodeHtmlEntities(title) : null,
    description: stringValue("description"),
    domain: stringValue("vanity_url") ?? stringValue("domain"),
    imageUrl,
    imageLocalPath: null,
  }
}

function extractMedia(
  legacy: RawTweetLegacy | undefined,
  tweetId: string,
): ParsedMedia[] {
  const candidates =
    legacy?.extended_entities?.media ?? legacy?.entities?.media ?? []

  if (!Array.isArray(candidates)) {
    return []
  }

  return candidates
    .map((item, index) => {
      const kind = normalizeMediaKind(item.type)
      const remoteUrl = resolveMediaUrl(item, kind)

      if (!remoteUrl) {
        return null
      }

      return {
        id: item.id_str ?? item.media_key ?? `${tweetId}-media-${index}`,
        kind,
        remoteUrl,
        posterUrl:
          kind !== "photo" && typeof item.media_url_https === "string"
            ? item.media_url_https
            : null,
        position: index,
      } satisfies ParsedMedia
    })
    .filter((item): item is ParsedMedia => item !== null)
}

function resolveMediaUrl(media: RawMediaItem, kind: ArchiveMedia["kind"]) {
  if (kind === "photo") {
    return typeof media?.media_url_https === "string"
      ? toOriginalPhotoUrl(media.media_url_https)
      : null
  }

  const variants = Array.isArray(media?.video_info?.variants)
    ? media.video_info.variants
    : []
  const bestMp4 = variants
    .filter(
      (variant) =>
        variant?.content_type === "video/mp4" && typeof variant?.url === "string",
    )
    .sort((left, right) => toNumber(right?.bitrate) - toNumber(left?.bitrate))[0]

  if (bestMp4?.url) {
    return bestMp4.url
  }

  return typeof media?.media_url_https === "string" ? media.media_url_https : null
}

/** pbs.twimg.com serves a resized copy by default; `name=orig` returns the uploaded original. */
export function toOriginalPhotoUrl(url: string) {
  try {
    const parsed = new URL(url)

    if (parsed.hostname !== "pbs.twimg.com" || !parsed.pathname.startsWith("/media/")) {
      return url
    }

    parsed.searchParams.set("name", "orig")
    return parsed.toString()
  } catch {
    return url
  }
}

function upgradeAvatarUrl(url: string | null) {
  return url ? url.replace(/_normal(\.[a-z]+)$/i, "_400x400$1") : null
}

function normalizeMediaKind(type: unknown): ArchiveMedia["kind"] {
  if (type === "video") {
    return "video"
  }

  if (type === "animated_gif") {
    return "gif"
  }

  return "photo"
}

function parseTwitterDate(value: unknown) {
  if (typeof value !== "string") {
    return null
  }

  const timestamp = Date.parse(value)

  return Number.isNaN(timestamp) ? null : new Date(timestamp).toISOString()
}

function normalizeSortIndex(value: unknown) {
  if (typeof value !== "string" || !/^\d{1,20}$/.test(value)) {
    return null
  }

  return value.padStart(20, "0")
}

/** Decodes the creation time embedded in a snowflake id (tweet ids since late 2010). */
export function decodeSnowflakeTimestamp(value: string) {
  if (!/^\d+$/.test(value)) {
    return null
  }

  try {
    const timestamp = Number((BigInt(value) >> 22n) + 1288834974657n)
    // Pre-snowflake ids decode to dates before Twitter existed.
    return timestamp > Date.UTC(2010, 10, 1) && timestamp < Date.now() + 86_400_000
      ? new Date(timestamp).toISOString()
      : null
  } catch {
    return null
  }
}

function toNumber(value: unknown) {
  return typeof value === "number" && Number.isFinite(value) ? value : 0
}
