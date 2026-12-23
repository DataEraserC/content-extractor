//! CCB external plugin process for content-extractor.
//!
//! Speaks the CCB stdio JSON plugin wire protocol v2 directly (no CCB crate
//! dependency): declares three Curated tools and a `/content` command. All
//! extraction goes through `extractor-abi::Service`, so the plugin shares the
//! same platform registry, accounts and effects as `cx` and the DSH host.

use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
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
                        "out_dir": {"type": "string", "description": "Optional absolute output directory; defaults to a new subdirectory under the configured output root"},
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
        "content:extract" => extract(service, config, &args),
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
    let options = args
        .get("options")
        .or_else(|| args.get("params"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !options.is_object() && !options.is_null() {
        return Err("options/params must be a JSON object".into());
    }
    let out_dir = match args.get("out_dir").and_then(Value::as_str).map(str::trim) {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                return Err(format!("out_dir must be an absolute path: {value}"));
            }
            path
        }
        _ => config.next_out_dir(),
    };
    let timeout_ms = match args.get("timeout_ms") {
        Some(value) => Some(
            value
                .as_u64()
                .ok_or("timeout_ms must be a positive integer")?,
        ),
        None => Some(DEFAULT_TIMEOUT_MS),
    };
    let request = ExtractRequest {
        extractor,
        url,
        id,
        options,
        out_dir: Some(out_dir.to_string_lossy().into_owned()),
        timeout_ms,
    };
    let result = service.extract(&request).map_err(|error| error.to_string())?;
    serde_json::to_value(result).map_err(|error| format!("encode extract result: {error}"))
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
    let text = command_text(service, config, raw_args);
    json!({
        "status": "handled",
        "action": {
            "kind": "reply",
            "speaker": "content",
            "content": { "text": text }
        }
    })
}

fn command_text(service: &Service, config: &Config, raw_args: &str) -> String {
    let tokens: Vec<String> = raw_args
        .split_whitespace()
        .map(|token| token.trim_matches('"').trim_matches('\'').to_string())
        .collect();
    let Some(subcommand) = tokens.first().map(String::as_str) else {
        return help_text();
    };
    match subcommand {
        "help" | "-h" | "--help" => help_text(),
        "extractors" => match list_extractors(service) {
            Ok(value) => {
                let rows = value
                    .get("extractors")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if rows.is_empty() {
                    return "没有注册任何提取器。".into();
                }
                let lines: Vec<String> = rows
                    .iter()
                    .map(|row| {
                        format!(
                            "- {}（{}）— kind: {}, platform: {}, credentials: {}",
                            row.get("id").and_then(Value::as_str).unwrap_or("?"),
                            row.get("label").and_then(Value::as_str).unwrap_or("?"),
                            row.get("kind").and_then(Value::as_str).unwrap_or("?"),
                            row.get("platform").and_then(Value::as_str).unwrap_or("?"),
                            row.get("credentials").and_then(Value::as_str).unwrap_or("?"),
                        )
                    })
                    .collect();
                format!("已注册 {} 个提取器：\n{}", rows.len(), lines.join("\n"))
            }
            Err(error) => format!("错误：{error}"),
        },
        "candidates" => {
            let Some(url) = tokens.get(1) else {
                return "用法：/content candidates <url>".into();
            };
            match candidates(service, &json!({ "url": url })) {
                Ok(value) => {
                    let found = value
                        .get("candidates")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if found.is_empty() {
                        return "没有提取器匹配这个输入；不会自动猜测提取器。".into();
                    }
                    let lines: Vec<String> = found
                        .iter()
                        .map(|entry| {
                            let extractor = entry.get("extractor").cloned().unwrap_or(Value::Null);
                            format!(
                                "- {}：{}（score {}，{}）",
                                extractor.get("id").and_then(Value::as_str).unwrap_or("?"),
                                extractor.get("label").and_then(Value::as_str).unwrap_or("?"),
                                entry.get("score").and_then(Value::as_u64).unwrap_or(0),
                                entry.get("reason").and_then(Value::as_str).unwrap_or("")
                            )
                        })
                        .collect();
                    format!(
                        "{} 个候选（最具体的在前）；选一个后执行 `/content extract <extractor> <url-or-id>`：\n{}",
                        found.len(),
                        lines.join("\n")
                    )
                }
                Err(error) => format!("错误：{error}"),
            }
        }
        "extract" => {
            if tokens.len() < 3 {
                return "用法：/content extract <extractor> <url-or-id> [out_dir]".into();
            }
            let extractor = &tokens[1];
            let input = &tokens[2];
            let mut args = json!({ "extractor": extractor });
            if input.starts_with("http://") || input.starts_with("https://") {
                args["url"] = json!(input);
            } else {
                args["id"] = json!(input);
            }
            if let Some(out_dir) = tokens.get(3) {
                args["out_dir"] = json!(out_dir);
            }
            match extract(service, config, &args) {
                Ok(result) => format_extract_result(&result),
                Err(error) => format!("错误：{error}"),
            }
        }
        other => format!("未知子命令 `{other}`。\n\n{}", help_text()),
    }
}

fn help_text() -> String {
    "内容提取（content-extractor）\n\
     用法：\n\
     - /content extractors — 列出已注册提取器\n\
     - /content candidates <url> — 查看哪些提取器可处理该 URL（不会自动选择）\n\
     - /content extract <extractor> <url-or-id> [out_dir] — 显式选择提取器并提取\n\
     - /content help — 显示本帮助\n\
     示例：/content candidates https://www.bilibili.com/video/BV...\n\
     输出目录：默认在 CCB 状态目录的 content-extractor 下创建新子目录；也可传绝对路径 out_dir。"
        .to_string()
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
    let mut lines = vec![
        "内容提取完成".to_string(),
        format!("类型：{kind}"),
        format!("提取器：{extractor}"),
    ];
    if let Some(files) = result.get("files").and_then(Value::as_array) {
        lines.push("文件：".into());
        if files.is_empty() {
            lines.push("- （无文件输出，仅元数据）".into());
        }
        for file in files {
            let role = file.get("role").and_then(Value::as_str).unwrap_or("?");
            let path = file.get("path").and_then(Value::as_str).unwrap_or("?");
            let bytes = file
                .get("bytes")
                .and_then(Value::as_u64)
                .map(|bytes| format!("（{bytes} 字节）"))
                .unwrap_or_default();
            lines.push(format!("- {role}: {path}{bytes}"));
        }
    }
    if let Some(metadata) = result.get("metadata").and_then(Value::as_object) {
        if let Some(title) = metadata.get("title").and_then(Value::as_str) {
            lines.push(format!("标题：{title}"));
        }
    }
    lines.join("\n")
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
    fn output_path_must_be_absolute() {
        let config = Config { out_root: std::path::Path::new("/tmp").to_path_buf() };
        let service = Service::discover();
        let error = extract(
            &service,
            &config,
            &json!({"extractor": "generic.file", "id": "x", "out_dir": "relative/path"}),
        )
        .expect_err("relative out_dir must fail");
        assert!(error.contains("absolute"));
    }
}