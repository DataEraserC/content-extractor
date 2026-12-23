//! Native implementations for the generic content extractors.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use extractor_core::content::{ContentKind, CredentialUse, ExtractorInfo};
use extractor_core::error::{Error, Result};
use extractor_core::extract::{
    out_path, ContentExtractor, ExtractContext, ExtractFile, ExtractInput, ExtractResult,
    ExtractSource,
};
use extractor_core::util::host_of;
use extractor_core::ytdlp::YtdlpExtractor;

const UA: &str = "Mozilla/5.0";

/// The descriptors for the two generic extractors.
#[must_use]
pub fn descriptors() -> Vec<ExtractorInfo> {
    vec![
        ExtractorInfo::new(
            "generic.file",
            "generic",
            "直链文件",
            ContentKind::File,
            vec!["http"],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec!["content_type", "bytes"]),
        ExtractorInfo::new(
            "generic.ytdlp",
            "generic",
            "yt-dlp（任意站点视频/音频）",
            ContentKind::Video,
            vec!["http"],
            CredentialUse::Enhances,
        )
        .with_metadata_keys(vec!["extractor_key", "formats", "subtitles"]),
    ]
}

/// Native implementations for the descriptors above.
#[must_use]
pub fn implementations() -> Vec<Arc<dyn ContentExtractor>> {
    let descriptors = descriptors();
    vec![
        Arc::new(FileExtractor),
        Arc::new(YtdlpExtractor::new(descriptors[1].clone())),
    ]
}

fn type_ext(content_type: &str) -> &'static str {
    match content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "video/mp4" => ".mp4",
        "video/webm" => ".webm",
        "audio/mpeg" => ".mp3",
        "audio/mp4" => ".m4a",
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "application/zip" => ".zip",
        "application/pdf" => ".pdf",
        "application/octet-stream" => ".bin",
        _ => ".bin",
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(value) = u8::from_str_radix(hex, 16) {
                    out.push(value);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Build a safe file name from a URL and content type, matching the JS shape.
#[must_use]
pub fn file_name_for(url: &str, content_type: &str) -> String {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let without = rest.split(['?', '#']).next().unwrap_or("");
    let path = without.split_once('/').map(|(_, path)| path).unwrap_or("");
    let raw = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .last()
        .unwrap_or("");
    let decoded = percent_decode(raw);
    let mut name: String = decoded
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | '(' | ')' | '[' | ']' | ' ') {
                ch
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    if name.is_empty() || name == "." || name == ".." {
        name = "download".to_string();
    }
    let has_ext = name.rsplit_once('.').is_some_and(|(_, ext)| !ext.is_empty());
    if !has_ext {
        let normalized = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        name.push_str(type_ext(&normalized));
    }
    name
}

struct FileExtractor;

impl ContentExtractor for FileExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[0].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        let url = input.url.trim();
        if !url.to_ascii_lowercase().starts_with("http://")
            && !url.to_ascii_lowercase().starts_with("https://")
        {
            return Err(Error::channel("generic.file needs an http(s) URL"));
        }
        if host_of(url).is_none() {
            return Err(Error::channel(format!("invalid URL: {url}")));
        }
        let cookie = ctx.cookie_header(url);
        let mut headers: Vec<(&str, &str)> = vec![("user-agent", UA)];
        if !cookie.is_empty() {
            headers.push(("cookie", cookie.as_str()));
        }
        let response = ctx
            .fetch(url, &headers)
            .map_err(|error| Error::http(format!("file download failed ({url}): {error}")))?;
        if !response.ok() {
            return Err(Error::http(format!(
                "file download failed ({}): HTTP {}",
                url.chars().take(120).collect::<String>(),
                response.status
            )));
        }
        let content_type = response.content_type;
        let name = file_name_for(url, &content_type);
        let path = out_path(ctx, &name);
        let bytes = response.body;
        let byte_count = bytes.len() as u64;
        ctx.write_file(&path, &bytes)?;
        let kind = if content_type.starts_with("image/") {
            ContentKind::Gallery
        } else if content_type.starts_with("audio/") {
            ContentKind::Audio
        } else if content_type.starts_with("video/") {
            ContentKind::Video
        } else {
            ContentKind::File
        };
        // The JS contract labels image/audio/video contents with those exact
        // strings, not the gallery enum variant.
        let kind_name = if content_type.starts_with("image/") {
            "image"
        } else if content_type.starts_with("audio/") {
            "audio"
        } else if content_type.starts_with("video/") {
            "video"
        } else {
            "file"
        };
        let mut metadata = Map::new();
        metadata.insert("url".to_string(), Value::String(url.to_string()));
        metadata.insert("title".to_string(), Value::String(name));
        if !content_type.is_empty() {
            metadata.insert("content_type".to_string(), Value::String(content_type));
        }
        metadata.insert("bytes".to_string(), Value::from(byte_count));
        let files = vec![ExtractFile {
            path: path.display().to_string(),
            role: "file".to_string(),
            bytes: Some(byte_count),
        }];
        let source = ExtractSource {
            extractor: "generic.file".to_string(),
            platform: "generic".to_string(),
            url: Some(url.to_string()),
            id: None,
        };
        let result_kind = if kind == ContentKind::Gallery {
            ContentKind::Other(kind_name.to_string())
        } else {
            kind
        };
        Ok(ExtractResult::new(result_kind, source, files, metadata).with_extra(json!({})))
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_keep_segments_and_fall_back_to_type() {
        assert_eq!(file_name_for("https://x.test/a/b%20c.png?sig=1", "image/png"), "b c.png");
        assert_eq!(file_name_for("https://x.test/download", "application/zip"), "download.zip");
        assert_eq!(file_name_for("https://x.test/", "text/html"), "download.bin");
        assert_eq!(file_name_for("https://x.test/..", ""), "download.bin");
        assert_eq!(file_name_for("https://x.test/a/b/c/d.mp4", ""), "d.mp4");
    }
}

#[cfg(test)]
mod extraction_tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::path::PathBuf;

    struct FakeCtx { dir: PathBuf, remaining: Cell<u64> }
    impl ExtractContext for FakeCtx {
        fn out_dir(&self) -> &std::path::Path { &self.dir }
        fn remaining_ms(&self) -> u64 { self.remaining.get() }
        fn fetch(&self, _url: &str, _headers: &[(&str, &str)]) -> Result<extractor_core::extract::FetchResponse> {
            Ok(extractor_core::extract::FetchResponse { status: 200, content_type: "image/png".to_string(), body: b"png".to_vec() })
        }
        fn download(&self, _url: &str, _headers: &[(&str, &str)], _path: &std::path::Path) -> Result<u64> { Ok(0) }
        fn write_file(&self, path: &std::path::Path, bytes: &[u8]) -> Result<()> {
            fs::write(path, bytes).map_err(|error| Error::io(error.to_string()))
        }
    }

    #[test]
    fn direct_file_extraction_writes_the_body() {
        let dir = std::env::temp_dir().join(format!("generic-content-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = FakeCtx { dir: dir.clone(), remaining: Cell::new(60_000) };
        let input = ExtractInput { url: "https://x.test/a/pic.png?sig=1".to_string(), id: String::new(), options: json!({}) };
        let result = FileExtractor.extract(&input, &ctx).unwrap();
        assert_eq!(result.kind.as_str(), "image");
        assert_eq!(result.metadata["title"], json!("pic.png"));
        assert_eq!(result.metadata["bytes"], json!(3));
        assert_eq!(result.files.len(), 1);
        assert_eq!(fs::read(&result.files[0].path).unwrap(), b"png");
        let _ = fs::remove_dir_all(&dir);
    }
}
