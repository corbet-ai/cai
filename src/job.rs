//! `cai job`: take one job-request file, run it, write one result file.
//!
//! Nothing is started before all checks pass: the request is validated
//! against the work-contract schema, paid work and repository work are
//! refused with a `no_offer` result, and every input file is opened without
//! following a symlink below the request directory, hash-checked, and
//! copied. Only then is a harness started, always through the cage.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use cai_m::{Catalog, Order, OrderType, PriceLimit, Zone};
use cai_s::Ledger;
use caih::error::ErrorKind;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Refused request (exit 2): invalid request, bad hash, a link in a path, a
/// missing cage, an existing output directory.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

fn refused<T>(msg: impl Into<String>) -> Result<T> {
    Err(Refused(msg.into()).into())
}

/// Settings for `cai job` passed from `main.rs`.
pub struct JobArgs {
    pub request: PathBuf,
    pub out: PathBuf,
    pub cage: PathBuf,
    /// Journal of every attempt, the same file `cai run` writes.
    pub runs: PathBuf,
    pub catalog: Catalog,
    pub ledger: Ledger,
    pub harnesses: Vec<caih::HarnessCard>,
    pub launcher_dirs: std::collections::BTreeMap<String, PathBuf>,
    pub repo_root: Option<PathBuf>,
    pub order_id: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn create_dir_0700(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path).with_context(|| format!("cannot create {}", path.display()))?;
    }
    Ok(())
}

/// Read `base/<rel>` opening each component below `base` without following
/// a symlink, refusing links and non-regular files. Returns the bytes read.
fn read_no_link(base: &Path, rel: &str) -> Result<Vec<u8>> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return refused(format!("path {rel:?} is not relative"));
    }
    let mut cur: PathBuf = base.to_path_buf();
    let mut components = rel_path.components().peekable();
    while let Some(comp) = components.next() {
        let std::path::Component::Normal(name) = comp else {
            return refused(format!("path {rel:?} is not a plain spelling"));
        };
        cur.push(name);
        let md = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("cannot stat {} (from {rel:?})", cur.display()));
            }
        };
        if md.file_type().is_symlink() {
            return refused(format!("refused a link in the path {rel:?}"));
        }
        let last = components.peek().is_none();
        if last {
            if !md.is_file() {
                return refused(format!("{rel:?} is not a regular file"));
            }
        } else if !md.is_dir() {
            return refused(format!("{rel:?} passes through a non-directory"));
        }
    }
    // Open with O_NOFOLLOW on the final component as a last guard.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&cur)
            .with_context(|| format!("cannot open {rel:?} below {}", base.display()))?;
        let mut bytes = Vec::new();
        f.read_to_end(&mut bytes)
            .with_context(|| format!("cannot read {rel:?} below {}", base.display()))?;
        Ok(bytes)
    }
    #[cfg(not(unix))]
    {
        std::fs::read(&cur).with_context(|| format!("cannot read {rel:?} below {}", base.display()))
    }
}

fn failure_class(kind: Option<ErrorKind>) -> &'static str {
    match kind {
        None => "none",
        Some(k) => match k {
            ErrorKind::QuotaExceeded | ErrorKind::RateLimit | ErrorKind::PaymentRequired => "quota",
            ErrorKind::AuthError => "auth",
            ErrorKind::NetworkError => "transport",
            ErrorKind::StartFailed => "harness",
            ErrorKind::TimedOut => "harness",
            ErrorKind::NonZeroExit => "harness",
            ErrorKind::KilledBySignal => "harness",
            ErrorKind::HarnessError => "harness",
            ErrorKind::Unparsable => "harness",
            ErrorKind::GateFailed => "harness",
            ErrorKind::GateTimedOut => "harness",
            ErrorKind::GateStartFailed => "harness",
            ErrorKind::ObserverMissingBinary => "harness",
            ErrorKind::ObserverMisconfigured => "harness",
            ErrorKind::ObserverTaskFailed => "harness",
            ErrorKind::ObserverProviderMissing => "harness",
            ErrorKind::ObserverGroupMissing => "harness",
            ErrorKind::ObserverProviderError => "harness",
            ErrorKind::ObserverRefreshFailed => "harness",
            ErrorKind::Unsupported => "harness",
            ErrorKind::Other(_) => "harness",
        },
    }
}

fn retry_after(
    reset_at_epoch: Option<u64>,
    retry_after_secs: Option<u64>,
    now: u64,
) -> Option<String> {
    if let Some(ep) = reset_at_epoch {
        return Some(cai_o::time::format_rfc3339(ep));
    }
    retry_after_secs.map(|s| cai_o::time::format_rfc3339(now.saturating_add(s)))
}

fn write_result(out_dir: &Path, result: &Value) -> Result<()> {
    let (_, schema) = caic::work_contract::SCHEMAS
        .iter()
        .find(|(name, _)| *name == "result")
        .expect("result schema is known");
    let validator = caic::work_contract::validator(schema)?;
    if !validator.is_valid(result) {
        bail!("internal result does not validate against the result schema");
    }
    let tmp = out_dir.join("result.json.tmp");
    let body = serde_json::to_string_pretty(result)?;
    {
        let mut f = std::fs::File::create(&tmp)
            .with_context(|| format!("cannot create {}", tmp.display()))?;
        f.write_all(body.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, out_dir.join("result.json"))?;
    Ok(())
}

struct JobRequest {
    order_id: String,
    slice_id: String,
    request_id: String,
    kind: String,
    tier: Option<String>,
    wait: String,
    deadline: Option<String>,
    zone: String,
    exclude_makers: Vec<String>,
    brief_path: String,
    brief_sha256: String,
    inputs: Vec<(String, String, String, String)>,
    has_workspace: bool,
    has_repository: bool,
    price_present: bool,
}

fn parse_request(value: &Value) -> Result<JobRequest> {
    let get = |k: &str| value.get(k);
    let s = |k: &str| -> Result<String> {
        get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("request field {k:?} is missing or not a string"))
    };
    let inputs: Vec<(String, String, String, String)> = match get("inputs") {
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for it in items {
                let f = |k: &str| {
                    it.get(k)
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_default()
                };
                out.push((f("path"), f("sha256"), f("media_type"), f("role")));
            }
            out
        }
        _ => Vec::new(),
    };
    Ok(JobRequest {
        order_id: s("order_id")?,
        slice_id: s("slice_id")?,
        request_id: s("request_id")?,
        kind: s("kind")?,
        tier: get("tier").and_then(Value::as_str).map(str::to_owned),
        wait: s("wait")?,
        deadline: get("deadline").and_then(Value::as_str).map(str::to_owned),
        zone: s("zone")?,
        exclude_makers: match get("exclude_makers") {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        },
        brief_path: get("brief")
            .and_then(|b| b.get("path"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        brief_sha256: get("brief")
            .and_then(|b| b.get("sha256"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        inputs,
        has_workspace: get("workspace").is_some(),
        has_repository: get("repository").is_some(),
        price_present: match get("price_limit") {
            None | Some(Value::Null) => false,
            Some(_) => true,
        },
    })
}

fn base_result(req: &JobRequest, job_id: &str, execution: &str, failure: &str) -> Value {
    json!({
        "version": 1,
        "order_id": req.order_id,
        "slice_id": req.slice_id,
        "request_id": req.request_id,
        "job_id": job_id,
        "execution": execution,
        "failure_class": failure,
    })
}

/// Run one job. Exit 0 completed, 1 a result was written with anything else,
/// 2 a refused request (no result).
pub fn run(args: JobArgs) -> Result<ExitCode> {
    let JobArgs {
        request,
        out,
        cage,
        runs,
        catalog,
        ledger,
        harnesses,
        launcher_dirs,
        repo_root,
        order_id,
    } = args;

    // The cage is required and must be an absolute path to an executable file.
    let cage_ok = cage.is_absolute()
        && std::fs::metadata(&cage).is_ok_and(|m| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                m.is_file() && m.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                m.is_file()
            }
        });
    if !cage_ok {
        eprintln!(
            "cai job: --cage must be an absolute path to an executable file: {}",
            cage.display()
        );
        return Ok(ExitCode::from(2));
    }

    if out.exists() {
        eprintln!(
            "cai job: output directory already exists: {}",
            out.display()
        );
        return Ok(ExitCode::from(2));
    }

    let raw = match std::fs::read(&request) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("cai job: cannot read {}: {e}", request.display());
            return Ok(ExitCode::from(2));
        }
    };
    let value: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("cai job: request is not JSON: {e}");
            return Ok(ExitCode::from(2));
        }
    };
    let (_, schema) = caic::work_contract::SCHEMAS
        .iter()
        .find(|(name, _)| *name == "job-request")
        .expect("job-request schema is known");
    let validator = caic::work_contract::validator(schema)?;
    if !validator.is_valid(&value) {
        eprintln!("cai job: request does not validate against the job-request schema");
        return Ok(ExitCode::from(2));
    }
    let req = match parse_request(&value) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cai job: {e:#}");
            return Ok(ExitCode::from(2));
        }
    };
    let job_id = order_id.clone();

    // Files: read once and compare the hash; those same bytes are written below. A refusal leaves
    // nothing behind, so the same request can be sent again to the same directory.
    let req_dir = request
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    // The brief first, so a wrong hash or a link refuses before anything runs.
    let read_checked = |rel: &str, want: &str| -> Result<Vec<u8>> {
        let bytes = read_no_link(&req_dir, rel)?;
        if sha256_hex(&bytes) != want {
            return refused(format!("sha256 of {rel:?} does not match the request"));
        }
        Ok(bytes)
    };
    let brief_bytes = match read_checked(&req.brief_path, &req.brief_sha256) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("cai job: {e:#}");
            return Ok(ExitCode::from(2));
        }
    };
    let mut input_bytes: Vec<(String, String, String, Vec<u8>)> = Vec::new();
    for (path, sha, media, role) in &req.inputs {
        match read_checked(path, sha) {
            Ok(b) => input_bytes.push((path.clone(), media.clone(), role.clone(), b)),
            Err(e) => {
                eprintln!("cai job: {e:#}");
                return Ok(ExitCode::from(2));
            }
        }
    }

    // From here the output directory exists and a result can be written.
    if let Err(e) = create_dir_0700(&out) {
        eprintln!("cai job: {e:#}");
        return Ok(ExitCode::from(2));
    }

    let finish = |result: &Value| -> Result<ExitCode> {
        write_result(&out, result).map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let code = if result.get("execution").and_then(Value::as_str) == Some("completed") {
            0
        } else {
            1
        };
        Ok(ExitCode::from(code))
    };

    // Money: only absent/null price_limit is run.
    if req.price_present {
        eprintln!("cai job: paid work is not possible yet");
        let result = base_result(&req, &job_id, "no_offer", "none");
        return finish(&result);
    }

    // Repository work is not possible yet.
    if req.has_workspace || req.has_repository {
        eprintln!("cai job: work in a repository is not possible yet");
        let result = base_result(&req, &job_id, "no_offer", "none");
        return finish(&result);
    }

    // Zone: a zone cai's Zone does not know gives no_offer, never a weaker zone.
    let zone = match req.zone.as_str() {
        "public" => Zone::Public,
        "private" => Zone::Private,
        "confidential" => Zone::Confidential,
        other => {
            eprintln!("cai job: unknown zone {other:?}");
            let result = base_result(&req, &job_id, "no_offer", "none");
            return finish(&result);
        }
    };

    // Unknown kind gives no_offer.
    if !catalog.kinds.contains_key(&req.kind) {
        eprintln!("cai job: unknown kind {:?}", req.kind);
        let result = base_result(&req, &job_id, "no_offer", "none");
        return finish(&result);
    }

    let work = out.join("work");
    if let Err(e) = create_dir_0700(&work) {
        eprintln!("cai job: {e:#}");
        return Ok(ExitCode::from(2));
    }
    for (path, _media, _role, bytes) in &input_bytes {
        let dest = work.join("inputs").join(Path::new(path));
        if let Some(parent) = dest.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            eprintln!("cai job: cannot create {}: {e}", parent.display());
            return Ok(ExitCode::from(2));
        }
        if let Err(e) = std::fs::write(&dest, bytes) {
            eprintln!("cai job: cannot write {}: {e}", dest.display());
            return Ok(ExitCode::from(2));
        }
    }
    let mut brief_for_model = String::from_utf8_lossy(&brief_bytes).into_owned();
    if !input_bytes.is_empty() {
        brief_for_model.push_str("\n\nInputs:\n");
        for (path, _media, role, _bytes) in &input_bytes {
            brief_for_model.push_str(&format!("- inputs/{path} ({role})\n"));
        }
    }
    // In the working directory: some harnesses are given the name of the brief, and the cage shows
    // them no other place.
    let brief_path = work.join("brief.md");
    if let Err(e) = std::fs::write(&brief_path, &brief_for_model) {
        eprintln!("cai job: cannot write {}: {e}", brief_path.display());
        return Ok(ExitCode::from(2));
    }

    // Order from the request. `exclude_sessions` needs nothing: every run is
    // a new session.
    let order_type = match req.wait.as_str() {
        "this-tier-wait" => OrderType::ThisTierWait,
        "deadline-then-upgrade" => OrderType::DeadlineThenUpgrade,
        _ => OrderType::NowAnyTier,
    };
    let work_abs = std::fs::canonicalize(&work).unwrap_or_else(|_| {
        if work.is_absolute() {
            work.clone()
        } else {
            std::env::current_dir()
                .map(|c| c.join(&work))
                .unwrap_or_else(|_| work.clone())
        }
    });
    let opts = crate::run::RunOptions {
        order: Order {
            kind: req.kind.clone(),
            tier: req.tier.clone(),
            order_type,
            deadline: req.deadline.clone(),
            zone,
            price_limit: PriceLimit::NothingExtra,
            tools: false,
            min_context_tokens: None,
            exclude_makers: req.exclude_makers.clone(),
            not_maker: None,
            runnable_only: true,
            units: 1.0,
            holder: "cai-job".into(),
        },
        brief_path: work_abs.join("brief.md"),
        gate: String::new(),
        dir: work_abs.clone(),
        timeout_override: None,
        gate_timeout: 600,
        runs_path: runs,
        quota_timeout: None,
        max_age_secs: 0,
        order_id: order_id.clone(),
        harnesses,
        wait_max_secs: 0,
        launcher_dirs,
        cage: Some(cage),
        answer_gate: true,
    };

    let mut outcomes: Vec<crate::run::AttemptOutcome> = Vec::new();
    let records = crate::run::execute_with_outcomes(
        &catalog,
        &ledger,
        &opts,
        repo_root.as_deref(),
        &mut outcomes,
    );
    if let Err(e) = &records {
        // A result, not a refusal: the sender has to learn what became of it.
        eprintln!("cai job: {e:#}");
        if e.is::<crate::run::NoOffer>() {
            return finish(&base_result(&req, &job_id, "no_offer", "none"));
        }
    }

    let now = cai_s::now_secs();
    // The last attempt that ran; one that could not start is in the journal only.
    let last = outcomes.last();
    if let Some((outcome, answer)) = last.and_then(|o| o.answer.as_ref().map(|a| (o, a)))
        && records.is_ok()
    {
        let rec = &outcome.record;
        let answer_path = out.join("answer.txt");
        if let Err(e) = std::fs::write(&answer_path, answer) {
            eprintln!("cai job: cannot write {}: {e}", answer_path.display());
            return Ok(ExitCode::from(2));
        }
        let mut usage = serde_json::Map::new();
        usage.insert("tokens_in".into(), json!(rec.tokens_in));
        usage.insert("tokens_out".into(), json!(rec.tokens_out));
        usage.insert("tokens_cached".into(), json!(rec.tokens_cached));
        usage.insert("cost".into(), json!({"amount": "0", "currency": "USD"}));
        let mut result = base_result(&req, &job_id, "completed", "none");
        let obj = result.as_object_mut().expect("result object");
        // A completed result must say what ran (result schema).
        obj.insert("maker".into(), json!(rec.maker));
        obj.insert("model".into(), json!(rec.model));
        if let Some(sid) = &outcome.session_id {
            obj.insert("session_id".into(), json!(sid));
        } else {
            // The result schema requires a session id when completed; where
            // the harness reports none, name the order's session.
            obj.insert("session_id".into(), json!(job_id.clone()));
        }
        obj.insert(
            "output".into(),
            json!({
                "path": "answer.txt",
                "sha256": sha256_hex(answer.as_bytes()),
                "media_type": "text/plain",
            }),
        );
        obj.insert("usage".into(), Value::Object(usage));
        return finish(&result);
    }

    // Nothing passed: report the last attempt that ran, if any ran.
    let mut result = base_result(&req, &job_id, "failed", "harness");
    let obj = result.as_object_mut().expect("result object");
    if let Some(outcome) = last {
        let rec = &outcome.record;
        let mut usage = serde_json::Map::new();
        usage.insert("tokens_in".into(), json!(rec.tokens_in));
        usage.insert("tokens_out".into(), json!(rec.tokens_out));
        usage.insert("tokens_cached".into(), json!(rec.tokens_cached));
        usage.insert("cost".into(), json!({"amount": "0", "currency": "USD"}));
        obj.insert("maker".into(), json!(rec.maker));
        obj.insert("model".into(), json!(rec.model));
        if let Some(sid) = &outcome.session_id {
            obj.insert("session_id".into(), json!(sid));
        }
        if let Some(kind) = rec.error.as_ref().map(|e| e.kind) {
            if kind == ErrorKind::TimedOut {
                obj.insert("execution".into(), json!("timed_out"));
            }
            obj.insert("failure_class".into(), json!(failure_class(Some(kind))));
            if let Some(ra) = retry_after(outcome.reset_at_epoch, outcome.retry_after_secs, now) {
                obj.insert("retry_after".into(), json!(ra));
            }
        }
        obj.insert("usage".into(), Value::Object(usage));
    } else {
        // No attempt started: cost is null (nothing was spent or reported).
        let mut usage = serde_json::Map::new();
        usage.insert("tokens_in".into(), Value::Null);
        usage.insert("tokens_out".into(), Value::Null);
        usage.insert("tokens_cached".into(), Value::Null);
        usage.insert("cost".into(), Value::Null);
        obj.insert("usage".into(), Value::Object(usage));
    }
    finish(&result)
}
