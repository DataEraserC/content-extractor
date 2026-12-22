// Twitter / X tweet extraction — text/photo posts and videos.
//
// ## Why FxTwitter's public API
//
// X requires a signed-in browser session for its own web endpoints and gates
// anonymous syndication from most networks. FxEmbed's FxTwitter API exposes the
// same public tweet object as JSON (text, author, stats, photo/video URLs and
// format ladders) without authentication. No X cookie is ever sent to it: the
// API is third-party, so sending a stored jar there would leak the credential.
// Both extractors therefore declare `credentials: 'none'`, and media is
// downloaded directly from `video.twimg.com` / `pbs.twimg.com`.
//
// ## Two ids, one URL shape
//
// `/<user>/status/<id>` cannot say whether a tweet is text/photos or carries a
// video, so `twitter.tweet` and `twitter.video` tie on specificity. The caller
// picks explicitly; choosing wrong is an actionable error naming the other id.

import { rm, stat, writeFile } from 'node:fs/promises'
import { createWriteStream } from 'node:fs'
import { join } from 'node:path'
import { Readable } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import { genericYtdlp } from '../generic/ytdlp.js'

const UA = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36'
const REFERER = 'https://x.com/'

/** Public tweet JSON endpoint (v2). */
export const TWEET_API = 'https://api.fxtwitter.com/2/status/'

/** Hosts whose `/status/<id>` URL we accept; the API itself needs only the id. */
const TWITTER_HOST_RE = /(^|\.)((x|twitter|fxtwitter|vxtwitter|fixupx|fixvx)\.com)$/i

/** Tweet ids are decimal snowflakes; keep them as strings, never JSON numbers. */
const TWEET_ID_RE = /^\d{1,25}$/

/**
 * Extract the tweet id from a URL or a bare id.
 *
 * Accepts x.com / twitter.com (and mobile subdomains) plus the common public
 * embed mirrors, all of which carry `/status/<id>`.
 * @param {{url?: string, id?: string}} input - fetch input.
 * @returns {string} tweet id, or '' when the input is not a tweet reference.
 */
export function tweetIdOf(input) {
  const url = String(input?.url ?? '')
  if (url) {
    let parsed
    try {
      parsed = new URL(url)
    } catch {
      return ''
    }
    if (!TWITTER_HOST_RE.test(parsed.hostname)) return ''
    const match = /\/status(?:es)?\/(\d+)/i.exec(parsed.pathname)
    return match && TWEET_ID_RE.test(match[1]) ? match[1] : ''
  }
  const id = String(input?.id ?? '')
  return TWEET_ID_RE.test(id) ? id : ''
}

/**
 * Pick the best downloadable MP4 variant of a FxTwitter video/gif object.
 *
 * Prefers H.264 MP4 (widest player support), then the highest bitrate. HLS
 * (`m3u8`) and other containers are skipped; the extractor falls back to yt-dlp
 * when no MP4 variant exists.
 * @param {object} video - one entry from `media.videos` / `media.all`.
 * @returns {object|null} chosen format, or null when no MP4 is available.
 */
export function bestVideoFormat(video) {
  const formats = Array.isArray(video?.formats) ? video.formats : []
  const mp4 = formats.filter((entry) => entry?.url && (
    entry.container === 'mp4' || /\.mp4(?:[?#]|$)/i.test(String(entry.url))
  ))
  const candidates = mp4.map((entry) => ({ ...entry }))
  if (candidates.length === 0 && video?.url && /\.mp4(?:[?#]|$)/i.test(String(video.url))) {
    candidates.push({ url: video.url, container: 'mp4' })
  }
  if (candidates.length === 0) return null
  return candidates.reduce((best, entry) => {
    const h264 = String(entry.codec ?? '').toLowerCase() === 'h264' ? 1 : 0
    const bestH264 = String(best.codec ?? '').toLowerCase() === 'h264' ? 1 : 0
    if (h264 !== bestH264) return h264 > bestH264 ? entry : best
    return Number(entry.bitrate ?? 0) > Number(best.bitrate ?? 0) ? entry : best
  })
}

/** Split `media` into deduplicated photo and video lists. */
function mediaLists(media) {
  const photos = []
  const videos = []
  const seen = new Set()
  const push = (list, entry) => {
    const url = entry?.url ?? entry?.formats?.jpeg ?? entry?.formats?.webp
    if (!entry || !url) return
    const key = entry.id ? `${entry.id}` : url
    if (seen.has(key)) return
    seen.add(key)
    list.push({ ...entry, url })
  }
  if (Array.isArray(media?.photos)) for (const entry of media.photos) push(photos, entry)
  if (Array.isArray(media?.videos)) for (const entry of media.videos) push(videos, entry)
  if (Array.isArray(media?.all)) {
    for (const entry of media.all) {
      const type = String(entry?.type ?? '').toLowerCase()
      const videoShape = type === 'video' || (
        type === 'gif' && (
          (Array.isArray(entry?.formats) && entry.formats.length > 0) ||
          entry?.duration !== undefined ||
          Boolean(entry?.thumbnail_url)
        )
      )
      if (videoShape) push(videos, entry)
      else if (type === 'photo' || type === 'gif') push(photos, entry)
    }
  }
  return { photos, videos }
}

/** Filename extension for a photo URL or its declared format. */
function imageExt(photo) {
  const fromUrl = /\.(jpe?g|png|gif|webp)(?:[?#]|$)/i.exec(String(photo?.url ?? ''))
  if (fromUrl) return fromUrl[1].toLowerCase().replace(/^jpeg$/, 'jpg')
  const format = String(photo?.format ?? '').toLowerCase()
  const subtype = /^image\/([a-z0-9.+-]+)$/.exec(format)?.[1] ?? format.replace(/[^a-z0-9]/g, '')
  if (subtype === 'jpg' || subtype === 'jpeg') return 'jpg'
  if (subtype === 'png' || subtype === 'gif' || subtype === 'webp') return subtype
  return 'jpg'
}

/**
 * Project a FxTwitter status onto the open metadata map.
 * @param {object} status - `status` (or legacy `tweet`) object.
 * @param {object} [author] - top-level `author` when present.
 * @param {string} [inputUrl] - original input URL, for url fallback.
 * @param {string} [id] - tweet id.
 * @returns {{metadata: object, photos: Array<object>, videos: Array<object>}}
 */
export function projectTweet(status, author = {}, inputUrl = '', id = '') {
  const who = status?.author && Object.keys(status.author).length > 0 ? status.author : (author ?? {})
  const tweetId = String(id || status?.id || '')
  const text = typeof status?.text === 'string'
    ? status.text
    : (typeof status?.raw_text?.text === 'string' ? status.raw_text.text : '')
  const metadata = {}
  const put = (key, value) => {
    if (value !== undefined && value !== null && value !== '') metadata[key] = value
  }

  const canonical = who.screen_name
    ? `https://x.com/${who.screen_name}/status/${tweetId}`
    : (status?.url || inputUrl)
  const firstLine = text.split('\n').map((line) => line.trim()).find(Boolean) ?? ''
  const title = firstLine ? firstLine.slice(0, 80) : `${who.name ?? 'Twitter'}${who.screen_name ? ` (@${who.screen_name})` : ''}`

  put('id', tweetId)
  put('tweet_id', tweetId)
  put('title', title)
  put('text', text)
  put('description', text)
  put('word_count', text.length)
  put('author', who.name)
  put('author_handle', who.screen_name)
  put('author_id', who.id === undefined ? undefined : String(who.id))
  put('author_avatar', who.avatar_url)
  put('url', canonical)
  put('created_at', status?.created_timestamp)
  put('lang', status?.lang)
  put('possibly_sensitive', status?.possibly_sensitive)
  put('like_count', status?.likes)
  put('reply_count', status?.replies)
  put('retweet_count', status?.reposts ?? status?.retweets)
  put('quote_count', status?.quotes)
  put('bookmark_count', status?.bookmarks)
  put('view_count', status?.views)
  if (status?.quote?.id) put('quoted_tweet_id', String(status.quote.id))
  if (status?.poll) put('poll', status.poll)

  const media = mediaLists(status?.media ?? {})
  const photos = media.photos.map((photo) => ({
    url: photo.url,
    format: photo.format,
    width: photo.width,
    height: photo.height,
    alt: photo.altText,
  }))
  const videos = media.videos.map((video) => {
    const formats = Array.isArray(video.formats) ? video.formats : []
    const best = bestVideoFormat(video)
    return {
      id: video.id,
      type: video.type,
      url: best?.url ?? video.url,
      thumbnail_url: video.thumbnail_url,
      duration: video.duration,
      width: video.width,
      height: video.height,
      formats,
    }
  })

  put('images', photos.map((photo) => photo.url))
  put('image_count', photos.length)
  put('thumbnail', photos[0]?.url ?? videos[0]?.thumbnail_url)
  if (videos.length > 0) {
    put('video_url', videos[0].url)
    put('video_urls', videos.map((video) => video.url).filter(Boolean))
    put('duration', videos[0].duration)
    put('width', videos[0].width)
    put('height', videos[0].height)
    put('video_formats', videos[0].formats)
  }
  return { metadata, photos, videos }
}

/**
 * Fetch one public tweet from the FxTwitter API. No cookies are accepted or
 * sent: the endpoint is third-party.
 * @param {string} id - tweet id.
 * @param {number} timeoutMs - hard deadline for the request.
 * @returns {Promise<{status: object, author: object}>}
 */
export async function fetchTweet(id, timeoutMs) {
  const deadlineMs = Math.max(1000, timeoutMs)
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), deadlineMs)
  let response
  let body
  try {
    response = await fetch(`${TWEET_API}${id}`, {
      signal: controller.signal,
      headers: { 'user-agent': UA, accept: 'application/json' },
    })
    try {
      body = await response.json()
    } catch {
      body = null
    }
  } catch (error) {
    const reason = error?.name === 'AbortError'
      ? `timed out after ${Math.round(deadlineMs / 1000)}s`
      : (error?.message ?? String(error))
    throw new Error(`Twitter/X public API request failed for tweet ${id}: ${reason}`)
  } finally {
    clearTimeout(timer)
  }
  const status = body?.status ?? body?.tweet
  if (!response.ok || Number(body?.code ?? 200) !== 200 || !status || status.type === 'tombstone') {
    const reason = body?.message ?? `HTTP ${response.status}`
    throw new Error(
      `Twitter/X tweet ${id} could not be read (${reason}). ` +
      'It may be deleted, protected, or the public API may be rate-limited; retry later.',
    )
  }
  return { status, author: body?.author ?? status.author ?? {} }
}

/** Download a URL to disk with streaming I/O. */
async function downloadToFile(url, path, timeoutMs) {
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), timeoutMs)
  try {
    const response = await fetch(url, {
      signal: controller.signal,
      headers: { 'user-agent': UA, referer: REFERER },
    })
    if (!response.ok || !response.body) throw new Error(`HTTP ${response.status}`)
    await pipeline(Readable.fromWeb(response.body), createWriteStream(path))
    return (await stat(path)).size
  } catch (error) {
    await rm(path, { force: true })
    throw error
  } finally {
    clearTimeout(timer)
  }
}

/** Shared tweet read for both extractors. */
async function readTweet(input, timeoutMs) {
  const id = tweetIdOf(input)
  if (!id) throw new Error(`not a Twitter/X status URL or id: ${String(input.url ?? input.id ?? '').slice(0, 120)}`)
  const { status, author } = await fetchTweet(id, Math.max(5000, timeoutMs))
  const projected = projectTweet(status, author, String(input.url ?? ''), id)
  return { id, status, projected }
}

/** Include the short tweet text as an artifact when it is non-empty. */
async function writeTextArtifact(id, title, text, outDir, files) {
  if (!text) return
  const textPath = join(outDir, `twitter-${id}.md`)
  const body = [`# ${title ?? ''}`, '', text].join('\n')
  await writeFile(textPath, body, 'utf8')
  files.push({ path: textPath, role: 'text', bytes: Buffer.byteLength(body) })
}

/** Twitter/X tweet (text and/or photos). */
export const twitterTweet = {
  id: 'twitter.tweet',
  platform: 'twitter',
  label: 'Twitter/X 推文',
  kind: 'post',
  patterns: ['/status/'],
  credentials: 'none',
  metadataKeys: [
    'tweet_id', 'author_handle', 'author_id', 'author_avatar', 'text', 'word_count',
    'description', 'images', 'image_count', 'thumbnail', 'like_count', 'reply_count',
    'retweet_count', 'quote_count', 'bookmark_count', 'view_count', 'lang',
    'possibly_sensitive', 'quoted_tweet_id', 'poll',
  ],

  /** Narrow the advisory `/status/` pattern to real Twitter/X hosts and ids. */
  suggests(input) {
    return tweetIdOf(input) !== ''
  },

  /**
   * Extract a tweet's text and photos (params.images=false skips downloads).
   * @param {{url?: string, id?: string, params?: object}} input - extract input.
   * @param {object} opts - extract options.
   * @returns {Promise<object>} ExtractResult.
   */
  async extract(input, opts) {
    const deadline = Date.now() + opts.timeoutMs
    const { id, status, projected } = await readTweet(input, Math.max(1000, deadline - Date.now()))
    if (projected.videos.length > 0) {
      throw new Error(
        `this tweet (${id}) contains a video — use extractor="twitter.video" instead; ` +
        'the URL cannot say whether a tweet is text/photos or video, so both are offered.',
      )
    }
    const { metadata, photos } = projected
    const files = []
    await writeTextArtifact(id, metadata.title, metadata.text, opts.outDir, files)

    if (opts.params?.images !== false) {
      let index = 0
      for (const photo of photos) {
        const remaining = deadline - Date.now()
        if (remaining <= 0) break
        index += 1
        const imagePath = join(opts.outDir, `twitter-${id}-img${index}.${imageExt(photo)}`)
        try {
          const bytes = await downloadToFile(photo.url, imagePath, remaining)
          files.push({ path: imagePath, role: 'image', bytes })
        } catch { /* one bad image must not sink the tweet */ }
      }
    }

    const metaPath = join(opts.outDir, `twitter-${id}.meta.json`)
    await writeFile(metaPath, JSON.stringify({
      kind: 'post',
      source: { extractor: this.id, url: metadata.url ?? input.url, id },
      metadata,
    }, null, 2), 'utf8')
    files.push({ path: metaPath, role: 'metadata' })
    return { kind: 'post', source: { url: metadata.url ?? input.url, id }, files, metadata, extra: { status } }
  },
}

/** Twitter/X video (including animated GIFs, which X serves as MP4). */
export const twitterVideo = {
  id: 'twitter.video',
  platform: 'twitter',
  label: 'Twitter/X 视频',
  kind: 'video',
  patterns: ['/status/'],
  credentials: 'none',
  metadataKeys: [
    'tweet_id', 'author_handle', 'author_id', 'author_avatar', 'text', 'description',
    'duration', 'width', 'height', 'video_url', 'video_urls', 'video_formats',
    'thumbnail', 'like_count', 'reply_count', 'retweet_count', 'quote_count',
    'bookmark_count', 'view_count', 'lang', 'possibly_sensitive', 'quoted_tweet_id',
  ],

  suggests: twitterTweet.suggests,

  /**
   * Download the highest-quality MP4 of a tweet's video/GIF.
   * @param {{url?: string, id?: string}} input - extract input.
   * @param {object} opts - extract options.
   * @returns {Promise<object>} ExtractResult.
   */
  async extract(input, opts) {
    const original = String(input.url ?? '')
    const deadline = Date.now() + opts.timeoutMs
    const { id, status, projected } = await readTweet(input, Math.max(1000, deadline - Date.now()))
    if (projected.videos.length === 0) {
      throw new Error(
        `this tweet (${id}) has no video — it is a text/image post; ` +
        'use extractor "twitter.tweet" instead',
      )
    }
    const { metadata, videos } = projected
    const chosen = videos.map((video) => bestVideoFormat(video))
    if (chosen.some((format) => format === null)) {
      // No direct MP4 variant (e.g. HLS-only): yt-dlp owns that media path.
      const result = await genericYtdlp.extract(input, { ...opts, cookiesPath: '' })
      result.metadata = { ...result.metadata, ...metadata, tweet_id: id }
      result.source = { ...result.source, extractor: this.id, id }
      const metaPath = result.files.find((file) => file.role === 'metadata')?.path
      if (metaPath) {
        await writeFile(metaPath, JSON.stringify({
          kind: 'video', source: result.source, metadata: result.metadata,
        }, null, 2), 'utf8')
      }
      return result
    }

    const files = []
    await writeTextArtifact(id, metadata.title, metadata.text, opts.outDir, files)
    const multiple = chosen.length > 1
    for (let index = 0; index < chosen.length; index += 1) {
      const remaining = deadline - Date.now()
      if (remaining <= 0) throw new Error(`ran out of time before downloading video ${index + 1} of tweet ${id}`)
      const format = chosen[index]
      const ext = /\.webm(?:[?#]|$)/i.test(String(format.url)) ? 'webm' : 'mp4'
      const stem = multiple ? `twitter-${id}-video${index + 1}` : `twitter-${id}`
      const videoPath = join(opts.outDir, `${stem}.${ext}`)
      const bytes = await downloadToFile(format.url, videoPath, remaining)
      files.push({ path: videoPath, role: 'media', bytes })
    }

    const metaPath = join(opts.outDir, `twitter-${id}.meta.json`)
    await writeFile(metaPath, JSON.stringify({
      kind: 'video',
      source: { extractor: this.id, url: metadata.url ?? original, id },
      metadata,
    }, null, 2), 'utf8')
    files.push({ path: metaPath, role: 'metadata' })
    return { kind: 'video', source: { url: metadata.url ?? original, id }, files, metadata, extra: { status } }
  },
}
