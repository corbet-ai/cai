//! `cai job`: take one job-request file, run it, write one result file.
//!
//! Nothing is started before all checks pass: the request is validated
//! against the work-contract schema, paid work and repository work are
//! refused with a `no_offer` result, and every input file is opened without
//! following a symlink below the request directory, hash-checked, and
//! copied. Only then is a harness started, always through the cage.
//!
//! A result that is not `completed` always carries a `reason`, the same line that
//! goes to stderr: whoever sent the order reads the result file, not our output.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use cai_m::{Catalog, Order, OrderType, PriceLimit, Zone};
use caih::error::ErrorKind;
use caip::KindProfile;
use caip::prompt::{PromptLimits, PromptSheet};
use cais::Ledger;
use serde::Deserialize as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::approval::{
    ApprovalUrl, JobPriceLimit, WantedFile, format_microusd_to_usd, load_wanted_file,
    parse_usd_to_microusd,
};
use crate::job_files::{Folders, Want};
use crate::run::AttemptOutcome;

/// Settings for `cai job` passed from `main.rs`.
pub struct JobArgs {
    pub request: PathBuf,
    pub out: PathBuf,
    pub cage: PathBuf,
    /// Journal of every attempt, the same file `cai run` writes.
    pub runs: PathBuf,
    /// Optional JSON file describing `wanted`, `max_calls`, and `max_rounds` for paid approvals.
    pub wanted: Option<PathBuf>,
    pub catalog: Catalog,
    pub ledger: Ledger,
    pub harnesses: Vec<caih::HarnessCard>,
    /// Folder of the prompt sheets: what is known of the limits of a model.
    pub prompt_sheets: PathBuf,
    pub launcher_dirs: BTreeMap<String, PathBuf>,
    pub repo_root: Option<PathBuf>,
    pub order_id: String,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn create_dir_0700(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))
}

/// Read `base/<rel>` without following a link below `base`: every part is opened inside the one
/// before it, so that nobody can put a link there between a check and the opening.
fn read_no_link(base: &Path, rel: &Path) -> Result<Vec<u8>> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let folder = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut at = open(base, folder, Mode::empty())
        .with_context(|| format!("cannot open {}", base.display()))?;
    let mut parts = rel.components().peekable();
    while let Some(part) = parts.next() {
        let std::path::Component::Normal(name) = part else {
            bail!("path {rel:?} is not a plain spelling");
        };
        let flags = if parts.peek().is_some() {
            folder | OFlags::NOFOLLOW
        } else {
            // NONBLOCK: a pipe under that name must not hold us up; it is refused below.
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
        };
        at = openat(&at, name, flags, Mode::empty())
            .with_context(|| format!("cannot open {rel:?}, or a link stands in its path"))?;
    }
    let mut file = std::fs::File::from(at);
    if !file.metadata()?.is_file() {
        bail!("{rel:?} is not a regular file");
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("cannot read {rel:?}"))?;
    Ok(bytes)
}

fn failure_class(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::QuotaExceeded | ErrorKind::RateLimit | ErrorKind::PaymentRequired => "quota",
        ErrorKind::AuthError => "auth",
        ErrorKind::NetworkError => "transport",
        _ => "harness",
    }
}

fn retry_after(
    reset_at_epoch: Option<u64>,
    retry_after_secs: Option<u64>,
    now: u64,
) -> Option<String> {
    if let Some(ep) = reset_at_epoch {
        return Some(caio::time::format_rfc3339(ep));
    }
    retry_after_secs.map(|s| caio::time::format_rfc3339(now.saturating_add(s)))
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
    item_id: String,
    step: String,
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
    price_limit: JobPriceLimit,
    model: Option<String>,
    seed: Option<u64>,
    want: Option<Want>,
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
    let price_limit = match get("price_limit") {
        None | Some(Value::Null) => JobPriceLimit::None,
        Some(Value::String(w)) if w == "any" => JobPriceLimit::Any,
        Some(Value::Object(obj)) => {
            let amount = obj
                .get("amount")
                .and_then(Value::as_str)
                .context("price_limit.amount is missing or not a string")?;
            JobPriceLimit::AmountMicroUsd(parse_usd_to_microusd(amount)?)
        }
        Some(_) => bail!("invalid price_limit"),
    };
    Ok(JobRequest {
        order_id: s("order_id")?,
        slice_id: s("slice_id")?,
        item_id: s("item_id")?,
        step: s("step")?,
        request_id: s("request_id")?,
        kind: s("kind")?,
        // Empty is the same as absent: the kind's default tier.
        tier: get("tier")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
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
        price_limit,
        model: get("model").and_then(Value::as_str).map(str::to_owned),
        seed: get("seed").and_then(Value::as_u64),
        want: get("want")
            .map(Want::deserialize)
            .transpose()
            .context("request field \"want\" cannot be read")?,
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

/// The result of a job that did not complete, with its `reason`: one line, whatever `why` holds.
fn not_completed(
    req: &JobRequest,
    job_id: &str,
    execution: &str,
    failure: &str,
    why: &str,
) -> Value {
    let reason = why.split_whitespace().collect::<Vec<_>>().join(" ");
    eprintln!("cai job: {reason}");
    let mut result = base_result(req, job_id, execution, failure);
    result["reason"] = json!(reason);
    result
}

/// Why one attempt failed, in words of our own: what a harness wrote never gets here.
fn why_failed(outcome: &AttemptOutcome) -> String {
    let rec = &outcome.record;
    let Some(error) = &rec.error else {
        return outcome
            .why
            .clone()
            .unwrap_or_else(|| "it left no result".to_owned());
    };
    match (&outcome.why, error.kind, error.exit_code) {
        (Some(why), _, _) => why.clone(),
        (None, ErrorKind::TimedOut, _) => format!("{error} after {:.0} s", rec.seconds),
        // `caih`'s cage ends with 125 when it refuses; the harness has not run then.
        (None, ErrorKind::NonZeroExit, Some(125)) => {
            format!("{error}, the code of a cage that refuses to start")
        }
        _ => error.to_string(),
    }
}

/// The failed attempts, one line each. With several each one is named, since the result itself
/// names the model of the last one only.
fn failed_attempts(outcomes: &[AttemptOutcome]) -> Vec<String> {
    let failed = outcomes.iter().filter(|o| !o.record.pass);
    failed
        .map(|o| match outcomes.len() {
            1 => why_failed(o),
            _ => format!(
                "attempt {} ({}): {}",
                o.record.attempt,
                o.record.model,
                why_failed(o)
            ),
        })
        .collect()
}

/// The limits in the sheet that answers for this kind, model and access, if there is one.
fn limits_of<'s>(
    sheets: &'s BTreeMap<String, PromptSheet>,
    kind: &str,
    model: &str,
    access: &str,
) -> Option<&'s PromptLimits> {
    sheets
        .values()
        .find(|s| {
            s.kinds.iter().any(|k| k == kind)
                && s.answers
                    .iter()
                    .any(|a| a.model == model && a.access == access)
        })
        .map(|s| &s.limits)
}

/// Run one job. Exit 0 completed, 1 a result was written with anything else,
/// 2 a refused request (no result).
pub fn run(args: JobArgs) -> Result<ExitCode> {
    let JobArgs {
        request,
        out,
        cage,
        runs,
        wanted,
        mut catalog,
        ledger,
        harnesses,
        prompt_sheets,
        launcher_dirs,
        repo_root,
        order_id,
    } = args;

    // The cage is required and must be an absolute path to an executable file.
    let cage_ok = cage.is_absolute()
        && std::fs::metadata(&cage)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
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

    // Validate optional --wanted FILE and deadline before creating the output directory.
    let wanted_file = match wanted {
        Some(path) => match load_wanted_file(&path) {
            Ok(wf) => wf,
            Err(e) => {
                eprintln!("cai job: {e:#}");
                return Ok(ExitCode::from(2));
            }
        },
        None => WantedFile::default(),
    };
    let deadline_epoch = match req.deadline.as_deref() {
        Some(d) => match caio::time::parse_rfc3339(d) {
            Some(ep) => Some(ep),
            None => {
                eprintln!("cai job: invalid RFC 3339 deadline {d:?}");
                return Ok(ExitCode::from(2));
            }
        },
        None => None,
    };

    // Only validate CAI_APPROVAL_URL when price_limit is present. When absent,
    // the approval service is never contacted.
    let approval_url = if req.price_limit != JobPriceLimit::None {
        match std::env::var("CAI_APPROVAL_URL") {
            Ok(raw) => match ApprovalUrl::parse(&raw) {
                Ok(url) => Some(url),
                Err(e) => {
                    eprintln!("cai job: {e:#}");
                    return Ok(ExitCode::from(2));
                }
            },
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                eprintln!("cai job: CAI_APPROVAL_URL is not valid UTF-8");
                return Ok(ExitCode::from(2));
            }
        }
    } else {
        None
    };

    // Files: read once and compare the hash; those same bytes are written below. A refusal leaves
    // nothing behind, so the same request can be sent again to the same directory.
    let req_dir = request
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    // The brief first, so a wrong hash or a link refuses before anything runs.
    let read_checked = |rel: &Path, want: &str| -> Result<Vec<u8>> {
        let bytes = read_no_link(&req_dir, rel)?;
        if sha256_hex(&bytes) != want {
            bail!("sha256 of {rel:?} does not match the request");
        }
        Ok(bytes)
    };
    let brief_bytes = match read_checked(Path::new(&req.brief_path), &req.brief_sha256) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("cai job: {e:#}");
            return Ok(ExitCode::from(2));
        }
    };
    let mut input_bytes: Vec<(String, String, String, Vec<u8>)> = Vec::new();
    // The contract: the brief is relative to the request, the inputs to the directory of the brief.
    let brief_dir = Path::new(&req.brief_path).parent().unwrap_or(Path::new(""));
    for (path, sha, media, role) in &req.inputs {
        match read_checked(&brief_dir.join(path), sha) {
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
    let no_offer = |why: &str| not_completed(&req, &job_id, "no_offer", "none", why);

    // Money: without CAI_APPROVAL_URL, paid work is not possible yet.
    if req.price_limit != JobPriceLimit::None && approval_url.is_none() {
        return finish(&no_offer("paid work is not possible yet"));
    }

    // Repository work is not possible yet.
    if req.has_workspace || req.has_repository {
        return finish(&no_offer("work in a repository is not possible yet"));
    }

    // Zone: a zone cai's Zone does not know gives no_offer, never a weaker zone.
    let zone = match req.zone.as_str() {
        "public" => Zone::Public,
        "private" => Zone::Private,
        "confidential" => Zone::Confidential,
        other => return finish(&no_offer(&format!("unknown zone {other:?}"))),
    };

    // Unknown kind or tier gives no_offer.
    let Some(kind) = catalog.kinds.get_mut(&req.kind) else {
        return finish(&no_offer(&format!("unknown kind {:?}", req.kind)));
    };
    if let Some(tier) = &req.tier
        && !kind.tiers.iter().any(|t| &t.id == tier)
    {
        let known: Vec<&str> = kind.tiers.iter().map(|t| t.id.as_str()).collect();
        let why = format!("unknown tier {tier:?}, the kind has {}", known.join(", "));
        return finish(&no_offer(&why));
    }
    let none_left = |kind: &KindProfile| kind.tiers.iter().all(|t| t.candidates.is_empty());
    // A named model is that model or nothing: the others are not even candidates.
    if let Some(model) = &req.model {
        for tier in &mut kind.tiers {
            tier.candidates.retain(|c| &c.model == model);
        }
        if none_left(kind) {
            let why = format!("model {model:?} is not offered for kind {:?}", req.kind);
            return finish(&no_offer(&why));
        }
    }
    // Neither is an offer that cannot make what is wanted. The finished file would show it, but
    // only after a minute and a piece of the quota, and every time again.
    let mut out_of_reach: Vec<String> = Vec::new();
    if let Some(want) = &req.want {
        if !want.can_be_checked() {
            return finish(&no_offer("none of the wanted media types can be checked"));
        }
        // The limits only save a try, so work goes on without them.
        let sheets = caip::prompt::load_sheets(&prompt_sheets, &catalog.kinds_vocab)
            .unwrap_or_else(|e| {
                eprintln!("cai job: the limits of the models are not known: {e:#}");
                BTreeMap::new()
            });
        for tier in &mut kind.tiers {
            tier.candidates.retain(|c| {
                // A candidate that names no access is left to the check of the finished file.
                let access = c.access.as_deref().unwrap_or_default();
                let why = limits_of(&sheets, &req.kind, &c.model, access)
                    .and_then(|limits| want.out_of_reach(limits));
                match why {
                    None => true,
                    Some(why) => {
                        out_of_reach.push(format!("{} by {access}: {why}", c.model));
                        false
                    }
                }
            });
        }
        if none_left(kind) && !out_of_reach.is_empty() {
            let why = format!("no offer can make it: {}", out_of_reach.join("; "));
            return finish(&no_offer(&why));
        }
    }

    let mut brief_for_model = String::from_utf8_lossy(&brief_bytes).into_owned();
    if !input_bytes.is_empty() {
        brief_for_model.push_str("\n\nInputs:\n");
        for (path, _media, role, _bytes) in &input_bytes {
            brief_for_model.push_str(&format!("- inputs/{path} ({role})\n"));
        }
    }
    if let Some(want) = &req.want {
        brief_for_model.push_str(&want.brief_section(req.seed));
    } else if let Some(seed) = req.seed {
        brief_for_model.push_str(&format!("\n\nSeed: {seed}\n"));
    }
    let paid_inputs = if approval_url.is_some() {
        Some(input_bytes.clone())
    } else {
        None
    };
    let mut folders = Folders::new(
        out.clone(),
        input_bytes
            .into_iter()
            .map(|(path, _media, _role, bytes)| (path, bytes))
            .collect(),
        brief_for_model.clone(),
        req.want.clone(),
    );
    let work_abs = match folders.fresh() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("cai job: {e:#}");
            return Ok(ExitCode::from(2));
        }
    };

    // Order from the request. `exclude_sessions` needs nothing: every run is
    // a new session.
    let order_type = match req.wait.as_str() {
        "this-tier-wait" => OrderType::ThisTierWait,
        "deadline-then-upgrade" => OrderType::DeadlineThenUpgrade,
        _ => OrderType::NowAnyTier,
    };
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
        order_id: req.order_id.clone(),
        slice_id: req.slice_id.clone(),
        request_id: req.request_id.clone(),
        harnesses,
        wait_max_secs: 0,
        launcher_dirs,
        cage: Some(cage),
        answer_gate: true,
    };

    let mut outcomes: Vec<AttemptOutcome> = Vec::new();
    let records = crate::run::execute_with_outcomes(
        &catalog,
        &ledger,
        &opts,
        repo_root.as_deref(),
        &mut outcomes,
        &mut folders,
    );
    if let Err(e) = &records {
        // A result, not a refusal: the sender has to learn what became of it.
        if let Some(none) = e.downcast_ref::<crate::run::NoOffer>() {
            if let (Some(url), Some(inputs)) = (approval_url.as_ref(), paid_inputs.as_deref()) {
                let caller_file = std::env::var_os("CAI_CALLER_FILE").map(PathBuf::from);
                let paid = crate::approval::run_paid_job(crate::approval::PaidJobInput {
                    url,
                    caller_file: caller_file.as_deref(),
                    catalog: &catalog,
                    out_dir: &out,
                    runs_path: &opts.runs_path,
                    starting_attempt: outcomes.len().min(u8::MAX as usize) as u8,
                    job_id: &job_id,
                    order_id: &req.order_id,
                    slice_id: &req.slice_id,
                    request_id: &req.request_id,
                    item_id: &req.item_id,
                    step: &req.step,
                    kind: &req.kind,
                    tier: req.tier.as_deref(),
                    wait: &req.wait,
                    deadline_epoch,
                    zone,
                    exclude_makers: &req.exclude_makers,
                    price_limit: req.price_limit,
                    brief_for_model: &brief_for_model,
                    inputs,
                    want: req.want.as_ref(),
                    seed: req.seed,
                    wanted_file: &wanted_file,
                });
                let mut result = match &paid.reason {
                    None => base_result(&req, &job_id, paid.execution, paid.failure_class),
                    Some(why) => {
                        not_completed(&req, &job_id, paid.execution, paid.failure_class, why)
                    }
                };
                if let Some(maker) = paid.maker {
                    result["maker"] = json!(maker);
                }
                if let Some(model) = paid.model {
                    result["model"] = json!(model);
                }
                if let Some(sid) = paid.session_id {
                    result["session_id"] = json!(sid);
                }
                let cost = paid.cost_microusd.map(|c| {
                    json!({
                        "amount": format_microusd_to_usd(c),
                        "currency": "USD",
                    })
                });
                result["usage"] = json!({
                    "tokens_in": Value::Null,
                    "tokens_out": Value::Null,
                    "tokens_cached": Value::Null,
                    "cost": cost,
                });
                if let Some(output) = paid.output {
                    result["output"] = output;
                }
                if let Some(outputs) = paid.outputs {
                    result["outputs"] = json!(outputs);
                }
                return finish(&result);
            }
            let mut why = format!("{e:#}");
            if !out_of_reach.is_empty() {
                why.push_str(&format!("; cannot make it: {}", out_of_reach.join("; ")));
            }
            let mut result = no_offer(&why);
            if let Some(at) = &none.retry_at {
                result["retry_after"] = json!(at);
            }
            return finish(&result);
        }
    }
    let interrupted = records
        .as_ref()
        .is_err_and(|e| e.is::<crate::run::InterruptedError>());
    // Everything that went wrong, for `reason`. On a job that completes after all it is said on
    // stderr only.
    let mut trouble = if interrupted {
        // What the signal cut off has no reason of its own.
        Vec::new()
    } else {
        failed_attempts(&outcomes)
    };
    if let Err(e) = &records {
        trouble.push(format!("{e:#}"));
    }

    let now = cais::now_secs();
    // The last attempt that ran; one that could not start is in the journal only.
    let last = outcomes.last();
    let Some(outcome) = last else {
        // Nothing ran: nothing was spent or reported.
        let execution = if interrupted { "cancelled" } else { "failed" };
        let mut result = not_completed(&req, &job_id, execution, "harness", &trouble.join("; "));
        result["usage"] =
            json!({"tokens_in": null, "tokens_out": null, "tokens_cached": null, "cost": null});
        return finish(&result);
    };
    let rec = &outcome.record;

    // An answer is an answer, also when the journal or the slot failed afterwards (said above).
    let mut output = None;
    if let Some(answer) = &outcome.answer {
        match std::fs::write(out.join("answer.txt"), answer) {
            Ok(()) => {
                output = Some(json!({
                    "path": "answer.txt",
                    "sha256": sha256_hex(answer.as_bytes()),
                    "media_type": "text/plain",
                }));
            }
            Err(e) => trouble.push(format!("cannot write the answer: {e}")),
        }
    }
    let mut outputs = None;
    if let Some(accepted) = &folders.accepted {
        match accepted.store(&out) {
            Ok(list) => outputs = Some(list),
            Err(e) => trouble.push(format!("{e:#}")),
        }
    }
    let done = output.is_some() || outputs.is_some();
    let kind = rec.error.as_ref().map(|e| e.kind);
    let (execution, failure) = if done {
        ("completed", "none")
    } else if interrupted {
        ("cancelled", "harness")
    } else if kind == Some(ErrorKind::TimedOut) {
        ("timed_out", "harness")
    } else {
        ("failed", kind.map_or("harness", failure_class))
    };
    let mut result = if done {
        for line in &trouble {
            eprintln!("cai job: {line}");
        }
        base_result(&req, &job_id, execution, failure)
    } else {
        not_completed(&req, &job_id, execution, failure, &trouble.join("; "))
    };
    result["maker"] = json!(rec.maker);
    // What the harness says it ran; the name in our declarations may be an alias.
    let said = |s: &Option<String>| s.clone().filter(|s| !s.trim().is_empty());
    result["model"] = json!(said(&outcome.reported_model).unwrap_or_else(|| rec.model.clone()));
    if let Some(sid) = said(&outcome.session_id) {
        result["session_id"] = json!(sid);
    } else if done {
        // The contract requires one; where the harness names none, the job's own id stands in.
        result["session_id"] = json!(job_id);
    }
    if !done && let Some(at) = retry_after(outcome.reset_at_epoch, outcome.retry_after_secs, now) {
        result["retry_after"] = json!(at);
    }
    // Only offers that cost nothing extra run here. Null when the harness reported nothing.
    let reported = rec.tokens_in.is_some() || rec.tokens_out.is_some();
    result["usage"] = json!({
        "tokens_in": rec.tokens_in,
        "tokens_out": rec.tokens_out,
        "tokens_cached": rec.tokens_cached,
        "cost": reported.then(|| json!({"amount": "0", "currency": "USD"})),
    });
    if let Some(output) = output {
        result["output"] = output;
    }
    if let Some(outputs) = outputs {
        result["outputs"] = json!(outputs);
    }
    if done {
        if req.seed.is_some() {
            eprintln!("cai job: not checked: seed");
        }
        if let (Some(want), Some(accepted)) = (&req.want, &folders.accepted) {
            for wish in accepted.unchecked(want) {
                eprintln!("cai job: not checked: {wish}");
            }
        }
    }
    finish(&result)
}
