//! Native content extractors for 完美世界电竞 community posts.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use extractor_core::content::{ContentKind, CredentialUse, ExtractorInfo};
use extractor_core::error::{Error, Result};
use extractor_core::extract::{
    out_path, ContentExtractor, ExtractContext, ExtractFile, ExtractInput, ExtractResult,
    ExtractSource,
};
use extractor_core::util::host_of;

/// The public post API the SPA calls.
pub const POST_API: &str = "https://appengine.wmpvp.com/steamcn/community/post/getPostById";
const CDN_REFERER: &str = "https://news.wmpvp.com/";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

/// Both descriptors, in picker order.
#[must_use]
pub fn descriptors() -> Vec<ExtractorInfo> {
    vec![
        ExtractorInfo::new(
            "wmpvp.video",
            "wmpvp",
            "完美世界电竞社区视频",
            ContentKind::Video,
            vec!["news.wmpvp.com/community-", "id="],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec![
            "vid", "steam_id", "play_formats", "read_count", "like_count",
            "reply_count", "tags", "width", "height",
        ]),
        ExtractorInfo::new(
            "wmpvp.note",
            "wmpvp",
            "完美世界电竞社区图文",
            ContentKind::Post,
            vec!["news.wmpvp.com/community-", "id="],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec![
            "text", "images", "image_count", "read_count", "like_count", "tags",
        ]),
    ]
}

/// Native implementations for both descriptors.
#[must_use]
pub fn implementations() -> Vec<Arc<dyn ContentExtractor>> {
    vec![Arc::new(VideoExtractor), Arc::new(NoteExtractor)]
}

fn post_id_of(input: &ExtractInput) -> Option<String> {
    let url = input.url.trim();
    if let Some(host) = host_of(url) {
        if host == "news.wmpvp.com" || host.ends_with(".news.wmpvp.com") {
            for marker in ["?id=", "&id="] {
                if let Some(at) = url.find(marker) {
                    let digits: String = url[at + marker.len()..]
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect();
                    if !digits.is_empty() {
                        return Some(digits);
                    }
                }
            }
        }
    }
    let id = input.id.trim();
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
        Some(id.to_string())
    } else {
        None
    }
}

fn json_number(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(0.0),
        Some(Value::Bool(flag)) => {
            if *flag { 1.0 } else { 0.0 }
        }
        _ => 0.0,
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
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Pick the best play format: highest pixel area, ties broken by byte size.
#[must_use]
pub fn best_format(list: Option<&Vec<Value>>) -> Option<Value> {
    let mut best: Option<&Value> = None;
    let Some(list) = list else { return None };
    for entry in list {
        if !truthy(entry.get("playURL"))
            || entry.get("status").and_then(Value::as_str) == Some("Deleted")
        {
            continue;
        }
        let Some(current) = best else {
            best = Some(entry);
            continue;
        };
        let area = json_number(entry.get("width")) * json_number(entry.get("height"));
        let current_area =
            json_number(current.get("width")) * json_number(current.get("height"));
        let better = if (area - current_area).abs() > f64::EPSILON {
            area > current_area
        } else {
            json_number(entry.get("size")) > json_number(current.get("size"))
        };
        if better {
            best = Some(entry);
        }
    }
    best.cloned()
}

/// Project the API's post object onto the open metadata map.
#[must_use]
pub fn project_post(post: &Value) -> Map<String, Value> {
    let user = post.get("communityUserItem").unwrap_or(&Value::Null);
    let base = post
        .get("videoInfo")
        .and_then(|video| video.get("videoBase"))
        .unwrap_or(&Value::Null);
    let mut metadata = Map::new();
    put(&mut metadata, "title", post.get("title").cloned());
    put(&mut metadata, "author", user.get("nickname").cloned());
    put(
        &mut metadata,
        "author_id",
        value_to_string(post.get("userId")).map(Value::String),
    );
    put(
        &mut metadata,
        "id",
        value_to_string(post.get("id")).map(Value::String),
    );
    put(&mut metadata, "url", post.get("postUrl").cloned());
    put(
        &mut metadata,
        "description",
        post.get("content")
            .filter(|value| !value.is_null())
            .or_else(|| post.get("summary"))
            .cloned(),
    );
    put(&mut metadata, "thumbnail", base.get("coverURL").cloned());
    put(
        &mut metadata,
        "duration",
        base.get("duration")
            .filter(|value| !value.is_null())
            .map(|value| Value::from(json_number(Some(value)))),
    );
    put(
        &mut metadata,
        "created_at",
        post.get("gmtCreate")
            .filter(|value| !value.is_null())
            .map(|value| Value::from((json_number(Some(value)) / 1000.0).floor() as i64)),
    );
    put(&mut metadata, "vid", post.get("vid").cloned());
    put(&mut metadata, "steam_id", post.get("steamId").cloned());
    put(&mut metadata, "read_count", post.get("readTotalCount").cloned());
    put(&mut metadata, "like_count", post.get("likeCountTotal").cloned());
    put(&mut metadata, "reply_count", post.get("replyCount").cloned());
    let tags: Vec<Value> = post
        .get("postTagDTOList")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|tag| tag.get("name").and_then(Value::as_str))
                .filter(|name| !name.is_empty())
                .map(|name| Value::String(name.to_string()))
                .collect()
        })
        .unwrap_or_default();
    metadata.insert("tags".to_string(), Value::Array(tags));
    put(&mut metadata, "author_avatar", user.get("avatar").cloned());
    let formats: Vec<Value> = post
        .get("videoInfo")
        .and_then(|video| video.get("playInfoList"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|entry| {
                    let mut format = Map::new();
                    for key in ["definition", "width", "height", "size", "format"] {
                        if let Some(value) = entry.get(key).filter(|value| !value.is_null()) {
                            format.insert(key.to_string(), value.clone());
                        }
                    }
                    if let Some(value) = entry.get("playURL").filter(|value| !value.is_null()) {
                        format.insert("url".to_string(), value.clone());
                    }
                    Value::Object(format)
                })
                .collect()
        })
        .unwrap_or_default();
    if !formats.is_empty() {
        metadata.insert("play_formats".to_string(), Value::Array(formats));
    }
    metadata
}

struct FetchedPost {
    id: String,
    post: Value,
    metadata: Map<String, Value>,
}

fn fetch_post(
    input: &ExtractInput,
    ctx: &dyn ExtractContext,
) -> Result<FetchedPost> {
    let id = post_id_of(input).ok_or_else(|| {
        Error::channel("a 完美世界电竞 post needs a community-detail URL with ?id=… or a numeric id")
    })?;
    let url = format!("{POST_API}?postId={id}&token=");
    let headers: Vec<(&str, &str)> = vec![
        ("user-agent", UA),
        ("x-requested-with", "XMLHttpRequest"),
        ("platform", "h5_web"),
    ];
    let response = ctx
        .fetch(&url, &headers)
        .map_err(|error| Error::http(format!("完美世界电竞 post API failed (postId={id}): {error}")))?;
    if !response.ok() {
        return Err(Error::http(format!(
            "完美世界电竞 post API failed (postId={id}): HTTP {}",
            response.status
        )));
    }
    let body = response
        .json()
        .map_err(|error| Error::http(format!("完美世界电竞 post API failed (postId={id}): {error}")))?;
    let code = body.get("code").and_then(Value::as_i64);
    let post = body
        .get("result")
        .and_then(|result| result.get("post"))
        .filter(|post| !post.is_null());
    if code != Some(1) || post.is_none() {
        let detail = body
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("code {}", code.unwrap_or(0)));
        return Err(Error::http(format!(
            "完美世界电竞 post API returned no post (postId={id}): {detail}"
        )));
    }
    let post = post.unwrap().clone();
    let mut metadata = project_post(&post);
    if !truthy(metadata.get("url")) {
        metadata.insert(
            "url".to_string(),
            Value::String(format!("https://news.wmpvp.com/community-detail.html?id={id}")),
        );
    }
    Ok(FetchedPost { id, post, metadata })
}

fn download_with_referer(
    url: &str,
    path: &std::path::Path,
    ctx: &dyn ExtractContext,
) -> Result<u64> {
    let cookie = ctx.cookie_header(url);
    let mut headers: Vec<(&str, &str)> = vec![
        ("user-agent", UA),
        ("referer", CDN_REFERER),
    ];
    if !cookie.is_empty() {
        headers.push(("cookie", cookie.as_str()));
    }
    ctx.download(url, &headers, path)
}

fn finish(
    kind: &str,
    extractor: &str,
    fetched: FetchedPost,
    ctx: &dyn ExtractContext,
    files: &mut Vec<ExtractFile>,
) -> Result<ExtractResult> {
    let meta_path = out_path(ctx, &format!("wmpvp-{}.meta.json", fetched.id));
    let payload = json!({
        "kind": kind,
        "source": {
            "extractor": extractor,
            "id": fetched.id,
            "url": fetched.metadata.get("url"),
        },
        "metadata": fetched.metadata,
        "extra": { "post": fetched.post },
    });
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|error| Error::other(format!("cannot encode metadata sidecar: {error}")))?;
    ctx.write_file(&meta_path, &bytes)?;
    files.push(ExtractFile {
        path: meta_path.display().to_string(),
        role: "metadata".to_string(),
        bytes: None,
    });
    let result_kind = if kind == "video" {
        ContentKind::Video
    } else {
        ContentKind::Post
    };
    let source = ExtractSource {
        extractor: extractor.to_string(),
        platform: "wmpvp".to_string(),
        id: Some(fetched.id),
        url: fetched
            .metadata
            .get("url")
            .and_then(Value::as_str)
            .map(ToString::to_string),
    };
    Ok(
        ExtractResult::new(result_kind, source, files.clone(), fetched.metadata)
            .with_extra(json!({ "post": fetched.post })),
    )
}

struct VideoExtractor;

impl ContentExtractor for VideoExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[0].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        let fetched = fetch_post(input, ctx)?;
        let play_list = fetched
            .post
            .get("videoInfo")
            .and_then(|video| video.get("playInfoList"))
            .and_then(Value::as_array);
        let format = best_format(play_list).ok_or_else(|| {
            Error::http(format!(
                "完美世界电竞 post {} has no playable video format — it is probably an image/text post; use extractor \"wmpvp.note\" instead",
                fetched.id
            ))
        })?;
        if ctx.remaining_ms() == 0 {
            return Err(Error::other(
                "完美世界电竞 post fetched but no time left to download the video",
            ));
        }
        let ext: String = format
            .get("format")
            .and_then(Value::as_str)
            .map(|value| value.chars().filter(char::is_ascii_alphanumeric).collect())
            .filter(|value: &String| !value.is_empty())
            .unwrap_or_else(|| "mp4".to_string());
        let video_url = format
            .get("playURL")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::http("play format has no URL"))?;
        let video_path = out_path(ctx, &format!("wmpvp-{}.{ext}", fetched.id));
        let bytes = download_with_referer(video_url, &video_path, ctx)?;
        let mut files = vec![ExtractFile {
            path: video_path.display().to_string(),
            role: "media".to_string(),
            bytes: Some(bytes),
        }];
        let mut fetched = fetched;
        if let Some(width) = format.get("width").filter(|value| !value.is_null()) {
            fetched.metadata.insert("width".to_string(), width.clone());
        }
        if let Some(height) = format.get("height").filter(|value| !value.is_null()) {
            fetched.metadata.insert("height".to_string(), height.clone());
        }
        finish("video", "wmpvp.video", fetched, ctx, &mut files)
    }
}

struct NoteExtractor;

impl ContentExtractor for NoteExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[1].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        let mut fetched = fetch_post(input, ctx)?;
        let play_list = fetched
            .post
            .get("videoInfo")
            .and_then(|video| video.get("playInfoList"))
            .and_then(Value::as_array);
        if best_format(play_list).is_some() {
            return Err(Error::http(format!(
                "完美世界电竞 post {} is a video post, not an image/text note; use extractor \"wmpvp.video\" instead",
                fetched.id
            )));
        }
        let mut files = Vec::new();
        let images = fetched
            .post
            .get("imageList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut index = 0;
        for image in &images {
            let image_url = if let Some(url) = image.as_str() {
                Some(url.to_string())
            } else {
                image
                    .get("url")
                    .and_then(Value::as_str)
                    .or_else(|| image.get("imageUrl").and_then(Value::as_str))
                    .map(ToString::to_string)
            };
            let Some(image_url) = image_url else { continue };
            if ctx.remaining_ms() == 0 {
                break;
            }
            index += 1;
            let image_path = out_path(ctx, &format!("wmpvp-{}-img{index}.jpg", fetched.id));
            if let Ok(bytes) = download_with_referer(&image_url, &image_path, ctx) {
                files.push(ExtractFile {
                    path: image_path.display().to_string(),
                    role: "image".to_string(),
                    bytes: Some(bytes),
                });
            }
        }
        fetched
            .metadata
            .insert("image_count".to_string(), Value::from(images.len()));
        let mapped: Vec<Value> = images
            .iter()
            .filter_map(|image| {
                if let Some(url) = image.as_str() {
                    Some(url.to_string())
                } else {
                    image
                        .get("url")
                        .and_then(Value::as_str)
                        .or_else(|| image.get("imageUrl").and_then(Value::as_str))
                        .map(ToString::to_string)
                }
            })
            .filter(|url| !url.is_empty())
            .map(Value::String)
            .collect();
        fetched.metadata.insert("images".to_string(), Value::Array(mapped));
        if let Some(content) = fetched
            .post
            .get("content")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            fetched
                .metadata
                .insert("text".to_string(), Value::String(content.to_string()));
        }
        finish("post", "wmpvp.note", fetched, ctx, &mut files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(url: &str, id: &str) -> ExtractInput {
        ExtractInput { url: url.to_string(), id: id.to_string(), options: json!({}) }
    }

    #[test]
    fn post_id_and_format_selection() {
        assert_eq!(post_id_of(&input("https://news.wmpvp.com/community-detail.html?id=392049040", "")).as_deref(), Some("392049040"));
        assert_eq!(post_id_of(&input("https://news.wmpvp.com/community-pcDetail.html?id=123&x=1", "")).as_deref(), Some("123"));
        assert_eq!(post_id_of(&input("", "392049040")).as_deref(), Some("392049040"));
        assert_eq!(post_id_of(&input("https://evil.com/community-detail.html?id=1", "")), None);
        assert_eq!(post_id_of(&input("https://news.wmpvp.com/other.html", "")), None);
        assert_eq!(post_id_of(&input("", "")), None);
        let list = vec![
            json!({ "playURL": "u1", "width": 640, "height": 360, "size": 10, "status": "Normal" }),
            json!({ "playURL": "u2", "width": 1280, "height": 720, "size": 20, "status": "Normal" }),
            json!({ "playURL": "u3", "width": 1280, "height": 720, "size": 30, "status": "Normal" }),
            json!({ "playURL": "u4", "width": 1920, "height": 1080, "size": 5, "status": "Deleted" }),
        ];
        assert_eq!(best_format(Some(&list)).unwrap()["playURL"], json!("u3"));
        assert!(best_format(Some(&vec![])).is_none());
        assert!(best_format(None).is_none());
    }

    #[test]
    fn project_post_matches_fixture() {
        let post = json!({
            "id": 392049040, "userId": 78780121, "steamId": "76561198440121747",
            "title": "来自Le_Noir的击杀集锦视频", "content": null, "summary": "来自Le_Noir的击杀集锦视频",
            "vid": "c0d3baefdacf71f1803ee7f6d4480102",
            "videoInfo": {
                "videoBase": { "coverURL": "https://highlights.wmpvp.com/image/x.jpg", "duration": "148.154" },
                "playInfoList": [{ "width": 1280, "height": 720, "size": 74773664, "playURL": "https://highlights.wmpvp.com/sv/x.mp4", "definition": "OD", "format": "mp4", "status": "Normal" }]
            },
            "readTotalCount": 14, "likeCountTotal": 0, "replyCount": 0,
            "gmtCreate": 1794072215000u64,
            "postUrl": "https://news.wmpvp.com/community-detail.html?id=392049040",
            "communityUserItem": { "nickname": "Le_Noir", "avatar": "https://cdn.wmpvp.com/a.jpg" },
            "postTagDTOList": [{ "name": "CSGO" }, { "name": "美女主播（DOTA2）" }]
        });
        let metadata = project_post(&post);
        assert_eq!(metadata["title"], json!("来自Le_Noir的击杀集锦视频"));
        assert_eq!(metadata["author"], json!("Le_Noir"));
        assert_eq!(metadata["author_id"], json!("78780121"));
        assert_eq!(metadata["id"], json!("392049040"));
        assert_eq!(metadata["description"], json!("来自Le_Noir的击杀集锦视频"));
        assert_eq!(metadata["duration"], json!(148.154));
        assert_eq!(metadata["created_at"], json!(1794072215));
        assert_eq!(metadata["thumbnail"], json!("https://highlights.wmpvp.com/image/x.jpg"));
        assert_eq!(metadata["tags"], json!(["CSGO", "美女主播（DOTA2）"]));
        assert_eq!(metadata["read_count"], json!(14));
        assert_eq!(metadata["play_formats"][0]["url"], json!("https://highlights.wmpvp.com/sv/x.mp4"));
    }
}
