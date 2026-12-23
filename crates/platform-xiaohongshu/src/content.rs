//! Native content extractors for xiaohongshu notes and videos.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use extractor_core::content::{ContentKind, CredentialUse, ExtractorInfo};
use extractor_core::error::{Error, Result};
use extractor_core::extract::{
    out_path, ContentExtractor, ExtractContext, ExtractFile, ExtractInput, ExtractResult,
    ExtractSource,
};
use extractor_core::util::host_of;
use extractor_core::ytdlp;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const REFERER: &str = "https://www.xiaohongshu.com/";

/// Both descriptors, in picker order.
#[must_use]
pub fn descriptors() -> Vec<ExtractorInfo> {
    vec![
        ExtractorInfo::new(
            "xiaohongshu.note",
            "xiaohongshu",
            "小红书图文笔记",
            ContentKind::Post,
            vec!["xiaohongshu.com"],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec![
            "note_id",
            "xsec_token",
            "author",
            "author_id",
            "avatar",
            "text",
            "images",
            "image_count",
            "liked_count",
            "collected_count",
            "comment_count",
            "share_count",
            "tags",
            "ip_location",
            "created_at",
        ]),
        ExtractorInfo::new(
            "xiaohongshu.video",
            "xiaohongshu",
            "小红书视频笔记",
            ContentKind::Video,
            vec!["xiaohongshu.com"],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec![
            "note_id",
            "xsec_token",
            "author",
            "author_id",
            "duration",
            "video_url",
            "thumbnail",
            "liked_count",
            "collected_count",
            "comment_count",
            "share_count",
            "tags",
            "created_at",
        ]),
    ]
}

/// Native implementations for both descriptors.
#[must_use]
pub fn implementations() -> Vec<Arc<dyn ContentExtractor>> {
    vec![Arc::new(NoteExtractor), Arc::new(VideoExtractor)]
}

fn is_hex(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

/// Extract the first 24-hex note id from a URL or path.
#[must_use]
pub fn note_id_of(url: &str) -> String {
    let bytes = url.as_bytes();
    let mut run_start: Option<usize> = None;
    for (index, byte) in bytes.iter().enumerate() {
        if is_hex(*byte) {
            if run_start.is_none() {
                run_start = Some(index);
            }
            if index + 1 - run_start.unwrap() >= 24 {
                let start = run_start.unwrap();
                return url[start..start + 24].to_string();
            }
        } else {
            run_start = None;
        }
    }
    String::new()
}

fn percent_decode_query(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                if let Some(value) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    out.push(value);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct SimpleUrl {
    host: String,
    path: String,
    query: String,
}

fn parse_url(input: &str) -> Option<SimpleUrl> {
    let rest = input.split_once("://")?.1;
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (before_query, query) = without_fragment
        .split_once('?')
        .map(|(left, right)| (left, right.to_string()))
        .unwrap_or((without_fragment, String::new()));
    let (authority, path) = before_query
        .split_once('/')
        .map(|(authority, path)| (authority, format!("/{path}")))
        .unwrap_or((before_query, "/".to_string()));
    let host = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority)
        .rsplit_once(':')
        .map(|(host, _)| host)
        .unwrap_or_else(|| authority.rsplit_once(':').map(|(h, _)| h).unwrap_or(authority))
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(SimpleUrl { host, path, query })
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded_name = percent_decode_query(name);
        if decoded_name == key {
            return Some(percent_decode_query(value));
        }
    }
    None
}

fn is_interstitial(path: &str) -> bool {
    path.split('/').any(|segment| {
        segment.eq_ignore_ascii_case("404") || segment.eq_ignore_ascii_case("login")
    })
}

/// Extract a real note URL from a short-link landing page.
#[must_use]
pub fn note_url_from_redirect(final_url: &str) -> String {
    let Some(parsed) = parse_url(final_url) else { return String::new() };
    if !is_interstitial(&parsed.path)
        && !note_id_of(&parsed.path).is_empty()
        && parsed.host.contains("xiaohongshu.com")
    {
        return final_url.to_string();
    }
    let Some(redirect_path) = query_param(&parsed.query, "redirectPath").filter(|value| !value.is_empty()) else {
        return String::new();
    };
    let real = if redirect_path.to_ascii_lowercase().starts_with("http://")
        || redirect_path.to_ascii_lowercase().starts_with("https://")
    {
        redirect_path
    } else if redirect_path.starts_with('/') {
        format!("https://www.xiaohongshu.com{redirect_path}")
    } else {
        format!("https://www.xiaohongshu.com/{redirect_path}")
    };
    let Some(real_parsed) = parse_url(&real) else { return String::new() };
    if is_interstitial(&real_parsed.path) {
        return String::new();
    }
    if note_id_of(&real).is_empty() {
        String::new()
    } else {
        real
    }
}

/// Pull `window.__INITIAL_STATE__` out of a page, normalising bare `undefined`.
pub fn initial_state_of(html: &str) -> Result<Value> {
    let marker = "window.__INITIAL_STATE__";
    let marker_at = html
        .find(marker)
        .ok_or_else(|| Error::http("no __INITIAL_STATE__ in the page"))?;
    let bytes = html.as_bytes();
    let mut cursor = marker_at + marker.len();
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    if cursor >= bytes.len() || bytes[cursor] != b'=' {
        return Err(Error::http("no __INITIAL_STATE__ in the page"));
    }
    cursor += 1;
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    let start = cursor;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, ch) in html[start..].char_indices() {
        let index = start + offset;
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let text = &html[start..=index];
                    let normalized = replace_undefined(text);
                    return serde_json::from_str(&normalized).map_err(|error| {
                        Error::http(format!("__INITIAL_STATE__ is not valid JSON: {error}"))
                    });
                }
            }
            _ => {}
        }
    }
    Err(Error::http("__INITIAL_STATE__ is truncated"))
}

fn replace_undefined(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 9 <= bytes.len() && &bytes[i..i + 9] == b"undefined" {
            let before = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let after = i + 9 < bytes.len()
                && (bytes[i + 9].is_ascii_alphanumeric() || bytes[i + 9] == b'_');
            if !before && !after {
                out.push_str("null");
                i += 9;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn token_of(url: &str) -> String {
    parse_url(url)
        .and_then(|parsed| query_param(&parsed.query, "xsec_token"))
        .unwrap_or_default()
}

fn resolve_url(url: &str, ctx: &dyn ExtractContext) -> Result<String> {
    let target = url.trim();
    let lower = target.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(Error::channel(format!(
            "unsupported URL scheme (need http/https): {}",
            target.chars().take(80).collect::<String>()
        )));
    }
    let host = host_of(target).unwrap_or_default();
    if !host.contains("xhslink.com") {
        return Ok(target.to_string());
    }
    let final_url = ctx.resolve_redirect(target)?;
    let note_url = note_url_from_redirect(&final_url);
    if !note_url.is_empty() {
        return Ok(note_url);
    }
    Err(Error::http(format!(
        "share short link did not resolve to a note page (landed on {}). Copy the full link with xsec_token from a signed-in browser instead.",
        final_url.chars().take(100).collect::<String>()
    )))
}

fn put(metadata: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    let Some(value) = value else { return };
    if value.is_null() {
        return;
    }
    if matches!(&value, Value::String(text) if text.is_empty()) {
        return;
    }
    metadata.insert(key.to_string(), value);
}

fn value_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// One note image and its optional dimensions.
#[derive(Debug, Clone)]
pub struct NoteImage {
    pub url: String,
    pub width: Option<Value>,
    pub height: Option<Value>,
}

/// Project a note record onto the open metadata map.
#[must_use]
pub fn project_note(
    note: &Value,
    url: &str,
    note_id: &str,
    resolved_url: Option<&str>,
) -> (Map<String, Value>, Vec<NoteImage>, String) {
    let mut metadata = Map::new();
    let user = note.get("user").unwrap_or(&Value::Null);
    let interact = note.get("interactInfo").unwrap_or(&Value::Null);
    let note_id_value = if note_id.is_empty() {
        value_string(note.get("noteId")).unwrap_or_default()
    } else {
        note_id.to_string()
    };
    put(&mut metadata, "note_id", Some(Value::String(note_id_value.clone())));
    put(&mut metadata, "id", Some(Value::String(note_id_value)));
    let title = note
        .get("title")
        .filter(|value| !value.is_null())
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            note.get("desc")
                .and_then(Value::as_str)
                .map(|desc| desc.chars().take(60).collect())
        })
        .unwrap_or_default();
    put(&mut metadata, "title", Some(Value::String(title)));
    put(&mut metadata, "description", note.get("desc").cloned());
    put(&mut metadata, "author", user.get("nickname").cloned());
    put(&mut metadata, "author_id", user.get("userId").cloned());
    put(&mut metadata, "avatar", user.get("avatar").cloned());
    let resolved = resolved_url.unwrap_or(url);
    let token = token_of(resolved);
    put(&mut metadata, "xsec_token", Some(Value::String(token)));
    put(&mut metadata, "url", Some(Value::String(url.to_string())));
    put(&mut metadata, "created_at", note.get("time").cloned());
    put(&mut metadata, "ip_location", note.get("ipLocation").cloned());
    put(&mut metadata, "liked_count", interact.get("likedCount").cloned());
    put(&mut metadata, "collected_count", interact.get("collectedCount").cloned());
    put(&mut metadata, "comment_count", interact.get("commentCount").cloned());
    put(&mut metadata, "share_count", interact.get("shareCount").cloned());
    if let Some(tags_list) = note.get("tagList").and_then(Value::as_array) {
        let tags: Vec<Value> = tags_list
            .iter()
            .filter_map(|tag| tag.get("name").and_then(Value::as_str))
            .filter(|name| !name.is_empty())
            .map(|name| Value::String(name.to_string()))
            .collect();
        if !tags.is_empty() {
            metadata.insert("tags".to_string(), Value::Array(tags));
        }
    }
    let mut images = Vec::new();
    if let Some(list) = note.get("imageList").and_then(Value::as_array) {
        for image in list {
            let image_url = image
                .get("urlDefault")
                .and_then(Value::as_str)
                .or_else(|| image.get("url_pre").and_then(Value::as_str))
                .or_else(|| image.get("url").and_then(Value::as_str));
            let Some(image_url) = image_url.filter(|value| !value.is_empty()) else { continue };
            images.push(NoteImage {
                url: image_url.to_string(),
                width: image.get("width").cloned().filter(|value| !value.is_null()),
                height: image.get("height").cloned().filter(|value| !value.is_null()),
            });
        }
    }
    metadata.insert(
        "images".to_string(),
        Value::Array(images.iter().map(|image| Value::String(image.url.clone())).collect()),
    );
    metadata.insert("image_count".to_string(), Value::from(images.len()));
    if let Some(thumbnail) = images.first() {
        metadata.insert("thumbnail".to_string(), Value::String(thumbnail.url.clone()));
    }
    let mut video_url = String::new();
    if let Some(streams) = note
        .get("video")
        .and_then(|video| video.get("media"))
        .and_then(|media| media.get("stream"))
    {
        for codec in ["h264", "h265", "av1"] {
            if let Some(candidate) = streams
                .get(codec)
                .and_then(Value::as_array)
                .and_then(|list| list.first())
                .and_then(|entry| entry.get("masterUrl"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                video_url = candidate.to_string();
                break;
            }
        }
    }
    put(&mut metadata, "video_url", Some(Value::String(video_url.clone())));
    if let Some(duration) = note
        .get("video")
        .and_then(|video| video.get("capa"))
        .and_then(|capa| capa.get("duration"))
        .filter(|value| value.is_number())
        .cloned()
    {
        metadata.insert("duration".to_string(), duration);
    }
    (metadata, images, video_url)
}

fn note_of(state: &Value, note_id: &str) -> Result<Value> {
    let map = state
        .get("note")
        .and_then(|note| note.get("noteDetailMap"))
        .and_then(Value::as_object)
        .ok_or_else(|| Error::http("the page state has no note.noteDetailMap — not a xiaohongshu note page"))?;
    let entry = map.get(note_id).or_else(|| {
        map.values().find(|value| value.get("note").is_some_and(|note| !note.is_null()))
    });
    let note = entry
        .and_then(|entry| entry.get("note"))
        .filter(|note| !note.is_null())
        .ok_or_else(|| Error::http(format!("the page state has no note record for id {note_id}")))?;
    Ok(note.clone())
}

fn fetch_html(ctx: &dyn ExtractContext, url: &str) -> Result<String> {
    let cookie = ctx.cookie_header(url);
    let mut headers: Vec<(&str, &str)> = vec![
        ("user-agent", UA),
        ("accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
        ("accept-language", "zh-CN,zh;q=0.9,en;q=0.8"),
        ("referer", REFERER),
    ];
    if !cookie.is_empty() {
        headers.push(("cookie", cookie.as_str()));
    }
    let response = ctx
        .fetch(url, &headers)
        .map_err(|error| Error::http(format!("cannot read xiaohongshu page: {error}")))?;
    if !response.ok() {
        return Err(Error::http(format!(
            "HTTP {} reading {}. Most notes need a login: import a cookie (action=import) or pass the full share URL with xsec_token.",
            response.status,
            url.chars().take(100).collect::<String>()
        )));
    }
    let text = String::from_utf8_lossy(&response.body).into_owned();
    if !text.contains("__INITIAL_STATE__") || !text.contains("noteDetailMap") {
        return Err(Error::http(format!(
            "no note state in the page for {}: the site redirects anonymous server-side requests to /404 or login, not a token problem. Import a login cookie with `/content-login xiaohongshu manual` (or the browser method), or use xiaohongshu.video with a full share URL carrying xsec_token.",
            url.chars().take(100).collect::<String>()
        )));
    }
    Ok(text)
}

struct ReadNote {
    id: String,
    note: Value,
    projected: (Map<String, Value>, Vec<NoteImage>, String),
}

fn read_note(input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ReadNote> {
    let original = input.url.trim().to_string();
    let resolved_url = resolve_url(&original, ctx)?;
    let html = fetch_html(ctx, &resolved_url)?;
    let state = initial_state_of(&html)?;
    let mut id = note_id_of(&resolved_url);
    if id.is_empty() {
        id = note_id_of(&original);
    }
    if id.is_empty() {
        return Err(Error::http(format!(
            "no 24-digit note id found in {}",
            original.chars().take(120).collect::<String>()
        )));
    }
    let note = note_of(&state, &id)?;
    let projected = project_note(&note, &original, &id, Some(&resolved_url));
    Ok(ReadNote { id, note, projected })
}

fn image_ext(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    for ext in ["jpeg", "jpg", "png", "gif", "webp"] {
        if without_query.ends_with(&format!(".{ext}")) {
            return ext.to_string();
        }
    }
    "jpg".to_string()
}

struct NoteExtractor;

impl ContentExtractor for NoteExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[0].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        let ReadNote { id, note, projected } = read_note(input, ctx)?;
        let (mut metadata, images, video_url) = projected;
        if !video_url.is_empty() {
            return Err(Error::http(format!(
                "this note ({id}) is a VIDEO note — use extractor=\"xiaohongshu.video\" instead; the URL cannot say which kind it is, so both are offered."
            )));
        }
        let original = input.url.trim().to_string();
        let stem = format!("xhs-{id}");
        let title = metadata.get("title").and_then(Value::as_str).unwrap_or("");
        let description = metadata.get("description").and_then(Value::as_str).unwrap_or("").to_string();
        let body = format!("# {title}\n\n{description}");
        let text_path = out_path(ctx, &format!("{stem}.md"));
        ctx.write_file(&text_path, body.as_bytes())?;
        let mut files = vec![ExtractFile {
            path: text_path.display().to_string(),
            role: "text".to_string(),
            bytes: Some(body.len() as u64),
        }];
        metadata.insert("text".to_string(), Value::String(description.to_string()));
        metadata.insert(
            "word_count".to_string(),
            Value::from(description.encode_utf16().count()),
        );
        if input.option_bool("images") != Some(false) {
            for (index, image) in images.iter().enumerate() {
                if ctx.remaining_ms() == 0 {
                    break;
                }
                let number = index + 1;
                let ext = image_ext(&image.url);
                let image_path = out_path(ctx, &format!("{stem}-img{number}.{ext}"));
                let cookie = ctx.cookie_header(&image.url);
                let mut headers: Vec<(&str, &str)> = vec![
                    ("user-agent", UA),
                    ("referer", REFERER),
                ];
                if !cookie.is_empty() {
                    headers.push(("cookie", cookie.as_str()));
                }
                if let Ok(bytes) = ctx.download(&image.url, &headers, &image_path) {
                    files.push(ExtractFile {
                        path: image_path.display().to_string(),
                        role: "image".to_string(),
                        bytes: Some(bytes),
                    });
                }
            }
        }
        let meta_path = out_path(ctx, &format!("{stem}.meta.json"));
        let payload = json!({
            "kind": "post",
            "source": { "extractor": "xiaohongshu.note", "url": original, "id": id },
            "metadata": metadata,
        });
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|error| Error::other(format!("cannot encode metadata sidecar: {error}")))?;
        ctx.write_file(&meta_path, &bytes)?;
        files.push(ExtractFile {
            path: meta_path.display().to_string(),
            role: "metadata".to_string(),
            bytes: None,
        });
        let source = ExtractSource {
            extractor: "xiaohongshu.note".to_string(),
            platform: "xiaohongshu".to_string(),
            url: Some(original),
            id: Some(id),
        };
        Ok(ExtractResult::new(ContentKind::Post, source, files, metadata).with_extra(json!({ "note": note })))
    }
}

struct VideoExtractor;

impl ContentExtractor for VideoExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[1].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        let original = input.url.trim().to_string();
        let url = resolve_url(&original, ctx)?;
        let mut resolved_input = input.clone();
        resolved_input.url = url.clone();
        let mut result = ytdlp::extract_video(
            &resolved_input,
            ctx,
            "xiaohongshu.video",
            "xiaohongshu",
            ContentKind::Video,
        )?;
        let id = result
            .metadata
            .get("id")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .filter(|id| !id.is_empty())
            .or_else(|| {
                let id = note_id_of(&url);
                if id.is_empty() { Some(note_id_of(&original)) } else { Some(id) }
            })
            .unwrap_or_default();
        result.metadata.insert("note_id".to_string(), Value::String(id.clone()));
        let token = {
            let first = token_of(&url);
            if first.is_empty() { token_of(&original) } else { first }
        };
        if !token.is_empty() {
            result.metadata.insert("xsec_token".to_string(), Value::String(token));
        }
        result.source.id = Some(id.clone());
        result.source.extractor = "xiaohongshu.video".to_string();
        result.source.platform = "xiaohongshu".to_string();
        if let Some(meta_file) = result
            .files
            .iter()
            .find(|file| file.role == "metadata")
            .map(|file| file.path.clone())
        {
            let payload = json!({
                "kind": "video",
                "source": {
                    "extractor": "xiaohongshu.video",
                    "url": result.source.url,
                    "id": id,
                },
                "metadata": result.metadata,
            });
            let bytes = serde_json::to_vec_pretty(&payload)
                .map_err(|error| Error::other(format!("cannot encode metadata sidecar: {error}")))?;
            ctx.write_file(std::path::Path::new(&meta_file), &bytes)?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_ids_redirects_and_state() {
        assert_eq!(note_id_of("https://www.xiaohongshu.com/discovery/item/6a9d0eb2000000002a024480?x=1"), "6a9d0eb2000000002a024480");
        let direct = "https://www.xiaohongshu.com/explore/6a9d0ea6000000001f00c12d?xsec_token=tok&xsec_source=pc_search";
        assert_eq!(note_url_from_redirect(direct), direct);
        let landed = "https://www.xiaohongshu.com/404?redirectPath=https%3A%2F%2Fwww.xiaohongshu.com%2Fdiscovery%2Fitem%2F6a9d0eb2000000002a024480%3Fxsec_token%3Dtok%26xsec_source%3Dpc_trash";
        let extracted = note_url_from_redirect(landed);
        assert_eq!(extracted, "https://www.xiaohongshu.com/discovery/item/6a9d0eb2000000002a024480?xsec_token=tok&xsec_source=pc_trash");
        assert_eq!(note_url_from_redirect("https://www.xiaohongshu.com/login?redirectPath=http%3A%2F%2Fwww.xiaohongshu.com%2Fexplore%3FexSource%3Dnull"), "");
        assert_eq!(note_url_from_redirect("https://www.xiaohongshu.com/explore"), "");
        let html = "window.__INITIAL_STATE__={\"note\":{\"a\":\"x;y\",\"nested\":{\"k\":1},\"gone\":undefined}};</script>";
        let parsed = initial_state_of(html).unwrap();
        assert_eq!(parsed["note"]["nested"]["k"], json!(1));
        assert_eq!(parsed["note"]["gone"], Value::Null);
        assert!(initial_state_of("<html></html>").unwrap_err().to_string().contains("no __INITIAL_STATE__"));
    }

    #[test]
    fn project_note_matches_fixture() {
        let note = json!({
            "noteId": "6a9d0eb2000000002a024480",
            "title": "夏日通勤包",
            "desc": "今天背这个",
            "type": "normal",
            "time": 1720000000000u64,
            "ipLocation": "上海",
            "user": { "nickname": "小明", "userId": "u1", "avatar": "https://x/a.jpg" },
            "interactInfo": { "likedCount": "120", "collectedCount": "30", "commentCount": "5", "shareCount": "2" },
            "tagList": [{ "name": "包" }],
            "imageList": [{ "urlDefault": "https://x/1.jpg", "width": 1080, "height": 1440 }, { "url_pre": "https://x/2.jpg" }],
        });
        let url = "https://www.xiaohongshu.com/explore/6a9d0eb2000000002a024480?xsec_token=tok";
        let (metadata, images, video_url) = project_note(&note, url, "6a9d0eb2000000002a024480", Some(url));
        assert_eq!(metadata["note_id"], json!("6a9d0eb2000000002a024480"));
        assert_eq!(metadata["title"], json!("夏日通勤包"));
        assert_eq!(metadata["author"], json!("小明"));
        assert_eq!(metadata["xsec_token"], json!("tok"));
        assert_eq!(metadata["tags"], json!(["包"]));
        assert_eq!(metadata["image_count"], json!(2));
        assert_eq!(images[0].url, "https://x/1.jpg");
        assert_eq!(images[1].url, "https://x/2.jpg");
        assert_eq!(video_url, "");
        assert!(metadata.get("video_url").is_none() || metadata["video_url"].is_null());
    }
}
