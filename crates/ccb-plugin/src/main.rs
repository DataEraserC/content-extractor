//! CCB external plugin process for content-extractor.
//!
//! Speaks the CCB stdio JSON plugin wire protocol v2 directly (no CCB crate
//! dependency): declares three Curated tools and a `/content` command. All
//! extraction goes through `extractor-abi::Service`, so the plugin shares the
//! same platform registry, accounts and effects as `cx` and the DSH host.

use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use extractor::Service;
use extractor_core::extract::ExtractRequest;
use serde_json::{Value, json};

const WIRE_VERSION: u32 = 2;
const DEFAULT_TIMEOUT_MS: u64 = 300_000;

struct Config {
    out_root: PathBuf,
}

impl Config {
    fn parse() -> Result<Self, String> {
        let mut out_root = None;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--out-root" => {
                    let value = args.next().ok_or("--out-root requires a path")?;
                    out_root = Some(PathBuf::from(value));
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let out_root = out_root
            .or_else(|| std::env::var_os("CCB_CONTENT_EXTRACTOR_OUT").map(PathBuf::from))
            .unwrap_or_else(default_out_root);
        if !out_root.is_absolute() {
            return Err(format!(
                "--out-root must be an absolute path: {}",
                out_root.display()
            ));
        }
        Ok(Self { out_root })
    }

    fn next_out_dir(&self) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let base = self.out_root.join(format!("{}-{}", nanos, std::process::id()));
        if !base.exists() {
            return base;
        }
        for index in 0..1000 {
            let candidate = self.out_root.join(format!("{}-{}-{index}", nanos, std::process::id()));
            if !candidate.exists() {
                return candidate;
            }
        }
        base
    }
}

fn default_out_root() -> PathBuf {
    if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(state).join("ccb/content-extractor");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".local/state/ccb/content-extractor");
    }
    std::env::temp_dir().join("ccb-content-extractor")
}

fn manifest() -> Value {
    json!({
        "id": "content.extractor",
        "name": "Content Extractor",
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": ["tool", "command"],
        "transport": "stdio_json",
        "tools": [
            {
                "name": "content:extractors",
                "plugin_id": "content.extractor",
                "layer": "curated",
                "class_a_f": "A",
                "permission_chars": ["r"],
                "input_schema": {"type": "object", "properties": {}, "additionalProperties": false},
                "execution": {"kind": "plugin"}
            },
            {
                "name": "content:candidates",
                "plugin_id": "content.extractor",
                "layer": "curated",
                "class_a_f": "A",
                "permission_chars": ["r"],
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "url": {"type": "string", "description": "Page or resource URL (http/https)"}
                    },
                    "required": ["url"],
                    "additionalProperties": false
                },
                "execution": {"kind": "plugin"}
            },
            {
                "name": "content:extract",
                "plugin_id": "content.extractor",
                "layer": "curated",
                "class_a_f": "B",
                "permission_chars": ["s"],
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "extractor": {"type": "string", "description": "Explicit extractor id from content:candidates, e.g. bilibili.article"},
                        "url": {"type": "string", "description": "Page or resource URL (http/https)"},
                        "id": {"type": "string", "description": "Bare resource id when the extractor supports one"},
                        "params": {"type": "object", "description": "Extractor-specific options, e.g. {\"images\":false}"},
                        "options": {"type": "object", "description": "Alias of params"},
                        "timeout_ms": {"type": "integer", "minimum": 1000, "description": "Hard deadline in milliseconds (default 300000)"}
                    },
                    "required": ["extractor"],
                    "additionalProperties": false
                },
                "execution": {"kind": "plugin"}
            }
        ],
        "commands": [
            {
                "pattern": "content",
                "handler": "content",
                "description": "内容提取：/content help | extractors | candidates <url> | extract <extractor> <url-or-id> [out_dir]"
            }
        ],
        "config_schema": null
    })
}

fn main() {
    if let Err(error) = run() {
        eprintln!("ccb-plugin-content-extractor: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let config = Config::parse()?;
    let service = Service::discover();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());

    send(
        &mut writer,
        &json!({
            "type": "manifest",
            "version": WIRE_VERSION,
            "manifest": manifest(),
        }),
    )?;

    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| format!("read host message: {error}"))?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: Value = serde_json::from_str(trimmed)
            .map_err(|error| format!("decode host message {trimmed}: {error}"))?;
        match message.get("type").and_then(Value::as_str) {
            Some("call_tool") => {
                let request_id = message.get("request_id").cloned().unwrap_or(json!(0));
                let action = message.get("action").cloned().unwrap_or(Value::Null);
                let result = match handle_tool(&service, &config, &action) {
                    Ok(value) => json!({"status": "ok", "value": value}),
                    Err(error) => json!({"status": "err", "error": error}),
                };
                send(
                    &mut writer,
                    &json!({
                        "type": "call_tool_result",
                        "request_id": request_id,
                        "result": result,
                    }),
                )?;
            }
            Some("invoke_command") => {
                let request_id = message.get("request_id").cloned().unwrap_or(json!(0));
                let invocation = message.get("invocation").cloned().unwrap_or(Value::Null);
                let result = handle_command(&service, &config, &invocation);
                send(
                    &mut writer,
                    &json!({
                        "type": "invoke_command_result",
                        "request_id": request_id,
                        "result": result,
                    }),
                )?;
            }
            Some("shutdown") => break,
            Some(other) => {
                eprintln!("ccb-plugin-content-extractor: ignoring unsupported request {other}");
            }
            None => eprintln!("ccb-plugin-content-extractor: ignoring message without type"),
        }
    }
    Ok(())
}

fn send(out: &mut impl Write, message: &Value) -> Result<(), String> {
    let line = serde_json::to_string(message).map_err(|error| format!("encode message: {error}"))?;
    writeln!(out, "{line}").map_err(|error| format!("write message: {error}"))?;
    out.flush().map_err(|error| format!("flush message: {error}"))
}

fn handle_tool(service: &Service, config: &Config, action: &Value) -> Result<Value, String> {
    let tool = action
        .get("action_type")
        .and_then(Value::as_str)
        .ok_or("action is missing action_type")?;
    let args = action.get("args").cloned().unwrap_or_else(|| json!({}));
    match tool {
        "content:extractors" => list_extractors(service),
        "content:candidates" => candidates(service, &args),
        "content:extract" => {
            let mut value = extract(service, config, &args)?;
            let send_content = build_ccb_content(&value);
            if let Some(object) = value.as_object_mut() {
                object.insert("ccb_send_content".into(), send_content);
            }
            Ok(value)
        }
        other => Err(format!("unknown tool {other}")),
    }
}

fn list_extractors(service: &Service) -> Result<Value, String> {
    let rows = service.extractors();
    Ok(json!({ "extractors": rows, "count": rows.len() }))
}

fn candidates(service: &Service, args: &Value) -> Result<Value, String> {
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("content:candidates needs a non-empty url")?;
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(format!("unsupported URL scheme (need http/https): {}", &url[..url.len().min(60)]));
    }
    let found = service.candidates(url);
    Ok(json!({ "candidates": found }))
}

fn extract(service: &Service, config: &Config, args: &Value) -> Result<Value, String> {
    let extractor = args
        .get("extractor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("content:extract needs an explicit extractor id; call content:candidates first")?
        .to_string();
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if url.is_none() && id.is_none() {
        return Err("content:extract needs a url or an id".into());
    }
    if let Some(url) = &url {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(format!(
                "unsupported URL scheme (need http/https): {}",
                &url[..url.len().min(60)]
            ));
        }
    }
    if args.get("out_dir").is_some() {
        return Err("out_dir is managed by the CCB plugin and cannot be overridden".into());
    }
    let options = args
        .get("options")
        .or_else(|| args.get("params"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !options.is_object() && !options.is_null() {
        return Err("options/params must be a JSON object".into());
    }
    let timeout_ms = match args.get("timeout_ms") {
        Some(value) => Some(
            value
                .as_u64()
                .ok_or("timeout_ms must be a positive integer")?,
        ),
        None => Some(DEFAULT_TIMEOUT_MS),
    };
    std::fs::create_dir_all(&config.out_root).map_err(|error| {
        format!(
            "cannot create output root {}: {error}",
            config.out_root.display()
        )
    })?;
    let canonical_root = std::fs::canonicalize(&config.out_root).map_err(|error| {
        format!(
            "cannot resolve output root {}: {error}",
            config.out_root.display()
        )
    })?;
    let out_dir = config.next_out_dir();
    let request = ExtractRequest {
        extractor,
        url,
        id,
        options,
        out_dir: Some(out_dir.to_string_lossy().into_owned()),
        timeout_ms,
    };
    let result = service.extract(&request).map_err(|error| error.to_string())?;
    let value = serde_json::to_value(result).map_err(|error| format!("encode extract result: {error}"))?;
    validate_result_files(&value, &canonical_root)?;
    Ok(value)
}

/// The CCB plugin never accepts a caller-chosen output location. Verify every
/// extracted file resolves inside the configured managed root before exposing
/// any path back to the Agent or command reply.
fn validate_result_files(result: &Value, canonical_root: &Path) -> Result<(), String> {
    let files = result
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for file in files {
        let raw = file
            .get("path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .ok_or("extract result contains a file without a path")?;
        let path = Path::new(raw);
        if !path.is_absolute() {
            return Err(format!("extract result path is not absolute: {raw}"));
        }
        let canonical = std::fs::canonicalize(path)
            .map_err(|error| format!("extracted file {raw} is not accessible: {error}"))?;
        if !canonical.starts_with(canonical_root) {
            return Err(format!(
                "extracted file {} escapes managed output root",
                path.display()
            ));
        }
    }
    Ok(())
}

fn handle_command(service: &Service, config: &Config, invocation: &Value) -> Value {
    let handler = invocation
        .get("handler")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if handler != "content" {
        return json!({
            "status": "error",
            "code": "capability_unsupported",
            "message": format!("unknown command handler {handler}")
        });
    }
    let raw_args = invocation
        .get("raw_args")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let content = command_content(service, config, raw_args);
    json!({
        "status": "handled",
        "action": {
            "kind": "reply",
            "speaker": "content",
            "content": content
        }
    })
}

fn plain_content(text: String) -> Value {
    json!({ "text": text })
}

fn command_content(service: &Service, config: &Config, raw_args: &str) -> Value {
    let tokens: Vec<String> = raw_args
        .split_whitespace()
        .map(|token| token.trim_matches('"').trim_matches('\'').to_string())
        .collect();
    let Some(subcommand) = tokens.first().map(String::as_str) else {
        return plain_content(help_text());
    };
    match subcommand {
        "help" | "-h" | "--help" => plain_content(help_text()),
        "extractors" => plain_content(match list_extractors(service) {
            Ok(value) => {
                let rows = value
                    .get("extractors")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if rows.is_empty() {
                    "没有注册任何提取器。".into()
                } else {
                    let lines: Vec<String> = rows
                        .iter()
                        .map(|row| {
                            format!(
                                "- {}（{}）— 类型: {}，平台: {}，登录: {}",
                                row.get("id").and_then(Value::as_str).unwrap_or("?"),
                                row.get("label").and_then(Value::as_str).unwrap_or("?"),
                                describe_kind(row.get("kind").and_then(Value::as_str).unwrap_or("?")),
                                row.get("platform").and_then(Value::as_str).unwrap_or("?"),
                                describe_credentials(row.get("credentials").and_then(Value::as_str).unwrap_or("?")),
                            )
                        })
                        .collect();
                    format!("已注册 {} 个提取器：\n{}", rows.len(), lines.join("\n"))
                }
            }
            Err(error) => format!("错误：{error}"),
        }),
        "candidates" => plain_content(match tokens.get(1) {
            None => "用法：/content candidates <url>".into(),
            Some(url) => match candidates(service, &json!({ "url": url })) {
                Ok(value) => {
                    let found = value
                        .get("candidates")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if found.is_empty() {
                        "没有提取器匹配这个输入；不会自动猜测提取器。".into()
                    } else {
                        let lines: Vec<String> = found
                            .iter()
                            .map(|entry| {
                                let extractor = entry.get("extractor").cloned().unwrap_or(Value::Null);
                                format!(
                                    "- {}：{}（{}）",
                                    extractor.get("id").and_then(Value::as_str).unwrap_or("?"),
                                    extractor.get("label").and_then(Value::as_str).unwrap_or("?"),
                                    describe_kind(extractor.get("kind").and_then(Value::as_str).unwrap_or("?")),
                                )
                            })
                            .collect();
                        format!(
                            "{} 个候选（最具体的在前）；选一个后执行 `/content extract <extractor> <url-or-id>`：\n{}",
                            found.len(),
                            lines.join("\n")
                        )
                    }
                }
                Err(error) => format!("错误：{error}"),
            },
        }),
        "extract" => {
            if tokens.len() < 3 {
                return plain_content("用法：/content extract <extractor> <url-or-id>".into());
            }
            if tokens.len() > 3 {
                return plain_content(
                    "错误：不接受额外输出路径参数；提取文件由 CCB 受管目录管理。".into(),
                );
            }
            let extractor = &tokens[1];
            let input = &tokens[2];
            let mut args = json!({ "extractor": extractor });
            if input.starts_with("http://") || input.starts_with("https://") {
                args["url"] = json!(input);
            } else {
                args["id"] = json!(input);
            }
            match extract(service, config, &args) {
                Ok(result) => build_ccb_content(&result),
                Err(error) => plain_content(format!("错误：{error}")),
            }
        }
        other => plain_content(format!("未知子命令 `{other}`。\n\n{}", help_text())),
    }
}

fn describe_kind(kind: &str) -> &str {
    match kind {
        "video" => "视频",
        "audio" => "音频",
        "article" => "文章",
        "post" => "图文动态",
        "live" => "直播",
        "file" => "文件",
        other => other,
    }
}

fn describe_credentials(value: &str) -> &str {
    match value {
        "required" => "需要登录",
        "enhances" => "可选登录提升质量",
        "none" => "无需登录",
        other => other,
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 10.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn help_text() -> String {
    "内容提取（content-extractor）\n\
     用法：\n\
     - /content extractors — 列出已注册提取器\n\
     - /content candidates <url> — 查看哪些提取器可处理该 URL（不会自动选择）\n\
     - /content extract <extractor> <url-or-id> — 显式选择提取器并提取，结果以文本+附件回复\n\
     - /content help — 显示本帮助\n\
     示例：/content candidates https://www.bilibili.com/video/BV...\n\
     输出文件统一存放在 CCB 受管目录，不支持指定任意输出路径；提取完成后直接作为附件发出。"
        .to_string()
}

fn describe_role(role: &str) -> &str {
    match role {
        "video" => "视频",
        "audio" => "音频",
        "image" => "图片",
        "thumbnail" | "cover" => "封面",
        "file" => "文件",
        "metadata" => "元数据",
        other => other,
    }
}

fn file_size(file: &Value) -> Option<u64> {
    if let Some(bytes) = file.get("bytes").and_then(Value::as_u64) {
        return Some(bytes);
    }
    file.get("path")
        .and_then(Value::as_str)
        .and_then(|path| std::fs::metadata(path).ok())
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
}

fn format_extract_result(result: &Value) -> String {
    let kind = result
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let source = result.get("source").cloned().unwrap_or(Value::Null);
    let extractor = source
        .get("extractor")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let metadata = result.get("metadata").and_then(Value::as_object);
    let title = metadata
        .and_then(|metadata| metadata.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut lines = vec![match title {
        Some(title) => format!("已提取内容：{title}"),
        None => "已提取内容".to_string(),
    }];
    lines.push(format!("类型：{}", describe_kind(kind)));
    lines.push(format!("提取器：{extractor}"));
    if let Some(author) = metadata
        .and_then(|metadata| metadata.get("author"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!("作者：{author}"));
    }
    if let Some(files) = result.get("files").and_then(Value::as_array) {
        lines.push("文件：".into());
        if files.is_empty() {
            lines.push("- （无文件输出，仅元数据）".into());
        }
        for file in files {
            let role = file.get("role").and_then(Value::as_str).unwrap_or("file");
            let name = file
                .get("path")
                .and_then(Value::as_str)
                .and_then(|path| Path::new(path).file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "未命名文件".to_string());
            let size = file_size(file)
                .map(|bytes| format!("（{}）", human_size(bytes)))
                .unwrap_or_default();
            lines.push(format!("- {}：{name}{size}", describe_role(role)));
        }
    }
    lines.join("\n")
}

/// Canonical CCB content for both the human command Reply and the Agent tool's
/// `ccb_send_content`: readable summary text followed by local file segments.
fn build_ccb_content(result: &Value) -> Value {
    let summary = format_extract_result(result);
    let mut segments = vec![json!({ "type": "text", "text": summary })];
    if let Some(files) = result.get("files").and_then(Value::as_array) {
        for file in files {
            let Some(path) = file.get("path").and_then(Value::as_str) else {
                continue;
            };
            let name = Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "file".to_string());
            let mut segment = json!({
                "type": "file",
                "path": path,
                "name": name,
            });
            if let Some(size) = file_size(file) {
                segment["size"] = json!(size);
            }
            segments.push(segment);
        }
    }
    json!({ "text": summary, "segments": segments })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_dirs_are_unique_under_root() {
        let root = std::env::temp_dir().join(format!("ccb-content-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let config = Config { out_root: root.clone() };
        let first = config.next_out_dir();
        let second = config.next_out_dir();
        assert!(first.starts_with(&root));
        assert!(second.starts_with(&root));
        assert_ne!(first, second);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_rejects_missing_identity() {
        let root = std::env::temp_dir();
        let config = Config { out_root: root };
        let service = Service::discover();
        let error = extract(&service, &config, &json!({"extractor": "generic.file"}))
            .expect_err("missing url/id must fail");
        assert!(error.contains("needs a url or an id"));
    }

    #[test]
    fn extract_rejects_caller_supplied_out_dir() {
        let config = Config { out_root: std::path::Path::new("/tmp").to_path_buf() };
        let service = Service::discover();
        let error = extract(
            &service,
            &config,
            &json!({ "extractor": "generic.file", "id": "x", "out_dir": "/tmp/elsewhere" }),
        )
        .expect_err("caller out_dir must fail");
        assert!(error.contains("managed by the CCB plugin"));
    }

    #[test]
    fn manifest_extract_schema_does_not_expose_out_dir() {
        let manifest = manifest();
        let tools = manifest["tools"].as_array().unwrap();
        let extract = tools
            .iter()
            .find(|tool| tool["name"] == "content:extract")
            .unwrap();
        let properties = extract["input_schema"]["properties"].as_object().unwrap();
        assert!(!properties.contains_key("out_dir"));
        assert!(properties.contains_key("extractor"));
        assert!(properties.contains_key("timeout_ms"));
    }

    #[test]
    fn readable_content_includes_summary_and_file_segments() {
        let result = json!({
            "kind": "video",
            "source": { "extractor": "bilibili.video" },
            "files": [
                { "path": "/home/nixos/.local/state/ccb/content-extractor/1/demo.mp4", "role": "video", "bytes": 2048 },
                { "path": "/home/nixos/.local/state/ccb/content-extractor/1/cover.jpg", "role": "thumbnail", "bytes": 120 }
            ],
            "metadata": { "title": "演示视频", "author": "测试作者" }
        });
        let content = build_ccb_content(&result);
        let text = content["text"].as_str().unwrap();
        assert!(text.contains("已提取内容：演示视频"));
        assert!(text.contains("类型：视频"));
        assert!(text.contains("作者：测试作者"));
        assert!(text.contains("- 视频：demo.mp4（2.0 KB）"));
        assert!(text.contains("- 封面：cover.jpg（120 B）"));
        assert!(!text.contains("/home/nixos/.local/state/ccb/content-extractor"));
        let segments = content["segments"].as_array().unwrap();
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0]["type"], "text");
        assert_eq!(segments[1]["type"], "file");
        assert_eq!(segments[1]["name"], "demo.mp4");
        assert_eq!(segments[1]["path"], "/home/nixos/.local/state/ccb/content-extractor/1/demo.mp4");
        assert_eq!(segments[1]["size"], 2048);
        assert_eq!(segments[2]["name"], "cover.jpg");
    }

    #[test]
    fn extracted_files_must_stay_inside_managed_root() {
        let root = std::env::temp_dir().join(format!("ccb-content-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let inside = root.join("inside.txt");
        std::fs::write(&inside, b"ok").unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        validate_result_files(
            &json!({ "files": [{ "path": inside.to_string_lossy() }] }),
            &canonical_root,
        )
        .unwrap();
        let outside = std::env::temp_dir().join(format!("ccb-content-outside-{}.txt", std::process::id()));
        std::fs::write(&outside, b"no").unwrap();
        let error = validate_result_files(
            &json!({ "files": [{ "path": outside.to_string_lossy() }] }),
            &canonical_root,
        )
        .expect_err("outside file must be rejected");
        assert!(error.contains("escapes managed output root"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&outside);
    }
}