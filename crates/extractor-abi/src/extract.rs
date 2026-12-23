//! Real effects for content extraction.
//!
//! [`extractor_core::extract::ExtractContext`] is implemented here so protocol
//! extractors never touch the filesystem, environment, clock, network or child
//! processes themselves. This module owns:
//!
//! * bounded HTTP fetches and streaming downloads with the request deadline;
//! * output writes confined to the request's `outDir`;
//! * one external tool call with a hard deadline and process-group kill.
//!
//! Cookie headers are built only when the caller supplied a jar and only for
//! the matching URL; they are never placed in results, logs or errors.

use std::fs::{self, OpenOptions};
use std::net::{SocketAddr, ToSocketAddrs};

/// Resolve names with IPv4 addresses first. Some CDNs publish AAAA records
/// that black-hole connections on this host; trying those before the working
/// A record burns the whole request deadline. IPv6 remains as a fallback.
#[derive(Debug)]
struct Ipv4FirstResolver;

impl reqwest::dns::Resolve for Ipv4FirstResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addresses = (host.as_str(), 0u16)
                .to_socket_addrs()
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })?;
            let mut addresses: Vec<SocketAddr> = addresses.collect();
            addresses.sort_by_key(|address| if address.is_ipv4() { 0 } else { 1 });
            let addresses: reqwest::dns::Addrs = Box::new(addresses.into_iter());
            Ok(addresses)
        })
    }
}

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use extractor_core::error::{Error, Result};
use extractor_core::extract::{ExtractContext, FetchResponse, ToolOutput};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) struct HostExtractContext {
    out_dir: PathBuf,
    deadline: Instant,
    cookie_jar: Option<String>,
    now_unix: i64,
    client: reqwest::blocking::Client,
}

impl HostExtractContext {
    pub(crate) fn new(
        out_dir: PathBuf,
        deadline: Instant,
        cookie_jar: Option<String>,
        now_unix: i64,
    ) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .dns_resolver(std::sync::Arc::new(Ipv4FirstResolver))
            .build()
            .map_err(|error| Error::http(format!("cannot build HTTP client: {error}")))?;
        let out_dir = fs::canonicalize(&out_dir)
            .map_err(|error| Error::io(format!("cannot resolve {}: {error}", out_dir.display())))?;
        Ok(Self { out_dir, deadline, cookie_jar, now_unix, client })
    }

    fn request_timeout(&self, url: &str) -> Result<Duration> {
        let remaining = self.remaining_ms();
        if remaining == 0 {
            return Err(Error::http(format!("request timed out before fetching {url}")));
        }
        Ok(Duration::from_millis(remaining))
    }

    fn request(&self, url: &str, headers: &[(&str, &str)]) -> Result<reqwest::blocking::Response> {
        let timeout = self.request_timeout(url)?;
        let mut request = self.client.get(url).timeout(timeout);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send().map_err(|error| {
            if error.is_timeout() {
                Error::http(format!("GET {url} timed out"))
            } else {
                Error::http(format!("GET {url} failed: {error}"))
            }
        })
    }

    /// Resolve `path` inside `out_dir`, creating its parent without following
    /// an existing symlink out of the output directory.
    fn resolve_target(&self, path: &Path) -> Result<PathBuf> {
        if !path.is_absolute() {
            return Err(Error::io(format!(
                "output path must be absolute: {}",
                path.display()
            )));
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(Error::io(format!(
                "output path escapes the output directory: {}",
                path.display()
            )));
        }
        if !path.starts_with(&self.out_dir) {
            return Err(Error::io(format!(
                "output path is outside the output directory: {}",
                path.display()
            )));
        }
        let parent = path
            .parent()
            .ok_or_else(|| Error::io(format!("output path has no parent: {}", path.display())))?;
        let name = path
            .file_name()
            .ok_or_else(|| Error::io(format!("output path has no file name: {}", path.display())))?;

        let mut ancestor = parent;
        loop {
            if ancestor.exists() {
                let real = fs::canonicalize(ancestor).map_err(|error| {
                    Error::io(format!("cannot resolve {}: {error}", ancestor.display()))
                })?;
                if !real.starts_with(&self.out_dir) {
                    return Err(Error::io(format!(
                        "output path resolves outside the output directory: {}",
                        path.display()
                    )));
                }
                break;
            }
            ancestor = ancestor.parent().ok_or_else(|| {
                Error::io(format!(
                    "output path has no existing parent: {}",
                    path.display()
                ))
            })?;
        }
        fs::create_dir_all(parent).map_err(|error| {
            Error::io(format!("cannot create {}: {error}", parent.display()))
        })?;
        let real_parent = fs::canonicalize(parent)
            .map_err(|error| Error::io(format!("cannot resolve {}: {error}", parent.display())))?;
        if !real_parent.starts_with(&self.out_dir) {
            return Err(Error::io(format!(
                "output path resolves outside the output directory: {}",
                path.display()
            )));
        }
        Ok(real_parent.join(name))
    }

    fn temp_path(&self, target: &Path) -> PathBuf {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = target
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("output");
        let temp_name = format!(".{name}.{}.{counter}.part", std::process::id());
        target.with_file_name(temp_name)
    }
}

impl ExtractContext for HostExtractContext {
    fn out_dir(&self) -> &Path {
        &self.out_dir
    }

    fn remaining_ms(&self) -> u64 {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        remaining.as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn cookie_header(&self, url: &str) -> String {
        match &self.cookie_jar {
            Some(jar) if !jar.is_empty() => {
                extractor_core::cookies::cookie_header_for_url(jar, url, self.now_unix)
            }
            _ => String::new(),
        }
    }

    fn fetch(&self, url: &str, headers: &[(&str, &str)]) -> Result<FetchResponse> {
        let response = self.request(url, headers)?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = response
            .bytes()
            .map_err(|error| Error::http(format!("cannot read response body from {url}: {error}")))?
            .to_vec();
        Ok(FetchResponse { status, content_type, body })
    }

    fn download(&self, url: &str, headers: &[(&str, &str)], path: &Path) -> Result<u64> {
        let target = self.resolve_target(path)?;
        let mut response = self.request(url, headers)?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(Error::http(format!(
                "HTTP {status} downloading {url}"
            )));
        }
        let temp = self.temp_path(&target);
        let result = (|| -> Result<u64> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
                .map_err(|error| {
                    Error::io(format!("cannot create {}: {error}", temp.display()))
                })?;
            let mut buffer = [0u8; 64 * 1024];
            let mut total = 0u64;
            loop {
                let read = response.read(&mut buffer).map_err(|error| {
                    Error::io(format!("cannot read {url}: {error}"))
                })?;
                if read == 0 {
                    break;
                }
                file.write_all(&buffer[..read]).map_err(|error| {
                    Error::io(format!("cannot write {}: {error}", temp.display()))
                })?;
                total += read as u64;
            }
            file.flush()
                .map_err(|error| Error::io(format!("cannot flush {}: {error}", temp.display())))?;
            drop(file);
            fs::rename(&temp, &target).map_err(|error| {
                Error::io(format!("cannot move download into {}: {error}", target.display()))
            })?;
            Ok(total)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let target = self.resolve_target(path)?;
        let temp = self.temp_path(&target);
        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
                .map_err(|error| {
                    Error::io(format!("cannot create {}: {error}", temp.display()))
                })?;
            file.write_all(bytes)
                .map_err(|error| Error::io(format!("cannot write {}: {error}", temp.display())))?;
            file.flush()
                .map_err(|error| Error::io(format!("cannot flush {}: {error}", temp.display())))?;
            drop(file);
            fs::rename(&temp, &target).map_err(|error| {
                Error::io(format!("cannot move file into {}: {error}", target.display()))
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    fn resolve_redirect(&self, url: &str) -> Result<String> {
        let client = reqwest::blocking::Client::builder()
            .dns_resolver(std::sync::Arc::new(Ipv4FirstResolver))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| Error::http(format!("cannot build HTTP client: {error}")))?;
        let mut current = url.to_string();
        for _ in 0..10 {
            let response = client
                .get(&current)
                .timeout(self.request_timeout(&current)?)
                .send()
                .map_err(|error| Error::http(format!("GET {current} failed: {error}")))?;
            if response.status().is_redirection() {
                if let Some(location) = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                {
                    let base = reqwest::Url::parse(&current)
                        .map_err(|error| Error::http(format!("invalid URL {current}: {error}")))?;
                    current = base
                        .join(location)
                        .map_err(|error| Error::http(format!("invalid redirect from {current}: {error}")))?
                        .to_string();
                    continue;
                }
            }
            return Ok(current);
        }
        Err(Error::http(format!("too many redirects resolving {url}")))
    }

    fn cookie_file(&self) -> Result<Option<PathBuf>> {
        let Some(jar) = self.cookie_jar.as_deref().filter(|text| !text.trim().is_empty()) else {
            return Ok(None);
        };
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = self
            .out_dir
            .join(format!(".cookies-{}-{counter}.txt", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options
            .open(&path)
            .map_err(|error| Error::io(format!("cannot create cookie file: {error}")))?;
        if let Err(error) = file.write_all(jar.as_bytes()).and_then(|()| file.flush()) {
            let _ = fs::remove_file(&path);
            return Err(Error::io(format!("cannot write cookie file: {error}")));
        }
        Ok(Some(path))
    }

    fn sleep(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms.min(self.remaining_ms())));
    }

    fn remove_file(&self, path: &Path) {

        let confined = path.is_absolute()
            && path.starts_with(&self.out_dir)
            && !path
                .components()
                .any(|component| matches!(component, Component::ParentDir));
        if confined {
            let _ = fs::remove_file(path);
        }
    }

    fn run_tool(&self, tool: &str, args: &[String]) -> Result<ToolOutput> {
        self.run_tool_until(tool, args, self.deadline)
    }

    fn run_tool_with_timeout(
        &self,
        tool: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<ToolOutput> {
        let cap = Instant::now()
            .checked_add(Duration::from_millis(timeout_ms))
            .unwrap_or(self.deadline);
        self.run_tool_until(tool, args, self.deadline.min(cap))
    }
}

impl HostExtractContext {
    /// Spawn one external tool in its own process group and wait until
    /// `deadline`; a timeout kills the whole group.
    fn run_tool_until(
        &self,
        tool: &str,
        args: &[String],
        deadline: Instant,
    ) -> Result<ToolOutput> {
        if deadline <= Instant::now() {
            return Ok(ToolOutput {
                code: 1,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: true,
            });
        }
        let resolved = resolve_tool(tool);
        let mut command = Command::new(&resolved);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let child = command
            .spawn()
            .map_err(|error| Error::channel(format!("cannot run {tool}: {error}")))?;
        let pid = child.id();
        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = child.wait_with_output();
            let _ = tx.send(result);
        });
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(Ok(output)) => {
                let _ = waiter.join();
                Ok(ToolOutput {
                    code: output.status.code().unwrap_or(1),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                    timed_out: false,
                })
            }
            Ok(Err(error)) => {
                let _ = waiter.join();
                Err(Error::io(format!("cannot wait for {tool}: {error}")))
            }
            Err(RecvTimeoutError::Timeout) => {
                kill_process_tree(pid);
                match rx.recv_timeout(Duration::from_secs(5)) {
                    Ok(Ok(output)) => {
                        let _ = waiter.join();
                        Ok(ToolOutput {
                            code: output.status.code().unwrap_or(137),
                            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                            timed_out: true,
                        })
                    }
                    Ok(Err(error)) => Err(Error::io(format!("cannot wait for {tool}: {error}"))),
                    Err(_) => Ok(ToolOutput {
                        code: 137,
                        stdout: String::new(),
                        stderr: String::new(),
                        timed_out: true,
                    }),
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = waiter.join();
                Err(Error::other(format!("{tool} exited without a status")))
            }
        }
    }
}

/// Resolve an external binary: configured path wins, otherwise PATH plus the
/// standard NixOS per-user/system profile directories. A bare name that is not
/// found is returned unchanged so `Command::new` reports the usual error.
fn resolve_tool(tool: &str) -> String {
    if tool.contains('/') {
        return tool.to_string();
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join(".nix-profile/bin"));
    }
    if let Some(user) = std::env::var_os("USER") {
        dirs.push(PathBuf::from(format!(
            "/etc/profiles/per-user/{}/bin",
            user.to_string_lossy()
        )));
    }
    dirs.push(PathBuf::from("/run/current-system/sw/bin"));
    for dir in dirs {
        let candidate = dir.join(tool);
        if is_executable(&candidate) {
            return candidate.display().to_string();
        }
    }
    tool.to_string()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(unix)]
fn kill_process_tree(pid: u32) {
    // The child was started as its own process group, so the negative pid
    // reaches helpers it spawned (e.g. ffmpeg under yt-dlp).
    let _ = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
}

#[cfg(not(unix))]
fn kill_process_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "extractor-host-context-{tag}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn context(dir: &Path, timeout_ms: u64) -> HostExtractContext {
        HostExtractContext::new(
            fs::canonicalize(dir).unwrap(),
            Instant::now() + Duration::from_millis(timeout_ms),
            Some(
                ".example.com\tTRUE\t/\tTRUE\t0\tsession\tsecret-value\n".to_string(),
            ),
            1_000,
        )
        .unwrap()
    }

    #[test]
    fn writes_are_confined_and_cookie_header_is_host_scoped() {
        let dir = fresh_dir("confine");
        let ctx = context(&dir, 5_000);
        ctx.write_file(&ctx.out_dir().join("ok.txt"), b"hello").unwrap();
        assert_eq!(fs::read_to_string(dir.join("ok.txt")).unwrap(), "hello");

        let outside = dir.parent().unwrap().join("outside.txt");
        let error = ctx.write_file(&outside, b"no").unwrap_err().to_string();
        assert!(error.contains("outside"));

        let escape = ctx.out_dir().join("..").join("escape.txt");
        assert!(ctx.write_file(&escape, b"no").is_err());

        assert!(!ctx.cookie_header("https://example.com/x").is_empty());
        assert!(ctx.cookie_header("https://elsewhere.com/x").is_empty());
        assert!(ctx.cookie_header("http://example.com/x").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_runner_captures_output_and_enforces_the_deadline() {
        let dir = fresh_dir("tool");
        let ctx = context(&dir, 5_000);
        let ok = ctx
            .run_tool(
                "sh",
                &["-c".to_string(), "printf out; printf err >&2".to_string()],
            )
            .unwrap();
        assert_eq!(ok.code, 0);
        assert_eq!(ok.stdout, "out");
        assert_eq!(ok.stderr, "err");
        assert!(!ok.timed_out);

        let short = context(&dir, 150);
        let timed = short
            .run_tool("sh", &["-c".to_string(), "sleep 10".to_string()])
            .unwrap();
        assert!(timed.timed_out);
        let _ = fs::remove_dir_all(&dir);
    }
}
