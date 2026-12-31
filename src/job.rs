//! `cai job`: take one order, run it, hand back one result.
//!
//! The order is a job-request file of the work contract, or a few flags made into the same request
//! ([`crate::ask`]). Nothing is started before all checks pass: the request is validated against
//! the work-contract schema, paid work and repository work are refused with a `no_offer` result,
//! and every file a request names is opened without following a symlink below the request
//! directory, hash-checked, and copied. Only then is a harness started, always through the cage.
//!
//! A result that is not `completed` always carries a `reason`, the same line that
//! goes to stderr: whoever sent the order reads the result file, not our output.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use cai_m::{Catalog, Hurdle, InputKind, Order, OrderType, PriceLimit, Zone};
use caih::error::{ErrorInfo, ErrorKind};
use caip::prompt::{PromptLimits, PromptSheet};
use caip::{KindEntry, KindProfile};
use cais::Ledger;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::approval::{
    ApprovalUrl, JobPriceLimit, WantedFile, format_microusd_to_usd, load_wanted_file,
    parse_usd_to_microusd,
};
use crate::ask::{Ask, Files, InputFile};
use crate::job_files::{Folders, InputNeeds, Want, needs_of, tokens_of_text, types_of};
use crate::run::AttemptOutcome;

/// Room for the answer in the context of a model. Few answers are longer; one that does not fit
/// comes back as cut off, and the next model is asked.
const ANSWER_TOKENS: u64 = 8_000;

/// What a harness tells the model before our first word: its rules and its tools.
const HARNESS_TOKENS: u64 = 20_000;

/// Where the order of a job comes from.
pub enum JobOrder {
    /// A request file of the work contract.
    File(PathBuf),
    /// Flags, made into the same request.
    Asked(Box<Ask>),
}

/// Settings for `cai job` passed from `main.rs`.
pub struct JobArgs {
    pub order: JobOrder,
    /// The folder the result goes to. `None`: the answer is printed, and nothing else is kept but
    /// the lines in the journal.
    pub out: Option<PathBuf>,
    pub cage: PathBuf,
    /// Journal of every attempt, the same file `cai job climb` writes.
    pub runs: PathBuf,
    /// Optional JSON file describing `wanted`, `max_calls`, and `max_rounds` for paid approvals.
    pub wanted: Option<PathBuf>,
    pub catalog: Catalog,
    pub ledger: Ledger,
    pub harnesses: Vec<caih::HarnessCard>,
    /// Folder of the prompt sheets, which say the limits of a model; without one the built-in.
    pub prompt_sheets: Option<PathBuf>,
    pub launcher_dirs: BTreeMap<String, PathBuf>,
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

fn failure_class(error: &ErrorInfo) -> &'static str {
    match error.kind {
        ErrorKind::QuotaExceeded | ErrorKind::RateLimit | ErrorKind::PaymentRequired => "quota",
        ErrorKind::AuthError => "auth",
        ErrorKind::NetworkError => "transport",
        // It broke down, and a later try may get through. What it turned down (a 4xx), it will
        // turn down again.
        ErrorKind::ProviderError if error.http_status.is_none_or(|status| status >= 500) => {
            "transport"
        }
        ErrorKind::Refused => "refused",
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
    inputs: Vec<NamedInput>,
    has_workspace: bool,
    has_repository: bool,
    price_limit: JobPriceLimit,
    model: Option<String>,
    seed: Option<u64>,
    want: Option<Want>,
}

/// A file as a request names it, before it is read.
#[derive(Debug, Clone, Deserialize)]
struct NamedInput {
    path: String,
    sha256: String,
    media_type: String,
    role: String,
    #[serde(default)]
    language: Option<String>,
}

fn parse_request(value: &Value) -> Result<JobRequest> {
    let get = |k: &str| value.get(k);
    let s = |k: &str| -> Result<String> {
        get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("request field {k:?} is missing or not a string"))
    };
    let inputs = get("inputs")
        .map(Vec::<NamedInput>::deserialize)
        .transpose()
        .context("request field \"inputs\" cannot be read")?
        .unwrap_or_default();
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

/// The result of a job that did not complete, with its `reason`. Whoever reads standard error gets
/// `why` in its lines; the contract wants one line, whatever `why` holds.
fn not_completed(
    req: &JobRequest,
    job_id: &str,
    execution: &str,
    failure: &str,
    why: &str,
) -> Value {
    eprintln!("cai job: {why}");
    let mut result = base_result(req, job_id, execution, failure);
    result["reason"] = json!(one_line(why));
    result
}

/// Several lines as one. What is no whole sentence is set off by a semicolon.
fn one_line(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(if out.ends_with('.') { " " } else { "; " });
        }
        out.push_str(&line);
    }
    out
}

/// The failure class of an order nobody took. A program has to tell what passes from what does
/// not: `quota` where it is a question of how much is left or free, `transport` where nobody
/// could look, `none` where the order is one that nobody here can do.
fn class_of(none: &crate::run::NoOffer) -> &'static str {
    match none.later {
        Some(Hurdle::Busy | Hurdle::UsedUp) => "quota",
        Some(_) => "transport",
        None => "none",
    }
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
        (None, ErrorKind::ProviderError, _) => match error.http_status {
            Some(status) => format!("the provider failed or turned it down (HTTP {status})"),
            None => "the provider failed or turned it down".to_owned(),
        },
        (None, ErrorKind::CutOff, _) => {
            "the answer was cut off: it grew longer than this model may write at once".to_owned()
        }
        (None, ErrorKind::Refused, _) => {
            "a filter of the provider refused the question or the answer".to_owned()
        }
        (None, ErrorKind::Empty, _) => "the answer came without a word".to_owned(),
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

/// What a file is to this kind of work that is neither text nor a picture nor a PDF: a recording,
/// where its models listen or watch. From a film a model that listens is given the sound.
fn listens(kind: &KindEntry) -> Option<InputKind> {
    let takes = |what: InputKind| kind.modalities_in.iter().any(|m| m == what.as_str());
    [InputKind::Audio, InputKind::Video]
        .into_iter()
        .find(|what| takes(*what))
}

/// Whether an order needs a model with tools, and how much a model has to be able to read.
///
/// Without tools a model is asked directly, where it can be: seconds and a few hundred tokens
/// instead of a harness that first reads its own rules. Then everything has to go into the
/// question and come back as the answer.
fn way_of(
    catalog: &Catalog,
    kind: &KindProfile,
    want: Option<&Want>,
    brief: &str,
    needs: &InputNeeds,
) -> (bool, u64) {
    let brief = tokens_of_text(brief.len());
    let all_at_once = brief + needs.tokens + ANSWER_TOKENS;
    let models = catalog.vendors.values().flat_map(|vendor| &vendor.models);
    let largest = models.filter_map(|m| m.context_tokens).max().unwrap_or(0);
    let tools = want.is_some_and(|want| !want.can_be_an_answer())
        || !needs.can_go_along
        || all_at_once > largest
        || kind.tiers.iter().all(|t| t.settings.tools == Some(true));
    // With tools the files are read from the folder, in parts if need be.
    let context = if tools {
        HARNESS_TOKENS + brief + ANSWER_TOKENS
    } else {
        all_at_once
    };
    (tools, context)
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

/// The order with its files, checked against the contract. Files are read once and what was
/// checked is what the model gets. A refusal leaves nothing behind, so the same order can be given
/// again.
fn take(order: JobOrder, job_id: &str, kinds: &[KindEntry]) -> Result<(JobRequest, Files)> {
    let (request, asked) = match order {
        JobOrder::File(path) => {
            let raw =
                std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            let request: Value = serde_json::from_slice(&raw).context("request is not JSON")?;
            (request, Err(path))
        }
        JobOrder::Asked(ask) => {
            let (request, files) = ask.request(job_id, kinds)?;
            (request, Ok(files))
        }
    };
    let faults = caic::work_contract::faults("job-request", &request)?;
    if !faults.is_empty() {
        bail!("the order is not valid:\n  {}", faults.join("\n  "));
    }
    let request = parse_request(&request)?;
    let files = match asked {
        Ok(files) => files,
        Err(path) => files_of(&request, &path)?,
    };
    Ok((request, files))
}

/// The files a request names, each compared with its hash.
fn files_of(request: &JobRequest, file: &Path) -> Result<Files> {
    let folder = match file.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    let checked = |rel: &Path, want: &str| -> Result<Vec<u8>> {
        let bytes = read_no_link(folder, rel)?;
        if sha256_hex(&bytes) != want {
            bail!("sha256 of {rel:?} does not match the request");
        }
        Ok(bytes)
    };
    let brief = checked(Path::new(&request.brief_path), &request.brief_sha256)?;
    // The contract: the brief is relative to the request, the inputs to the directory of the brief.
    let beside = Path::new(&request.brief_path)
        .parent()
        .unwrap_or(Path::new(""));
    let inputs = request
        .inputs
        .iter()
        .map(|named| {
            Ok(InputFile {
                bytes: checked(&beside.join(&named.path), &named.sha256)?,
                path: named.path.clone(),
                media_type: named.media_type.clone(),
                role: named.role.clone(),
                language: named.language.clone(),
            })
        })
        .collect::<Result<Vec<InputFile>>>()?;
    Ok(Files { brief, inputs })
}

/// Run one job. Exit 0 completed, 1 a result was written with anything else,
/// 2 a refused request (no result).
pub fn run(args: JobArgs) -> Result<ExitCode> {
    let JobArgs {
        order,
        out,
        cage,
        runs,
        wanted,
        mut catalog,
        ledger,
        harnesses,
        prompt_sheets,
        launcher_dirs,
        order_id,
    } = args;

    if let Err(e) = crate::start::check_cage(&cage) {
        eprintln!("cai job: {e:#}");
        return Ok(ExitCode::from(2));
    }

    // Without a folder for the result the work still needs one; it goes when the job is over.
    let mut passing = None;
    let out = match out {
        Some(out) if out.exists() => {
            eprintln!(
                "cai job: output directory already exists: {}",
                out.display()
            );
            return Ok(ExitCode::from(2));
        }
        Some(out) => out,
        None => {
            let folder = tempfile::Builder::new()
                .prefix("cai-job-")
                .tempdir()
                .context("cannot create a folder to work in")?;
            passing.insert(folder).path().join("job")
        }
    };

    let job_id = order_id;
    let (req, files) = match take(order, &job_id, &catalog.kinds_vocab) {
        Ok(taken) => taken,
        Err(e) => {
            eprintln!("cai job: {e:#}");
            return Ok(ExitCode::from(2));
        }
    };

    // What a kind lives on cannot be left out. Its model answers all the same ("I have started a
    // picture", "I see none"), and these words would pass for the work. Where nobody offers the
    // kind, that is said further down and comes first.
    let served = catalog.kinds.contains_key(&req.kind);
    let kinds = &catalog.kinds_vocab;
    if let Some(kind) = kinds.iter().find(|k| served && k.id == req.kind) {
        let mut missing = Vec::new();
        let made = &kind.modalities_out;
        if kind.makes_only_media() && !req.want.as_ref().is_some_and(|want| want.is_of(made)) {
            missing.push(format!(
                "want: {:?} makes files; say of which type with --want ({}) and where they go with \
                 --out",
                kind.id,
                types_of(made)
            ));
        }
        if let Some(what) = kind.works_on()
            && files.inputs.iter().all(|file| file.bytes.is_empty())
        {
            missing.push(format!(
                "inputs: {:?} works on a file ({what}); hand it over with --input",
                kind.id
            ));
        }
        if !missing.is_empty() {
            eprintln!(
                "cai job: the order is not valid:\n  {}",
                missing.join("\n  ")
            );
            return Ok(ExitCode::from(2));
        }
    }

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

    // From here the output directory exists and a result can be written.
    if let Err(e) = create_dir_0700(&out) {
        eprintln!("cai job: {e:#}");
        return Ok(ExitCode::from(2));
    }

    let finish = |result: &Value| -> Result<ExitCode> {
        write_result(&out, result).map_err(|e| anyhow::anyhow!("{e:#}"))?;
        if result.get("execution").and_then(Value::as_str) != Some("completed") {
            return Ok(ExitCode::from(1));
        }
        if passing.is_some() {
            // The result goes with its folder: what of it is worth keeping is said here.
            let said = |field: &str| result.get(field).and_then(Value::as_str).unwrap_or("?");
            let answer = std::fs::read(out.join("answer.txt")).context("the answer is gone")?;
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&answer)?;
            if !answer.ends_with(b"\n") {
                stdout.write_all(b"\n")?;
            }
            stdout.flush()?;
            eprintln!(
                "cai job: answered by {} (request {})",
                said("model"),
                said("request_id")
            );
        }
        Ok(ExitCode::SUCCESS)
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
    if !catalog.kinds.contains_key(&req.kind) {
        return finish(&no_offer(&catalog.unserved(&req.kind)));
    }
    let kind = catalog.kinds.get_mut(&req.kind).expect("looked up above");
    if let Some(tier) = &req.tier
        && !kind.tiers.iter().any(|t| &t.id == tier)
    {
        let known: Vec<&str> = kind.tiers.iter().map(|t| t.id.as_str()).collect();
        let why = format!("unknown tier {tier:?}, the kind has {}", known.join(", "));
        return finish(&no_offer(&why));
    }
    let none_left = |kind: &KindProfile| kind.tiers.iter().all(|t| t.candidates.is_empty());
    if let Some(model) = &req.model
        && let Err(why) = crate::run::only_model(kind, model)
    {
        return finish(&no_offer(&why));
    }
    // Neither is an offer that cannot make what is wanted. The finished file would show it, but
    // only after a minute and a piece of the quota, and every time again.
    let mut out_of_reach: Vec<String> = Vec::new();
    if let Some(want) = &req.want {
        if !want.can_be_checked() {
            return finish(&no_offer("none of the wanted media types can be checked"));
        }
        // The limits only save a try, so work goes on without them.
        let sheets = crate::prompt::sheets(prompt_sheets.as_deref(), &catalog.kinds_vocab)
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
            let why = format!(
                "nobody here can make what is wanted.\n  {}",
                out_of_reach.join("\n  ")
            );
            return finish(&no_offer(&why));
        }
    }

    let mut brief = String::from_utf8_lossy(&files.brief).into_owned();
    if !files.inputs.is_empty() {
        brief.push_str("\n\nInputs:\n");
        for file in &files.inputs {
            brief.push_str(&format!("- inputs/{} ({}", file.path, file.role));
            if let Some(language) = &file.language {
                brief.push_str(&format!("; spoken language: {language}"));
            }
            brief.push_str(")\n");
        }
    }
    let kinds = &catalog.kinds_vocab;
    let recordings = kinds.iter().find(|k| k.id == req.kind).and_then(listens);
    let needs = needs_of(files.inputs.iter().map(|f| f.bytes.as_slice()), recordings);
    let kind = &catalog.kinds[&req.kind];
    let (tools, context_tokens) = way_of(&catalog, kind, req.want.as_ref(), &brief, &needs);
    let paid_inputs = approval_url.is_some().then(|| files.inputs.clone());
    let mut folders = Folders::new(
        out.clone(),
        req.kind.clone(),
        files.inputs,
        brief,
        req.seed,
        req.want.clone(),
    );
    let work_abs = match folders.fresh(tools) {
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
        named_model: req.model.is_some(),
        order: Order {
            kind: req.kind.clone(),
            tier: req.tier.clone(),
            order_type,
            deadline: req.deadline.clone(),
            zone,
            price_limit: PriceLimit::NothingExtra,
            tools,
            min_context_tokens: Some(context_tokens),
            inputs: needs.kinds,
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
        max_age_secs: crate::run::READING_SECS,
        order_id: req.order_id.clone(),
        slice_id: req.slice_id.clone(),
        request_id: req.request_id.clone(),
        harnesses,
        wait_max_secs: 0,
        launcher_dirs,
        cage: Some(cage),
        answer_gate: true,
        progress: Some("cai job"),
    };

    let mut outcomes: Vec<AttemptOutcome> = Vec::new();
    let records =
        crate::run::execute_with_outcomes(&catalog, &ledger, &opts, &mut outcomes, &mut folders);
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
                    named_model: req.model.is_some(),
                    exclude_makers: &req.exclude_makers,
                    price_limit: req.price_limit,
                    brief_for_model: &folders.brief_for(false),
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
            let mut why = none.to_string();
            for line in &out_of_reach {
                why.push_str(&format!("\n  {line}"));
            }
            let mut result = not_completed(&req, &job_id, "no_offer", class_of(none), &why);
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
        (
            "failed",
            rec.error.as_ref().map_or("harness", failure_class),
        )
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
