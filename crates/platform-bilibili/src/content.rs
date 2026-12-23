//! Native content extractors for bilibili.
//!
//! `bilibili.article` and `bilibili.opus` share the opus page renderer
//! (`window.__INITIAL_STATE__.detail.modules`); the video, audio and live
//! descriptors delegate to the shared yt-dlp engine.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use extractor_core::content::{ContentKind, CredentialUse, ExtractorInfo};
use extractor_core::error::{Error, Result};
use extractor_core::extract::{
    out_path, ContentExtractor, ExtractContext, ExtractFile, ExtractInput, ExtractResult,
    ExtractSource,
};
use extractor_core::ytdlp::YtdlpExtractor;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

/// All bilibili content descriptors, in picker order.
#[must_use]
pub fn descriptors() -> Vec<ExtractorInfo> {
    vec![
        ExtractorInfo::new(
            "bilibili.video",
            "bilibili",
            "哔哩哔哩视频",
            ContentKind::Video,
            vec!["bilibili.com/video/"],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec![
            "bvid", "aid", "cid", "pages", "view_count", "danmaku_count", "uploader_id",
        ]),
        ExtractorInfo::new(
            "bilibili.article",
            "bilibili",
            "哔哩哔哩专栏文章",
            ContentKind::Article,
            vec!["bilibili.com/read/"],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec![
            "cvid", "author_id", "text", "images", "word_count",
            "view_count", "like_count", "coin_count", "favorite_count", "collection",
        ]),
        ExtractorInfo::new(
            "bilibili.opus",
            "bilibili",
            "哔哩哔哩动态/图文",
            ContentKind::Post,
            vec!["bilibili.com/opus/"],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec![
            "opus_id", "author_id", "text", "images", "view_count", "like_count",
        ]),
        ExtractorInfo::new(
            "bilibili.audio",
            "bilibili",
            "哔哩哔哩音频",
            ContentKind::Audio,
            vec!["bilibili.com/audio/"],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec!["auid", "lyric", "duration"]),
        ExtractorInfo::new(
            "bilibili.live",
            "bilibili",
            "哔哩哔哩直播",
            ContentKind::Live,
            vec!["live.bilibili.com/"],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec!["room_id", "live_status", "area_name"]),
    ]
}

/// Native implementations for the descriptors above.
#[must_use]
pub fn implementations() -> Vec<Arc<dyn ContentExtractor>> {
    let descriptors = descriptors();
    vec![
        Arc::new(YtdlpExtractor::new(descriptors[0].clone())),
        Arc::new(ArticleExtractor),
        Arc::new(OpusExtractor),
        Arc::new(YtdlpExtractor::new(descriptors[3].clone())),
        Arc::new(YtdlpExtractor::new(descriptors[4].clone())),
    ]
}

/// One inline image and its optional dimensions.
#[derive(Debug, Clone)]
pub struct ImageInfo {
    pub url: String,
    pub width: Option<Value>,
    pub height: Option<Value>,
}

/// Pull the `window.__INITIAL_STATE__` object out of a page.
pub fn initial_state_of(html: &str) -> Result<Value> {
    let marker = "window.__INITIAL_STATE__";
    let marker_at = html
        .find(marker)
        .ok_or_else(|| Error::http("no __INITIAL_STATE__ in the page"))?;
    let mut cursor = marker_at + marker.len();
    let bytes = html.as_bytes();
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
                    return serde_json::from_str(text).map_err(|error| {
                        Error::http(format!("__INITIAL_STATE__ is not valid JSON: {error}"))
                    });
                }
            }
            _ => {}
        }
    }
    Err(Error::http("__INITIAL_STATE__ is truncated"))
}

/// Read an id that may exceed JavaScript's safe integer range from raw HTML.
#[must_use]
pub fn exact_id_of(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut search_from = 0;
    while let Some(relative) = html[search_from..].find("\"id\"") {
        let at = search_from + relative + 4;
        let mut cursor = at;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b':' {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            let digits_start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor - digits_start >= 6 {
                return html[digits_start..cursor].to_string();
            }
        }
        search_from = at;
    }
    for key in ["comment_id_str", "rid_str", "id_str"] {
        let quoted_key = format!("\"{key}\"");
        let Some(relative) = html.find(&quoted_key) else { continue };
        let mut cursor = relative + quoted_key.len();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b':' {
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'"' {
            continue;
        }
        cursor += 1;
        let start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor - start >= 6 && cursor < bytes.len() && bytes[cursor] == b'"' {
            return html[start..cursor].to_string();
        }
    }
    String::new()
}

/// The canonical cv number of an article page.
#[must_use]
pub fn cvid_of(state: &Value, url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    if let Some(at) = lower.find("/read/cv") {
        let digits: String = lower[at + "/read/cv".len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if !digits.is_empty() {
            return digits;
        }
    }
    if let Some(list) = state
        .get("detail")
        .and_then(|detail| detail.get("modules"))
        .and_then(Value::as_array)
    {
        for entry in list {
            if let Some(text) = entry
                .get("module_copyright")
                .and_then(|value| value.get("right_text"))
                .and_then(Value::as_str)
            {
                let trimmed = text.trim();
                let lower = trimmed.to_ascii_lowercase();
                if let Some(rest) = lower.strip_prefix("cv") {
                    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                        return rest.to_string();
                    }
                }
            }
        }
    }
    String::new()
}

fn modules_of(state: &Value) -> Result<HashMap<String, Value>> {
    let list = state
        .get("detail")
        .and_then(|detail| detail.get("modules"))
        .and_then(Value::as_array)
        .ok_or_else(|| Error::http("the page state has no detail.modules — not an article/opus page"))?;
    let mut out = HashMap::new();
    for entry in list {
        if let Some(module_type) = entry.get("module_type").and_then(Value::as_str) {
            out.insert(module_type.to_string(), entry.clone());
        }
    }
    Ok(out)
}

fn words_of(paragraph: &Value) -> String {
    let Some(nodes) = paragraph
        .get("text")
        .and_then(|text| text.get("nodes"))
        .and_then(Value::as_array)
    else {
        return String::new();
    };
    let mut out = String::new();
    for node in nodes {
        if let Some(words) = node
            .get("word")
            .and_then(|word| word.get("words"))
            .and_then(Value::as_str)
        {
            out.push_str(words);
        }
    }
    out
}

fn json_text(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(ToString::to_string)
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

fn value_to_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// Render content modules into text plus an ordered image list.
#[must_use]
pub fn render_content(content_module: Option<&Value>) -> (String, Vec<ImageInfo>) {
    let Some(paragraphs) = content_module
        .and_then(|module| module.get("module_content"))
        .and_then(|content| content.get("paragraphs"))
        .and_then(Value::as_array)
    else {
        return (String::new(), Vec::new());
    };
    let mut lines: Vec<String> = Vec::new();
    let mut images: Vec<ImageInfo> = Vec::new();
    for paragraph in paragraphs {
        if let Some(heading) = paragraph
            .get("heading")
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            lines.push(format!("## {heading}"));
            continue;
        }
        if truthy(paragraph.get("blockquote")) {
            let quoted = words_of(paragraph.get("blockquote").unwrap_or(&Value::Null));
            if !quoted.is_empty() {
                lines.push(format!("> {quoted}"));
            }
            continue;
        }
        if let Some(code) = paragraph
            .get("code")
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            lines.push(format!("```\n{code}\n```"));
            continue;
        }
        if truthy(paragraph.get("line")) {
            lines.push("---".to_string());
            continue;
        }
        if let Some(pics) = paragraph
            .get("pic")
            .and_then(|value| value.get("pics"))
            .and_then(Value::as_array)
            .filter(|pics| !pics.is_empty())
        {
            for pic in pics {
                let Some(url) = pic.get("url").and_then(Value::as_str).filter(|url| !url.is_empty()) else {
                    continue;
                };
                images.push(ImageInfo {
                    url: url.to_string(),
                    width: pic.get("width").cloned().filter(|v| !v.is_null()),
                    height: pic.get("height").cloned().filter(|v| !v.is_null()),
                });
                lines.push(format!("![]({url})"));
            }
            continue;
        }
        if let Some(items) = paragraph
            .get("list")
            .and_then(|value| value.get("items"))
            .and_then(Value::as_array)
        {
            for item in items {
                let text = words_of(item);
                if !text.is_empty() {
                    lines.push(format!("- {text}"));
                }
            }
            continue;
        }
        let text = words_of(paragraph);
        if !text.is_empty() {
            lines.push(text);
        }
    }
    (lines.join("\n\n"), images)
}

/// Project an article/opus page state onto the open metadata map.
#[must_use]
pub fn project_article(
    state: &Value,
    url: &str,
    kind: &str,
    exact_id: &str,
) -> Result<(Map<String, Value>, Vec<ImageInfo>)> {
    let modules = modules_of(state)?;
    let basic = state.get("detail").and_then(|detail| detail.get("basic")).unwrap_or(&Value::Null);
    let title = modules
        .get("MODULE_TYPE_TITLE")
        .and_then(|entry| entry.get("module_title"))
        .and_then(|value| value.get("text"))
        .and_then(Value::as_str)
        .or_else(|| basic.get("title").and_then(Value::as_str))
        .unwrap_or("");
    let author = modules
        .get("MODULE_TYPE_AUTHOR")
        .and_then(|entry| entry.get("module_author"))
        .cloned()
        .unwrap_or(Value::Null);
    let stat = modules
        .get("MODULE_TYPE_STAT")
        .and_then(|entry| entry.get("module_stat"))
        .cloned()
        .unwrap_or(Value::Null);
    let collection = modules
        .get("MODULE_TYPE_COLLECTION")
        .and_then(|entry| entry.get("module_collection"));
    let (text, mut images) = render_content(modules.get("MODULE_TYPE_CONTENT"));
    if let Some(top_pics) = modules
        .get("MODULE_TYPE_TOP")
        .and_then(|entry| entry.get("module_top"))
        .and_then(|value| value.get("display"))
        .and_then(|value| value.get("album"))
        .and_then(|value| value.get("pics"))
        .and_then(Value::as_array)
    {
        for pic in top_pics {
            let Some(pic_url) = pic.get("url").and_then(Value::as_str).filter(|url| !url.is_empty()) else {
                continue;
            };
            if images.iter().any(|image| image.url == pic_url) {
                continue;
            }
            images.insert(
                0,
                ImageInfo {
                    url: pic_url.to_string(),
                    width: pic.get("width").cloned().filter(|v| !v.is_null()),
                    height: pic.get("height").cloned().filter(|v| !v.is_null()),
                },
            );
        }
    }
    let mut metadata = Map::new();
    put(&mut metadata, "title", Some(Value::String(title.to_string())));
    put(&mut metadata, "author", json_text(author.get("name")).map(Value::String));
    put(&mut metadata, "author_id", value_to_string(author.get("mid")).map(Value::String));
    put(&mut metadata, "url", Some(Value::String(url.to_string())));
    put(
        &mut metadata,
        "description",
        modules
            .get("MODULE_TYPE_BOTTOM")
            .and_then(|entry| entry.get("module_bottom"))
            .and_then(|value| value.get("share_info"))
            .and_then(|value| value.get("summary"))
            .and_then(Value::as_str)
            .map(|text| Value::String(text.to_string())),
    );
    put(
        &mut metadata,
        "thumbnail",
        images.first().map(|image| Value::String(image.url.clone())),
    );
    put(
        &mut metadata,
        "created_at",
        author.get("pub_ts").and_then(|value| match value {
            Value::Number(number) => Some(Value::Number(number.clone())),
            Value::String(text) => text
                .trim()
                .parse::<i64>()
                .ok()
                .map(Value::from)
                .or_else(|| text.trim().parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number)),
            _ => None,
        }),
    );
    put(&mut metadata, "text", Some(Value::String(text.clone())));
    let word_count = text.encode_utf16().count();
    put(&mut metadata, "word_count", Some(Value::from(word_count)));
    put(
        &mut metadata,
        "images",
        Some(Value::Array(
            images.iter().map(|image| Value::String(image.url.clone())).collect(),
        )),
    );
    put(&mut metadata, "image_count", Some(Value::from(images.len())));
    for (key, stat_key) in [
        ("view_count", "view"),
        ("like_count", "like"),
        ("coin_count", "coin"),
        ("favorite_count", "favorite"),
        ("reply_count", "comment"),
        ("share_count", "forward"),
    ] {
        put(
            &mut metadata,
            key,
            stat.get(stat_key)
                .and_then(|entry| entry.get("count"))
                .cloned(),
        );
    }
    if let Some(name) = collection
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        put(&mut metadata, "collection", Some(Value::String(name.to_string())));
    }
    let snowflake = if !exact_id.is_empty() {
        exact_id.to_string()
    } else {
        value_to_string(state.get("id"))
            .or_else(|| value_to_string(basic.get("comment_id_str")))
            .unwrap_or_default()
    };
    if kind == "article" {
        let cvid = cvid_of(state, url);
        put(&mut metadata, "id", Some(Value::String(cvid.clone())));
        put(&mut metadata, "cvid", Some(Value::String(cvid)));
        put(&mut metadata, "opus_id", Some(Value::String(snowflake)));
    } else {
        put(&mut metadata, "id", Some(Value::String(snowflake.clone())));
        put(&mut metadata, "opus_id", Some(Value::String(snowflake)));
    }
    put(
        &mut metadata,
        "author_avatar",
        author.get("face").and_then(Value::as_str).map(|s| Value::String(s.to_string())),
    );
    put(
        &mut metadata,
        "pub_location",
        author
            .get("pub_location_text")
            .and_then(Value::as_str)
            .map(|s| Value::String(s.to_string())),
    );
    Ok((metadata, images))
}

fn fetch_html(ctx: &dyn ExtractContext, url: &str) -> Result<String> {
    let cookie = ctx.cookie_header(url);
    let mut headers: Vec<(&str, &str)> = vec![
        ("user-agent", UA),
        ("accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
        ("accept-language", "zh-CN,zh;q=0.9,en;q=0.8"),
        ("referer", "https://www.bilibili.com/"),
    ];
    if !cookie.is_empty() {
        headers.push(("cookie", cookie.as_str()));
    }
    let mut last = String::new();
    let mut attempts = 0;
    while ctx.remaining_ms() > 0 && attempts < 12 {
        attempts += 1;
        match ctx.fetch(url, &headers) {
            Ok(response) if response.ok() => {
                let text = String::from_utf8_lossy(&response.body).into_owned();
                if text.contains("__INITIAL_STATE__") {
                    return Ok(text);
                }
                last = format!("shell page without state ({} bytes)", text.len());
            }
            Ok(response) => last = format!("HTTP {}", response.status),
            Err(error) => last = error.to_string(),
        }
        if ctx.remaining_ms() <= 800 {
            break;
        }
        ctx.sleep(400);
    }
    Err(Error::http(format!(
        "cannot read the bilibili page after {attempts} attempts ({}): {last}. bilibili returns a shell page for most datacentre requests; retry later or supply a login cookie.",
        url.chars().take(100).collect::<String>()
    )))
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

struct ArticleExtractor;

impl ContentExtractor for ArticleExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[1].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        extract_text("article", "bilibili.article", input, ctx)
    }
}

struct OpusExtractor;

impl ContentExtractor for OpusExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[2].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        extract_text("post", "bilibili.opus", input, ctx)
    }
}

fn extract_text(
    kind: &str,
    extractor: &str,
    input: &ExtractInput,
    ctx: &dyn ExtractContext,
) -> Result<ExtractResult> {
    let url = input.url.trim();
    if !url.to_ascii_lowercase().starts_with("http://")
        && !url.to_ascii_lowercase().starts_with("https://")
    {
        return Err(Error::channel(format!("{extractor} needs a page URL")));
    }
    let html = fetch_html(ctx, url)?;
    let state = initial_state_of(&html)?;
    let (metadata, images) = project_article(&state, url, kind, &exact_id_of(&html))?;
    let stem = if kind == "article" {
        format!("bili-cv{}", metadata.get("cvid").and_then(Value::as_str).unwrap_or("x"))
    } else {
        format!("bili-opus{}", metadata.get("opus_id").and_then(Value::as_str).unwrap_or("x"))
    };
    let title = metadata.get("title").and_then(Value::as_str).unwrap_or("");
    let body_text = metadata.get("text").and_then(Value::as_str).unwrap_or("");
    let body = format!("# {title}\n\n{body_text}");
    let text_path = out_path(ctx, &format!("{stem}.md"));
    ctx.write_file(&text_path, body.as_bytes())?;
    let mut files = vec![ExtractFile {
        path: text_path.display().to_string(),
        role: "text".to_string(),
        bytes: Some(body.len() as u64),
    }];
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
                ("referer", "https://www.bilibili.com/"),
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
        "kind": kind,
        "source": { "extractor": extractor, "url": url },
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
    let result_kind = if kind == "article" {
        ContentKind::Article
    } else {
        ContentKind::Post
    };
    let source = ExtractSource {
        extractor: extractor.to_string(),
        platform: "bilibili".to_string(),
        url: Some(url.to_string()),
        id: metadata.get("id").and_then(Value::as_str).map(ToString::to_string),
    };
    Ok(ExtractResult::new(result_kind, source, files, metadata).with_extra(json!({ "state": state })))
}


#[cfg(test)]
mod tests {
    use super::*;

    fn article_state() -> Value {
        json!({
            "id": 1,
            "detail": {
                "basic": { "title": "未知的光 - 哔哩哔哩", "rid_str": "1", "comment_id_str": "1" },
                "modules": [
                    { "module_type": "MODULE_TYPE_TITLE", "module_title": { "text": "未知的光" } },
                    { "module_type": "MODULE_TYPE_AUTHOR", "module_author": { "name": "健行见远渐忘", "mid": 91221505, "pub_ts": "1507815144", "face": "https://i0.hdslb.com/a.jpg", "pub_location_text": "发布于北京" } },
                    { "module_type": "MODULE_TYPE_TOP", "module_top": { "display": { "album": { "pics": [{ "url": "https://i0.hdslb.com/top.jpg", "width": 929, "height": 273 }] } } } },
                    { "module_type": "MODULE_TYPE_CONTENT", "module_content": { "paragraphs": [
                        { "para_type": 1, "text": { "nodes": [{ "type": "TEXT_NODE_TYPE_WORD", "word": { "words": "天空像是倾倒出的墨水。" } }] } },
                        { "para_type": 2, "pic": { "pics": [{ "url": "https://i0.hdslb.com/inline.jpg", "width": 500, "height": 368 }] } },
                        { "para_type": 1, "text": { "nodes": [{ "word": { "words": "第二段。" } }] } }
                    ] } },
                    { "module_type": "MODULE_TYPE_COLLECTION", "module_collection": { "name": "静夜思" } },
                    { "module_type": "MODULE_TYPE_STAT", "module_stat": { "like": { "count": 32904 }, "comment": { "count": 14034 }, "favorite": { "count": 17567 }, "coin": { "count": 2688 }, "forward": { "count": 176 } } },
                    { "module_type": "MODULE_TYPE_COPYRIGHT", "module_copyright": { "right_text": "cv1" } },
                    { "module_type": "MODULE_TYPE_BOTTOM", "module_bottom": { "share_info": { "summary": "天空像是倾倒出的墨水，黑得静谧而深邃。" } } }
                ]
            }
        })
    }

    #[test]
    fn initial_state_brace_matches_semicolons_and_refuses_garbage() {
        let html = format!(
            "<html><script>window.__INITIAL_STATE__={};(function(){{var x=\"a;b\"}})()</script></html>",
            serde_json::to_string(&article_state()).unwrap()
        );
        let parsed = initial_state_of(&html).unwrap();
        assert_eq!(parsed["id"], json!(1));
        assert_eq!(parsed["detail"]["modules"].as_array().unwrap().len(), 8);
        assert!(initial_state_of("<html>nothing</html>").unwrap_err().to_string().contains("no __INITIAL_STATE__"));
        assert!(initial_state_of("window.__INITIAL_STATE__={\"a\":1").unwrap_err().to_string().contains("truncated"));
    }

    #[test]
    fn render_content_keeps_text_headings_images_and_blocks() {
        let content = json!({ "module_content": { "paragraphs": [
            { "heading": { "text": "小标题" } },
            { "para_type": 1, "text": { "nodes": [{ "word": { "words": "正文一" } }, { "word": { "words": "续" } }] } },
            { "para_type": 2, "pic": { "pics": [{ "url": "https://x/1.jpg" }, { "url": "https://x/2.png" }] } },
            { "blockquote": { "text": { "nodes": [{ "word": { "words": "引用" } }] } } },
            { "code": { "text": "let a = 1" } },
            { "line": true },
            { "list": { "items": [{ "text": { "nodes": [{ "word": { "words": "项一" } }] } }] } }
        ] } });
        let (text, images) = render_content(Some(&content));
        assert!(text.contains("## 小标题"));
        assert!(text.contains("正文一续"));
        assert!(text.contains("> 引用"));
        assert!(text.contains("```\nlet a = 1\n```"));
        assert!(text.contains("---"));
        assert!(text.contains("- 项一"));
        let urls: Vec<&str> = images.iter().map(|image| image.url.as_str()).collect();
        assert_eq!(urls, vec!["https://x/1.jpg", "https://x/2.png"]);
    }

    #[test]
    fn project_article_matches_the_page_fixture() {
        let (metadata, images) = project_article(&article_state(), "https://www.bilibili.com/read/cv1/", "article", "").unwrap();
        assert_eq!(metadata["title"], json!("未知的光"));
        assert_eq!(metadata["author"], json!("健行见远渐忘"));
        assert_eq!(metadata["author_id"], json!("91221505"));
        assert_eq!(metadata["cvid"], json!("1"));
        assert_eq!(metadata["id"], json!("1"));
        assert_eq!(metadata["created_at"], json!(1507815144));
        assert_eq!(metadata["like_count"], json!(32904));
        assert_eq!(metadata["reply_count"], json!(14034));
        assert_eq!(metadata["collection"], json!("静夜思"));
        assert_eq!(metadata["description"], json!("天空像是倾倒出的墨水，黑得静谧而深邃。"));
        let text = metadata["text"].as_str().unwrap();
        assert!(text.contains("天空像是倾倒出的墨水。"));
        assert!(text.contains("第二段。"));
        assert_eq!(images[0].url, "https://i0.hdslb.com/top.jpg");
        assert_eq!(metadata["image_count"], json!(2));
        assert_eq!(metadata["word_count"], json!(text.encode_utf16().count()));
    }

    #[test]
    fn cvid_exact_id_and_opus_kind() {
        let mut state = article_state();
        state["id"] = json!(38554821905721204u64);
        assert_eq!(cvid_of(&state, "https://www.bilibili.com/read/mobile?id=1"), "1");
        assert_eq!(cvid_of(&json!({ "detail": { "modules": [] } }), "https://www.bilibili.com/read/"), "");
        let html = "window.__INITIAL_STATE__={\"id\":38554821905721204,\"detail\":{\"modules\":[]}};";
        assert_eq!(exact_id_of(html), "38554821905721204");
        let (metadata, _) = project_article(&state, "https://www.bilibili.com/read/cv1/", "article", &exact_id_of(html)).unwrap();
        assert_eq!(metadata["opus_id"], json!("38554821905721204"));
        let (metadata, _) = project_article(&article_state(), "https://www.bilibili.com/opus/1", "post", "").unwrap();
        assert_eq!(metadata["opus_id"], json!("1"));
        assert!(metadata.get("cvid").is_none());
        assert!(project_article(&json!({ "id": 1 }), "https://x", "article", "").unwrap_err().to_string().contains("no detail.modules"));
    }
}

#[cfg(test)]
mod extraction_tests {
    use super::*;
    use extractor_core::extract::FetchResponse;
    use std::cell::Cell;
    use std::fs;
    use std::path::PathBuf;

    struct FakeCtx {
        dir: PathBuf,
        html: String,
        remaining: Cell<u64>,
    }

    impl ExtractContext for FakeCtx {
        fn out_dir(&self) -> &std::path::Path { &self.dir }
        fn remaining_ms(&self) -> u64 { self.remaining.get() }
        fn fetch(&self, _url: &str, _headers: &[(&str, &str)]) -> Result<FetchResponse> {
            Ok(FetchResponse { status: 200, content_type: "text/html".to_string(), body: self.html.as_bytes().to_vec() })
        }
        fn download(&self, _url: &str, _headers: &[(&str, &str)], path: &std::path::Path) -> Result<u64> {
            fs::write(path, b"image-bytes").map_err(|error| Error::io(error.to_string()))?;
            Ok(11)
        }
        fn write_file(&self, path: &std::path::Path, bytes: &[u8]) -> Result<()> {
            fs::write(path, bytes).map_err(|error| Error::io(error.to_string()))
        }
    }

    #[test]
    fn article_extraction_writes_markdown_images_and_sidecar() {
        let dir = std::env::temp_dir().join(format!("bili-content-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let html = format!(
            "window.__INITIAL_STATE__={};",
            serde_json::to_string(&article_state()).unwrap()
        );
        let ctx = FakeCtx { dir: dir.clone(), html, remaining: Cell::new(60_000) };
        let input = ExtractInput {
            url: "https://www.bilibili.com/read/cv1/".to_string(),
            id: String::new(),
            options: json!({}),
        };
        let result = ArticleExtractor.extract(&input, &ctx).unwrap();
        assert_eq!(result.kind, ContentKind::Article);
        assert_eq!(result.source.id.as_deref(), Some("1"));
        let roles: Vec<&str> = result.files.iter().map(|f| f.role.as_str()).collect();
        assert_eq!(roles, vec!["text", "metadata"]);
        assert!(result.files.iter().all(|file| std::path::Path::new(&file.path).exists()));
        let markdown = fs::read_to_string(&result.files[0].path).unwrap();
        assert!(markdown.starts_with("# 未知的光\n\n"));
        assert!(markdown.contains("天空像是倾倒出的墨水。"));
        let sidecar: Value = serde_json::from_slice(&fs::read(&result.files[1].path).unwrap()).unwrap();
        assert_eq!(sidecar["kind"], json!("article"));
        assert_eq!(sidecar["metadata"]["cvid"], json!("1"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn article_state() -> Value {
        json!({
            "id": 1,
            "detail": { "modules": [
                { "module_type": "MODULE_TYPE_TITLE", "module_title": { "text": "未知的光" } },
                { "module_type": "MODULE_TYPE_CONTENT", "module_content": { "paragraphs": [
                    { "text": { "nodes": [{ "word": { "words": "天空像是倾倒出的墨水。" } }] } }
                ] } },
                { "module_type": "MODULE_TYPE_COPYRIGHT", "module_copyright": { "right_text": "cv1" } }
            ] }
        })
    }
}
