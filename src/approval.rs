//! Client for the clear-yes approval service used by `cai job` when a request
//! carries a `price_limit` and no free/plan offer can run.
//!
//! Security and contract invariants:
//! - Only loopback HTTP (`http://127.0.0.1:<port>` or `http://localhost:<port>`)
//!   is accepted. TCP connects to `127.0.0.1:<port>` while preserving the exact
//!   `Host` header required by the service.
//! - Caller secrets and approval tokens are wrapped in redacted types whose
//!   `Debug`/`Display` never reveal their values, and are never written to disk,
//!   stderr, or error messages.
//! - Money conversion between decimal USD strings and whole micro-dollars is
//!   exact integer arithmetic without floating point; more than 6 decimals is
//!   refused with exit code 2.
//! - A request's `price_limit` only lowers: it never raises an approval's bound.
//! - No harness or cage is started for paid work. The next model is tried only
//!   after a settled, unusable answer. Never repeat after `not_confirmed` or
//!   after a `repeat` reply without content.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cai_m::{BillingForm, Catalog, OrderType, Zone};
use caih::error::{ErrorInfo, ErrorKind};
use caih::proc::{SignalGuard, pending_signal};
use data_encoding::BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::ask::InputFile;
use crate::job::sha256_hex;
use crate::job_files::{self, Want};
use crate::run::{RunRecordInput, append_run_record, build_run_record};

/// Maximum safe integer allowed by the approval contract (`2^53 - 1`).
pub(crate) const MAX_SAFE_INT: u64 = 9_007_199_254_740_991;

/// Hard cap on HTTP response bodies read from the local approval service.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of models permitted in one `TaskPart` by `request.schema.json`.
const MAX_PART_MODELS: usize = 8;

/// Maximum long-poll duration supported by `GET /api/requests/{id}?wait=N`.
const MAX_POLL_SECS: u64 = 60;

/// Cap on exponential backoff between transient errors while polling.
const MAX_BACKOFF: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Exact money conversion (no floating point)
// ---------------------------------------------------------------------------

/// Parsed `price_limit` from `job-request.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobPriceLimit {
    /// Absent or null: only free/plan offers may run.
    None,
    /// `"any"`: adds no bound of its own; the service approval still binds.
    Any,
    /// Exact upper limit in whole micro-dollars (`1 USD = 1_000_000`).
    AmountMicroUsd(u64),
}

/// Convert a decimal USD string matching `^(0|[1-9][0-9]*)(\.[0-9]+)?$` into
/// exact whole micro-dollars without floating point. Rejects more than 6
/// fractional digits or amounts above `MAX_SAFE_INT`.
pub(crate) fn parse_usd_to_microusd(raw: &str) -> Result<u64> {
    if raw.is_empty() {
        bail!("price_limit amount must not be empty");
    }
    let (whole_str, frac_str) = match raw.split_once('.') {
        Some((w, f)) => {
            if f.is_empty() || f.contains('.') {
                bail!("price_limit amount {raw:?} is not a valid decimal");
            }
            (w, f)
        }
        None => (raw, ""),
    };
    if whole_str.is_empty() || !whole_str.bytes().all(|b| b.is_ascii_digit()) {
        bail!("price_limit amount {raw:?} is not a valid decimal");
    }
    if whole_str.len() > 1 && whole_str.starts_with('0') {
        bail!("price_limit amount {raw:?} must not have leading zeros");
    }
    if !frac_str.bytes().all(|b| b.is_ascii_digit()) {
        bail!("price_limit amount {raw:?} is not a valid decimal");
    }
    if frac_str.len() > 6 {
        bail!("price_limit amount {raw:?} has more than 6 decimal places");
    }
    let whole: u64 = whole_str
        .parse()
        .with_context(|| format!("price_limit amount {raw:?} overflows"))?;
    let mut frac: u64 = 0;
    for b in frac_str.bytes() {
        frac = frac * 10 + u64::from(b - b'0');
    }
    let scale = 10u64.pow(6 - frac_str.len() as u32);
    let total = whole
        .checked_mul(1_000_000)
        .and_then(|v| v.checked_add(frac * scale))
        .with_context(|| format!("price_limit amount {raw:?} overflows"))?;
    if total > MAX_SAFE_INT {
        bail!("price_limit amount {raw:?} exceeds maximum safe micro-dollar value");
    }
    Ok(total)
}

/// Format whole micro-dollars as an exact decimal USD string matching
/// `^(0|[1-9][0-9]*)(\.[0-9]+)?$` with trailing fractional zeros stripped.
pub(crate) fn format_microusd_to_usd(microusd: u64) -> String {
    let whole = microusd / 1_000_000;
    let frac = microusd % 1_000_000;
    if frac == 0 {
        return whole.to_string();
    }
    let mut frac_str = format!("{frac:06}");
    while frac_str.ends_with('0') {
        frac_str.pop();
    }
    format!("{whole}.{frac_str}")
}

// ---------------------------------------------------------------------------
// Redacted secret wrappers
// ---------------------------------------------------------------------------

/// Caller secret read from `CAI_CALLER_FILE`. Never printed in Debug/Display.
#[derive(Clone)]
struct Secret(String);

impl Secret {
    fn new(value: String, label: &str) -> Result<Self> {
        validate_header_secret(&value, label)?;
        Ok(Self(value))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Approval-scoped token returned by the service. Never printed in Debug/Display.
#[derive(Clone)]
struct ApprovalToken(String);

impl ApprovalToken {
    fn new(value: String) -> Result<Self> {
        validate_header_secret(&value, "approval token")?;
        Ok(Self(value))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApprovalToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for ApprovalToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

fn validate_header_secret(value: &str, label: &str) -> Result<()> {
    if value.is_empty() {
        bail!("{label} is empty");
    }
    if value
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == b'\0')
    {
        bail!("{label} contains invalid control characters");
    }
    Ok(())
}

/// Read the caller secret from `path`, trimming only trailing newlines.
/// Error messages never include file contents.
fn read_caller_secret(path: &Path) -> Result<Secret> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read CAI_CALLER_FILE {}", path.display()))?;
    let trimmed = raw.trim_end_matches(['\r', '\n']).to_owned();
    Secret::new(trimmed, "CAI_CALLER_FILE secret")
}

// ---------------------------------------------------------------------------
// Configuration: CAI_APPROVAL_URL
// ---------------------------------------------------------------------------

/// Validated loopback approval service URL (`http://127.0.0.1:<port>` or
/// `http://localhost:<port>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalUrl {
    host_header: String,
    port: u16,
}

impl ApprovalUrl {
    /// Strictly accept only `http://127.0.0.1:<port>` or `http://localhost:<port>`
    /// (with an optional single trailing `/`). Rejects https, non-loopback hosts,
    /// userinfo, paths, queries, fragments, and whitespace.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let rest = raw
            .strip_prefix("http://")
            .with_context(|| "CAI_APPROVAL_URL must start with http://")?;
        let host_port = rest.strip_suffix('/').unwrap_or(rest);
        if host_port.is_empty()
            || host_port
                .bytes()
                .any(|b| matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\') || b.is_ascii_whitespace())
        {
            bail!("CAI_APPROVAL_URL must be http://127.0.0.1:<port> or http://localhost:<port>");
        }
        let (host, port_str) = host_port
            .split_once(':')
            .with_context(|| "CAI_APPROVAL_URL must include an explicit port")?;
        if host != "127.0.0.1" && host != "localhost" {
            bail!("CAI_APPROVAL_URL host must be 127.0.0.1 or localhost");
        }
        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            bail!("CAI_APPROVAL_URL port must be a valid decimal number");
        }
        let port: u16 = port_str
            .parse()
            .with_context(|| "CAI_APPROVAL_URL port is out of range")?;
        if port == 0 {
            bail!("CAI_APPROVAL_URL port must be between 1 and 65535");
        }
        Ok(Self {
            host_header: format!("{host}:{port}"),
            port,
        })
    }

    fn socket_addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }
}

// ---------------------------------------------------------------------------
// Strict `--wanted FILE` contract types
// ---------------------------------------------------------------------------

/// Output media type enum matching `request.schema.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MediaType {
    Text,
    Image,
    Video,
    AudioSpeech,
    AudioMusic,
    Other,
}

/// `Wanted` object matching `request.schema.json` exactly (closed object).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApprovalWanted {
    pub(crate) media_type: MediaType,
    pub(crate) count: Option<u64>,
    pub(crate) width: Option<u64>,
    pub(crate) height: Option<u64>,
    pub(crate) length_seconds: Option<u64>,
    pub(crate) speech_characters: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sound: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) frames_per_second: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) quality_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) text_tokens_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) text_tokens_out: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) input_pictures: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) input_film_seconds: Option<u64>,
}

impl ApprovalWanted {
    pub(crate) fn default_text() -> Self {
        Self {
            media_type: MediaType::Text,
            count: None,
            width: None,
            height: None,
            length_seconds: None,
            speech_characters: None,
            sound: None,
            frames_per_second: None,
            quality_step: None,
            text_tokens_in: None,
            text_tokens_out: None,
            input_pictures: None,
            input_film_seconds: None,
        }
    }

    fn validate(&self) -> Result<()> {
        for (name, val) in [
            ("count", self.count),
            ("width", self.width),
            ("height", self.height),
            ("length_seconds", self.length_seconds),
            ("speech_characters", self.speech_characters),
            ("frames_per_second", self.frames_per_second),
            ("text_tokens_in", self.text_tokens_in),
            ("text_tokens_out", self.text_tokens_out),
            ("input_pictures", self.input_pictures),
            ("input_film_seconds", self.input_film_seconds),
        ] {
            if let Some(n) = val
                && (n == 0 || n > MAX_SAFE_INT)
            {
                bail!("wanted field {name:?} must be between 1 and {MAX_SAFE_INT}");
            }
        }
        if let Some(q) = &self.quality_step {
            let len = q.chars().count();
            if len == 0 || len > 32 {
                bail!("wanted field \"quality_step\" must be 1..=32 characters");
            }
        }
        Ok(())
    }
}

fn default_one() -> u64 {
    1
}

/// Optional `--wanted FILE` JSON input (closed object).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WantedFile {
    #[serde(default = "ApprovalWanted::default_text")]
    pub(crate) wanted: ApprovalWanted,
    #[serde(default = "default_one")]
    pub(crate) max_calls: u64,
    #[serde(default = "default_one")]
    pub(crate) max_rounds: u64,
}

impl Default for WantedFile {
    fn default() -> Self {
        Self {
            wanted: ApprovalWanted::default_text(),
            max_calls: 1,
            max_rounds: 1,
        }
    }
}

impl WantedFile {
    fn validate(&self) -> Result<()> {
        if self.max_calls == 0 || self.max_calls > MAX_SAFE_INT {
            bail!("wanted max_calls must be between 1 and {MAX_SAFE_INT}");
        }
        if self.max_rounds == 0 || self.max_rounds > MAX_SAFE_INT {
            bail!("wanted max_rounds must be between 1 and {MAX_SAFE_INT}");
        }
        self.wanted.validate()
    }
}

/// Load and strictly validate `--wanted FILE`.
pub(crate) fn load_wanted_file(path: &Path) -> Result<WantedFile> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read --wanted file {}", path.display()))?;
    let parsed: WantedFile = serde_json::from_str(&raw)
        .with_context(|| format!("invalid --wanted file {}", path.display()))?;
    parsed.validate()?;
    Ok(parsed)
}

// ---------------------------------------------------------------------------
// Deterministic identifiers and call payload
// ---------------------------------------------------------------------------

fn hash_fields(domain: &str, fields: &[&str]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0u8]);
    for field in fields {
        let len = field.len() as u64;
        hasher.update(len.to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hasher.finalize().into()
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Derive a deterministic `step_id` with UUIDv7 shape matching
/// `^step_[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$`.
pub(crate) fn derive_step_id(order_id: &str, slice_id: &str, item_id: &str, step: &str) -> String {
    let digest = hash_fields("cai-job-step-v1", &[order_id, slice_id, item_id, step]);
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    // Set UUID version 7 and RFC 4122 variant bits.
    b[6] = (b[6] & 0x0f) | 0x70;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "step_{}-{}-{}-{}-{}",
        hex_lower(&b[0..4]),
        hex_lower(&b[4..6]),
        hex_lower(&b[6..8]),
        hex_lower(&b[8..10]),
        hex_lower(&b[10..16]),
    )
}

/// Derive a deterministic idempotency key for `POST /api/requests`.
pub(crate) fn derive_request_idempotency_key(
    order_id: &str,
    slice_id: &str,
    item_id: &str,
    step: &str,
) -> String {
    let digest = hash_fields("cai-job-req-v1", &[order_id, slice_id, item_id, step]);
    format!("req_{}", hex_lower(&digest[..16]))
}

/// Derive a deterministic idempotency key for one paid call attempt.
///
/// Independent of the candidate list position: changing candidate order
/// between runs never turns an already-called model into a new paid call.
pub(crate) fn derive_call_idempotency_key(
    order_id: &str,
    slice_id: &str,
    item_id: &str,
    step: &str,
    provider: &str,
    model: &str,
    model_call_num: usize,
) -> String {
    let call_num = model_call_num.to_string();
    let digest = hash_fields(
        "cai-job-call-v1",
        &[
            order_id, slice_id, item_id, step, provider, model, &call_num,
        ],
    );
    format!("call_{}", hex_lower(&digest[..16]))
}

#[derive(Serialize)]
struct CallInputEntry<'a> {
    path: &'a str,
    media_type: &'a str,
    role: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<&'a str>,
    content_base64: String,
}

#[derive(Serialize)]
struct CallContentEnvelope<'a> {
    brief: &'a str,
    inputs: Vec<CallInputEntry<'a>>,
}

/// Serialize brief and checked input files deterministically so a rerun sends
/// identical bytes (matching the service's idempotency hash check).
fn build_call_content(brief: &str, inputs: &[InputFile]) -> Result<Vec<u8>> {
    let entries = inputs
        .iter()
        .map(|file| CallInputEntry {
            path: &file.path,
            media_type: &file.media_type,
            role: &file.role,
            language: file.language.as_deref(),
            content_base64: BASE64.encode(&file.bytes),
        })
        .collect();
    let envelope = CallContentEnvelope {
        brief,
        inputs: entries,
    };
    serde_json::to_vec(&envelope).context("cannot encode call content")
}

// ---------------------------------------------------------------------------
// Minimal loopback HTTP/1.1 client (safe Rust, no extra dependency)
// ---------------------------------------------------------------------------

enum HttpError {
    /// Signal interrupted the request.
    Interrupted,
    /// TCP connection failed before any request bytes were sent.
    Connect(String),
    /// Error after connecting/sending, or malformed HTTP response.
    Transport(String),
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

struct HttpClient<'a> {
    url: &'a ApprovalUrl,
    caller_secret: &'a Secret,
}

impl<'a> HttpClient<'a> {
    fn new(url: &'a ApprovalUrl, caller_secret: &'a Secret) -> Self {
        Self { url, caller_secret }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        approval_token: Option<&ApprovalToken>,
        body: Option<&[u8]>,
        read_timeout: Duration,
    ) -> std::result::Result<HttpResponse, HttpError> {
        self.request_inner(method, path, approval_token, body, read_timeout, false)
    }

    fn request_cleanup(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        read_timeout: Duration,
    ) -> std::result::Result<HttpResponse, HttpError> {
        self.request_inner(method, path, None, body, read_timeout, true)
    }

    fn request_inner(
        &self,
        method: &str,
        path: &str,
        approval_token: Option<&ApprovalToken>,
        body: Option<&[u8]>,
        read_timeout: Duration,
        allow_when_signalled: bool,
    ) -> std::result::Result<HttpResponse, HttpError> {
        if !allow_when_signalled && pending_signal() != 0 {
            return Err(HttpError::Interrupted);
        }
        let addr = self.url.socket_addr();
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|e| HttpError::Connect(format!("cannot connect to approval service: {e}")))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| HttpError::Connect(format!("cannot set write timeout: {e}")))?;
        stream
            .set_read_timeout(Some(read_timeout))
            .map_err(|e| HttpError::Connect(format!("cannot set read timeout: {e}")))?;

        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nx-caller-secret: {}\r\n",
            self.url.host_header,
            self.caller_secret.as_str(),
        );
        if let Some(tok) = approval_token {
            head.push_str(&format!("x-approval-token: {}\r\n", tok.as_str()));
        }
        if let Some(payload) = body {
            head.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        head.push_str("\r\n");

        write_all_checked(&mut stream, head.as_bytes())?;
        if let Some(payload) = body {
            write_all_checked(&mut stream, payload)?;
        }
        stream.flush().map_err(|e| map_io_err("write failed", e))?;

        read_http_response(&mut stream)
    }

    fn post_json(
        &self,
        path: &str,
        approval_token: Option<&ApprovalToken>,
        body: &Value,
        read_timeout: Duration,
    ) -> std::result::Result<HttpResponse, HttpError> {
        let payload = serde_json::to_vec(body)
            .map_err(|e| HttpError::Transport(format!("cannot serialize request body: {e}")))?;
        self.request("POST", path, approval_token, Some(&payload), read_timeout)
    }
}

fn map_io_err(ctx: &str, err: io::Error) -> HttpError {
    if err.kind() == io::ErrorKind::Interrupted || pending_signal() != 0 {
        HttpError::Interrupted
    } else {
        HttpError::Transport(format!("{ctx}: {err}"))
    }
}

fn write_all_checked(stream: &mut TcpStream, mut buf: &[u8]) -> std::result::Result<(), HttpError> {
    while !buf.is_empty() {
        match stream.write(buf) {
            Ok(0) => {
                return Err(HttpError::Transport(
                    "connection closed while writing".into(),
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted && pending_signal() == 0 => continue,
            Err(e) => return Err(map_io_err("write failed", e)),
        }
    }
    Ok(())
}

fn read_until_header_end(
    stream: &mut TcpStream,
) -> std::result::Result<(Vec<u8>, Vec<u8>), HttpError> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let leftover = buf.split_off(pos + 4);
            return Ok((buf, leftover));
        }
        if buf.len() > 64 * 1024 {
            return Err(HttpError::Transport(
                "HTTP response headers too large".into(),
            ));
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                return Err(HttpError::Transport(
                    "connection closed before HTTP headers ended".into(),
                ));
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted && pending_signal() == 0 => continue,
            Err(e) => return Err(map_io_err("read failed", e)),
        }
    }
}

fn read_more(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    cursor: &mut usize,
) -> std::result::Result<usize, HttpError> {
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(0),
            Ok(n) => {
                if *cursor > 0 && *cursor == buf.len() {
                    buf.clear();
                    *cursor = 0;
                }
                buf.extend_from_slice(&chunk[..n]);
                return Ok(n);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted && pending_signal() == 0 => continue,
            Err(e) => return Err(map_io_err("read failed", e)),
        }
    }
}

fn read_exact_buffered(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    cursor: &mut usize,
    len: usize,
) -> std::result::Result<Vec<u8>, HttpError> {
    if len > MAX_RESPONSE_BYTES {
        return Err(HttpError::Transport("HTTP response body too large".into()));
    }
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let avail = buf.len() - *cursor;
        if avail > 0 {
            let take = avail.min(len - out.len());
            out.extend_from_slice(&buf[*cursor..*cursor + take]);
            *cursor += take;
        } else if read_more(stream, buf, cursor)? == 0 {
            return Err(HttpError::Transport("unexpected EOF in HTTP body".into()));
        }
    }
    Ok(out)
}

fn read_line_buffered(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    cursor: &mut usize,
) -> std::result::Result<String, HttpError> {
    loop {
        if let Some(rel) = buf[*cursor..].windows(2).position(|w| w == b"\r\n") {
            let end = *cursor + rel;
            let line = String::from_utf8(buf[*cursor..end].to_vec())
                .map_err(|_| HttpError::Transport("invalid UTF-8 in chunk header".into()))?;
            *cursor = end + 2;
            return Ok(line);
        }
        if buf.len() - *cursor > 8192 {
            return Err(HttpError::Transport("chunk header line too long".into()));
        }
        if read_more(stream, buf, cursor)? == 0 {
            return Err(HttpError::Transport(
                "unexpected EOF in chunked body".into(),
            ));
        }
    }
}

fn read_chunked_body(
    stream: &mut TcpStream,
    mut buf: Vec<u8>,
) -> std::result::Result<Vec<u8>, HttpError> {
    let mut cursor = 0usize;
    let mut out = Vec::new();
    loop {
        let size_line = read_line_buffered(stream, &mut buf, &mut cursor)?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| HttpError::Transport("invalid HTTP chunk size".into()))?;
        if size == 0 {
            break;
        }
        if out.len().saturating_add(size) > MAX_RESPONSE_BYTES {
            return Err(HttpError::Transport("HTTP response body too large".into()));
        }
        let data = read_exact_buffered(stream, &mut buf, &mut cursor, size)?;
        out.extend_from_slice(&data);
        let crlf = read_exact_buffered(stream, &mut buf, &mut cursor, 2)?;
        if crlf != b"\r\n" {
            return Err(HttpError::Transport("missing CRLF after HTTP chunk".into()));
        }
    }
    Ok(out)
}

fn read_http_response(stream: &mut TcpStream) -> std::result::Result<HttpResponse, HttpError> {
    let (header_bytes, mut leftover) = read_until_header_end(stream)?;
    let header_str = std::str::from_utf8(&header_bytes)
        .map_err(|_| HttpError::Transport("non-UTF-8 HTTP headers".into()))?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| HttpError::Transport("empty HTTP response".into()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| HttpError::Transport("malformed HTTP status line".into()))?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let val = value.trim();
            if key == "content-length" {
                let parsed: usize = val
                    .parse()
                    .map_err(|_| HttpError::Transport("invalid Content-Length".into()))?;
                content_length = Some(parsed);
            } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }

    let body = if is_chunked {
        read_chunked_body(stream, leftover)?
    } else if let Some(len) = content_length {
        let mut cursor = 0usize;
        read_exact_buffered(stream, &mut leftover, &mut cursor, len)?
    } else {
        let mut chunk = [0u8; 8192];
        loop {
            if leftover.len() > MAX_RESPONSE_BYTES {
                return Err(HttpError::Transport("HTTP response body too large".into()));
            }
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => leftover.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted && pending_signal() == 0 => {
                    continue;
                }
                Err(e) => return Err(map_io_err("read failed", e)),
            }
        }
        leftover
    };

    Ok(HttpResponse { status, body })
}

fn parse_service_error(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "ERR_UNKNOWN".to_owned())
}

// ---------------------------------------------------------------------------
// Candidate selection from Catalog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaidCandidate {
    account: String,
    tier: String,
    provider: String,
    model: String,
    maker: String,
}

/// Collect paid (`metered` or `credits`) models matching kind, tier ladder,
/// zone, excluded makers, and optional named model. Mirrors `caim::order`'s
/// tier ladder order and fail-closed maker exclusion.
fn collect_paid_candidates(
    catalog: &Catalog,
    kind_name: &str,
    req_tier: Option<&str>,
    wait: &str,
    zone: Zone,
    exclude_makers: &[String],
    step: &str,
) -> Vec<PaidCandidate> {
    let Some(kp) = catalog.kinds.get(kind_name) else {
        return Vec::new();
    };
    let req_tier_id = req_tier.unwrap_or(&kp.default_tier);
    let Some(req_idx) = kp.tiers.iter().position(|t| t.id == req_tier_id) else {
        return Vec::new();
    };
    let order_type = match wait {
        "this-tier-wait" => OrderType::ThisTierWait,
        "deadline-then-upgrade" => OrderType::DeadlineThenUpgrade,
        _ => OrderType::NowAnyTier,
    };
    let tier_indices: Vec<usize> = match order_type {
        OrderType::ThisTierWait => vec![req_idx],
        OrderType::DeadlineThenUpgrade => (req_idx..kp.tiers.len()).collect(),
        OrderType::NowAnyTier => {
            let mut seq = Vec::with_capacity(kp.tiers.len());
            seq.push(req_idx);
            seq.extend((req_idx + 1)..kp.tiers.len());
            seq.extend((0..req_idx).rev());
            seq
        }
    };
    let is_review = step == "review";
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for idx in tier_indices {
        let tp = &kp.tiers[idx];
        for cand in &tp.candidates {
            let Some(acc) = catalog.accounts.get(&cand.account) else {
                continue;
            };
            if acc.off.is_some() {
                continue;
            }
            if !matches!(acc.form, BillingForm::Metered | BillingForm::Credits) {
                continue;
            }
            if !acc.zones.contains(&zone) {
                continue;
            }
            if acc.review_only && !is_review {
                continue;
            }
            if !acc.models_allow.is_empty() && !acc.models_allow.iter().any(|m| m == &cand.model) {
                continue;
            }
            let Some(vendor) = catalog.vendors.get(&acc.vendor) else {
                continue;
            };
            let Some(model) = vendor.models.iter().find(|m| m.id == cand.model) else {
                continue;
            };
            if !exclude_makers.is_empty() {
                if model.is_routed_maker() {
                    continue;
                }
                let excluded = exclude_makers.iter().any(|ex| {
                    model.maker.eq_ignore_ascii_case(ex)
                        || model
                            .possible_makers
                            .iter()
                            .any(|pm| pm.eq_ignore_ascii_case(ex))
                });
                if excluded {
                    continue;
                }
            }
            let key = (vendor.name.clone(), model.id.clone());
            if seen.insert(key.clone()) {
                out.push(PaidCandidate {
                    account: acc.name.clone(),
                    tier: tp.id.clone(),
                    provider: key.0,
                    model: key.1,
                    maker: model.maker.clone(),
                });
                if out.len() >= MAX_PART_MODELS {
                    return out;
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Service response types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct IntakeResp {
    request_id: String,
    record: IntakeRespRecord,
    link: String,
}

#[derive(Debug, Deserialize)]
struct IntakeRespRecord {
    terms: IntakeRespTerms,
}

#[derive(Debug, Deserialize)]
struct IntakeRespTerms {
    total_max_calls: u64,
    price_status: String,
    #[serde(default)]
    service_upper_price_microusd: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PollResp {
    status: String,
    #[serde(default)]
    undo_window: Option<bool>,
    #[serde(default)]
    approval_id: Option<String>,
    #[serde(default)]
    max_amount_microusd: Option<u64>,
    #[serde(default)]
    max_calls: Option<u64>,
    #[serde(default)]
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CallResp {
    outcome: String,
    #[serde(default)]
    settlement_status: Option<String>,
    #[serde(default)]
    cost_microusd: Option<u64>,
    #[serde(default)]
    content_base64: Option<String>,
}

struct ActiveApproval {
    approval_id: String,
    max_amount_microusd: u64,
    max_calls: u64,
    token: ApprovalToken,
}

// ---------------------------------------------------------------------------
// Paid job execution
// ---------------------------------------------------------------------------

/// Input parameters for running a paid job through the approval service.
pub(crate) struct PaidJobInput<'a> {
    pub(crate) url: &'a ApprovalUrl,
    pub(crate) caller_file: Option<&'a Path>,
    pub(crate) catalog: &'a Catalog,
    pub(crate) out_dir: &'a Path,
    pub(crate) runs_path: &'a Path,
    pub(crate) starting_attempt: u8,
    pub(crate) job_id: &'a str,
    pub(crate) order_id: &'a str,
    pub(crate) slice_id: &'a str,
    pub(crate) request_id: &'a str,
    pub(crate) item_id: &'a str,
    pub(crate) step: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) tier: Option<&'a str>,
    pub(crate) wait: &'a str,
    pub(crate) deadline_epoch: Option<u64>,
    pub(crate) zone: Zone,
    pub(crate) named_model: bool,
    pub(crate) exclude_makers: &'a [String],
    pub(crate) price_limit: JobPriceLimit,
    pub(crate) brief_for_model: &'a str,
    pub(crate) inputs: &'a [InputFile],
    pub(crate) want: Option<&'a Want>,
    pub(crate) seed: Option<u64>,
    pub(crate) wanted_file: &'a WantedFile,
}

/// Outcome returned by [`run_paid_job`] for `job.rs` to write into `result.json`.
pub(crate) struct PaidOutcome {
    pub(crate) execution: &'static str,
    pub(crate) failure_class: &'static str,
    /// Why it did not complete; `None` only when it did.
    pub(crate) reason: Option<String>,
    pub(crate) maker: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) session_id: Option<String>,
    /// Exact micro-dollar sum, or `None` when unknown / nothing ran.
    pub(crate) cost_microusd: Option<u64>,
    pub(crate) output: Option<Value>,
    pub(crate) outputs: Option<Vec<Value>>,
}

impl PaidOutcome {
    fn no_offer(reason: impl fmt::Display) -> Self {
        Self {
            execution: "no_offer",
            failure_class: "none",
            reason: Some(reason.to_string()),
            maker: None,
            model: None,
            session_id: None,
            cost_microusd: None,
            output: None,
            outputs: None,
        }
    }

    fn cancelled(reason: impl fmt::Display, cost_microusd: Option<u64>) -> Self {
        Self {
            execution: "cancelled",
            failure_class: "none",
            reason: Some(reason.to_string()),
            maker: None,
            model: None,
            session_id: None,
            cost_microusd,
            output: None,
            outputs: None,
        }
    }

    fn failed(
        failure_class: &'static str,
        reason: impl fmt::Display,
        maker: Option<String>,
        model: Option<String>,
        cost_microusd: Option<u64>,
    ) -> Self {
        Self {
            execution: "failed",
            failure_class,
            reason: Some(reason.to_string()),
            maker,
            model,
            session_id: None,
            cost_microusd,
            output: None,
            outputs: None,
        }
    }
}

const SIGNAL: &str = "stopped by a signal";

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn best_effort_dismiss(client: &HttpClient<'_>, request_id: &str) {
    let path = format!("/api/requests/{request_id}/dismiss");
    let timeout = Duration::from_secs(5);
    if matches!(client.request_cleanup("POST", &path, None, timeout), Ok(r) if r.status == 200) {
        return;
    }
    // Refused: the person may have said yes in the meantime. Then the approval is stopped.
    let path = format!("/api/requests/{request_id}?wait=0");
    if let Ok(resp) = client.request_cleanup("GET", &path, None, timeout)
        && let Ok(poll) = serde_json::from_slice::<PollResp>(&resp.body)
        && let Some(aid) = poll.approval_id
    {
        best_effort_stop(client, &aid, "agent_stop");
    }
}

fn best_effort_stop(client: &HttpClient<'_>, approval_id: &str, reason: &str) {
    let path = format!("/api/approvals/{approval_id}/stop");
    let body = json!({ "reason": reason });
    if let Ok(payload) = serde_json::to_vec(&body) {
        let _ = client.request_cleanup("POST", &path, Some(&payload), Duration::from_secs(5));
    }
}

/// Sleep up to `dur` in short increments, stopping early on a termination signal
/// or when `deadline_epoch` is reached. Returns `false` if interrupted.
fn sleep_interruptible(dur: Duration, deadline_epoch: Option<u64>) -> bool {
    let end = Instant::now() + dur;
    loop {
        if pending_signal() != 0 {
            return false;
        }
        if let Some(dl) = deadline_epoch
            && cais::now_secs() >= dl
        {
            return true;
        }
        let now = Instant::now();
        if now >= end {
            return true;
        }
        std::thread::sleep((end - now).min(Duration::from_millis(50)));
    }
}

/// RAII guard that stops an approval with `agent_stop` on every non-success exit
/// after the person has said yes.
struct ApprovalStopGuard<'a> {
    client: &'a HttpClient<'a>,
    approval_id: String,
    reason: Option<&'static str>,
}

impl<'a> ApprovalStopGuard<'a> {
    fn new(client: &'a HttpClient<'a>, approval_id: String) -> Self {
        Self {
            client,
            approval_id,
            reason: Some("agent_stop"),
        }
    }

    fn complete(&mut self) {
        self.reason = None;
        best_effort_stop(self.client, &self.approval_id, "task_completed");
    }
}

impl Drop for ApprovalStopGuard<'_> {
    fn drop(&mut self) {
        if let Some(reason) = self.reason.take() {
            best_effort_stop(self.client, &self.approval_id, reason);
        }
    }
}

/// Abort waiting on a question: once the person has answered (an `approval_id`
/// was seen, even inside the undo window), stop it with `agent_stop`; otherwise
/// dismiss the still-pending question.
fn give_up(client: &HttpClient<'_>, request_id: &str, seen_approval_id: Option<&str>) {
    if let Some(aid) = seen_approval_id {
        best_effort_stop(client, aid, "agent_stop");
    } else {
        best_effort_dismiss(client, request_id);
    }
}

#[allow(clippy::too_many_arguments)]
fn record_paid_attempt(
    input: &PaidJobInput<'_>,
    cand: &PaidCandidate,
    attempt: u8,
    started_at: String,
    seconds: f64,
    gate: Option<&str>,
    pass: bool,
    cost_microusd: Option<u64>,
    error: Option<ErrorInfo>,
) {
    let cost = cost_microusd.and_then(|c| format_microusd_to_usd(c).parse::<f64>().ok());
    let rec = build_run_record(RunRecordInput {
        kind: input.kind,
        tier: &cand.tier,
        account: &cand.account,
        model: &cand.model,
        pool: None,
        pools: Vec::new(),
        attempt,
        order_id: input.order_id,
        slice_id: input.slice_id,
        request_id: input.request_id,
        step: crate::run::step_of(input.step),
        offer: format!("{}/{}", cand.account, cand.model),
        harness: "approval-service".to_owned(),
        maker: &cand.maker,
        zone: input.zone,
        named_model: input.named_model,
        started_at,
        exit_code: None,
        gate: gate.map(str::to_owned),
        pass,
        seconds,
        tokens_in: None,
        tokens_out: None,
        tokens_cached: None,
        cost,
        gate_exit_code: None,
        error,
    });
    if let Err(e) = append_run_record(input.runs_path, &rec) {
        eprintln!("cai job: cannot append paid attempt to journal: {e:#}");
    }
}

fn poll_for_approval(
    client: &HttpClient<'_>,
    request_id: &str,
    deadline_epoch: Option<u64>,
) -> std::result::Result<ActiveApproval, Box<PaidOutcome>> {
    let mut backoff = Duration::from_millis(200);
    let mut seen_approval_id: Option<String> = None;
    loop {
        if pending_signal() != 0 {
            give_up(client, request_id, seen_approval_id.as_deref());
            return Err(Box::new(PaidOutcome::cancelled(SIGNAL, None)));
        }
        let wait_secs = if let Some(dl) = deadline_epoch {
            let now = cais::now_secs();
            if now >= dl {
                give_up(client, request_id, seen_approval_id.as_deref());
                return Err(Box::new(PaidOutcome::no_offer(
                    "approval deadline reached without a yes",
                )));
            }
            (dl - now).min(MAX_POLL_SECS)
        } else {
            MAX_POLL_SECS
        };

        let path = format!("/api/requests/{request_id}?wait={wait_secs}");
        let read_timeout = Duration::from_secs(wait_secs.saturating_add(5));
        match client.request("GET", &path, None, None, read_timeout) {
            Err(HttpError::Interrupted) => {
                give_up(client, request_id, seen_approval_id.as_deref());
                return Err(Box::new(PaidOutcome::cancelled(SIGNAL, None)));
            }
            Err(HttpError::Connect(_) | HttpError::Transport(_)) => {
                if !sleep_interruptible(backoff, deadline_epoch) {
                    give_up(client, request_id, seen_approval_id.as_deref());
                    return Err(Box::new(PaidOutcome::cancelled(SIGNAL, None)));
                }
                backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
            }
            Ok(resp) if resp.status >= 500 => {
                if !sleep_interruptible(backoff, deadline_epoch) {
                    give_up(client, request_id, seen_approval_id.as_deref());
                    return Err(Box::new(PaidOutcome::cancelled(SIGNAL, None)));
                }
                backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
            }
            Ok(resp) if resp.status != 200 => {
                let code = parse_service_error(&resp.body);
                give_up(client, request_id, seen_approval_id.as_deref());
                return Err(Box::new(PaidOutcome::no_offer(format!(
                    "approval service refused poll: {code}"
                ))));
            }
            Ok(resp) => {
                backoff = Duration::from_millis(200);
                let poll: PollResp = match serde_json::from_slice(&resp.body) {
                    Ok(p) => p,
                    Err(_) => {
                        give_up(client, request_id, seen_approval_id.as_deref());
                        return Err(Box::new(PaidOutcome::no_offer(
                            "approval service returned invalid poll response",
                        )));
                    }
                };
                match poll.status.as_str() {
                    "pending" => {}
                    "denied" => {
                        return Err(Box::new(PaidOutcome::no_offer(
                            "approval request was denied",
                        )));
                    }
                    "dismissed" => {
                        return Err(Box::new(PaidOutcome::no_offer(
                            "approval request was dismissed",
                        )));
                    }
                    "undone" => {
                        return Err(Box::new(PaidOutcome::cancelled(
                            "the approval was taken back",
                            None,
                        )));
                    }
                    "approved" => {
                        if let Some(ref aid) = poll.approval_id {
                            seen_approval_id = Some(aid.clone());
                        }
                        if poll.undo_window == Some(true) {
                            if !sleep_interruptible(Duration::from_millis(200), deadline_epoch) {
                                give_up(client, request_id, seen_approval_id.as_deref());
                                return Err(Box::new(PaidOutcome::cancelled(SIGNAL, None)));
                            }
                            continue;
                        }
                        if let (Some(aid), Some(max_amt), Some(max_calls), Some(tok)) = (
                            poll.approval_id,
                            poll.max_amount_microusd,
                            poll.max_calls,
                            poll.token,
                        ) && max_amt > 0
                            && max_calls > 0
                        {
                            let token = ApprovalToken::new(tok).map_err(|_| {
                                give_up(client, request_id, seen_approval_id.as_deref());
                                Box::new(PaidOutcome::no_offer(
                                    "approval service returned an invalid approval token",
                                ))
                            })?;
                            return Ok(ActiveApproval {
                                approval_id: aid,
                                max_amount_microusd: max_amt,
                                max_calls,
                                token,
                            });
                        }
                        // Approved but not active yet; poll again.
                        if !sleep_interruptible(Duration::from_millis(200), deadline_epoch) {
                            give_up(client, request_id, seen_approval_id.as_deref());
                            return Err(Box::new(PaidOutcome::cancelled(SIGNAL, None)));
                        }
                    }
                    other => {
                        give_up(client, request_id, seen_approval_id.as_deref());
                        return Err(Box::new(PaidOutcome::no_offer(format!(
                            "approval service returned unexpected status {other:?}"
                        ))));
                    }
                }
            }
        }
    }
}

/// Ask the approval service for a yes, long-poll without any model, and execute
/// paid calls directly through the service.
pub(crate) fn run_paid_job(input: PaidJobInput<'_>) -> PaidOutcome {
    if input.price_limit == JobPriceLimit::AmountMicroUsd(0) {
        return PaidOutcome::no_offer("price_limit is 0; paid offers cannot run");
    }

    let candidates = collect_paid_candidates(
        input.catalog,
        input.kind,
        input.tier,
        input.wait,
        input.zone,
        input.exclude_makers,
        input.step,
    );
    if candidates.is_empty() {
        return PaidOutcome::no_offer(format!(
            "no paid offers match kind {:?}, zone {}",
            input.kind, input.zone
        ));
    }

    let Some(caller_path) = input.caller_file else {
        return PaidOutcome::no_offer("CAI_CALLER_FILE is not set");
    };
    let caller_secret = match read_caller_secret(caller_path) {
        Ok(s) => s,
        Err(e) => return PaidOutcome::no_offer(format!("{e:#}")),
    };

    let _sig_guard = match SignalGuard::install() {
        Ok(g) => g,
        Err(e) => return PaidOutcome::no_offer(format!("cannot install signal guard: {e:#}")),
    };

    let content_bytes = match build_call_content(input.brief_for_model, input.inputs) {
        Ok(b) => b,
        Err(e) => return PaidOutcome::no_offer(format!("{e:#}")),
    };
    let content_b64 = BASE64.encode(&content_bytes);

    let step_id = derive_step_id(input.order_id, input.slice_id, input.item_id, input.step);
    let req_idem_key =
        derive_request_idempotency_key(input.order_id, input.slice_id, input.item_id, input.step);
    let task_summary = truncate_chars(
        &format!("{} {}: {}", input.step, input.kind, input.item_id),
        200,
    );
    let part_desc = truncate_chars(&format!("{} {}", input.step, input.kind), 160);
    // Sort canonically so reordering the same candidate set between runs still
    // produces an identical question body (outcome "repeat"). Execution below
    // keeps `candidates` in declared profile order.
    let mut sorted_models: Vec<(&str, &str)> = candidates
        .iter()
        .map(|c| (c.provider.as_str(), c.model.as_str()))
        .collect();
    sorted_models.sort_unstable();
    let model_refs: Vec<Value> = sorted_models
        .into_iter()
        .map(|(provider, model)| json!({ "provider": provider, "model": model }))
        .collect();

    // No price field is ever sent by the caller; the service computes prices.
    let intake_body = json!({
        "step_id": step_id,
        "kind": "spend",
        "task_summary": task_summary,
        "agent_says": Value::Null,
        "idempotency_key": req_idem_key,
        "terms": {
            "model_selector": {
                "mode": "list",
                "models": model_refs,
            },
            "parts": [{
                "part_id": "main",
                "description": part_desc,
                "models": model_refs,
                "max_calls": input.wanted_file.max_calls,
                "max_rounds": input.wanted_file.max_rounds,
                "wanted": input.wanted_file.wanted,
            }]
        }
    });

    let client = HttpClient::new(input.url, &caller_secret);
    let intake_resp =
        match client.post_json("/api/requests", None, &intake_body, Duration::from_secs(10)) {
            Ok(r) if r.status == 200 || r.status == 201 => r,
            Ok(r) => {
                let code = parse_service_error(&r.body);
                return PaidOutcome::no_offer(format!("approval service refused request: {code}"));
            }
            Err(HttpError::Interrupted) => return PaidOutcome::cancelled(SIGNAL, None),
            Err(HttpError::Connect(msg) | HttpError::Transport(msg)) => {
                return PaidOutcome::no_offer(format!("approval service unreachable: {msg}"));
            }
        };

    let intake: IntakeResp = match serde_json::from_slice(&intake_resp.body) {
        Ok(v) => v,
        Err(_) => {
            return PaidOutcome::no_offer("approval service returned invalid request response");
        }
    };

    // Step 4: price_limit only LOWERS. If computed price is above it, dismiss.
    if let JobPriceLimit::AmountMicroUsd(limit) = input.price_limit
        && let Some(computed) = intake.record.terms.service_upper_price_microusd
        && computed > limit
    {
        best_effort_dismiss(&client, &intake.request_id);
        return PaidOutcome::no_offer(format!(
            "computed price ${} exceeds price_limit ${}",
            format_microusd_to_usd(computed),
            format_microusd_to_usd(limit)
        ));
    }

    // Step 5: Print the approval link on stderr exactly once.
    eprintln!("{}", intake.link);

    // Step 6: Long-poll in cai itself; no harness, no model runs.
    let approval = match poll_for_approval(&client, &intake.request_id, input.deadline_epoch) {
        Ok(a) => a,
        Err(outcome) => return *outcome,
    };

    // From here on, a person has said yes: every non-success exit stops it with `agent_stop`.
    let mut stop_guard = ApprovalStopGuard::new(&client, approval.approval_id.clone());

    // Effective limit: price_limit only lowers, never raises the approval's bound.
    let effective_limit = match input.price_limit {
        JobPriceLimit::AmountMicroUsd(limit) => approval.max_amount_microusd.min(limit),
        JobPriceLimit::Any => approval.max_amount_microusd,
        JobPriceLimit::None => return PaidOutcome::no_offer("no price_limit set"),
    };
    let effective_max_calls = approval.max_calls.min(input.wanted_file.max_calls);
    let per_call_upper = if intake.record.terms.price_status == "computed"
        && intake.record.terms.total_max_calls > 0
    {
        intake
            .record
            .terms
            .service_upper_price_microusd
            .filter(|&c| c > 0)
            .map(|c| c.div_ceil(intake.record.terms.total_max_calls))
    } else {
        None
    };

    // Without a computed per-call price, one call may consume the entire approval.
    // Refuse and stop unless the approval's own maximum is within `price_limit`.
    if let JobPriceLimit::AmountMicroUsd(limit) = input.price_limit
        && per_call_upper.is_none()
        && approval.max_amount_microusd > limit
    {
        return PaidOutcome::no_offer(format!(
            "approval maximum ${} exceeds price_limit ${} without a computed per-call price",
            format_microusd_to_usd(approval.max_amount_microusd),
            format_microusd_to_usd(limit)
        ));
    }

    let mut calls_made: u64 = 0;
    let mut spent_microusd: u64 = 0;
    let mut attempt = input.starting_attempt;
    let mut per_model_calls: HashMap<(String, String), usize> = HashMap::new();
    let mut last_maker: Option<String> = None;
    let mut last_model: Option<String> = None;
    // Why each paid call so far was no success, one line each.
    let mut missed: Vec<String> = Vec::new();

    for cand in &candidates {
        if pending_signal() != 0 {
            return PaidOutcome::cancelled(SIGNAL, (calls_made > 0).then_some(spent_microusd));
        }

        let over_calls = calls_made >= effective_max_calls;
        let over_money = spent_microusd >= effective_limit
            || per_call_upper.is_some_and(|p| spent_microusd.saturating_add(p) > effective_limit);
        if over_calls || over_money {
            missed.push(if over_calls {
                format!("no further call: {calls_made} of {effective_max_calls} are used")
            } else {
                format!(
                    "no further call: ${} of ${} are spent",
                    format_microusd_to_usd(spent_microusd),
                    format_microusd_to_usd(effective_limit)
                )
            });
            return PaidOutcome::failed(
                "quota",
                missed.join("; "),
                last_maker,
                last_model,
                (calls_made > 0).then_some(spent_microusd),
            );
        }

        let model_call_num = {
            let entry = per_model_calls
                .entry((cand.provider.clone(), cand.model.clone()))
                .or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        let call_idem = derive_call_idempotency_key(
            input.order_id,
            input.slice_id,
            input.item_id,
            input.step,
            &cand.provider,
            &cand.model,
            model_call_num,
        );
        let call_body = json!({
            "idempotency_key": call_idem,
            "provider": cand.provider,
            "model": cand.model,
            "wanted": input.wanted_file.wanted,
            "content_base64": content_b64,
        });
        let call_path = format!("/api/approvals/{}/calls", approval.approval_id);
        let call_started_at = caio::time::format_rfc3339(cais::now_secs());
        let call_timer = Instant::now();
        let resp = match client.post_json(
            &call_path,
            Some(&approval.token),
            &call_body,
            Duration::from_secs(120),
        ) {
            Ok(r) => r,
            Err(HttpError::Connect(msg)) => {
                // Failed before sending anything: no provider call happened, no RunRecord.
                return PaidOutcome::failed(
                    "transport",
                    format!("paid call connect error: {msg}"),
                    Some(cand.maker.clone()),
                    Some(cand.model.clone()),
                    None,
                );
            }
            Err(HttpError::Interrupted) => {
                let secs = call_timer.elapsed().as_secs_f64();
                attempt = attempt.saturating_add(1);
                record_paid_attempt(
                    &input,
                    cand,
                    attempt,
                    call_started_at,
                    secs,
                    None,
                    false,
                    None,
                    Some(ErrorInfo::new(ErrorKind::NetworkError)),
                );
                return PaidOutcome::cancelled(SIGNAL, None);
            }
            Err(HttpError::Transport(msg)) => {
                let secs = call_timer.elapsed().as_secs_f64();
                attempt = attempt.saturating_add(1);
                record_paid_attempt(
                    &input,
                    cand,
                    attempt,
                    call_started_at,
                    secs,
                    None,
                    false,
                    None,
                    Some(ErrorInfo::new(ErrorKind::NetworkError)),
                );
                // Never retry or continue after an uncertain call outcome.
                return PaidOutcome::failed(
                    "transport",
                    format!("paid call transport error: {msg}"),
                    Some(cand.maker.clone()),
                    Some(cand.model.clone()),
                    None,
                );
            }
        };
        let call_seconds = call_timer.elapsed().as_secs_f64();

        if resp.status >= 500 {
            let code = parse_service_error(&resp.body);
            attempt = attempt.saturating_add(1);
            record_paid_attempt(
                &input,
                cand,
                attempt,
                call_started_at,
                call_seconds,
                None,
                false,
                None,
                Some(ErrorInfo::new(ErrorKind::NetworkError)),
            );
            return PaidOutcome::failed(
                "transport",
                format!("paid call server error: {code}"),
                Some(cand.maker.clone()),
                Some(cand.model.clone()),
                None,
            );
        }

        if resp.status != 200 {
            // Refused before invoking any provider: no RunRecord written.
            let code = parse_service_error(&resp.body);
            let why = format!("paid call refused: {code}");
            let booked = (calls_made > 0).then_some(spent_microusd);
            return match code.as_str() {
                "ERR_APPROVAL_STOPPED" | "ERR_APPROVAL_TERMINAL" | "ERR_UNDO_WINDOW_EXPIRED" => {
                    PaidOutcome::cancelled(why, booked)
                }
                "ERR_INSUFFICIENT_AVAILABLE"
                | "ERR_CALLS_EXCEEDED"
                | "ERR_APPROVAL_LOOP_PAUSED"
                | "ERR_RECONCILIATION_PAUSED"
                | "ERR_APPROVAL_SLEEPING"
                | "ERR_EPOCH_STALE" => PaidOutcome::failed(
                    "quota",
                    why,
                    Some(cand.maker.clone()),
                    Some(cand.model.clone()),
                    booked,
                ),
                "ERR_UNAUTHORIZED" | "ERR_ORIGIN_MISMATCH" => PaidOutcome::failed(
                    "auth",
                    why,
                    Some(cand.maker.clone()),
                    Some(cand.model.clone()),
                    booked,
                ),
                _ => PaidOutcome::failed(
                    "refused",
                    why,
                    Some(cand.maker.clone()),
                    Some(cand.model.clone()),
                    booked,
                ),
            };
        }

        let call_resp: CallResp = match serde_json::from_slice(&resp.body) {
            Ok(v) => v,
            Err(_) => {
                attempt = attempt.saturating_add(1);
                record_paid_attempt(
                    &input,
                    cand,
                    attempt,
                    call_started_at,
                    call_seconds,
                    None,
                    false,
                    None,
                    Some(ErrorInfo::new(ErrorKind::NetworkError)),
                );
                return PaidOutcome::failed(
                    "transport",
                    "approval service returned invalid call response",
                    Some(cand.maker.clone()),
                    Some(cand.model.clone()),
                    None,
                );
            }
        };

        last_maker = Some(cand.maker.clone());
        last_model = Some(cand.model.clone());

        // Repeat reply without content: the provider was not called again;
        // report the cost it names, never make a further call, write no new RunRecord.
        if call_resp.outcome == "repeat" && call_resp.content_base64.is_none() {
            let cost = if call_resp.settlement_status.as_deref() == Some("settled") {
                call_resp
                    .cost_microusd
                    .map(|c| spent_microusd.saturating_add(c))
            } else {
                None
            };
            return PaidOutcome::failed(
                "transport",
                "this call was made before and its answer is gone; it was not made again",
                Some(cand.maker.clone()),
                Some(cand.model.clone()),
                cost,
            );
        }

        // Only a settled booking allows advancing to the next model.
        let Some(cost) = call_resp
            .cost_microusd
            .filter(|_| call_resp.settlement_status.as_deref() == Some("settled"))
        else {
            attempt = attempt.saturating_add(1);
            record_paid_attempt(
                &input,
                cand,
                attempt,
                call_started_at,
                call_seconds,
                None,
                false,
                None,
                Some(ErrorInfo::new(ErrorKind::NetworkError)),
            );
            return PaidOutcome::failed(
                "transport",
                "what the call cost is not settled, so no further one was made",
                Some(cand.maker.clone()),
                Some(cand.model.clone()),
                None,
            );
        };

        calls_made = calls_made.saturating_add(1);
        spent_microusd = spent_microusd.saturating_add(cost);
        attempt = attempt.saturating_add(1);

        let raw_bytes = match call_resp.content_base64.as_deref() {
            Some(b64) => match BASE64.decode(b64.as_bytes()) {
                Ok(b) => b,
                Err(_) => {
                    record_paid_attempt(
                        &input,
                        cand,
                        attempt,
                        call_started_at,
                        call_seconds,
                        Some("fail"),
                        false,
                        Some(cost),
                        Some(ErrorInfo::new(ErrorKind::HarnessError)),
                    );
                    missed.push(format!("call {calls_made}: invalid base64 response"));
                    continue;
                }
            },
            None => {
                record_paid_attempt(
                    &input,
                    cand,
                    attempt,
                    call_started_at,
                    call_seconds,
                    Some("fail"),
                    false,
                    Some(cost),
                    Some(ErrorInfo::new(ErrorKind::HarnessError)),
                );
                missed.push(format!("call {calls_made}: response carried no content"));
                continue;
            }
        };

        if let Some(want) = input.want {
            match job_files::accept_bytes(raw_bytes, want) {
                Ok(accepted) => match accepted.store(input.out_dir) {
                    Ok(outputs) => {
                        record_paid_attempt(
                            &input,
                            cand,
                            attempt,
                            call_started_at,
                            call_seconds,
                            Some("pass"),
                            true,
                            Some(cost),
                            None,
                        );
                        stop_guard.complete();
                        // Of a job that completes the misses are said here only.
                        for line in &missed {
                            eprintln!("cai job: {line}");
                        }
                        if input.seed.is_some() {
                            eprintln!("cai job: not checked: seed");
                        }
                        for wish in accepted.unchecked(want) {
                            eprintln!("cai job: not checked: {wish}");
                        }
                        return PaidOutcome {
                            execution: "completed",
                            failure_class: "none",
                            reason: None,
                            maker: Some(cand.maker.clone()),
                            model: Some(cand.model.clone()),
                            session_id: Some(input.job_id.to_owned()),
                            cost_microusd: Some(spent_microusd),
                            output: None,
                            outputs: Some(outputs),
                        };
                    }
                    Err(e) => {
                        record_paid_attempt(
                            &input,
                            cand,
                            attempt,
                            call_started_at,
                            call_seconds,
                            Some("fail"),
                            false,
                            Some(cost),
                            Some(ErrorInfo::new(ErrorKind::HarnessError)),
                        );
                        return PaidOutcome::failed(
                            "harness",
                            format!("cannot store paid output: {e:#}"),
                            Some(cand.maker.clone()),
                            Some(cand.model.clone()),
                            Some(spent_microusd),
                        );
                    }
                },
                Err(why) => {
                    record_paid_attempt(
                        &input,
                        cand,
                        attempt,
                        call_started_at,
                        call_seconds,
                        Some("fail"),
                        false,
                        Some(cost),
                        Some(ErrorInfo::new(ErrorKind::GateFailed)),
                    );
                    missed.push(format!("call {calls_made}: {why}"));
                }
            }
        } else {
            match String::from_utf8(raw_bytes) {
                Ok(text) if !text.trim().is_empty() => {
                    let answer_path = input.out_dir.join("answer.txt");
                    match std::fs::write(&answer_path, &text) {
                        Ok(()) => {
                            record_paid_attempt(
                                &input,
                                cand,
                                attempt,
                                call_started_at,
                                call_seconds,
                                Some("pass"),
                                true,
                                Some(cost),
                                None,
                            );
                            stop_guard.complete();
                            // Of a job that completes the misses are said here only.
                            for line in &missed {
                                eprintln!("cai job: {line}");
                            }
                            if input.seed.is_some() {
                                eprintln!("cai job: not checked: seed");
                            }
                            let output = json!({
                                "path": "answer.txt",
                                "sha256": sha256_hex(text.as_bytes()),
                                "media_type": "text/plain",
                            });
                            return PaidOutcome {
                                execution: "completed",
                                failure_class: "none",
                                reason: None,
                                maker: Some(cand.maker.clone()),
                                model: Some(cand.model.clone()),
                                session_id: Some(input.job_id.to_owned()),
                                cost_microusd: Some(spent_microusd),
                                output: Some(output),
                                outputs: None,
                            };
                        }
                        Err(e) => {
                            record_paid_attempt(
                                &input,
                                cand,
                                attempt,
                                call_started_at,
                                call_seconds,
                                Some("fail"),
                                false,
                                Some(cost),
                                Some(ErrorInfo::new(ErrorKind::HarnessError)),
                            );
                            return PaidOutcome::failed(
                                "harness",
                                format!("cannot write the answer: {e}"),
                                Some(cand.maker.clone()),
                                Some(cand.model.clone()),
                                Some(spent_microusd),
                            );
                        }
                    }
                }
                _ => {
                    record_paid_attempt(
                        &input,
                        cand,
                        attempt,
                        call_started_at,
                        call_seconds,
                        Some("fail"),
                        false,
                        Some(cost),
                        Some(ErrorInfo::new(ErrorKind::HarnessError)),
                    );
                    missed.push(format!("call {calls_made}: empty or non-text answer"));
                }
            }
        }
    }

    PaidOutcome::failed(
        "harness",
        missed.join("; "),
        last_maker,
        last_model,
        (calls_made > 0).then_some(spent_microusd),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_conversion_is_exact() {
        assert_eq!(parse_usd_to_microusd("0").unwrap(), 0);
        assert_eq!(parse_usd_to_microusd("1").unwrap(), 1_000_000);
        assert_eq!(parse_usd_to_microusd("1.5").unwrap(), 1_500_000);
        assert_eq!(parse_usd_to_microusd("0.000001").unwrap(), 1);
        assert_eq!(parse_usd_to_microusd("12.345678").unwrap(), 12_345_678);
        assert!(parse_usd_to_microusd("1.1234567").is_err());
        assert!(parse_usd_to_microusd("01").is_err());
        assert!(parse_usd_to_microusd("-1").is_err());
        assert!(parse_usd_to_microusd("1.").is_err());
        assert!(parse_usd_to_microusd(".5").is_err());
        assert_eq!(format_microusd_to_usd(0), "0");
        assert_eq!(format_microusd_to_usd(1_000_000), "1");
        assert_eq!(format_microusd_to_usd(1_500_000), "1.5");
        assert_eq!(format_microusd_to_usd(1), "0.000001");
        assert_eq!(format_microusd_to_usd(12_345_678), "12.345678");
    }

    #[test]
    fn approval_url_accepts_only_loopback_http_with_port() {
        assert!(ApprovalUrl::parse("http://127.0.0.1:8080").is_ok());
        assert!(ApprovalUrl::parse("http://localhost:8080/").is_ok());
        assert!(ApprovalUrl::parse("https://127.0.0.1:8080").is_err());
        assert!(ApprovalUrl::parse("http://example.com:8080").is_err());
        assert!(ApprovalUrl::parse("http://127.0.0.1:8080/path").is_err());
        assert!(ApprovalUrl::parse("http://user@127.0.0.1:8080").is_err());
        assert!(ApprovalUrl::parse("http://127.0.0.1").is_err());
        assert!(ApprovalUrl::parse("http://127.0.0.1:0").is_err());
    }

    #[test]
    fn deterministic_ids_match_schema_patterns() {
        let s1 = derive_step_id("ord", "slc", "itm", "build");
        let s2 = derive_step_id("ord", "slc", "itm", "build");
        let s3 = derive_step_id("ord", "slc", "itm", "review");
        assert_eq!(s1, s2);
        assert_ne!(s1, s3);
        assert!(s1.starts_with("step_"));
        assert_eq!(s1.len(), 5 + 36);
        assert_eq!(&s1[19..20], "7");
        assert!(matches!(&s1[24..25], "8" | "9" | "a" | "b"));
        let k1 = derive_request_idempotency_key("ord", "slc", "itm", "build");
        assert_eq!(
            k1,
            derive_request_idempotency_key("ord", "slc", "itm", "build")
        );
        assert_ne!(
            k1,
            derive_request_idempotency_key("ord", "slc", "itm", "review")
        );
        assert_eq!(k1.len(), 36);
    }

    #[test]
    fn call_key_depends_on_model_call_num_not_list_order() {
        let a = derive_call_idempotency_key("ord", "slc", "itm", "build", "prov", "m2", 1);
        let b = derive_call_idempotency_key("ord", "slc", "itm", "build", "prov", "m2", 1);
        let c = derive_call_idempotency_key("ord", "slc", "itm", "build", "prov", "m2", 2);
        let d = derive_call_idempotency_key("ord", "slc", "itm", "build", "prov", "m1", 1);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }

    #[test]
    fn secrets_are_redacted_in_debug_and_display() {
        let s = Secret::new("top-secret-value".into(), "test").unwrap();
        let t = ApprovalToken::new("top-secret-token".into()).unwrap();
        assert!(!format!("{s:?}").contains("top-secret"));
        assert!(!format!("{s}").contains("top-secret"));
        assert!(!format!("{t:?}").contains("top-secret"));
        assert!(!format!("{t}").contains("top-secret"));
    }

    #[test]
    fn wanted_file_rejects_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.json");
        std::fs::write(
            &bad,
            r#"{"wanted":{"media_type":"text","count":null,"width":null,"height":null,"length_seconds":null,"speech_characters":null},"approved":true}"#,
        )
        .unwrap();
        assert!(load_wanted_file(&bad).is_err());

        let good = dir.path().join("good.json");
        std::fs::write(
            &good,
            r#"{"wanted":{"media_type":"image","count":1,"width":1280,"height":720,"length_seconds":null,"speech_characters":null},"max_calls":2,"max_rounds":1}"#,
        )
        .unwrap();
        let wf = load_wanted_file(&good).unwrap();
        assert_eq!(wf.max_calls, 2);
        assert_eq!(wf.wanted.media_type, MediaType::Image);
    }
}
