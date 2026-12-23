//! Shared yt-dlp-backed content extraction protocol.
//!
//! yt-dlp is the existing engine for arbitrary sites; these helpers only build
//! argv, invoke the host effect seam and project the JSON result. No filesystem,
//! process or clock API is touched here — [`ExtractContext`] owns all effects.

use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::content::ContentKind;
use crate::error::{Error, Result};
use crate::extract::{
    ContentExtractor, ExtractContext, ExtractFile, ExtractInput, ExtractResult, ExtractSource,
    ToolOutput,
};

/// Default yt-dlp format selector used by the video extractors.
pub const DEFAULT_FORMAT: &str = "bv*+ba/b";
const MAX_STDERR_TAIL: usize = 800;

fn stderr_tail(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let units: Vec<u16> = trimmed.encode_utf16().collect();
    if units.len() <= MAX_STDERR_TAIL {
        return trimmed.to_string();
    }
    let start = units.len() - MAX_STDERR_TAIL;
    format!("…{}", String::from_utf16_lossy(&units[start..]))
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

fn non_null<'a>(object: &'a Value, key: &str) -> Option<&'a Value> {
    object.get(key).filter(|value| !value.is_null())
}

/// Project yt-dlp's info JSON onto the open metadata map.
#[must_use]
pub fn project_info(info: &Value) -> (Map<String, Value>, Value) {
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

/// Run a metadata-only yt-dlp probe and parse its final JSON line.
pub fn probe_info(
    ctx: &dyn ExtractContext,
    url: &str,
    binary: &str,
    timeout_ms: u64,
    cookie_file: Option<&Path>,
) -> Result<(Map<String, Value>, Value)> {
    let mut args: Vec<String> = vec![
        "--no-progress".to_string(),
        "--skip-download".to_string(),
        "--dump-single-json".to_string(),
        "--no-playlist".to_string(),
    ];
    if let Some(path) = cookie_file {
        args.push("--cookies".to_string());
        args.push(path.display().to_string());
    }
    args.push("--".to_string());
    args.push(url.to_string());
    let timeout_ms = timeout_ms.clamp(5_000, 60_000);
    let result = ctx
        .run_tool_with_timeout(binary, &args, timeout_ms)
        .map_err(|error| Error::http(format!("yt-dlp metadata probe failed: {error}")))?;
    if result.timed_out {
        return Err(Error::other(format!(
            "yt-dlp metadata probe timed out after {}s",
            (timeout_ms + 500) / 1000
        )));
    }
    let json_line = result
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rfind(|line| line.starts_with('{'));
    let Some(json_line) = json_line else {
        let detail = stderr_tail(&result.stderr);
        let detail = if detail.is_empty() {
            let fallback = stderr_tail(&result.stdout);
            if fallback.is_empty() { "(empty)".to_string() } else { fallback }
        } else {
            detail
        };
        return Err(Error::http(format!(
            "yt-dlp metadata probe produced no JSON: {detail}"
        )));
    };
    let info: Value = serde_json::from_str(json_line).map_err(|error| {
        Error::http(format!("yt-dlp metadata probe returned invalid JSON: {error}"))
    })?;
    if result.code != 0 && !info.get("id").is_some_and(truthy) {
        let detail = stderr_tail(&result.stderr);
        let detail = if detail.is_empty() { "no output".to_string() } else { detail };
        return Err(Error::http(format!(
            "yt-dlp metadata probe exited {}: {detail}",
            result.code
        )));
    }
    Ok(project_info(&info))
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

/// Download media with yt-dlp and return the confined output path.
pub fn fetch_media(
    ctx: &dyn ExtractContext,
    url: &str,
    format: &str,
    binary: &str,
    timeout_ms: u64,
    cookie_file: Option<&Path>,
) -> Result<PathBuf> {
    if timeout_ms == 0 {
        return Err(Error::other("yt-dlp ran out of time after the metadata probe"));
    }
    let template = ctx.out_dir().join("%(title).80s [%(id)s].%(ext)s");
    let mut args: Vec<String> = vec![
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
    ];
    if let Some(path) = cookie_file {
        args.push("--cookies".to_string());
        args.push(path.display().to_string());
    }
    args.push("--".to_string());
    args.push(url.to_string());
    let fetched: ToolOutput = ctx
        .run_tool_with_timeout(binary, &args, timeout_ms)
        .map_err(|error| Error::http(format!("yt-dlp download failed: {error}")))?;
    if fetched.timed_out {
        return Err(Error::other(format!(
            "yt-dlp timed out after {}s",
            (timeout_ms + 500) / 1000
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
    Ok(media_path)
}

/// True when `path` is absolute, under `out_dir` and has no `..` component.
#[must_use]
pub fn confined_path(out_dir: &Path, path: &Path) -> bool {
    path.is_absolute()
        && path.starts_with(out_dir)
        && !path.components().any(|component| matches!(component, Component::ParentDir))
}

/// Write a JSON sidecar and push it onto `files`.
pub fn write_meta_sidecar(
    ctx: &dyn ExtractContext,
    path: &Path,
    payload: &Value,
    files: &mut Vec<ExtractFile>,
) -> Result<u64> {
    let bytes = serde_json::to_vec_pretty(payload)
        .map_err(|error| Error::other(format!("cannot encode metadata sidecar: {error}")))?;
    let length = bytes.len() as u64;
    ctx.write_file(path, &bytes)?;
    files.push(ExtractFile {
        path: path.display().to_string(),
        role: "metadata".to_string(),
        bytes: None,
    });
    Ok(length)
}

/// Full yt-dlp video extraction used by the simple video platforms.
pub fn extract_video(
    input: &ExtractInput,
    ctx: &dyn ExtractContext,
    extractor: &str,
    platform: &str,
    kind: ContentKind,
) -> Result<ExtractResult> {
    let url = input.url.trim();
    if url.is_empty() {
        return Err(Error::channel(format!("{extractor} needs a URL")));
    }
    let binary = input
        .option_str("binary")
        .filter(|value| !value.is_empty())
        .unwrap_or("yt-dlp");
    let format = input
        .option_str("format")
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_FORMAT);
    let cookie_file = ctx.cookie_file()?;
    let result = (|| -> Result<ExtractResult> {
        let probe_timeout = ctx.remaining_ms().clamp(5_000, 60_000);
        let (generic_metadata, extra) =
            probe_info(ctx, url, binary, probe_timeout, cookie_file.as_deref())?;
        let fetch_timeout = ctx.remaining_ms();
        let media_path = fetch_media(
            ctx,
            url,
            format,
            binary,
            fetch_timeout,
            cookie_file.as_deref(),
        )?;
        let path = media_path.display().to_string();
        let mut metadata = generic_metadata;
        let id = metadata
            .get("id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        metadata.insert("video_url".to_string(), Value::String(url.to_string()));
        let mut files = vec![ExtractFile {
            path: path.clone(),
            role: "media".to_string(),
            bytes: None,
        }];
        let sidecar = PathBuf::from(format!("{path}.meta.json"));
        let payload = json!({
            "kind": kind.as_str(),
            "source": { "extractor": extractor, "url": url, "id": id },
            "metadata": metadata,
        });
        write_meta_sidecar(ctx, &sidecar, &payload, &mut files)?;
        let source = ExtractSource {
            extractor: extractor.to_string(),
            platform: platform.to_string(),
            url: Some(url.to_string()),
            id,
        };
        Ok(ExtractResult::new(kind, source, files, metadata).with_extra(extra))
    })();
    if let Some(path) = cookie_file {
        ctx.remove_file(&path);
    }
    result
}

/// Simple `ContentExtractor` that delegates to [`extract_video`].
pub struct YtdlpExtractor {
    descriptor: crate::content::ExtractorInfo,
}

impl YtdlpExtractor {
    #[must_use]
    pub fn new(descriptor: crate::content::ExtractorInfo) -> Self {
        Self { descriptor }
    }
}

impl ContentExtractor for YtdlpExtractor {
    fn descriptor(&self) -> crate::content::ExtractorInfo {
        self.descriptor.clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        extract_video(
            input,
            ctx,
            &self.descriptor.id,
            &self.descriptor.platform,
            self.descriptor.kind.clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_info_maps_common_keys_and_keeps_unknown_in_extra() {
        let info = json!({
            "id": "BV1xx", "title": "一个视频", "uploader": "某UP主", "uploader_id": "42",
            "webpage_url": "https://www.bilibili.com/video/BV1xx", "description": "简介",
            "duration": 61, "thumbnail": "https://i0.hdslb.com/x.jpg", "timestamp": 1700000000,
            "view_count": 1000, "like_count": 50, "tags": ["a", "b"], "extractor_key": "BiliBili",
            "some_future_field": { "nested": true }
        });
        let (metadata, extra) = project_info(&info);
        assert_eq!(metadata["title"], json!("一个视频"));
        assert_eq!(metadata["author"], json!("某UP主"));
        assert_eq!(metadata["author_id"], json!("42"));
        assert_eq!(metadata["id"], json!("BV1xx"));
        assert_eq!(metadata["url"], json!("https://www.bilibili.com/video/BV1xx"));
        assert_eq!(metadata["duration"], json!(61));
        assert_eq!(metadata["created_at"], json!(1700000000));
        assert_eq!(metadata["tags"], json!(["a", "b"]));
        assert_eq!(extra["info"]["some_future_field"]["nested"], json!(true));
        let (sparse, _) = project_info(&json!({ "id": "x", "title": "", "description": null }));
        assert!(sparse.get("title").is_none());
        assert!(sparse.get("description").is_none());
    }
}
