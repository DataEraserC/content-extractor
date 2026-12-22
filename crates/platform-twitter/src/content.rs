//! Native Twitter/X content extraction protocol.
//!
//! The extractor decides what to fetch (FxTwitter's public JSON API, then
//! `pbs.twimg.com` / `video.twimg.com` media), how to project the response and
//! which files to emit. Every effect goes through [`ExtractContext`], so this
//! crate performs no filesystem, process, clock or environment access.
//!
//! `twitter.tweet` and `twitter.video` tie on the `/status/` pattern because a
//! tweet URL cannot say whether it carries a video; the caller chooses
//! explicitly and a wrong choice names the other id.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use extractor_core::content::{ContentKind, CredentialUse, ExtractorInfo};
use extractor_core::error::{Error, Result};
use extractor_core::extract::{
    out_path, ContentExtractor, ExtractContext, ExtractFile, ExtractInput, ExtractResult,
    ExtractSource,
};

/// Public tweet JSON endpoint (v2).
pub const TWEET_API: &str = "https://api.fxtwitter.com/2/status/";

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const REFERER: &str = "https://x.com/";
const DEFAULT_YTDLP_FORMAT: &str = "bv*+ba/b";
const MAX_TWEET_ID_LEN: usize = 25;
const MAX_STDERR_TAIL: usize = 800;

/// The descriptors for both Twitter extractors.
#[must_use]
pub fn descriptors() -> Vec<ExtractorInfo> {
    vec![
        ExtractorInfo::new(
            "twitter.tweet",
            "twitter",
            "Twitter/X 推文",
            ContentKind::Post,
            vec!["/status/"],
            CredentialUse::None,
        )
        .with_metadata_keys(vec![
            "tweet_id",
            "author_handle",
            "author_id",
            "author_avatar",
            "text",
            "word_count",
            "description",
            "images",
            "image_count",
            "thumbnail",
            "like_count",
            "reply_count",
            "retweet_count",
            "quote_count",
            "bookmark_count",
            "view_count",
            "lang",
            "possibly_sensitive",
            "quoted_tweet_id",
            "poll",
        ]),
        ExtractorInfo::new(
            "twitter.video",
            "twitter",
            "Twitter/X 视频",
            ContentKind::Video,
            vec!["/status/"],
            CredentialUse::None,
        )
        .with_metadata_keys(vec![
            "tweet_id",
            "author_handle",
            "author_id",
            "author_avatar",
            "text",
            "description",
            "duration",
            "width",
            "height",
            "video_url",
            "video_urls",
            "video_formats",
            "thumbnail",
            "like_count",
            "reply_count",
            "retweet_count",
            "quote_count",
            "bookmark_count",
            "view_count",
            "lang",
            "possibly_sensitive",
            "quoted_tweet_id",
        ]),
    ]
}

/// The native implementations behind [`descriptors`].
#[must_use]
pub fn implementations() -> Vec<Arc<dyn ContentExtractor>> {
    vec![Arc::new(TweetExtractor), Arc::new(VideoExtractor)]
}

/// Extract the tweet id from a URL or a bare id.
///
/// Accepts x.com / twitter.com (and mobile subdomains) plus the common public
/// embed mirrors, all of which carry `/status/<id>`.
#[must_use]
pub fn tweet_id_of(url: &str, id: &str) -> String {
    if !url.is_empty() {
        let Some(host) = extractor_core::util::host_of(url) else {
            return String::new();
        };
        if !is_twitter_host(&host) {
            return String::new();
        }
        let path = url_path(url);
        let lower = path.to_ascii_lowercase();
        let match_at = lower
            .find("/status/")
            .map(|index| index + "/status/".len())
            .or_else(|| lower.find("/statuses/").map(|index| index + "/statuses/".len()));
        let Some(start) = match_at else {
            return String::new();
        };
        let digits: String = lower[start..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        return if valid_tweet_id(&digits) { digits } else { String::new() };
    }
    if valid_tweet_id(id) { id.to_string() } else { String::new() }
}

fn is_twitter_host(host: &str) -> bool {
    const DOMAINS: &[&str] = &[
        "x.com",
        "twitter.com",
        "fxtwitter.com",
        "vxtwitter.com",
        "fixupx.com",
        "fixvx.com",
    ];
    DOMAINS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn valid_tweet_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_TWEET_ID_LEN && id.bytes().all(|b| b.is_ascii_digit())
}

fn url_path(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    match rest.find('/') {
        Some(index) => rest[index..].split(['?', '#']).next().unwrap_or(""),
        None => "",
    }
}

fn strip_query_hash(url: &str) -> &str {
    match url.find(['?', '#']) {
        Some(index) => &url[..index],
        None => url,
    }
}

fn mp4_url(url: &str) -> bool {
    strip_query_hash(url).to_ascii_lowercase().ends_with(".mp4")
}

fn webm_url(url: &str) -> bool {
    strip_query_hash(url).to_ascii_lowercase().ends_with(".webm")
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn json_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// JavaScript `Number(value)` for the JSON scalars FxTwitter emits.
fn json_number(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(f64::NAN),
        Some(Value::Bool(flag)) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Null) | None => 0.0,
        Some(_) => f64::NAN,
    }
}

fn put(metadata: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    let Some(value) = value else {
        return;
    };
    if value.is_null() {
        return;
    }
    if matches!(&value, Value::String(text) if text.is_empty()) {
        return;
    }
    metadata.insert(key.to_string(), value);
}

fn non_null<'a>(object: &'a Value, key: &str) -> Option<&'a Value> {
    object.get(key).filter(|value| !value.is_null())
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|text| !text.is_empty())
}

/// Keep the first `limit` UTF-16 code units, matching JavaScript `slice`.
fn take_chars(text: &str, limit: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(limit).collect();
    String::from_utf16_lossy(&units)
}

/// One media entry's URL, preferring the direct URL then JPEG/WebP formats.
fn media_entry_url(entry: &Value) -> Option<String> {
    match entry.get("url") {
        Some(Value::String(text)) => return if text.is_empty() { None } else { Some(text.clone()) },
        Some(Value::Null) | None => {}
        Some(other) => return Some(json_text(other)),
    }
    let formats = entry.get("formats")?;
    for key in ["jpeg", "webp"] {
        match formats.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) => {
                return if text.is_empty() { None } else { Some(text.clone()) };
            }
            Some(other) => return Some(json_text(other)),
        }
    }
    None
}

/// Split `media` into deduplicated photo and video lists.
fn media_lists(media: &Value) -> (Vec<Value>, Vec<Value>) {
    let mut photos = Vec::new();
    let mut videos = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut push = |list: &mut Vec<Value>, entry: &Value| {
        let Some(object) = entry.as_object() else {
            return;
        };
        let Some(url) = media_entry_url(entry) else {
            return;
        };
        let key = entry
            .get("id")
            .filter(|value| truthy(value))
            .map(json_text)
            .unwrap_or_else(|| url.clone());
        if !seen.insert(key) {
            return;
        }
        let mut projected = object.clone();
        projected.insert("url".to_string(), Value::String(url));
        list.push(Value::Object(projected));
    };

    if let Some(list) = media.get("photos").and_then(Value::as_array) {
        for entry in list {
            push(&mut photos, entry);
        }
    }
    if let Some(list) = media.get("videos").and_then(Value::as_array) {
        for entry in list {
            push(&mut videos, entry);
        }
    }
    if let Some(list) = media.get("all").and_then(Value::as_array) {
        for entry in list {
            let kind = entry
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let has_formats = entry
                .get("formats")
                .and_then(Value::as_array)
                .is_some_and(|formats| !formats.is_empty());
            let video_shape = kind == "video"
                || (kind == "gif"
                    && (has_formats
                        || entry.get("duration").is_some()
                        || entry
                            .get("thumbnail_url")
                            .is_some_and(truthy)));
            if video_shape {
                push(&mut videos, entry);
            } else if kind == "photo" || kind == "gif" {
                push(&mut photos, entry);
            }
        }
    }
    (photos, videos)
}

/// Pick the best downloadable MP4 variant of a FxTwitter video/gif object.
///
/// Prefers H.264 MP4 (widest player support), then the highest bitrate. HLS
/// (`m3u8`) and other containers are skipped; the extractor falls back to
/// yt-dlp when no MP4 variant exists.
#[must_use]
pub fn best_video_format(video: &Value) -> Option<Value> {
    let formats = video
        .get("formats")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut candidates: Vec<Value> = formats
        .into_iter()
        .filter(|entry| {
            let Some(url) = entry
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
            else {
                return false;
            };
            let container = entry.get("container").and_then(Value::as_str).unwrap_or("");
            container == "mp4" || mp4_url(url)
        })
        .collect();
    if candidates.is_empty() {
        if let Some(url) = video
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty() && mp4_url(url))
        {
            candidates.push(json!({ "url": url, "container": "mp4" }));
        }
    }
    let mut entries = candidates.iter();
    let mut best = entries.next()?.clone();
    for entry in entries {
        let h264 = entry
            .get("codec")
            .and_then(Value::as_str)
            .is_some_and(|codec| codec.eq_ignore_ascii_case("h264"));
        let best_h264 = best
            .get("codec")
            .and_then(Value::as_str)
            .is_some_and(|codec| codec.eq_ignore_ascii_case("h264"));
        if h264 != best_h264 {
            if h264 {
                best = entry.clone();
            }
            continue;
        }
        if json_number(entry.get("bitrate")) > json_number(best.get("bitrate")) {
            best = entry.clone();
        }
    }
    Some(best)
}

/// One photo entry used to download and name an image file.
#[derive(Debug, Clone)]
pub struct PhotoView {
    pub url: String,
    pub format: Option<String>,
    pub alt: Option<String>,
}

/// Projected tweet metadata plus the media lists extraction needs.
#[derive(Debug, Clone)]
pub struct ProjectedTweet {
    pub metadata: Map<String, Value>,
    pub photos: Vec<PhotoView>,
    pub videos: Vec<Value>,
}

/// Project a FxTwitter status onto the open metadata map.
#[must_use]
pub fn project_tweet(
    status: &Value,
    author: &Value,
    input_url: &str,
    id: &str,
) -> ProjectedTweet {
    let status_author = status
        .get("author")
        .and_then(Value::as_object)
        .filter(|object| !object.is_empty());
    let who = status_author.or_else(|| author.as_object());
    let who_get = |key: &str| who.and_then(|object| object.get(key));

    let tweet_id = if !id.is_empty() {
        id.to_string()
    } else {
        status
            .get("id")
            .filter(|value| truthy(value))
            .map(json_text)
            .unwrap_or_default()
    };
    let text = match status.get("text") {
        Some(Value::String(text)) => text.clone(),
        _ => status
            .get("raw_text")
            .and_then(|raw| raw.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    };
    let screen_name = non_empty_str(who_get("screen_name")).map(str::to_string);
    let canonical = match screen_name.as_deref() {
        Some(screen) => format!("https://x.com/{screen}/status/{tweet_id}"),
        None => non_empty_str(status.get("url"))
            .map(str::to_string)
            .unwrap_or_else(|| input_url.to_string()),
    };
    let first_line = text
        .split('\n')
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let title = if first_line.is_empty() {
        let name = who_get("name").and_then(Value::as_str).unwrap_or("Twitter");
        match screen_name.as_deref() {
            Some(screen) => format!("{name} (@{screen})"),
            None => name.to_string(),
        }
    } else {
        take_chars(first_line, 80)
    };

    let mut metadata = Map::new();
    put(&mut metadata, "id", Some(Value::String(tweet_id.clone())));
    put(&mut metadata, "tweet_id", Some(Value::String(tweet_id)));
    put(&mut metadata, "title", Some(Value::String(title)));
    put(&mut metadata, "text", Some(Value::String(text.clone())));
    put(&mut metadata, "description", Some(Value::String(text.clone())));
    put(
        &mut metadata,
        "word_count",
        Some(Value::from(text.encode_utf16().count() as u64)),
    );
    if let Some(name) = who_get("name").and_then(Value::as_str) {
        put(&mut metadata, "author", Some(Value::String(name.to_string())));
    }
    if let Some(handle) = who_get("screen_name").and_then(Value::as_str) {
        put(&mut metadata, "author_handle", Some(Value::String(handle.to_string())));
    }
    if let Some(value) = who_get("id") {
        let text = match value {
            Value::Null => "null".to_string(),
            other => json_text(other),
        };
        put(&mut metadata, "author_id", Some(Value::String(text)));
    }
    if let Some(avatar) = who_get("avatar_url").and_then(Value::as_str) {
        put(&mut metadata, "author_avatar", Some(Value::String(avatar.to_string())));
    }
    put(
        &mut metadata,
        "url",
        if canonical.is_empty() { None } else { Some(Value::String(canonical)) },
    );
    put(&mut metadata, "created_at", status.get("created_timestamp").cloned());
    put(&mut metadata, "lang", status.get("lang").cloned());
    put(&mut metadata, "possibly_sensitive", status.get("possibly_sensitive").cloned());
    put(&mut metadata, "like_count", status.get("likes").cloned());
    put(&mut metadata, "reply_count", status.get("replies").cloned());
    put(
        &mut metadata,
        "retweet_count",
        non_null(status, "reposts")
            .or_else(|| non_null(status, "retweets"))
            .cloned(),
    );
    put(&mut metadata, "quote_count", status.get("quotes").cloned());
    put(&mut metadata, "bookmark_count", status.get("bookmarks").cloned());
    put(&mut metadata, "view_count", status.get("views").cloned());
    if let Some(quote_id) = status
        .get("quote")
        .and_then(|quote| quote.get("id"))
        .filter(|value| truthy(value))
    {
        put(&mut metadata, "quoted_tweet_id", Some(Value::String(json_text(quote_id))));
    }
    if let Some(poll) = status.get("poll").filter(|value| truthy(value)) {
        put(&mut metadata, "poll", Some(poll.clone()));
    }

    let empty_media = json!({});
    let media = status.get("media").unwrap_or(&empty_media);
    let (raw_photos, raw_videos) = media_lists(media);
    let photos: Vec<PhotoView> = raw_photos
        .into_iter()
        .map(|raw| PhotoView {
            url: raw.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
            format: raw.get("format").and_then(Value::as_str).map(str::to_string),
            alt: raw.get("altText").and_then(Value::as_str).map(str::to_string),
        })
        .collect();

    let mut videos = Vec::new();
    for raw in raw_videos {
        let formats = raw
            .get("formats")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let best = best_video_format(&raw);
        let url = best
            .as_ref()
            .and_then(|format| format.get("url").cloned())
            .or_else(|| raw.get("url").cloned());
        let mut projected = Map::new();
        for key in ["id", "type", "thumbnail_url", "duration", "width", "height"] {
            if let Some(value) = raw.get(key).filter(|value| !value.is_null()) {
                projected.insert(key.to_string(), value.clone());
            }
        }
        projected.insert("formats".to_string(), Value::Array(formats));
        if let Some(url) = url.filter(|value| !value.is_null()) {
            projected.insert("url".to_string(), url);
        }
        videos.push(Value::Object(projected));
    }

    let image_urls: Vec<Value> = photos
        .iter()
        .map(|photo| Value::String(photo.url.clone()))
        .collect();
    put(&mut metadata, "images", Some(Value::Array(image_urls)));
    put(&mut metadata, "image_count", Some(Value::from(photos.len() as u64)));
    let thumbnail = photos
        .first()
        .map(|photo| photo.url.clone())
        .or_else(|| {
            videos
                .first()
                .and_then(|video| video.get("thumbnail_url"))
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
                .map(str::to_string)
        });
    put(&mut metadata, "thumbnail", thumbnail.map(Value::String));
    if let Some(first) = videos.first() {
        put(&mut metadata, "video_url", first.get("url").cloned());
        let urls: Vec<Value> = videos
            .iter()
            .filter_map(|video| video.get("url").and_then(Value::as_str))
            .filter(|url| !url.is_empty())
            .map(|url| Value::String(url.to_string()))
            .collect();
        put(&mut metadata, "video_urls", Some(Value::Array(urls)));
        put(&mut metadata, "duration", first.get("duration").cloned());
        put(&mut metadata, "width", first.get("width").cloned());
        put(&mut metadata, "height", first.get("height").cloned());
        put(
            &mut metadata,
            "video_formats",
            Some(first.get("formats").cloned().unwrap_or_else(|| Value::Array(Vec::new()))),
        );
    }

    ProjectedTweet { metadata, photos, videos }
}

fn image_ext(photo: &PhotoView) -> String {
    let lower = strip_query_hash(&photo.url).to_ascii_lowercase();
    for (suffix, extension) in [
        (".jpg", "jpg"),
        (".jpeg", "jpg"),
        (".png", "png"),
        (".gif", "gif"),
        (".webp", "webp"),
    ] {
        if lower.ends_with(suffix) {
            return extension.to_string();
        }
    }
    let format = photo.format.as_deref().unwrap_or("").to_ascii_lowercase();
    let subtype = match format.strip_prefix("image/") {
        Some(rest) => rest.to_string(),
        None => format.chars().filter(|c| c.is_ascii_alphanumeric()).collect(),
    };
    match subtype.as_str() {
        "jpg" | "jpeg" => "jpg".to_string(),
        "png" | "gif" | "webp" => subtype,
        _ => "jpg".to_string(),
    }
}

fn fetch_tweet(id: &str, ctx: &dyn ExtractContext) -> Result<(Value, Value)> {
    let url = format!("{TWEET_API}{id}");
    let response = ctx
        .fetch(&url, &[("user-agent", UA), ("accept", "application/json")])
        .map_err(|error| {
            Error::http(format!(
                "Twitter/X public API request failed for tweet {id}: {error}"
            ))
        })?;
    let body = response.json().ok();
    let status = body
        .as_ref()
        .and_then(|value| value.get("status").or_else(|| value.get("tweet")))
        .cloned();
    let author = body
        .as_ref()
        .and_then(|value| value.get("author"))
        .cloned()
        .or_else(|| status.as_ref().and_then(|value| value.get("author")).cloned())
        .unwrap_or_else(|| json!({}));
    let code = match body.as_ref().and_then(|value| value.get("code")) {
        None | Some(Value::Null) => 200.0,
        other => json_number(other),
    };
    let tombstone = status
        .as_ref()
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
        == Some("tombstone");
    if !response.ok()
        || code.is_nan()
        || (code - 200.0).abs() > f64::EPSILON
        || status.is_none()
        || tombstone
    {
        let reason = body
            .as_ref()
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {}", response.status));
        return Err(Error::http(format!(
            "Twitter/X tweet {id} could not be read ({reason}). It may be deleted, protected, or the public API may be rate-limited; retry later."
        )));
    }
    Ok((status.unwrap_or_else(|| json!({})), author))
}

struct ReadTweet {
    id: String,
    status: Value,
    projected: ProjectedTweet,
}

fn read_tweet(input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ReadTweet> {
    let id = tweet_id_of(&input.url, &input.id);
    if id.is_empty() {
        let shown = if !input.url.is_empty() { &input.url } else { &input.id };
        let shown = take_chars(shown, 120);
        return Err(Error::other(format!("not a Twitter/X status URL or id: {shown}")));
    }
    let (status, author) = fetch_tweet(&id, ctx)?;
    let projected = project_tweet(&status, &author, &input.url, &id);
    Ok(ReadTweet { id, status, projected })
}

fn metadata_url(metadata: &Map<String, Value>, fallback: &str) -> String {
    metadata
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn write_text_artifact(
    id: &str,
    title: &str,
    text: &str,
    ctx: &dyn ExtractContext,
    files: &mut Vec<ExtractFile>,
) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let path = out_path(ctx, &format!("twitter-{id}.md"));
    let body = format!("# {title}\n\n{text}");
    ctx.write_file(&path, body.as_bytes())?;
    files.push(ExtractFile {
        path: path.display().to_string(),
        role: "text".to_string(),
        bytes: Some(body.len() as u64),
    });
    Ok(())
}

struct Sidecar<'a> {
    extractor: &'a str,
    kind: &'a str,
    source_url: &'a str,
    id: &'a str,
    metadata: &'a Map<String, Value>,
}

fn write_meta_sidecar(
    card: &Sidecar<'_>,
    path: &Path,
    ctx: &dyn ExtractContext,
    files: &mut Vec<ExtractFile>,
) -> Result<()> {
    let payload = json!({
        "kind": card.kind,
        "source": { "extractor": card.extractor, "url": card.source_url, "id": card.id },
        "metadata": card.metadata,
    });
    let text = serde_json::to_string_pretty(&payload)?;
    ctx.write_file(path, text.as_bytes())?;
    files.push(ExtractFile {
        path: path.display().to_string(),
        role: "metadata".to_string(),
        bytes: None,
    });
    Ok(())
}

fn media_headers() -> [(&'static str, &'static str); 2] {
    [("user-agent", UA), ("referer", REFERER)]
}

struct TweetExtractor;

impl ContentExtractor for TweetExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[0].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        let read = read_tweet(input, ctx)?;
        if !read.projected.videos.is_empty() {
            return Err(Error::other(format!(
                "this tweet ({}) contains a video — use extractor=\"twitter.video\" instead; the URL cannot say whether a tweet is text/photos or video, so both are offered.",
                read.id
            )));
        }
        let id = read.id;
        let metadata = read.projected.metadata;
        let title = metadata.get("title").and_then(Value::as_str).unwrap_or("").to_string();
        let text = metadata.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let source_url = metadata_url(&metadata, &input.url);
        let mut files = Vec::new();
        write_text_artifact(&id, &title, &text, ctx, &mut files)?;

        if input.option_bool("images") != Some(false) {
            for (index, photo) in read.projected.photos.iter().enumerate() {
                if ctx.remaining_ms() == 0 {
                    break;
                }
                let name = format!("twitter-{id}-img{}.{}", index + 1, image_ext(photo));
                let path = out_path(ctx, &name);
                let headers = media_headers();
                if let Ok(bytes) = ctx.download(&photo.url, &headers, &path) {
                    files.push(ExtractFile {
                        path: path.display().to_string(),
                        role: "image".to_string(),
                        bytes: Some(bytes),
                    });
                }
            }
        }

        let sidecar = out_path(ctx, &format!("twitter-{id}.meta.json"));
        write_meta_sidecar(
            &Sidecar {
                extractor: "twitter.tweet",
                kind: "post",
                source_url: &source_url,
                id: &id,
                metadata: &metadata,
            },
            &sidecar,
            ctx,
            &mut files,
        )?;
        let source = ExtractSource {
            extractor: "twitter.tweet".to_string(),
            platform: "twitter".to_string(),
            url: if source_url.is_empty() { None } else { Some(source_url) },
            id: Some(id),
        };
        Ok(ExtractResult::new(ContentKind::Post, source, files, metadata)
            .with_extra(json!({ "status": read.status })))
    }
}

struct VideoExtractor;

impl ContentExtractor for VideoExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[1].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        let read = read_tweet(input, ctx)?;
        if read.projected.videos.is_empty() {
            return Err(Error::other(format!(
                "this tweet ({}) has no video — it is a text/image post; use extractor \"twitter.tweet\" instead",
                read.id
            )));
        }
        let chosen: Vec<Option<Value>> =
            read.projected.videos.iter().map(best_video_format).collect();
        if chosen.iter().any(Option::is_none) {
            return ytdlp_fallback(&read, input, ctx);
        }
        let id = read.id;
        let metadata = read.projected.metadata;
        let title = metadata.get("title").and_then(Value::as_str).unwrap_or("").to_string();
        let text = metadata.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let source_url = metadata_url(&metadata, &input.url);
        let mut files = Vec::new();
        write_text_artifact(&id, &title, &text, ctx, &mut files)?;

        let chosen: Vec<Value> = chosen.into_iter().flatten().collect();
        let multiple = chosen.len() > 1;
        for (index, format) in chosen.iter().enumerate() {
            if ctx.remaining_ms() == 0 {
                return Err(Error::other(format!(
                    "ran out of time before downloading video {} of tweet {id}",
                    index + 1
                )));
            }
            let url = format.get("url").and_then(Value::as_str).unwrap_or("");
            let extension = if webm_url(url) { "webm" } else { "mp4" };
            let stem = if multiple {
                format!("twitter-{id}-video{}", index + 1)
            } else {
                format!("twitter-{id}")
            };
            let path = out_path(ctx, &format!("{stem}.{extension}"));
            let headers = media_headers();
            let bytes = ctx.download(url, &headers, &path)?;
            files.push(ExtractFile {
                path: path.display().to_string(),
                role: "media".to_string(),
                bytes: Some(bytes),
            });
        }

        let sidecar = out_path(ctx, &format!("twitter-{id}.meta.json"));
        write_meta_sidecar(
            &Sidecar {
                extractor: "twitter.video",
                kind: "video",
                source_url: &source_url,
                id: &id,
                metadata: &metadata,
            },
            &sidecar,
            ctx,
            &mut files,
        )?;
        let source = ExtractSource {
            extractor: "twitter.video".to_string(),
            platform: "twitter".to_string(),
            url: if source_url.is_empty() { None } else { Some(source_url) },
            id: Some(id),
        };
        Ok(ExtractResult::new(ContentKind::Video, source, files, metadata)
            .with_extra(json!({ "status": read.status })))
    }
}

fn ytdlp_fallback(
    read: &ReadTweet,
    input: &ExtractInput,
    ctx: &dyn ExtractContext,
) -> Result<ExtractResult> {
    let id = &read.id;
    let tweet_metadata = &read.projected.metadata;
    let url = if !input.url.is_empty() {
        input.url.clone()
    } else if let Some(url) = tweet_metadata
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
    {
        url.to_string()
    } else {
        format!("https://x.com/i/status/{id}")
    };
    let binary = input
        .option_str("binary")
        .filter(|value| !value.is_empty())
        .unwrap_or("yt-dlp");
    let probe_args: Vec<String> = vec![
        "--no-progress".to_string(),
        "--skip-download".to_string(),
        "--dump-single-json".to_string(),
        "--no-playlist".to_string(),
        "--".to_string(),
        url.clone(),
    ];
    let probe_timeout_ms = ctx.remaining_ms().clamp(5_000, 60_000);
    let probe = ctx
        .run_tool_with_timeout(binary, &probe_args, probe_timeout_ms)
        .map_err(|error| Error::http(format!("yt-dlp metadata probe failed: {error}")))?;
    if probe.timed_out {
        return Err(Error::other(format!(
            "yt-dlp metadata probe timed out after {}s",
            (probe_timeout_ms + 500) / 1000
        )));
    }
    let json_line = probe
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rfind(|line| line.starts_with('{'));
    let Some(json_line) = json_line else {
        let detail = stderr_tail(&probe.stderr);
        let detail = if detail.is_empty() {
            let fallback = stderr_tail(&probe.stdout);
            if fallback.is_empty() { "(empty)".to_string() } else { fallback }
        } else {
            detail
        };
        return Err(Error::http(format!(
            "yt-dlp metadata probe produced no JSON: {detail}"
        )));
    };
    let info: Value = serde_json::from_str(json_line)
        .map_err(|error| Error::http(format!("yt-dlp metadata probe returned invalid JSON: {error}")))?;
    if probe.code != 0 && !info.get("id").is_some_and(truthy) {
        let detail = stderr_tail(&probe.stderr);
        let detail = if detail.is_empty() { "no output".to_string() } else { detail };
        return Err(Error::http(format!(
            "yt-dlp metadata probe exited {}: {detail}",
            probe.code
        )));
    }
    let (generic_metadata, extra) = project_info(&info);
    let fetch_timeout_ms = ctx.remaining_ms();
    if fetch_timeout_ms == 0 {
        return Err(Error::other("yt-dlp ran out of time after the metadata probe"));
    }

    let format = input
        .option_str("format")
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_YTDLP_FORMAT);
    let template = ctx.out_dir().join("%(title).80s [%(id)s].%(ext)s");
    let fetch_args: Vec<String> = vec![
        "--no-progress".to_string(),
        "--newline".to_string(),
        "--print".to_string(),
        "after_move:filepath".to_string(),
        "--output".to_string(),
        template.display().to_string(),
        "--format".to_string(),
        format.to_string(),
        "--merge-output-format".to_string(),
        "mp4".to_string(),
        "--no-playlist".to_string(),
        "--".to_string(),
        url.clone(),
    ];
    let fetched = ctx
        .run_tool_with_timeout(binary, &fetch_args, fetch_timeout_ms)
        .map_err(|error| Error::http(format!("yt-dlp download failed: {error}")))?;
    if fetched.timed_out {
        return Err(Error::other(format!(
            "yt-dlp timed out after {}s",
            (fetch_timeout_ms + 500) / 1000
        )));
    }
    let parsed_path = parse_fetched_path(&fetched.stdout);
    let path = if fetched.code != 0 {
        if let Some(path) = parsed_path {
            path
        } else {
            let detail = stderr_tail(&fetched.stderr);
            let detail = if detail.is_empty() { stderr_tail(&fetched.stdout) } else { detail };
            let detail = if detail.is_empty() { "no output".to_string() } else { detail };
            return Err(Error::http(format!(
                "yt-dlp exited {}: {detail}",
                fetched.code
            )));
        }
    } else {
        parsed_path.ok_or_else(|| {
            let detail = stderr_tail(&fetched.stdout);
            let detail = if detail.is_empty() { "(empty stdout)".to_string() } else { detail };
            Error::http(format!("yt-dlp produced no output path: {detail}"))
        })?
    };
    let media_path = PathBuf::from(&path);
    if !confined_path(ctx.out_dir(), &media_path) {
        return Err(Error::other(format!(
            "yt-dlp reported a path outside the output directory: {path}"
        )));
    }

    let mut metadata = generic_metadata;
    for (key, value) in tweet_metadata {
        metadata.insert(key.clone(), value.clone());
    }
    metadata.insert("tweet_id".to_string(), Value::String(id.clone()));
    let source_url = input.url.clone();
    let mut files = vec![ExtractFile {
        path: path.clone(),
        role: "media".to_string(),
        bytes: None,
    }];
    let sidecar = PathBuf::from(format!("{path}.meta.json"));
    write_meta_sidecar(
        &Sidecar {
            extractor: "twitter.video",
            kind: "video",
            source_url: &source_url,
            id,
            metadata: &metadata,
        },
        &sidecar,
        ctx,
        &mut files,
    )?;
    let source = ExtractSource {
        extractor: "twitter.video".to_string(),
        platform: "twitter".to_string(),
        url: if source_url.is_empty() { None } else { Some(source_url) },
        id: Some(id.clone()),
    };
    Ok(ExtractResult::new(ContentKind::Video, source, files, metadata).with_extra(extra))
}

fn confined_path(out_dir: &Path, path: &Path) -> bool {
    path.is_absolute()
        && path.starts_with(out_dir)
        && !path.components().any(|component| matches!(component, Component::ParentDir))
}

fn project_info(info: &Value) -> (Map<String, Value>, Value) {
    let mut metadata = Map::new();
    let field = |keys: &[&str]| -> Option<Value> {
        keys.iter().find_map(|key| non_null(info, key).cloned())
    };
    put(&mut metadata, "title", field(&["title", "fulltitle"]));
    put(&mut metadata, "author", field(&["uploader", "channel", "creator"]));
    put(&mut metadata, "author_id", field(&["uploader_id", "channel_id"]));
    put(&mut metadata, "id", field(&["id"]));
    put(&mut metadata, "url", field(&["webpage_url", "original_url"]));
    put(&mut metadata, "description", field(&["description"]));
    put(&mut metadata, "duration", field(&["duration"]));
    put(&mut metadata, "thumbnail", field(&["thumbnail"]));
    put(&mut metadata, "view_count", field(&["view_count"]));
    put(&mut metadata, "like_count", field(&["like_count"]));
    put(&mut metadata, "comment_count", field(&["comment_count"]));
    put(
        &mut metadata,
        "created_at",
        field(&["timestamp", "release_timestamp"]),
    );
    put(&mut metadata, "upload_date", field(&["upload_date"]));
    put(
        &mut metadata,
        "extractor",
        field(&["extractor_key", "extractor"]),
    );
    for key in ["tags", "categories"] {
        if let Some(Value::Array(list)) = info.get(key) {
            if !list.is_empty() {
                put(&mut metadata, key, Some(Value::Array(list.clone())));
            }
        }
    }
    (metadata, json!({ "info": info }))
}

fn parse_fetched_path(stdout: &str) -> Option<String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    for line in lines.iter().rev() {
        if line.starts_with('/') {
            return Some((*line).to_string());
        }
    }
    for line in lines.iter().rev() {
        if let Some(rest) = line
            .strip_prefix("[download] ")
            .and_then(|rest| rest.strip_suffix(" has already been downloaded"))
        {
            return Some(rest.to_string());
        }
    }
    None
}

fn stderr_tail(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Keep the last 800 UTF-16 units, matching JavaScript `slice(-800)`.
    let units: Vec<u16> = trimmed.encode_utf16().collect();
    if units.len() <= MAX_STDERR_TAIL {
        return trimmed.to_string();
    }
    let start = units.len() - MAX_STDERR_TAIL;
    format!("…{}", String::from_utf16_lossy(&units[start..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use extractor_core::extract::{FetchResponse, ToolOutput};
    use std::cell::RefCell;
    use std::collections::HashMap;

    fn status_video() -> Value {
        json!({
            "id": "2134911558639911021",
            "url": "https://x.com/Minazuki_650000/status/2134911558639911021",
            "text": "",
            "created_timestamp": 1797837554,
            "likes": 2792, "replies": 7, "reposts": 53, "quotes": 0,
            "bookmarks": 548, "views": 47262, "possibly_sensitive": false,
            "media": {
                "all": [{
                    "id": "2134911533721489408", "type": "video",
                    "url": "https://video.twimg.com/720x1280.mp4",
                    "thumbnail_url": "https://pbs.twimg.com/thumb.jpg",
                    "duration": 16.27, "width": 720, "height": 1280,
                    "formats": [
                        { "url": "https://video.twimg.com/pl.m3u8", "container": "m3u8" },
                        { "url": "https://video.twimg.com/320x568.mp4", "container": "mp4", "codec": "h264", "bitrate": 632000 },
                        { "url": "https://video.twimg.com/720x1280.mp4", "container": "mp4", "codec": "h264", "bitrate": 2176000 }
                    ]
                }],
                "videos": [], "photos": []
            }
        })
    }

    fn author() -> Value {
        json!({
            "id": "1491332202876981249", "name": "月なき水",
            "screen_name": "Minazuki_650000",
            "avatar_url": "https://pbs.twimg.com/a.jpg"
        })
    }

    fn status_photo() -> Value {
        json!({
            "id": "42",
            "text": "第一行\n第二行 https://example.com",
            "created_timestamp": 1700000000,
            "likes": 3, "replies": 1, "reposts": 2,
            "author": { "id": 7, "name": "Name", "screen_name": "handle" },
            "media": {
                "photos": [
                    { "id": "p1", "type": "photo", "url": "https://pbs.twimg.com/p1.jpg?name=orig", "width": 100, "height": 200, "altText": "图" },
                    { "id": "p2", "type": "photo", "url": "https://pbs.twimg.com/p2.jpg?name=orig", "width": 300, "height": 400 }
                ],
                "videos": [], "all": []
            }
        })
    }

    type HeaderList = Vec<(String, String)>;

    struct FakeContext {
        out_dir: PathBuf,
        remaining: u64,
        responses: RefCell<HashMap<String, FetchResponse>>,
        writes: RefCell<HashMap<String, Vec<u8>>>,
        downloads: RefCell<Vec<(String, HeaderList)>>,
        fetches: RefCell<Vec<(String, HeaderList)>>,
        tool_outputs: RefCell<Vec<ToolOutput>>,
        fail_url: RefCell<Option<String>>,
    }

    impl FakeContext {
        fn new(out_dir: &str) -> Self {
            Self {
                out_dir: PathBuf::from(out_dir),
                remaining: 60_000,
                responses: RefCell::new(HashMap::new()),
                writes: RefCell::new(HashMap::new()),
                downloads: RefCell::new(Vec::new()),
                fetches: RefCell::new(Vec::new()),
                tool_outputs: RefCell::new(Vec::new()),
                fail_url: RefCell::new(None),
            }
        }

        fn with_json(self, url: &str, body: Value) -> Self {
            self.responses.borrow_mut().insert(
                url.to_string(),
                FetchResponse {
                    status: 200,
                    content_type: "application/json".to_string(),
                    body: serde_json::to_vec(&body).unwrap(),
                },
            );
            self
        }
    }

    impl ExtractContext for FakeContext {
        fn out_dir(&self) -> &Path {
            &self.out_dir
        }

        fn remaining_ms(&self) -> u64 {
            self.remaining
        }

        fn fetch(&self, url: &str, headers: &[(&str, &str)]) -> Result<FetchResponse> {
            self.fetches.borrow_mut().push((
                url.to_string(),
                headers
                    .iter()
                    .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                    .collect(),
            ));
            self.responses
                .borrow()
                .get(url)
                .cloned()
                .ok_or_else(|| Error::http(format!("no fake response for {url}")))
        }

        fn download(&self, url: &str, headers: &[(&str, &str)], path: &Path) -> Result<u64> {
            self.downloads.borrow_mut().push((
                url.to_string(),
                headers
                    .iter()
                    .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                    .collect(),
            ));
            if self.fail_url.borrow().as_deref() == Some(url) {
                return Err(Error::http(format!("HTTP 500 downloading {url}")));
            }
            let bytes = format!("media:{url}").into_bytes();
            let size = bytes.len() as u64;
            self.writes.borrow_mut().insert(path.display().to_string(), bytes);
            Ok(size)
        }

        fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
            self.writes
                .borrow_mut()
                .insert(path.display().to_string(), bytes.to_vec());
            Ok(())
        }

        fn remove_file(&self, path: &Path) {
            self.writes.borrow_mut().remove(&path.display().to_string());
        }

        fn run_tool(&self, _tool: &str, _args: &[String]) -> Result<ToolOutput> {
            self.tool_outputs
                .borrow_mut()
                .drain(..1)
                .next()
                .ok_or_else(|| Error::other("no fake tool output"))
        }

        fn cookie_header(&self, _url: &str) -> String {
            "auth_token=must-not-appear".to_string()
        }
    }

    #[test]
    fn tweet_ids_resolve_mirrors_and_refuse_foreign_hosts() {
        assert_eq!(
            tweet_id_of("https://x.com/u/status/2134911558639911021/video/1?a=1", ""),
            "2134911558639911021"
        );
        assert_eq!(tweet_id_of("https://mobile.twitter.com/u/status/42", ""), "42");
        assert_eq!(tweet_id_of("https://fxtwitter.com/u/status/42", ""), "42");
        assert_eq!(tweet_id_of("", "2134911558639911021"), "2134911558639911021");
        assert_eq!(tweet_id_of("https://example.com/u/status/42", ""), "");
        assert_eq!(tweet_id_of("https://x.com/u/status/not-a-number", ""), "");
        assert_eq!(tweet_id_of("", ""), "");
    }

    #[test]
    fn best_format_prefers_h264_then_bitrate_and_ignores_hls() {
        let video = json!({
            "url": "https://video.twimg.com/x/720.mp4",
            "formats": [
                { "url": "https://video.twimg.com/pl/x.m3u8", "container": "m3u8" },
                { "url": "https://video.twimg.com/320.mp4", "container": "mp4", "codec": "h264", "bitrate": 632000 },
                { "url": "https://video.twimg.com/hevc.mp4", "container": "mp4", "codec": "hevc", "bitrate": 9000000 },
                { "url": "https://video.twimg.com/720.mp4", "container": "mp4", "codec": "h264", "bitrate": 2176000 }
            ]
        });
        assert_eq!(
            best_video_format(&video).unwrap()["url"],
            json!("https://video.twimg.com/720.mp4")
        );
        assert!(best_video_format(&json!({
            "formats": [{ "url": "https://x.m3u8", "container": "m3u8" }]
        }))
        .is_none());
        assert_eq!(
            best_video_format(&json!({
                "url": "https://video.twimg.com/only.mp4",
                "formats": []
            }))
            .unwrap()["url"],
            json!("https://video.twimg.com/only.mp4")
        );
    }

    #[test]
    fn projection_matches_the_video_and_photo_shapes() {
        let video = project_tweet(
            &status_video(),
            &author(),
            "",
            "2134911558639911021",
        );
        assert_eq!(video.metadata["tweet_id"], json!("2134911558639911021"));
        assert_eq!(video.metadata["author"], json!("月なき水"));
        assert_eq!(video.metadata["author_handle"], json!("Minazuki_650000"));
        assert_eq!(
            video.metadata["url"],
            json!("https://x.com/Minazuki_650000/status/2134911558639911021")
        );
        assert_eq!(video.metadata["video_url"], json!("https://video.twimg.com/720x1280.mp4"));
        assert_eq!(video.metadata["duration"], json!(16.27));
        assert_eq!(video.metadata["width"], json!(720));
        assert_eq!(video.metadata["thumbnail"], json!("https://pbs.twimg.com/thumb.jpg"));
        assert_eq!(video.metadata["like_count"], json!(2792));
        assert_eq!(video.metadata["retweet_count"], json!(53));
        assert_eq!(video.metadata["bookmark_count"], json!(548));
        assert_eq!(video.videos.len(), 1);
        assert!(video.metadata.get("text").is_none());

        let photo = project_tweet(
            &status_photo(),
            &json!({}),
            "https://twitter.com/handle/status/42",
            "42",
        );
        assert_eq!(photo.metadata["title"], json!("第一行"));
        assert_eq!(photo.metadata["description"], json!("第一行\n第二行 https://example.com"));
        assert_eq!(photo.metadata["text"], status_photo()["text"]);
        assert_eq!(
            photo.metadata["word_count"],
            json!(status_photo()["text"].as_str().unwrap().encode_utf16().count() as u64)
        );
        assert_eq!(photo.metadata["author"], json!("Name"));
        assert_eq!(photo.metadata["author_id"], json!("7"));
        assert_eq!(photo.metadata["images"].as_array().unwrap().len(), 2);
        assert_eq!(photo.metadata["image_count"], json!(2));
        assert_eq!(photo.metadata["thumbnail"], json!("https://pbs.twimg.com/p1.jpg?name=orig"));
        assert_eq!(photo.photos[0].alt.as_deref(), Some("图"));
        assert!(photo.metadata.get("video_url").is_none());
        assert!(photo.videos.is_empty());
        assert_eq!(photo.metadata["url"], json!("https://x.com/handle/status/42"));
    }

    #[test]
    fn missing_text_uses_author_as_title() {
        let projected = project_tweet(
            &json!({ "id": "9", "text": "", "media": {} }),
            &json!({ "name": "Alice", "screen_name": "alice" }),
            "",
            "9",
        );
        assert_eq!(projected.metadata["title"], json!("Alice (@alice)"));
        assert_eq!(projected.metadata["images"], json!([]));
        assert_eq!(projected.metadata["image_count"], json!(0));
    }

    #[test]
    fn tweet_extraction_writes_text_images_and_sidecar_without_cookie_headers() {
        let ctx = FakeContext::new("/out").with_json(
            &format!("{TWEET_API}42"),
            json!({ "code": 200, "status": status_photo(), "author": {} }),
        );
        let input = ExtractInput {
            url: "https://twitter.com/handle/status/42".to_string(),
            id: String::new(),
            options: json!({}),
        };
        let result = TweetExtractor.extract(&input, &ctx).unwrap();
        assert_eq!(result.kind, ContentKind::Post);
        assert_eq!(result.source.extractor, "twitter.tweet");
        assert_eq!(result.source.platform, "twitter");
        assert_eq!(result.files.len(), 4);
        assert_eq!(result.extra["status"]["id"], json!("42"));
        let writes = ctx.writes.borrow();
        let text = writes.get("/out/twitter-42.md").unwrap();
        assert!(String::from_utf8_lossy(text).starts_with("# 第一行\n\n"));
        assert!(writes.contains_key("/out/twitter-42-img1.jpg"));
        assert!(writes.contains_key("/out/twitter-42-img2.jpg"));
        assert!(writes.contains_key("/out/twitter-42.meta.json"));
        let fetches = ctx.fetches.borrow();
        assert!(fetches
            .iter()
            .all(|(_, headers)| headers.iter().all(|(name, _)| name != "cookie")));
        let downloads = ctx.downloads.borrow();
        assert_eq!(downloads.len(), 2);
        assert!(downloads
            .iter()
            .all(|(_, headers)| headers.iter().all(|(name, _)| name != "cookie")));
        assert!(!serde_json::to_string(&result).unwrap().contains("must-not-appear"));
    }

    #[test]
    fn images_option_and_bad_image_download_do_not_sink_the_tweet() {
        let ctx = FakeContext::new("/out").with_json(
            &format!("{TWEET_API}42"),
            json!({ "code": 200, "status": status_photo(), "author": {} }),
        );
        let input = ExtractInput {
            url: String::new(),
            id: "42".to_string(),
            options: json!({ "images": false }),
        };
        let result = TweetExtractor.extract(&input, &ctx).unwrap();
        assert_eq!(result.files.len(), 2);
        assert!(ctx.downloads.borrow().is_empty());

        // With images enabled, one failed download is skipped and the tweet
        // still succeeds with the remaining image and the sidecar.
        let ctx = FakeContext::new("/out").with_json(
            &format!("{TWEET_API}42"),
            json!({ "code": 200, "status": status_photo(), "author": {} }),
        );
        *ctx.fail_url.borrow_mut() = Some("https://pbs.twimg.com/p1.jpg?name=orig".to_string());
        let input = ExtractInput {
            url: "https://x.com/handle/status/42".to_string(),
            id: String::new(),
            options: json!({}),
        };
        let result = TweetExtractor.extract(&input, &ctx).unwrap();
        let roles: Vec<&str> = result.files.iter().map(|file| file.role.as_str()).collect();
        assert_eq!(roles, vec!["text", "image", "metadata"]);
        assert!(result.files[1].path.ends_with("twitter-42-img2.jpg"));
    }

    #[test]
    fn video_extraction_downloads_best_mp4_and_sidecar() {
        let ctx = FakeContext::new("/out").with_json(
            &format!("{TWEET_API}2134911558639911021"),
            json!({ "code": 200, "status": status_video(), "author": author() }),
        );
        let input = ExtractInput {
            url: "https://x.com/Minazuki_650000/status/2134911558639911021/video/1"
                .to_string(),
            id: String::new(),
            options: json!({}),
        };
        let result = VideoExtractor.extract(&input, &ctx).unwrap();
        assert_eq!(result.kind, ContentKind::Video);
        assert_eq!(result.files.len(), 2);
        assert!(ctx
            .writes
            .borrow()
            .contains_key("/out/twitter-2134911558639911021.mp4"));
        assert!(ctx
            .writes
            .borrow()
            .contains_key("/out/twitter-2134911558639911021.meta.json"));
        let downloads = ctx.downloads.borrow();
        assert_eq!(downloads[0].0, "https://video.twimg.com/720x1280.mp4");
        assert!(!serde_json::to_string(&result).unwrap().contains("must-not-appear"));
    }

    #[test]
    fn wrong_kind_errors_name_the_other_extractor() {
        let ctx = FakeContext::new("/out").with_json(
            &format!("{TWEET_API}2134911558639911021"),
            json!({ "code": 200, "status": status_video(), "author": author() }),
        );
        let input = ExtractInput {
            url: "https://x.com/u/status/2134911558639911021".to_string(),
            id: String::new(),
            options: json!({}),
        };
        let error = TweetExtractor.extract(&input, &ctx).unwrap_err().to_string();
        assert!(error.contains("twitter.video"), "{error}");

        let ctx = FakeContext::new("/out").with_json(
            &format!("{TWEET_API}42"),
            json!({ "code": 200, "status": status_photo(), "author": {} }),
        );
        let input = ExtractInput {
            url: "https://x.com/u/status/42".to_string(),
            id: String::new(),
            options: json!({}),
        };
        let error = VideoExtractor.extract(&input, &ctx).unwrap_err().to_string();
        assert!(error.contains("twitter.tweet"), "{error}");
    }

    #[test]
    fn hls_only_video_falls_back_to_external_ytdlp() {
        let mut status = status_video();
        status["media"]["all"][0]["formats"] = json!([
            { "url": "https://video.twimg.com/pl.m3u8", "container": "m3u8" }
        ]);
        status["media"]["all"][0]["url"] = json!("https://video.twimg.com/pl.m3u8");
        let ctx = FakeContext::new("/out").with_json(
            &format!("{TWEET_API}2134911558639911021"),
            json!({ "code": 200, "status": status, "author": author() }),
        );
        ctx.tool_outputs.borrow_mut().extend([
            ToolOutput {
                code: 0,
                stdout: "{\"id\":\"2134911558639911021\",\"title\":\"fallback\",\"duration\":16}\n"
                    .to_string(),
                stderr: String::new(),
                timed_out: false,
            },
            ToolOutput {
                code: 0,
                stdout: "/out/fallback [2134911558639911021].mp4\n".to_string(),
                stderr: String::new(),
                timed_out: false,
            },
        ]);
        let input = ExtractInput {
            url: "https://x.com/u/status/2134911558639911021".to_string(),
            id: String::new(),
            options: json!({}),
        };
        let result = VideoExtractor.extract(&input, &ctx).unwrap();
        assert_eq!(result.kind, ContentKind::Video);
        // Tweet projection overrides the generic yt-dlp fields, as JS does.
        assert_eq!(result.metadata["title"], json!("月なき水 (@Minazuki_650000)"));
        assert_eq!(result.metadata["tweet_id"], json!("2134911558639911021"));
        assert!(ctx
            .writes
            .borrow()
            .contains_key("/out/fallback [2134911558639911021].mp4.meta.json"));
        assert!(result.extra.get("info").is_some());
    }

    #[test]
    fn api_errors_are_actionable_and_do_not_echo_credentials() {
        let ctx = FakeContext::new("/out").with_json(
            &format!("{TWEET_API}42"),
            json!({ "code": 404, "message": "NOT_FOUND" }),
        );
        let input = ExtractInput {
            url: "https://x.com/u/status/42".to_string(),
            id: String::new(),
            options: json!({}),
        };
        let error = TweetExtractor.extract(&input, &ctx).unwrap_err().to_string();
        assert!(error.contains("could not be read (NOT_FOUND)"));
        assert!(error.contains("deleted, protected"));
        assert!(!error.contains("must-not-appear"));
    }

    #[test]
    fn non_twitter_and_tombstone_inputs_are_refused() {
        let ctx = FakeContext::new("/out");
        let input = ExtractInput {
            url: "https://example.com/u/status/42".to_string(),
            id: String::new(),
            options: json!({}),
        };
        let error = TweetExtractor.extract(&input, &ctx).unwrap_err().to_string();
        assert!(error.contains("not a Twitter/X status URL or id"));

        let ctx = FakeContext::new("/out").with_json(
            &format!("{TWEET_API}42"),
            json!({ "code": 200, "status": { "type": "tombstone" } }),
        );
        let input = ExtractInput {
            id: "42".to_string(),
            url: String::new(),
            options: json!({}),
        };
        let error = TweetExtractor.extract(&input, &ctx).unwrap_err().to_string();
        assert!(error.contains("could not be read"));
    }
}
