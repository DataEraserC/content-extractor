//! `cx` — content extraction and per-platform login from a shell.
//!
//! Deliberately harness-free: everything here works on a plain box with no dsh
//! installed. It is also the easiest way to debug a provider, since it prints
//! the same JSON the ABI returns.
//!
//! ```sh
//! cx platforms                     # which sites, and how to log in
//! cx extractors                    # every content extractor
//! cx candidates <url>              # who COULD handle this url (plural)
//! cx resolve <extractor-id>        # the descriptor of an explicitly chosen one
//! cx extract --extractor ID <url> -o out [--json]
//! cx login start bilibili qr       # -> {"sessionId":…,"challenge":{…}}
//! cx login poll <sessionId>        # keep calling until result is done
//! cx import bilibili ./cookies.txt # store a finished credential
//! cx status                        # is anything still logged in?
//! cx export bilibili > jar.txt     # hand cookies to an extractor
//! ```
//!
//! Secrets boundary: `export` writes cookie text to stdout — that is its job.
//! No other subcommand prints a cookie value; `status` prints counts only.

use std::io::Read;
use std::process::ExitCode;

use serde_json::{json, Value};
// `extractor-abi` exposes the effectful facade as the crate `extractor`: the
// library it builds is `libextractor.so` for the C ABI, and the CLI is its second
// host.
use extractor::Service;
use extractor_core::Error;

/// Printed on a bad command line.
const USAGE: &str = "\
cx — content extraction and per-platform login

Usage:
  cx platforms
  cx extractors
  cx candidates <url>
  cx resolve <extractor-id>
  cx extract --extractor <id> <url> [-o DIR] [--id ID] [--timeout MS] [--option k=v ...] [--json]
  cx status
  cx accounts <channel>
  cx login start <channel> <method> [key=value ...] [--label NAME]
  cx login poll <sessionId>
  cx login submit <sessionId> [key=value ...]
  cx browse <channel>
  cx import <channel> [--method manual] [--label NAME] [--file PATH]
  cx check <channel> [account]
  cx pin <channel> <account>
  cx logout <channel> <account>
  cx clear <channel>
  cx export <channel> [account]
  cx materialize <channel> [account]
  cx cancel <sessionId>
  cx sweep
";

/// A parsed command line.
enum Command {
    Platforms,
    Extractors,
    Candidates { url: String },
    Resolve { extractor: String },
    Extract {
        extractor: String,
        url: Option<String>,
        id: Option<String>,
        out: Option<String>,
        timeout_ms: Option<u64>,
        options: Value,
        json: bool,
    },
    Status,
    Accounts { channel: String },
    Start { channel: String, method: String, params: Value },
    Poll { session_id: String },
    Submit { session_id: String, params: Value },
    Browse { channel: String },
    Import { channel: String, method: String, label: String, file: Option<String> },
    Check { channel: String, account: Option<String> },
    Pin { channel: String, account: String },
    Logout { channel: String, account: String },
    Clear { channel: String },
    Export { channel: String, account: Option<String> },
    Materialize { channel: String, account: Option<String> },
    Cancel { session_id: String },
    Sweep,
}

/// Print usage and exit.
fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

/// Emit one JSON value as the process's only stdout line.
fn emit(value: Value) -> ExitCode {
    println!("{value}");
    ExitCode::SUCCESS
}

/// Emit `{"ok":false,…}` and fail.
fn fail(error: &Error) -> ExitCode {
    let kind = match error {
        Error::Channel(_) => "channel",
        Error::Cookie(_) => "cookie",
        Error::Http(_) => "http",
        Error::Io(_) => "io",
        Error::Json(_) => "json",
        Error::Other(_) => "other",
    };
    println!("{}", json!({ "ok": false, "error": { "kind": kind, "message": error.to_string() } }));
    ExitCode::FAILURE
}

/// Read `--flag value` out of the argument list.
fn flag(arguments: &[String], name: &str) -> Option<String> {
    arguments.windows(2).find(|pair| pair[0] == name).map(|pair| pair[1].clone())
}

/// Parse `key=value` positional arguments into an object.
fn parse_params(arguments: &[String]) -> Value {
    let mut map = serde_json::Map::new();
    for argument in arguments {
        if let Some((key, value)) = argument.split_once('=') {
            map.insert(key.to_string(), Value::String(value.to_string()));
    }
    }
    Value::Object(map)
}

/// Parse `cx extract` arguments.
fn parse_extract(arguments: &[String]) -> Option<Command> {
    let mut extractor = String::new();
    let mut url: Option<String> = None;
    let mut id: Option<String> = None;
    let mut out: Option<String> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut options = serde_json::Map::new();
    let mut json = false;
    let mut index = 0;
    while index < arguments.len() {
        let argument = arguments[index].as_str();
        let mut take_value = |name: &str| -> Option<String> {
            index += 1;
            arguments.get(index).cloned().or_else(|| {
                let _ = name;
                None
            })
        };
        match argument {
            "--extractor" => extractor = take_value("--extractor")?,
            "-o" | "--out" => out = Some(take_value("--out")?),
            "--id" => id = Some(take_value("--id")?),
            "--timeout" => timeout_ms = Some(take_value("--timeout")?.parse().ok()?),
            "--binary" => {
                options.insert("binary".to_string(), Value::String(take_value("--binary")?));
            }
            "--format" => {
                options.insert("format".to_string(), Value::String(take_value("--format")?));
            }
            "--option" => {
                let pair = take_value("--option")?;
                let (key, value) = pair.split_once('=')?;
                let parsed = serde_json::from_str(value)
                    .unwrap_or_else(|_| Value::String(value.to_string()));
                options.insert(key.to_string(), parsed);
            }
            "--params" => {
                let text = take_value("--params")?;
                let value: Value = serde_json::from_str(&text).ok()?;
                let object = value.as_object()?;
                for (key, value) in object {
                    options.insert(key.clone(), value.clone());
                }
            }
            "--json" => json = true,
            other if other.starts_with('-') => return None,
            other => {
                if url.is_some() {
                    return None;
                }
                url = Some(other.to_string());
            }
        }
        index += 1;
    }
    if extractor.is_empty() {
        return None;
    }
    Some(Command::Extract {
        extractor,
        url,
        id,
        out,
        timeout_ms,
        options: Value::Object(options),
        json,
    })
}

/// Parse a command line. `None` means "print usage".
fn parse(arguments: &[String]) -> Option<Command> {
    match arguments.first().map(|s| s.as_str()) {
        Some("platforms") | Some("channels") => Some(Command::Platforms),
        Some("extractors") => Some(Command::Extractors),
        Some("candidates") => {
            arguments.get(1).cloned().map(|url| Command::Candidates { url })
        }
        Some("resolve") => {
            arguments.get(1).cloned().map(|extractor| Command::Resolve { extractor })
        }
        Some("extract") => parse_extract(&arguments[1..]),
        Some("status") => Some(Command::Status),
        Some("accounts") => arguments.get(1).cloned().map(|channel| Command::Accounts { channel }),
        Some("login") => match arguments.get(1).map(|s| s.as_str()) {
            Some("start") => match (arguments.get(2), arguments.get(3)) {
                (Some(channel), Some(method)) => Some(Command::Start {
                    channel: channel.clone(),
                    method: method.clone(),
                    params: parse_params(&arguments[4..]),
                }),
                _ => None,
            },
            Some("poll") => {
                arguments.get(2).cloned().map(|session_id| Command::Poll { session_id })
            }
            Some("submit") => arguments.get(2).cloned().map(|session_id| Command::Submit {
                session_id,
                params: parse_params(&arguments[3..]),
            }),
            _ => None,
        },
        Some("browse") => arguments.get(1).cloned().map(|channel| Command::Browse { channel }),
        Some("import") => arguments.get(1).cloned().map(|channel| Command::Import {
            channel,
            method: flag(arguments, "--method").unwrap_or_else(|| "manual".to_string()),
            label: flag(arguments, "--label").unwrap_or_default(),
            file: flag(arguments, "--file"),
        }),
        Some("check") => arguments.get(1).cloned().map(|channel| Command::Check {
            channel,
            account: arguments.get(2).cloned(),
        }),
        Some("pin") => match (arguments.get(1), arguments.get(2)) {
            (Some(channel), Some(account)) => {
                Some(Command::Pin { channel: channel.clone(), account: account.clone() })
            }
            _ => None,
        },
        Some("logout") => match (arguments.get(1), arguments.get(2)) {
                (Some(channel), Some(account)) => Some(Command::Logout {
                    channel: channel.clone(),
                    account: account.clone(),
                }),
                _ => None,
            },
        Some("clear") => arguments.get(1).cloned().map(|channel| Command::Clear { channel }),
        Some("export") => arguments.get(1).cloned().map(|channel| Command::Export {
                channel,
                account: arguments.get(2).cloned(),
            }),
        Some("materialize") => arguments.get(1).cloned().map(|channel| Command::Materialize {
                channel,
                account: arguments.get(2).cloned(),
            }),
        Some("cancel") => {
            arguments.get(1).cloned().map(|session_id| Command::Cancel { session_id })
        }
        Some("sweep") => Some(Command::Sweep),
        _ => None,
    }
}

/// Execute a parsed command against `hub`.
fn run(service: &Service, command: Command) -> extractor_core::Result<Value> {
    match command {
        Command::Platforms => {
            serde_json::to_value(service.site_platforms()).map_err(Error::from)
        }
        Command::Extractors => {
            serde_json::to_value(service.extractors()).map_err(Error::from)
        }
        // Plural and advisory: this prints every candidate, never a choice.
        Command::Candidates { url } => {
            serde_json::to_value(service.candidates(&url)).map_err(Error::from)
        }
        Command::Resolve { extractor } => {
            serde_json::to_value(service.resolve_extractor(&extractor)?).map_err(Error::from)
        }
        Command::Extract { extractor, url, id, out, timeout_ms, options, .. } => {
            if url.as_deref().unwrap_or("").is_empty() && id.as_deref().unwrap_or("").is_empty() {
                return Err(Error::channel("extract needs a url or an id"));
            }
            let out_dir = match out {
                Some(path) => {
                    let path = std::path::PathBuf::from(path);
                    if path.is_absolute() {
                        path
                    } else {
                        std::env::current_dir()
                            .map_err(|error| Error::io(format!("cannot resolve current directory: {error}")))?
                            .join(path)
                    }
                }
                None => std::env::current_dir()
                    .map_err(|error| Error::io(format!("cannot resolve current directory: {error}")))?,
            };
            let request = extractor_core::extract::ExtractRequest {
                extractor,
                url,
                id,
                options,
                out_dir: Some(out_dir.display().to_string()),
                timeout_ms,
            };
            serde_json::to_value(service.extract(&request)?).map_err(Error::from)
        }
        Command::Status => serde_json::to_value(service.statuses()).map_err(Error::from),
        Command::Accounts { channel } => {
            serde_json::to_value(service.accounts(&channel)?).map_err(Error::from)
        }
        Command::Start { channel, method, params } => {
            let request = extractor_core::StartRequest { platform: channel, method, params, label: None };
            serde_json::to_value(service.start(&request)?).map_err(Error::from)
        }
        Command::Poll { session_id } => {
            serde_json::to_value(service.poll(&session_id)?).map_err(Error::from)
        }
        Command::Submit { session_id, params } => {
            serde_json::to_value(service.submit(&session_id, &params)?).map_err(Error::from)
        }
        Command::Browse { channel } => {
            serde_json::to_value(service.browse(&channel)?).map_err(Error::from)
        }
        Command::Import { channel, method, label, file } => {
            let cookies = match file.as_deref() {
                Some("-") | None => {
                    let mut buffer = String::new();
                    std::io::stdin().read_to_string(&mut buffer).map_err(|error| {
                        Error::io(format!("cannot read the cookie data from stdin: {error}"))
                    })?;
                    buffer
                }
                // Reading a file named on the command line is this crate's
                // effect, not the core's: the core owns no `std::io::Error`.
                Some(path) => std::fs::read_to_string(path).map_err(|error| {
                    Error::io(format!("cannot read {path}: {error}"))
                })?,
            };
            let account = service.import(&channel, &method, &cookies, &label)?;
            serde_json::to_value(account).map_err(Error::from)
        }
        Command::Check { channel, account } => {
            let view = service.status(&channel, account.as_deref())?;
            serde_json::to_value(view).map_err(Error::from)
        }
        Command::Pin { channel, account } => {
            serde_json::to_value(service.pin(&channel, &account)?).map_err(Error::from)
        }
        Command::Logout { channel, account } => {
            Ok(json!({ "removed": service.logout(&channel, &account)? }))
        }
        Command::Clear { channel } => Ok(json!({ "removed": service.clear(&channel)? })),
        Command::Export { channel, account } => {
            Ok(json!({ "cookies": service.export(&channel, account.as_deref())? }))
        }
        Command::Materialize { channel, account } => {
            Ok(json!({ "path": service.materialize(&channel, account.as_deref())? }))
        }
        Command::Cancel { session_id } => {
            service.cancel(&session_id)?;
            Ok(json!({ "cancelled": true }))
        }
        Command::Sweep => Ok(json!({ "swept": service.sweep()? })),
    }
}

/// Render an extraction result for a human at a terminal.
fn render_extraction(result: &Value) -> String {
    let mut lines = Vec::new();
    let kind = result.get("kind").and_then(Value::as_str).unwrap_or("");
    lines.push(format!("Kind: {kind}"));
    if let Some(source) = result.get("source") {
        if let Some(extractor) = source.get("extractor").and_then(Value::as_str) {
            lines.push(format!("Extractor: {extractor}"));
        }
        if let Some(url) = source.get("url").and_then(Value::as_str) {
            lines.push(format!("Source: {url}"));
        }
    }
    if let Some(files) = result.get("files").and_then(Value::as_array) {
        for file in files {
            let path = file.get("path").and_then(Value::as_str).unwrap_or("");
            let role = file.get("role").and_then(Value::as_str).unwrap_or("file");
            match file.get("bytes").and_then(Value::as_u64) {
                Some(bytes) => lines.push(format!("File ({role}): {path} — {bytes} bytes")),
                None => lines.push(format!("File ({role}): {path}")),
            }
        }
    }
    if let Some(metadata) = result.get("metadata").and_then(Value::as_object) {
        for (key, value) in metadata {
            match value {
                Value::Null => {}
                Value::String(text) if text.is_empty() => {}
                Value::String(text) => {
                    let text = if text.chars().count() > 400 {
                        format!("{}…", text.chars().take(400).collect::<String>())
                    } else {
                        text.clone()
                    };
                    lines.push(format!("{key}: {text}"));
                }
                Value::Array(_) | Value::Object(_) => {
                    let text = value.to_string();
                    if text.len() <= 240 {
                        lines.push(format!("{key}: {text}"));
                    } else {
                        let shape = if value.is_array() { "array" } else { "object" };
                        lines.push(format!("{key}: <json {shape}, {} chars>", text.len()));
                    }
                }
                other => lines.push(format!("{key}: {other}")),
            }
        }
    }
    lines.join("\n")
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = parse(&arguments) else {
        return usage();
    };
    let human_extract = matches!(&command, Command::Extract { json: false, .. });

    // Opening the service cannot fail: the state root is resolved lazily and a
    // first write creates it. Errors surface per command, where they belong.
    let service = Service::discover();

    match run(&service, command) {
        Ok(value) if human_extract => {
            println!("{}", render_extraction(&value));
            ExitCode::SUCCESS
        }
        Ok(value) => emit(json!({ "ok": true, "result": value })),
        Err(error) if human_extract => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
        Err(error) => fail(&error),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn parse_extract_accepts_url_id_out_and_typed_options() {
        let Some(Command::Extract { extractor, url, id, out, timeout_ms, options, json }) =
            parse(&args(&[
                "extract",
                "--extractor",
                "twitter.tweet",
                "https://x.com/u/status/42",
                "-o",
                "out",
                "--timeout",
                "5000",
                "--option",
                "images=false",
                "--format",
                "bv*+ba/b",
                "--json",
            ]))
        else {
            panic!("extract command must parse");
        };
        assert_eq!(extractor, "twitter.tweet");
        assert_eq!(url.as_deref(), Some("https://x.com/u/status/42"));
        assert_eq!(id, None);
        assert_eq!(out.as_deref(), Some("out"));
        assert_eq!(timeout_ms, Some(5000));
        assert_eq!(options["images"], json!(false));
        assert_eq!(options["format"], json!("bv*+ba/b"));
        assert!(json);
    }

    #[test]
    fn parse_extract_accepts_params_object_and_bare_id() {
        let Some(Command::Extract { url, id, options, .. }) = parse(&args(&[
            "extract",
            "--extractor",
            "twitter.tweet",
            "--id",
            "42",
            "--params",
            r#"{"images":false}"#,
            "--option",
            "region=intl",
        ])) else {
            panic!("extract command must parse");
        };
        assert_eq!(url, None);
        assert_eq!(id.as_deref(), Some("42"));
        assert_eq!(options["images"], json!(false));
        assert_eq!(options["region"], json!("intl"));
    }

    #[test]
    fn parse_extract_requires_an_explicit_extractor() {
        assert!(parse(&args(&["extract", "https://x.com/u/status/42"])).is_none());
        assert!(parse(&args(&["extract", "--extractor", "twitter.tweet", "--bogus"])).is_none());
    }

    #[test]
    fn render_extraction_lists_kind_files_and_metadata() {
        let rendered = render_extraction(&json!({
            "kind": "post",
            "source": { "extractor": "twitter.tweet", "platform": "twitter", "url": "https://x.com/u/status/42" },
            "files": [{ "path": "/out/twitter-42.md", "role": "text", "bytes": 12 }],
            "metadata": { "title": "hello", "empty": "" }
        }));
        assert!(rendered.contains("Kind: post"));
        assert!(rendered.contains("File (text): /out/twitter-42.md — 12 bytes"));
        assert!(rendered.contains("title: hello"));
        assert!(!rendered.contains("empty"));
    }
}
