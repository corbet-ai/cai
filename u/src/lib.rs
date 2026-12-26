//! `cai-u`: run records (`runs.jsonl`) and first-pass reporting.

pub mod report;

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use cai_h::ErrorInfo;
use serde::{Deserialize, Serialize};

/// One line of `u/runs.jsonl`. Keeps compatibility with existing `bucket`/`source`/`model` rows
/// while adding optional `kind`/`tier`/`account`/`pool`/`pools` fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub ts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    pub bucket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub source: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pools: Vec<String>,
    pub attempt: u8,
    /// Order id shared by every attempt of one `cai run`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub order_id: String,
    /// Declared offer key (`account/model/access`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub offer: String,
    /// Harness card id that launched this attempt.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub harness: String,
    /// Maker of the offer (data from `v/`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub maker: String,
    /// Attempt start, RFC 3339 UTC.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_at: String,
    /// Harness process exit code when it exited normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Gate result: `pass`, `fail`, or absent when the gate never ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    pub pass: bool,
    pub seconds: f64,
    // Token counts always serialize (null when the harness reports none): one consistent
    // shape for every journal line, never omitted on some rows and present on others.
    #[serde(default)]
    pub tokens_in: Option<u64>,
    #[serde(default)]
    pub tokens_out: Option<u64>,
    #[serde(default)]
    pub tokens_cached: Option<u64>,
    /// Cost in USD only when the harness reports it; `null` otherwise, never invented.
    #[serde(default)]
    pub cost: Option<f64>,
    /// True on the winning (gate-passing) attempt of an order.
    #[serde(default)]
    pub winner: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    /// In-flight intent line written BEFORE the harness spawns (fsynced): if `cai` dies
    /// mid-run, this line is the attempt's record. `cai report` collapses it with the
    /// completed line of the same `(order_id, attempt)` and never double-counts it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inflight: bool,
}

/// Lock file serializing concurrent journal appends (fifty `cai run` processes share one
/// journal; lines must never interleave).
fn journal_lock_path(path: &Path) -> std::path::PathBuf {
    let mut name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "runs.jsonl".to_string());
    name.push_str(".lock");
    path.with_file_name(name)
}

/// Append one `RunRecord` JSON line to `path` under an exclusive file lock (created beside
/// the journal), fsynced before release: concurrent writers never interleave a line.
pub fn append(path: &Path, record: &RunRecord) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let lock_path = journal_lock_path(path);
    let _lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("cannot open journal lock {}", lock_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::{AsFd, AsRawFd};
        let rc = unsafe { libc::flock(_lock.as_fd().as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error()).context("cannot lock journal");
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    f.write_all(line.as_bytes())?;
    f.sync_all()
        .with_context(|| format!("cannot sync {}", path.display()))?;
    Ok(())
}
