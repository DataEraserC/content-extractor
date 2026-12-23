//! Content extraction protocol and its effect seam.
//!
//! Extraction is split into two sides of one boundary:
//!
//! * a [`ContentExtractor`] is pure protocol logic — it decides what to fetch,
//!   how to parse a response, which metadata to emit and which files to write;
//! * an [`ExtractContext`] performs the effects: HTTP, filesystem writes,
//!   spawning an external tool. `extractor-abi` implements it on a real
//!   machine, while tests can supply an in-memory fake.
//!
//! The protocol layer owns no state root, clock, process or socket. A request
//! names an extractor explicitly; there is no dispatch fallback here, matching
//! [`crate::registry`].
//!
//! ## Result shape
//!
//! The wire shape matches the long-standing JS contract: `kind`, `source`,
//! `files`, an open `metadata` map, and extractor-private `extra`. File paths
//! are absolute and confined to the request's `outDir`; cookie values never
//! appear in any field.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::content::ContentKind;
use crate::error::{Error, Result};

/// A request to run one explicitly chosen extractor.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractRequest {
    /// Explicitly chosen extractor id (e.g. `twitter.video`). Empty means the
    /// caller forgot to choose; the service refuses with the candidate hint.
    #[serde(default)]
    pub extractor: String,
    /// Page or resource URL.
    #[serde(default)]
    pub url: Option<String>,
    /// Bare resource id for extractors that accept one.
    #[serde(default)]
    pub id: Option<String>,
    /// Extractor-specific options. `params` is accepted as a legacy alias.
    #[serde(default, alias = "params")]
    pub options: Value,
    /// Output directory. Required for extraction; the CLI supplies its default.
    #[serde(default)]
    pub out_dir: Option<String>,
    /// Hard deadline spanning every fetch and write, in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl ExtractRequest {
    /// Normalize the URL/id pair passed to an extractor.
    #[must_use]
    pub fn input(&self) -> ExtractInput {
        ExtractInput {
            url: self.url.clone().unwrap_or_default(),
            id: self.id.clone().unwrap_or_default(),
            options: self.options.clone(),
        }
    }
}

/// What a content extractor receives as input.
#[derive(Debug, Clone, Default)]
pub struct ExtractInput {
    pub url: String,
    pub id: String,
    pub options: Value,
}

impl ExtractInput {
    /// Read a string option.
    #[must_use]
    pub fn option_str(&self, key: &str) -> Option<&str> {
        self.options.get(key).and_then(Value::as_str)
    }

    /// Read a boolean option.
    #[must_use]
    pub fn option_bool(&self, key: &str) -> Option<bool> {
        self.options.get(key).and_then(Value::as_bool)
    }
}

/// One HTTP response as exposed to a protocol extractor.
#[derive(Debug, Clone)]
pub struct FetchResponse {
    pub status: u16,
    /// Value of the response's `content-type` header, or empty when absent.
    pub content_type: String,
    pub body: Vec<u8>,
}

impl FetchResponse {
    /// True for 2xx status codes.
    #[must_use]
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Parse the body as JSON, preserving the HTTP error class.
    pub fn json(&self) -> Result<Value> {
        serde_json::from_slice(&self.body)
            .map_err(|error| Error::http(format!("bad JSON in response: {error}")))
    }
}

/// Result of running an external binary through the host effect layer.
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// The effects a content extractor may request from its host.
///
/// The trait deliberately exposes no ambient clock, environment or process
/// API: the host owns the deadline, resolves binaries and writes inside
/// `out_dir`. Implementations must keep cookie headers out of logs and errors.
pub trait ExtractContext {
    /// Absolute output directory; every written path lives under it.
    fn out_dir(&self) -> &Path;

    /// Milliseconds remaining before the request's overall deadline.
    fn remaining_ms(&self) -> u64;

    /// Build a `Cookie:` header scoped to `url` from the active credential.
    /// Empty when there is no credential. SECRET: send it only to the site it
    /// belongs to, never include it in a result or metadata.
    fn cookie_header(&self, _url: &str) -> String {
        String::new()
    }

    /// Perform one bounded HTTP GET.
    fn fetch(&self, url: &str, headers: &[(&str, &str)]) -> Result<FetchResponse>;

    /// Stream one HTTP GET into `path` and return the number of bytes written.
    /// A failed download must not leave a partial file behind.
    fn download(&self, url: &str, headers: &[(&str, &str)], path: &Path) -> Result<u64>;

    /// Write bytes to `path` (confined to [`Self::out_dir`]).
    fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()>;

    /// Remove `path` if it exists (confined to [`Self::out_dir`]).
    fn remove_file(&self, _path: &Path) {}

    /// Resolve the final URL after HTTP redirects. Hosts that cannot expose
    /// redirect targets return the input unchanged.
    fn resolve_redirect(&self, url: &str) -> Result<String> {
        Ok(url.to_string())
    }

    /// Materialize the active credential as a private Netscape cookie file for
    /// an external tool, or `None` when the host has no credential/effect seam.
    /// The caller must pass the returned path to [`Self::remove_file`] when it
    /// is done so the secret does not linger in the output directory.
    fn cookie_file(&self) -> Result<Option<std::path::PathBuf>> {
        Ok(None)
    }

    /// Ask the host to wait between retries, without exceeding the overall
    /// request deadline. Hosts without a clock seam return immediately.
    fn sleep(&self, _ms: u64) {}

    /// Run an external dependency with a hard deadline. The extractor owns the
    /// argv and parses stdout; the host resolves the binary and enforces the
    /// timeout. Default: this host has no tool runner.
    fn run_tool(&self, _tool: &str, _args: &[String]) -> Result<ToolOutput> {
        Err(Error::channel("this host cannot run external tools"))
    }

    /// Run an external dependency with a timeout no longer than `timeout_ms`,
    /// still bounded by the overall request deadline. Hosts without a
    /// per-call timeout delegate to [`Self::run_tool`].
    fn run_tool_with_timeout(
        &self,
        tool: &str,
        args: &[String],
        _timeout_ms: u64,
    ) -> Result<ToolOutput> {
        self.run_tool(tool, args)
    }
}

/// One artifact produced by extraction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractFile {
    pub path: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// Provenance of an extraction result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractSource {
    pub extractor: String,
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Open metadata map: conventions are documented per extractor, not enforced.
pub type Metadata = Map<String, Value>;

/// The result of one extraction.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractResult {
    pub kind: ContentKind,
    pub source: ExtractSource,
    pub files: Vec<ExtractFile>,
    pub metadata: Metadata,
    #[serde(default = "empty_extra")]
    pub extra: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<usize>,
}

fn empty_extra() -> Value {
    Value::Object(Map::new())
}

impl ExtractResult {
    /// Build a result with the open map defaults filled in.
    #[must_use]
    pub fn new(
        kind: ContentKind,
        source: ExtractSource,
        files: Vec<ExtractFile>,
        metadata: Metadata,
    ) -> Self {
        Self {
            kind,
            source,
            files,
            metadata,
            extra: empty_extra(),
            account_id: None,
            attempt: None,
        }
    }

    /// Attach extractor-private payload (kept out of the `.meta.json` sidecar
    /// unless an extractor chooses otherwise).
    #[must_use]
    pub fn with_extra(mut self, extra: Value) -> Self {
        self.extra = extra;
        self
    }
}

/// A native content extractor's protocol implementation.
///
/// A platform advertises the descriptor through [`Provider::extractors`] and
/// supplies the matching implementation through
/// [`Provider::content_extractors`]. The registry checks the id exists before
/// dispatching, so selection stays explicit.
///
/// [`Provider::extractors`]: crate::provider::Provider::extractors
/// [`Provider::content_extractors`]: crate::provider::Provider::content_extractors
pub trait ContentExtractor: Send + Sync {
    /// The descriptor this implementation serves.
    fn descriptor(&self) -> crate::content::ExtractorInfo;

    /// Run extraction through `ctx` for the host's effects.
    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult>;
}

/// Build a relative path inside the host's output directory.
#[must_use]
pub fn out_path(ctx: &dyn ExtractContext, name: &str) -> std::path::PathBuf {
    ctx.out_dir().join(name)
}
