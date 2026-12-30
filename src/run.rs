//! `cai job climb`, declared `slot take`, and `cai test run` admission & settlement orchestration.
//!
//! Invariants:
//! - Structured errors (`ErrorInfo`) only: never write free text from a harness, observer, or
//!   model into JSONL logs or stdout.
//! - Honors the matcher's `Decision` strictly (`Wait` and `NoEligible` never launch another tier).
//! - Single admission gate for EVERY harness launch (`cai job climb` AND `cai test run`): ask whether the
//!   offer can be started here ([`crate::start`]), observe its pools, match, then atomically
//!   reserve EVERY pool on the offer under `state.lock` (where `cai-s` reads the newest balance
//!   directly from `observe-cache.json`, checks age, subtracts active reservations, and checks
//!   the declared reserve), then start the harness.
//! - A quota is read for a candidate whose turn has come, never for all of them beforehand: one
//!   plan's own command takes up to twenty seconds, and most orders end at the first offer.
//! - Once a harness was started, settlement is ONE step under `state.lock`: publish the refreshed
//!   balance OR mark every consumed pool unknown, and ONLY THEN release the reservation(s). If
//!   neither can be written, the command exits non-zero and the reservation stays. Where nothing
//!   ran, nothing was drawn: the slots are given back and the last reading still holds.
//! - A gate runs what the harness wrote, so with a cage it runs in the cage as well.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use cai_m::{
    BriefVia, Catalog, Decision, KindProfile, Offer, Order, OrderType, PriceLimit, Site,
    SkippedOffer, Zone, match_first, match_target, offer_key_of,
};
use caib::case::Case;
use caib::eval::{self, Record as EvalRecord, write_brief_file};
use caib::gate::{self, GateRunner, RunCompletion, RunOutcome, RunSpec};
use caib::model::{BriefVia as OfferBriefVia, OfferView, ParsedView, Zone as OfferZone};
use caih::error::{ErrorInfo, ErrorKind, classify_outcome};
use caih::harness;
use caih::proc::{self, HarnessOutcome, Spec};
use caih::{BriefViaCard, CardLaunch, HarnessCard};
use caio::{PoolObservation, PoolTarget};
use cais::{DeclaredPool, HolderProcess, Ledger, TakeManyOutcome, TakeRequest};
use caiu::{RunRecord, append};

use crate::start::{Refusal, Start, Starter};

/// Root-side `GateRunner` for `cai-b` gates: converts the plain-data `RunSpec`/`RunOutcome`
/// seam field-for-field to and from `caih::proc` and delegates execution to it, so `cai-b`
/// never names a process-runner type.
///
/// A gate builds and tests what the harness wrote, so it runs code of the model. With a cage
/// around the harness it goes into the same cage, as `PROGRAM <working directory> sh -c <gate>`:
/// outside, that code would get every right of the account one step after it was held.
struct ProcGateRunner<'c> {
    cage: Option<&'c Path>,
}

/// One gate as it is started: the caller's command, inside the cage where there is one.
struct GateStart {
    argv: Vec<String>,
    env: Vec<(String, String)>,
    refusal: Option<Refusal>,
}

impl ProcGateRunner<'_> {
    fn prepare(&self, spec: &RunSpec<'_>) -> Result<GateStart> {
        let mut start = GateStart {
            argv: spec.argv.to_vec(),
            env: spec.env.to_vec(),
            refusal: None,
        };
        if let Some(cage) = self.cage {
            let dir = spec.cwd.context("a gate in a cage needs its folder")?;
            let refusal = Refusal::new()?;
            start.env.push(refusal.env());
            start.refusal = Some(refusal);
            start.argv.splice(0..0, in_cage(cage, dir));
        }
        Ok(start)
    }
}

impl GateStart {
    fn run(&self, spec: &RunSpec<'_>) -> Result<HarnessOutcome> {
        let done = proc::run_guarded(&Spec {
            argv: &self.argv,
            env: &self.env,
            ..proc_spec(spec)
        })?;
        match self.refusal.as_ref().and_then(Refusal::read) {
            Some(why) => bail!("the cage refused the gate: {why}"),
            None => Ok(done),
        }
    }
}

/// What stands in front of a command that runs in a cage.
fn in_cage(cage: &Path, dir: &Path) -> [String; 2] {
    [cage, dir].map(|path| path.to_string_lossy().into_owned())
}

fn proc_spec<'a>(spec: &'a RunSpec<'a>) -> Spec<'a> {
    Spec {
        argv: spec.argv,
        cwd: spec.cwd,
        timeout: spec.timeout,
        env: spec.env,
        env_unset: spec.env_unset,
        stdin_file: spec.stdin_file,
    }
}

fn offer_view(offer: &Offer) -> OfferView {
    OfferView {
        account: offer.account.clone(),
        model: offer.model.clone(),
        access_id: offer.access_id.clone(),
        runnable: offer.runnable,
        argv: offer.argv.clone(),
        timeout_secs: offer.timeout_secs,
        brief_via: match offer.brief_via {
            BriefVia::Stdin => OfferBriefVia::Stdin,
            BriefVia::FileArg => OfferBriefVia::FileArg,
        },
        zones: offer
            .zones
            .iter()
            .map(|z| match z {
                Zone::Public => OfferZone::Public,
                Zone::Private => OfferZone::Private,
                Zone::Confidential => OfferZone::Confidential,
            })
            .collect(),
    }
}

impl GateRunner for ProcGateRunner<'_> {
    fn run(&self, spec: &RunSpec<'_>) -> anyhow::Result<RunOutcome> {
        Ok(match self.prepare(spec)?.run(spec)? {
            HarnessOutcome::Completed(out) => out,
            HarnessOutcome::Interrupted { seconds, .. } => RunOutcome {
                code: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                seconds,
            },
        })
    }

    fn run_guarded(&self, spec: &RunSpec<'_>) -> anyhow::Result<RunCompletion> {
        Ok(match self.prepare(spec)?.run(spec)? {
            HarnessOutcome::Completed(out) => RunCompletion::Completed(out),
            HarnessOutcome::Interrupted { signal, seconds } => {
                RunCompletion::Interrupted { signal, seconds }
            }
        })
    }

    fn pending_signal(&self) -> i32 {
        proc::pending_signal()
    }
}

/// Shared inputs for constructing one `RunRecord` for `runs.jsonl`, used by
/// both harness runs and approval-service paid calls so there is one shape.
pub(crate) struct RunRecordInput<'a> {
    pub(crate) kind: &'a str,
    pub(crate) tier: &'a str,
    pub(crate) account: &'a str,
    pub(crate) model: &'a str,
    pub(crate) pool: Option<String>,
    pub(crate) pools: Vec<String>,
    pub(crate) attempt: u8,
    pub(crate) order_id: &'a str,
    pub(crate) slice_id: &'a str,
    pub(crate) request_id: &'a str,
    pub(crate) offer: String,
    pub(crate) harness: String,
    pub(crate) maker: &'a str,
    pub(crate) started_at: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) gate: Option<String>,
    pub(crate) pass: bool,
    pub(crate) seconds: f64,
    pub(crate) tokens_in: Option<u64>,
    pub(crate) tokens_out: Option<u64>,
    pub(crate) tokens_cached: Option<u64>,
    pub(crate) cost: Option<f64>,
    pub(crate) gate_exit_code: Option<i32>,
    pub(crate) error: Option<ErrorInfo>,
}

pub(crate) fn build_run_record(input: RunRecordInput<'_>) -> RunRecord {
    RunRecord {
        ts: now_secs(),
        kind: Some(input.kind.to_owned()),
        tier: Some(input.tier.to_owned()),
        bucket: input.kind.to_owned(),
        account: Some(input.account.to_owned()),
        source: input.account.to_owned(),
        model: input.model.to_owned(),
        pool: input.pool,
        pools: input.pools,
        attempt: input.attempt,
        order_id: input.order_id.to_owned(),
        slice_id: input.slice_id.to_owned(),
        request_id: input.request_id.to_owned(),
        step: None,
        reviews: String::new(),
        offer: input.offer,
        harness: input.harness,
        maker: input.maker.to_owned(),
        started_at: input.started_at,
        exit_code: input.exit_code,
        gate: input.gate,
        pass: input.pass,
        seconds: input.seconds,
        tokens_in: input.tokens_in,
        tokens_out: input.tokens_out,
        tokens_cached: input.tokens_cached,
        cost: input.cost,
        winner: input.pass,
        gate_exit_code: input.gate_exit_code,
        error: input.error,
        inflight: false,
        time_limit_secs: None,
    }
}

pub(crate) fn append_run_record(runs_path: &Path, rec: &RunRecord) -> Result<()> {
    append(runs_path, rec)
}

/// Settings for `cai job climb`.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub order: Order,
    pub brief_path: PathBuf,
    pub gate: String,
    pub dir: PathBuf,
    pub timeout_override: Option<u64>,
    pub gate_timeout: u64,
    pub runs_path: PathBuf,
    pub quota_timeout: Option<u64>,
    pub max_age_secs: u64,
    /// Order id for this run (must be non-empty).
    pub order_id: String,
    /// Piece of the order that lands (must be non-empty).
    pub slice_id: String,
    /// Attempt id within the slice (must be non-empty, no outer whitespace).
    pub request_id: String,
    /// Harness cards (embedded `caih` cards unless `--harnesses-dir` overrides); `cai job climb` starts workers only from these.
    pub harnesses: Vec<HarnessCard>,
    /// Poll budget for `wait` orders in seconds (0 = wait until the deadline/earliest reset).
    pub wait_max_secs: u64,
    /// Launcher NAME -> directory (local config); launchers are found here, then on PATH.
    pub launcher_dirs: std::collections::BTreeMap<String, PathBuf>,
    /// Cage program: every harness start is `PROGRAM <absolute work dir> <harness argv...>` with
    /// the working directory set to that work dir, and the gate goes the same way. `None` only
    /// where the caller said so in words (`--no-cage`); `cai job` always has one.
    pub cage: Option<PathBuf>,
    /// Job gate: the answer (parsed response text) is the gate. When set, the
    /// shell gate command is not run; a non-empty trimmed answer passes.
    /// The passing answer text is kept for the caller (see [`AttemptOutcome`]).
    pub answer_gate: bool,
    /// Who speaks on stderr while the order runs (`cai job climb`, `cai job`): what is passed over and
    /// why, and each start. An attempt may take an hour. `None` says nothing.
    pub progress: Option<&'static str>,
}

impl RunOptions {
    fn say(&self, line: &str) {
        if let Some(who) = self.progress {
            eprintln!("{who}: {line}");
        }
    }
}

/// Outcome of a declared-pool `cai quota take` operation.
pub use cais::DeclaredTakeOutcome;

/// Reserve `units` on a declared pool using ONLY its declared metadata from `a/`. Everything
/// (reaping dead holders, reading the newest cached balance, checking age, subtracting active
/// reservations, checking `protected_reserve`, and granting) runs under `state.lock`.
pub fn take_declared_slot(
    catalog: &Catalog,
    ledger: &Ledger,
    pool: &str,
    units: f64,
    holder: &str,
    process: HolderProcess,
) -> Result<DeclaredTakeOutcome> {
    let (_, decl) = catalog
        .pool_decl(pool)
        .with_context(|| format!("unknown pool {pool:?} (must be declared under a/)"))?;

    cais::take_declared_slot(
        ledger,
        pool,
        units,
        holder,
        DeclaredPool {
            capacity: decl.capacity,
            protected_reserve: decl.protected_reserve,
            max_age_secs: decl.max_age_secs,
            unmetered: decl.unmetered,
        },
        process,
    )
}

/// Active reservation guard for an admitted harness launch.
///
/// Dropping this guard without settling (e.g. during a panic unwind) runs one-step unknown
/// settlement under `state.lock`: mark every consumed pool unknown FIRST, and ONLY THEN release
/// the reservations. If `observe-cache.json` cannot be written, the reservations stay.
struct SlotGuard<'a> {
    ledger: &'a Ledger,
    ids: Vec<String>,
    pools: Vec<String>,
    settled: bool,
}

impl<'a> SlotGuard<'a> {
    fn new(ledger: &'a Ledger, ids: Vec<String>, pools: Vec<String>) -> Self {
        Self {
            ledger,
            ids,
            pools,
            settled: false,
        }
    }

    fn mark_settled(&mut self) {
        self.settled = true;
    }

    /// Give the slots back without a new reading: nothing was started on them, so nothing was
    /// drawn from the pools and their last reading still holds. Asking a plan again would cost up
    /// to twenty seconds for an answer already known.
    fn give_back(mut self) -> Result<()> {
        self.ledger.settle_observations(&[], &[], &self.ids)?;
        self.mark_settled();
        Ok(())
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        if !self.settled && !self.ids.is_empty() {
            let pool_refs: Vec<&str> = self.pools.iter().map(String::as_str).collect();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = self.ledger.settle_unknown(&pool_refs, &self.ids);
            }));
        }
    }
}

/// Returned when `cai job climb` or `cai test run` was interrupted by `SIGINT` or `SIGTERM` after
/// forwarding the signal to the harness's process group, waiting for it, and settling pools unknown.
#[derive(Debug, Clone, Copy)]
pub struct InterruptedError {
    pub signal: i32,
}

impl fmt::Display for InterruptedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "interrupted by signal {} (harness stopped and pools settled unknown)",
            self.signal
        )
    }
}

impl std::error::Error for InterruptedError {}

/// Leave only `model` among the candidates of a kind. A named model is that model or nothing: the
/// others are not even looked at.
pub fn only_model(kind: &mut KindProfile, model: &str) -> Result<(), String> {
    let mut names: Vec<&str> = Vec::new();
    for candidate in kind.tiers.iter().flat_map(|t| &t.candidates) {
        if !names.contains(&candidate.model.as_str()) {
            names.push(&candidate.model);
        }
    }
    if !names.contains(&model) {
        return Err(format!(
            "model {model:?} is not offered for kind {:?}, which has {}",
            kind.kind,
            names.join(", ")
        ));
    }
    for tier in &mut kind.tiers {
        tier.candidates.retain(|c| c.model == model);
    }
    Ok(())
}

/// How an attempt ended, on one line: `PASS  12.0s  gate exit 0`.
pub fn ended(rec: &RunRecord) -> String {
    let result = if rec.pass { "PASS" } else { "FAIL" };
    let line = format!("{result}  {:.1}s", rec.seconds);
    match (rec.error, rec.gate_exit_code) {
        (Some(e), _) => format!("{line}  {e}"),
        (None, Some(code)) => format!("{line}  gate exit {code}"),
        (None, None) => line,
    }
}

/// Why no order of this kind can be served: nobody knows the word, or nobody offers the work.
pub fn no_such_kind(catalog: &Catalog, kind: &str) -> String {
    let offered: Vec<&str> = catalog.kinds.keys().map(String::as_str).collect();
    let what = if catalog.kinds_vocab.iter().any(|k| k.id == kind) {
        "nothing is offered yet for kind"
    } else {
        "unknown kind"
    };
    format!(
        "{what} {kind:?}; there are offers for {}",
        offered.join(", ")
    )
}

/// Returned when an order ends before any harness started: no eligible offer, or the time an
/// order may wait ran out.
#[derive(Debug, Clone)]
pub struct NoOffer {
    pub said: String,
    /// When the first of the exhausted offers is free again, where one says so.
    pub retry_at: Option<String>,
}

impl fmt::Display for NoOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.said)
    }
}

impl std::error::Error for NoOffer {}

/// What `cai job` adds to the attempts: a working folder of its own for each, and a look at
/// what an attempt that ran has left behind.
pub trait AttemptHooks {
    /// The folder the next harness runs in, with its `brief.md`.
    fn folder(&mut self) -> Result<PathBuf>;
    /// May turn an attempt that ran into a failed one, or an empty answer into a pass.
    /// Where it turned one down: why, in words of our own.
    fn judge(&mut self, record: &mut RunRecord, answer: &mut Option<String>) -> Option<String>;
}

/// Single entry point in the workspace for starting a model harness. Requires an admitted
/// `SlotGuard` whose reservations record the harness's process group and will be settled under
/// `state.lock` after execution.
/// `spawned` tells a failed start (nothing ran, nothing spent) from a failure after it.
fn start_admitted_harness(
    guard: &SlotGuard<'_>,
    spec: &Spec<'_>,
    spawned: &mut bool,
) -> Result<HarnessOutcome> {
    proc::run_harness(spec, |pgid| {
        *spawned = true;
        guard.ledger.attach_harness_pgid(&guard.ids, pgid)
    })
}

fn settle_interrupted(ledger: &Ledger, mut guard: SlotGuard<'_>, signal: i32) -> anyhow::Error {
    let pool_refs: Vec<&str> = guard.pools.iter().map(String::as_str).collect();
    let res = ledger.settle_unknown(&pool_refs, &guard.ids);
    guard.mark_settled();
    match res {
        Ok(()) => InterruptedError { signal }.into(),
        Err(unk_err) => anyhow::Error::new(InterruptedError { signal }).context(format!(
            "interrupted by signal {signal} and could not mark pools unknown (reservation retained): {unk_err:#}"
        )),
    }
}

/// Where a run gets its readings from, and where its slots are settled.
trait RunBackend {
    /// The newest reading of each of `pools`, as far as there is one. What this run has read
    /// already is not read again.
    fn readings(&mut self, pools: &[String]) -> Result<Vec<PoolObservation>>;
    /// A waiting order looks again, to see a refill: what was read so far no longer counts.
    fn look_again(&mut self) -> Result<()>;
    /// Read what the harness drew from, then release its slots.
    fn settle(&mut self, guard: SlotGuard<'_>) -> Result<()>;
}

/// Sleep between two polls of a waiting order.
const POLL_SECS: u64 = 5;

struct LiveBackend<'a> {
    ledger: &'a Ledger,
    targets: Vec<PoolTarget>,
    max_age_secs: u64,
    quota_timeout: Option<u64>,
    repo_root: Option<&'a Path>,
    /// The readings of this run, by pool.
    read: HashMap<String, PoolObservation>,
}

impl<'a> LiveBackend<'a> {
    fn new(
        catalog: &Catalog,
        ledger: &'a Ledger,
        max_age_secs: u64,
        quota_timeout: Option<u64>,
        repo_root: Option<&'a Path>,
    ) -> Self {
        Self {
            ledger,
            targets: catalog.pool_targets(),
            max_age_secs,
            quota_timeout,
            repo_root,
            read: HashMap::new(),
        }
    }

    fn targets(&self, wanted: impl Fn(&str) -> bool) -> Vec<PoolTarget> {
        let targets = self.targets.iter();
        targets.filter(|t| wanted(&t.pool)).cloned().collect()
    }

    fn keep(&mut self, read: Vec<PoolObservation>) {
        self.read
            .extend(read.into_iter().map(|o| (o.pool.clone(), o)));
    }
}

impl RunBackend for LiveBackend<'_> {
    fn readings(&mut self, pools: &[String]) -> Result<Vec<PoolObservation>> {
        let missing =
            self.targets(|p| !self.read.contains_key(p) && pools.iter().any(|want| want == p));
        if !missing.is_empty() {
            let snap = self.ledger.observe_all(
                &missing,
                self.max_age_secs,
                self.quota_timeout,
                self.repo_root,
            )?;
            self.keep(snap.pools);
        }
        Ok(pools
            .iter()
            .filter_map(|pool| self.read.get(pool).cloned())
            .collect())
    }

    // From here on no reading of before the wait is good enough, however young it is.
    fn look_again(&mut self) -> Result<()> {
        self.read.clear();
        self.max_age_secs = 0;
        Ok(())
    }

    fn settle(&mut self, mut guard: SlotGuard<'_>) -> Result<()> {
        let pool_refs: Vec<&str> = guard.pools.iter().map(String::as_str).collect();
        // Only what the harness drew from has changed.
        let drawn = self.targets(|p| pool_refs.contains(&p));
        match self.ledger.settle_refresh(
            &drawn,
            &pool_refs,
            &guard.ids,
            self.quota_timeout,
            self.repo_root,
        ) {
            Ok(snap) => {
                guard.mark_settled();
                self.keep(snap.pools);
                Ok(())
            }
            Err(refresh_err) => {
                let fallback = self.ledger.settle_unknown(&pool_refs, &guard.ids);
                guard.mark_settled();
                match fallback {
                    Ok(()) => Err(refresh_err),
                    Err(unk_err) => Err(refresh_err.context(format!(
                        "settlement failed and could not mark pools unknown (reservation retained): {unk_err:#}"
                    ))),
                }
            }
        }
    }
}

/// Readings that come from two functions of the caller, for tests: one for the start, one for
/// every look after that.
struct CallbackBackend<'a, F1, F2> {
    ledger: &'a Ledger,
    initial: Option<F1>,
    refresh: F2,
    read: Vec<PoolObservation>,
}

impl<'a, F1, F2> CallbackBackend<'a, F1, F2> {
    fn new(ledger: &'a Ledger, initial: F1, refresh: F2) -> Self {
        Self {
            ledger,
            initial: Some(initial),
            refresh,
            read: Vec::new(),
        }
    }

    fn publish(&mut self, read: Vec<PoolObservation>) -> Result<()> {
        if !read.is_empty() {
            self.ledger.publish_observations(&read)?;
        }
        self.read = read;
        Ok(())
    }
}

impl<F1, F2> RunBackend for CallbackBackend<'_, F1, F2>
where
    F1: FnOnce() -> Result<Vec<PoolObservation>>,
    F2: FnMut(&[&str]) -> Result<Vec<PoolObservation>>,
{
    fn readings(&mut self, pools: &[String]) -> Result<Vec<PoolObservation>> {
        if let Some(initial) = self.initial.take() {
            self.publish(initial()?)?;
        }
        let wanted = |o: &&PoolObservation| pools.contains(&o.pool);
        Ok(self.read.iter().filter(wanted).cloned().collect())
    }

    fn look_again(&mut self) -> Result<()> {
        let read = (self.refresh)(&[])?;
        self.publish(read)
    }

    fn settle(&mut self, mut guard: SlotGuard<'_>) -> Result<()> {
        let pool_refs: Vec<&str> = guard.pools.iter().map(String::as_str).collect();
        // Run refresh callback OUTSIDE state.lock while guard keeps reservations active.
        // If `refresh` panics, `guard`'s Drop runs one-step `settle_unknown` under state.lock.
        match (self.refresh)(&pool_refs) {
            Ok(new_obs) => {
                let res = self
                    .ledger
                    .settle_observations(&new_obs, &pool_refs, &guard.ids);
                guard.mark_settled();
                res?;
                self.read = new_obs;
                Ok(())
            }
            Err(refresh_err) => {
                let fallback = self.ledger.settle_unknown(&pool_refs, &guard.ids);
                guard.mark_settled();
                match fallback {
                    Ok(()) => Err(refresh_err),
                    Err(unk_err) => Err(refresh_err.context(format!(
                        "settlement failed and could not mark pools unknown (reservation retained): {unk_err:#}"
                    ))),
                }
            }
        }
    }
}

/// This machine, as the matcher asks about it: can the offer be started here, and what is left
/// on its pools.
struct Here<'h, 'c, B> {
    starter: &'h Starter<'c>,
    order: &'h Order,
    backend: &'h mut B,
}

impl<B: RunBackend> Site for Here<'_, '_, B> {
    fn refuses(&mut self, offer: &Offer) -> Option<String> {
        self.starter.for_order(offer, self.order).err()
    }

    fn readings(&mut self, pools: &[String]) -> Result<Vec<PoolObservation>> {
        self.backend.readings(pools)
    }
}

enum AcquireOutcome<'a> {
    Granted(SlotGuard<'a>),
    Refused(String),
}

/// Fail-closed atomic multi-pool reservation shared by `cai job climb` and `cai test run`. Passes ONLY
/// declared pool metadata into `cai-s`; newest balances and observation age are read strictly
/// inside `state.lock`.
#[allow(clippy::too_many_arguments)]
fn acquire_offer_slots<'a>(
    catalog: &Catalog,
    ledger: &'a Ledger,
    offer: &Offer,
    units: f64,
    holder: &str,
    order_id: &str,
    attempt: u32,
    order_kind: &str,
) -> Result<AcquireOutcome<'a>> {
    if offer.quota_pools.is_empty() {
        return Ok(AcquireOutcome::Refused(
            "no matching quota pool declared".into(),
        ));
    }
    let process = HolderProcess::current()?;
    let floors: Vec<cais::PoolFloor> = offer
        .floors
        .iter()
        .filter(|f| f.kind == "*" || f.kind == order_kind)
        .map(|f| cais::PoolFloor {
            meter: f.meter,
            min_percent: f.min_percent,
        })
        .collect();
    let mut take_reqs = Vec::with_capacity(offer.quota_pools.len());
    for pid in &offer.quota_pools {
        let Some((_, decl)) = catalog.pool_decl(pid) else {
            return Ok(AcquireOutcome::Refused(format!("unknown quota pool {pid}")));
        };
        take_reqs.push(TakeRequest {
            pool: pid.clone(),
            units,
            holder: holder.to_owned(),
            capacity: decl.capacity,
            protected_reserve: decl.protected_reserve,
            max_age_secs: decl.max_age_secs,
            unmetered: decl.unmetered,
            process,
            offer_key: offer_key_of(offer),
            lanes: offer.lanes,
            order_id: order_id.to_owned(),
            attempt,
            floors: floors.clone(),
        });
    }

    match ledger.take_many(&take_reqs)? {
        TakeManyOutcome::Granted(list) => Ok(AcquireOutcome::Granted(SlotGuard::new(
            ledger,
            list.into_iter().map(|r| r.id).collect(),
            offer.quota_pools.clone(),
        ))),
        TakeManyOutcome::Refused(err) => Ok(AcquireOutcome::Refused(err.to_string())),
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

enum SelectedDecision {
    Run {
        offer: Box<Offer>,
        tier: String,
        /// What came before it and cannot be used.
        passed_over: Vec<SkippedOffer>,
    },
    Wait {
        tier: String,
        earliest_reset_at: Option<String>,
        reason: String,
    },
    NoEligible {
        reason: String,
    },
}

fn select_offer(
    catalog: &Catalog,
    order: &Order,
    site: &mut dyn Site,
    ledger: &Ledger,
    skip_keys: &[(String, String)],
    skip_access: &[(String, String, String)],
) -> Result<SelectedDecision> {
    let plan = match_first(
        catalog,
        order,
        site,
        ledger,
        &now_secs,
        skip_keys,
        skip_access,
    )?;
    match plan.decision {
        Decision::Take { tier, .. } | Decision::Upgrade { to_tier: tier, .. } => {
            Ok(SelectedDecision::Run {
                offer: plan
                    .chosen_offer
                    .context("the matcher took an offer without naming it")?
                    .into(),
                tier,
                passed_over: plan.skipped,
            })
        }
        Decision::Wait {
            tier,
            earliest_reset_at,
            reason,
        } => Ok(SelectedDecision::Wait {
            tier,
            earliest_reset_at,
            reason: with_skipped(reason, plan.skipped),
        }),
        Decision::NoEligible { reason } => Ok(SelectedDecision::NoEligible {
            reason: with_skipped(reason, plan.skipped),
        }),
    }
}

/// `reason` and what spoke against each offer: without it "no eligible offer" leaves open whether
/// a quota is used up, an account is switched off or nothing was ever declared.
fn with_skipped(reason: String, mut skipped: Vec<SkippedOffer>) -> String {
    skipped.retain(|offer| !was_tried(offer));
    let each = by_reason(&skipped);
    if each.is_empty() {
        reason
    } else {
        format!("{reason} ({})", each.join("; "))
    }
}

/// Whether the matcher left an offer out because this order has tried it. What came of that is
/// said elsewhere.
fn was_tried(offer: &SkippedOffer) -> bool {
    offer.reason.starts_with("already attempted")
}

/// What spoke against the offers, each reason once and behind the offers it is about: a kind has
/// a dozen candidates, and often one reason for half of them.
pub(crate) fn by_reason(skipped: &[SkippedOffer]) -> Vec<String> {
    let mut reasons: Vec<(&str, Vec<String>)> = Vec::new();
    for offer in skipped {
        let name = format!("{}/{}", offer.account, offer.model);
        match reasons.iter_mut().find(|(why, _)| *why == offer.reason) {
            // The same offer may stand on two tiers.
            Some((_, names)) if names.contains(&name) => {}
            Some((_, names)) => names.push(name),
            None => reasons.push((&offer.reason, vec![name])),
        }
    }
    reasons
        .into_iter()
        .map(|(why, names)| format!("{}: {why}", names.join(", ")))
        .collect()
}

struct AttemptCtx<'a> {
    brief_path: &'a Path,
    opts: &'a RunOptions,
    starter: &'a Starter<'a>,
    ledger: &'a Ledger,
    catalog: &'a Catalog,
}

/// What a finished attempt reported beyond its journal record.
#[derive(Debug, Default)]
struct AttemptExtra {
    /// Why it failed, where the kind of error in the record does not say it.
    why: Option<String>,
    /// The last words of a harness that failed, for standard error only ([`last_words`]).
    said: Option<String>,
    answer: Option<String>,
    session_id: Option<String>,
    reported_model: Option<String>,
    retry_after_secs: Option<u64>,
    reset_at_epoch: Option<u64>,
}

/// How many characters in a row, with a digit among them, are taken for a key.
const KEY_CHARS: usize = 32;

/// The end of what a harness wrote before it failed. What went wrong is often said there and
/// nowhere else ("exit 2" helps nobody), so whoever ordered sees it on standard error. It goes
/// into no journal and no result.
///
/// The harness holds a key, and an error may repeat it: whatever is as long as a key and looks
/// like one is left out.
fn last_words(text: &str) -> Option<String> {
    let of_key = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let plain = |line: &str| {
        let mut out = String::new();
        for piece in line.split_inclusive(|c| !of_key(c)) {
            let word = piece.trim_end_matches(|c| !of_key(c));
            if word.len() >= KEY_CHARS && word.bytes().any(|b| b.is_ascii_digit()) {
                out.push_str("[...]");
                out.push_str(&piece[word.len()..]);
            } else {
                out.push_str(piece);
            }
        }
        let shown = out.chars().filter(|c| !c.is_control()).take(200);
        shown.collect::<String>()
    };
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let last = &lines[lines.len().saturating_sub(3)..];
    (!last.is_empty()).then(|| {
        last.iter()
            .map(|l| plain(l))
            .collect::<Vec<_>>()
            .join(" | ")
    })
}

enum AttemptResult<'a> {
    Ran(
        Box<RunRecord>,
        SlotGuard<'a>,
        Option<(u64, ErrorKind)>,
        Option<AttemptExtra>,
    ),
    Interrupted(Box<RunRecord>, SlotGuard<'a>, i32),
    SlotRefused,
    /// The harness never started, though everything known beforehand spoke for it: its program
    /// did not run, the cage refused it, or its folder could not be sent to the other machine.
    /// Journaled as `start_failed`, never counted as a failed attempt of the offer in the
    /// report, and matching goes on to the next candidate. A slot already taken comes along, and
    /// why it did not start, in words of our own.
    StartFailed(Box<RunRecord>, Option<SlotGuard<'a>>, String),
}

/// Expand a card launch template: `{model}`, `{brief_file}`, `{workdir}`, `{timeout_s}`,
/// `{order_id}`, and (for remote launches) `{host}`, `{remote_workdir}`.
fn expand_launch_argv(
    template: &[String],
    model: &str,
    brief_file: Option<&str>,
    workdir: &Path,
    timeout_s: u64,
    order_id: &str,
    remote: Option<&caih::RemoteTransport>,
) -> Vec<String> {
    let remote_host = remote.map(|r| r.host.as_str());
    let remote_workdir = remote.map(|r| r.remote_workdir.replace("{order_id}", order_id));
    template
        .iter()
        .map(|arg| {
            let mut s = arg
                .replace("{model}", model)
                .replace("{brief_file}", brief_file.unwrap_or("{brief_file}"))
                .replace("{workdir}", &workdir.to_string_lossy())
                .replace("{timeout_s}", &timeout_s.to_string())
                .replace("{order_id}", order_id);
            if let Some(host) = remote_host {
                s = s.replace("{host}", host);
            }
            if let Some(rw) = &remote_workdir {
                s = s.replace("{remote_workdir}", rw);
            }
            s
        })
        .collect()
}

/// One start as it is carried out: the launch of the card, by the launcher found here, inside the
/// cage where there is one.
struct StartCommand {
    argv: Vec<String>,
    env: Vec<(String, String)>,
    /// The brief, where the harness reads it from its standard input.
    stdin: Option<PathBuf>,
    /// Where the cage says why it started nothing.
    refusal: Option<Refusal>,
    /// The brief as a file of the folder, there while the harness runs.
    _shown: Option<ShownBrief>,
}

impl StartCommand {
    #[allow(clippy::too_many_arguments)]
    fn new(
        start: &Start<'_>,
        offer: &Offer,
        brief: &Path,
        dir: &Path,
        secs: u64,
        order_id: &str,
        cage: Option<&Path>,
    ) -> Result<Self> {
        let by_file = matches!(start.launch.brief_via, BriefViaCard::FileArg);
        let shown = (by_file && cage.is_some() && !brief.starts_with(dir))
            .then(|| ShownBrief::put(dir, brief))
            .transpose()?;
        let brief = shown.as_ref().map_or(brief, |shown| &shown.0);
        let mut argv = expand_launch_argv(
            &start.launch.argv,
            &offer.model,
            Some(&brief.to_string_lossy()),
            dir,
            secs,
            order_id,
            start.launch.remote.as_ref(),
        );
        // A card names its launcher by NAME only; what runs is the file it was found as.
        if let Some(first) = argv.first_mut() {
            *first = start.launcher.to_string_lossy().into_owned();
        }
        // Environment from the card: named extras copied from the parent.
        let copied = start.card.env_extra.iter();
        let mut env: Vec<(String, String)> = copied
            .filter_map(|name| std::env::var(name).ok().map(|v| (name.clone(), v)))
            .collect();
        let mut refusal = None;
        if let Some(cage) = cage {
            argv.splice(0..0, in_cage(cage, dir));
            let note = Refusal::new()?;
            env.push(note.env());
            refusal = Some(note);
        }
        Ok(Self {
            argv,
            env,
            stdin: (!by_file).then(|| brief.to_owned()),
            refusal,
            _shown: shown,
        })
    }

    /// Why the cage started nothing, if it did not.
    fn refused(&self) -> Option<String> {
        let why = self.refusal.as_ref()?.read()?;
        Some(format!("the cage refused it: {why}"))
    }
}

/// The brief as a file of the folder a harness works in, for one that is given a path and sees
/// nothing else of ours. The original lies outside: an attempt that changes this copy changes
/// nothing for the next one. It is gone when the harness is done, so neither the gate nor the
/// caller finds a file that is no part of the work.
struct ShownBrief(PathBuf);

impl ShownBrief {
    fn put(dir: &Path, brief: &Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let text = std::fs::read(brief)
            .with_context(|| format!("cannot read brief {}", brief.display()))?;
        // The folder is the caller's: a file that is there already is never touched.
        let names = std::iter::once("brief.md".to_owned())
            .chain((2..100).map(|number| format!("brief-{number}.md")));
        for path in names.map(|name| dir.join(name)) {
            let made = std::fs::File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path);
            let mut file = match made {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).context(format!("cannot write {}", path.display())),
            };
            let shown = Self(path);
            std::io::Write::write_all(&mut file, &text)
                .with_context(|| format!("cannot write {}", shown.0.display()))?;
            return Ok(shown);
        }
        bail!("no free name for the brief in {}", dir.display())
    }
}

impl Drop for ShownBrief {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Expand a remote transport template (declared as data on the card): `{host}`,
/// `{remote_workdir}` (with `{order_id}`), `{workdir}`, `{bundle_file}`.
fn expand_remote_argv(
    template: &[String],
    transport: &caih::RemoteTransport,
    workdir: &str,
    order_id: &str,
    bundle_file: &str,
) -> Vec<String> {
    let remote_workdir = transport.remote_workdir.replace("{order_id}", order_id);
    template
        .iter()
        .map(|arg| {
            arg.replace("{host}", &transport.host)
                .replace("{remote_workdir}", &remote_workdir)
                .replace("{workdir}", workdir)
                .replace("{bundle_file}", bundle_file)
        })
        .collect()
}

/// Run one declared transport command (snapshot staging/fetch/cleanup) through the same
/// safe spawn as gates: minimal env, own process group, bounded timeout. Returns success.
fn run_transport_command(argv: &[String], cwd: &Path, timeout_secs: u64) -> bool {
    if argv.is_empty() {
        return false;
    }
    let spec = caih::proc::Spec {
        argv,
        cwd: Some(cwd),
        timeout: Duration::from_secs(timeout_secs.max(1)),
        env: &[],
        env_unset: &[],
        stdin_file: None,
    };
    match caih::proc::run(&spec) {
        Ok(out) => out.success(),
        Err(_) => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportOutcome {
    Ok,
    Failed,
    Interrupted(i32),
}

/// Interruptible transport command (honors `SignalGuard` / `ActivePgidGuard` so a signal
/// during staging or `fetch_argv` stops it immediately instead of hanging up to 300s).
fn run_transport_command_guarded(
    argv: &[String],
    cwd: &Path,
    timeout_secs: u64,
) -> TransportOutcome {
    if argv.is_empty() {
        return TransportOutcome::Ok;
    }
    let spec = caih::proc::Spec {
        argv,
        cwd: Some(cwd),
        timeout: Duration::from_secs(timeout_secs.max(1)),
        env: &[],
        env_unset: &[],
        stdin_file: None,
    };
    match caih::proc::run_guarded(&spec) {
        Ok(HarnessOutcome::Interrupted { signal, .. }) => TransportOutcome::Interrupted(signal),
        Ok(HarnessOutcome::Completed(out)) => {
            let pending = proc::pending_signal();
            if pending != 0 {
                TransportOutcome::Interrupted(pending)
            } else if out.success() {
                TransportOutcome::Ok
            } else {
                TransportOutcome::Failed
            }
        }
        Err(_) => {
            let pending = proc::pending_signal();
            if pending != 0 {
                TransportOutcome::Interrupted(pending)
            } else {
                TransportOutcome::Failed
            }
        }
    }
}

fn cleanup_remote_staging(
    transport: &caih::RemoteTransport,
    workdir: &Path,
    order_id: &str,
    bundle_file: Option<&Path>,
    remote_created: bool,
) {
    let workdir_s = workdir.to_string_lossy().into_owned();
    let bf_s = bundle_file
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if remote_created && !transport.cleanup_argv.is_empty() {
        let _ = run_transport_command(
            &expand_remote_argv(
                &transport.cleanup_argv,
                transport,
                &workdir_s,
                order_id,
                &bf_s,
            ),
            workdir,
            30,
        );
    }
    if let Some(bf) = bundle_file {
        let _ = std::fs::remove_file(bf);
    }
}

fn launch_has_model_template(l: &CardLaunch) -> bool {
    l.argv.iter().any(|a| a.contains("{model}"))
}

fn launch_pins_exact_model(l: &CardLaunch, model: &str) -> bool {
    !launch_has_model_template(l)
        && l.argv
            .iter()
            .any(|a| a == model || a.rsplit_once('/').is_some_and(|(_, tail)| tail == model))
}

/// Pick the card launch for an offer:
/// 1. The launch whose `l.id == offer.access_id`, if it is `{model}`-templated or its argv
///    matches `offer.model` as an exact token (or `provider/<model>`; no substring collisions).
/// 2. Any other launch pinned to exactly that model.
/// 3. ONLY when the card declares a single launch and it is `{model}`-templated, that launch.
///
/// NEVER falls back to `launches.first()` or an unrelated `{model}` launch on multi-launch cards.
pub fn pick_launch<'c>(card: &'c HarnessCard, offer: &Offer) -> Option<&'c CardLaunch> {
    if card.launches.is_empty() {
        return None;
    }
    card.launches
        .iter()
        .find(|l| l.id == offer.access_id && launch_pins_exact_model(l, &offer.model))
        .or_else(|| {
            card.launches
                .iter()
                .find(|l| l.id == offer.access_id && launch_has_model_template(l))
        })
        .or_else(|| {
            card.launches
                .iter()
                .find(|l| launch_pins_exact_model(l, &offer.model))
        })
        .or_else(|| {
            if card.launches.len() == 1 && launch_has_model_template(&card.launches[0]) {
                Some(&card.launches[0])
            } else {
                None
            }
        })
}

/// Like [`pick_launch`], enforcing `excluded` makers (`--not-maker`, `--exclude-maker`) for EVERY
/// card: an offer whose card/launch declares no maker, declares an excluded maker, disagrees with
/// `offer.maker`, or has no launch for the matched model is UNUSABLE (`None`, never falls back).
pub fn pick_launch_for_order<'c>(
    card: &'c HarnessCard,
    offer: &Offer,
    excluded: &[&str],
) -> Option<&'c CardLaunch> {
    let launch = pick_launch(card, offer)?;
    if !excluded.is_empty() {
        let declared = card.effective_maker(launch)?;
        if excluded.iter().any(|m| declared.eq_ignore_ascii_case(m)) {
            return None;
        }
        if !declared.eq_ignore_ascii_case(&offer.maker) {
            return None;
        }
    }
    Some(launch)
}

fn run_attempt<'a>(
    offer: &Offer,
    tier: &str,
    attempt: u8,
    ctx: &AttemptCtx<'a>,
) -> Result<AttemptResult<'a>> {
    let brief_path = ctx.brief_path;
    let opts = ctx.opts;
    let ledger = ctx.ledger;
    let catalog = ctx.catalog;

    let start = ctx.starter.for_order(offer, &opts.order);
    let secs = opts.timeout_override.unwrap_or(match &start {
        Ok(start) => start.launch.timeout_secs,
        Err(_) => offer.timeout_secs,
    });

    // Record builders shared by every outcome below (also used before any slot is taken).
    let pool_id = offer.quota_pools.first().cloned();
    let pools = offer.quota_pools.clone();
    let started_epoch = now_secs();
    let started_at = caio::time::format_rfc3339(started_epoch);
    let harness_id = offer.harness.clone();
    let empty_outcome = caih::proc::Outcome {
        code: None,
        stdout: String::new(),
        stderr: String::new(),
        timed_out: false,
        seconds: 0.0,
    };
    let empty_parsed = caih::Parsed::default();
    let make_record = |pass: bool,
                       seconds: f64,
                       outcome: &caih::proc::Outcome,
                       parsed: &caih::Parsed,
                       gate: Option<String>,
                       gate_exit: Option<i32>,
                       err: Option<ErrorInfo>|
     -> RunRecord {
        build_run_record(RunRecordInput {
            kind: &opts.order.kind,
            tier,
            account: &offer.account,
            model: &offer.model,
            pool: pool_id.clone(),
            pools: pools.clone(),
            attempt,
            order_id: &opts.order_id,
            slice_id: &opts.slice_id,
            request_id: &opts.request_id,
            offer: offer_key_of(offer),
            harness: harness_id.clone(),
            maker: &offer.maker,
            started_at: started_at.clone(),
            exit_code: outcome.code,
            gate,
            pass,
            seconds,
            tokens_in: parsed.tokens_in,
            tokens_out: parsed.tokens_out,
            tokens_cached: parsed.tokens_cached,
            cost: parsed.cost,
            gate_exit_code: gate_exit,
            error: err,
        })
    };

    let not_started = || {
        Box::new(make_record(
            false,
            0.0,
            &empty_outcome,
            &empty_parsed,
            None,
            None,
            Some(ErrorInfo::new(ErrorKind::StartFailed)),
        ))
    };

    // The matcher asked the same before it chose this offer. Asked again right before the start,
    // for a launcher may have gone meanwhile, and money is looked at twice.
    let start = match start {
        Ok(start) => start,
        Err(why) => return Ok(AttemptResult::StartFailed(not_started(), None, why)),
    };
    let remote_transport: Option<caih::RemoteTransport> = start.launch.remote.clone();
    // Started in the work dir (opts.dir), which is all a cage shows of ours.
    let command = StartCommand::new(
        &start,
        offer,
        brief_path,
        &opts.dir,
        secs,
        &opts.order_id,
        opts.cage.as_deref(),
    )?;
    let output_format = start.launch.output.clone();

    // Acquire ALL pools atomically under state.lock; guard stays alive across return so
    // reservations are settled (publish OR mark unknown, then release) in one lock step.
    let holder = format!("{}:a{attempt}", opts.order.holder);
    let guard = match acquire_offer_slots(
        catalog,
        ledger,
        offer,
        opts.order.units,
        &holder,
        &opts.order_id,
        u32::from(attempt),
        &opts.order.kind,
    )? {
        AcquireOutcome::Granted(g) => g,
        AcquireOutcome::Refused(_) => return Ok(AttemptResult::SlotRefused),
    };

    // Remote harness (remote over ssh): stage the repository snapshot on the other
    // machine BEFORE the run, as declared data on the card (bundle, prepare, copy, unpack).
    // A staging failure cleans up local/remote staging, hands the slot back to be settled, and
    // records `start_failed` (never counted as the offer's failed attempt).
    let mut remote_created = false;
    let mut bundle_file: Option<PathBuf> = None;
    if let Some(transport) = &remote_transport {
        let bf = opts
            .dir
            .join(format!("cai-snapshot-{}.bundle", opts.order_id));
        bundle_file = Some(bf.clone());
        let workdir_s = opts.dir.to_string_lossy().into_owned();
        let bf_s = bf.to_string_lossy().into_owned();

        let steps: &[(&[String], u64, bool)] = &[
            (&transport.bundle_argv, 300, false),
            (&transport.prepare_argv, 120, true),
            (&transport.copy_argv, 300, true),
            (&transport.unpack_argv, 300, false),
        ];
        let mut stage_outcome = TransportOutcome::Ok;
        for &(argv_tmpl, timeout_secs, marks_remote_created) in steps {
            if argv_tmpl.is_empty() {
                continue;
            }
            let out = run_transport_command_guarded(
                &expand_remote_argv(argv_tmpl, transport, &workdir_s, &opts.order_id, &bf_s),
                &opts.dir,
                timeout_secs,
            );
            match out {
                TransportOutcome::Ok => {
                    if marks_remote_created {
                        remote_created = true;
                    }
                }
                TransportOutcome::Failed | TransportOutcome::Interrupted(_) => {
                    stage_outcome = out;
                    break;
                }
            }
        }
        match stage_outcome {
            TransportOutcome::Ok => {}
            TransportOutcome::Interrupted(signal) => {
                cleanup_remote_staging(
                    transport,
                    &opts.dir,
                    &opts.order_id,
                    bundle_file.as_deref(),
                    remote_created,
                );
                let rec = make_record(
                    false,
                    0.0,
                    &empty_outcome,
                    &empty_parsed,
                    None,
                    None,
                    Some(ErrorInfo::new(ErrorKind::KilledBySignal)),
                );
                return Ok(AttemptResult::Interrupted(Box::new(rec), guard, signal));
            }
            TransportOutcome::Failed => {
                cleanup_remote_staging(
                    transport,
                    &opts.dir,
                    &opts.order_id,
                    bundle_file.as_deref(),
                    remote_created,
                );
                return Ok(AttemptResult::StartFailed(
                    not_started(),
                    Some(guard),
                    "its folder could not be sent to the other machine".to_owned(),
                ));
            }
        }
    }

    // In-flight intent line (fsynced BEFORE spawn): a crash or SIGKILL mid-run leaves this
    // record instead of nothing. `cai result report` collapses intent lines (`inflight: true`,
    // no gate/exit yet) with the completed line of the same attempt.
    let intent = make_record(false, 0.0, &empty_outcome, &empty_parsed, None, None, None);
    let mut intent = intent;
    intent.inflight = true;
    intent.time_limit_secs = Some(secs.saturating_add(opts.gate_timeout));
    let _ = append(&opts.runs_path, &intent);

    let mut spawned = false;
    let out = match start_admitted_harness(
        &guard,
        &Spec {
            argv: &command.argv,
            cwd: Some(&opts.dir),
            timeout: Duration::from_secs(secs),
            env: &command.env,
            env_unset: &start.card.env_unset,
            stdin_file: command.stdin.as_deref(),
        },
        &mut spawned,
    ) {
        Ok(HarnessOutcome::Completed(o)) => o,
        Ok(HarnessOutcome::Interrupted { signal, seconds }) => {
            if let Some(transport) = &remote_transport {
                cleanup_remote_staging(
                    transport,
                    &opts.dir,
                    &opts.order_id,
                    bundle_file.as_deref(),
                    remote_created,
                );
            }
            // Journal the in-flight attempt BEFORE settling: a signalled attempt that ran
            // must never be lost (graceful SIGINT/SIGTERM path).
            let rec = make_record(
                false,
                seconds,
                &empty_outcome,
                &empty_parsed,
                None,
                None,
                Some(ErrorInfo::new(ErrorKind::KilledBySignal)),
            );
            return Ok(AttemptResult::Interrupted(Box::new(rec), guard, signal));
        }
        Err(failed) => {
            if let Some(transport) = &remote_transport {
                cleanup_remote_staging(
                    transport,
                    &opts.dir,
                    &opts.order_id,
                    bundle_file.as_deref(),
                    remote_created,
                );
            }
            return Ok(if spawned {
                AttemptResult::Ran(not_started(), guard, None, None)
            } else {
                AttemptResult::StartFailed(not_started(), Some(guard), format!("{failed:#}"))
            });
        }
    };

    // The cage ran and the harness did not: no attempt of this offer, whatever the exit code.
    if let Some(why) = command.refused() {
        return Ok(AttemptResult::StartFailed(not_started(), Some(guard), why));
    }
    // Takes the brief out of the folder again, before the gate looks at it.
    drop(command);

    // Remote harness finished: fetch the verdict back (interruptible under SignalGuard),
    // then ALWAYS remove the remote staging directory and local bundle file.
    let mut fetch_failed = false;
    if let Some(transport) = &remote_transport {
        let early_sig = proc::pending_signal();
        let fetch_sig = if early_sig != 0 {
            Some(early_sig)
        } else {
            let workdir_s = opts.dir.to_string_lossy().into_owned();
            let bf_s = bundle_file
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            match run_transport_command_guarded(
                &expand_remote_argv(
                    &transport.fetch_argv,
                    transport,
                    &workdir_s,
                    &opts.order_id,
                    &bf_s,
                ),
                &opts.dir,
                300,
            ) {
                TransportOutcome::Interrupted(signal) => Some(signal),
                TransportOutcome::Ok => None,
                TransportOutcome::Failed => {
                    fetch_failed = true;
                    None
                }
            }
        };
        cleanup_remote_staging(
            transport,
            &opts.dir,
            &opts.order_id,
            bundle_file.as_deref(),
            remote_created,
        );
        if let Some(signal) = fetch_sig {
            let seconds = (out.seconds * 10.0).round() / 10.0;
            let parsed = harness::parse(
                harness::Output::from_name(&output_format).unwrap_or_default(),
                &out.stdout,
            );
            return Ok(AttemptResult::Interrupted(
                Box::new(make_record(
                    false,
                    seconds,
                    &out,
                    &parsed,
                    None,
                    None,
                    Some(ErrorInfo::new(ErrorKind::KilledBySignal)),
                )),
                guard,
                signal,
            ));
        }
    }

    let parsed = harness::parse(
        harness::Output::from_name(&output_format).unwrap_or_default(),
        &out.stdout,
    );
    let seconds = (out.seconds * 10.0).round() / 10.0;

    let pre_gate_sig = proc::pending_signal();
    if pre_gate_sig != 0 {
        return Ok(AttemptResult::Interrupted(
            Box::new(make_record(
                false,
                seconds,
                &out,
                &parsed,
                None,
                None,
                Some(ErrorInfo::new(ErrorKind::KilledBySignal)),
            )),
            guard,
            pre_gate_sig,
        ));
    }

    let start_error = classify_outcome(&out, parsed.error);

    if let Some(err) = start_error {
        let now = now_secs();
        let (err_reset, err_retry) = harness::extract_reset_hint_from_text(&out.stderr);
        let (out_reset, out_retry) = harness::extract_reset_hint_from_text(&out.stdout);
        // One reading of the vendor's hints for the cooldown and the caller; a reset time
        // already past says nothing.
        let reset_ep = [parsed.reset_at_epoch, err_reset, out_reset]
            .into_iter()
            .flatten()
            .find(|ep| *ep > now);
        let retry_s = parsed
            .retry_after_secs
            .or(err.retry_after_secs)
            .or(err_retry)
            .or(out_retry);
        let exhausted = err.kind.is_exhaustion().then(|| {
            let until = reset_ep.unwrap_or_else(|| {
                now.saturating_add(retry_s.unwrap_or(offer.retry_after_secs).max(1))
            });
            (until, err.kind)
        });
        return Ok(AttemptResult::Ran(
            Box::new(make_record(
                false,
                seconds,
                &out,
                &parsed,
                None,
                None,
                Some(err),
            )),
            guard,
            exhausted,
            Some(AttemptExtra {
                said: [&out.stderr, &parsed.response, &out.stdout]
                    .into_iter()
                    .find_map(|text| last_words(text)),
                session_id: parsed.session_id.clone(),
                reported_model: parsed.model.clone(),
                retry_after_secs: retry_s,
                reset_at_epoch: reset_ep,
                ..AttemptExtra::default()
            }),
        ));
    }

    // The result never came back: whatever lies in `dir` is not this attempt's, so no gate.
    if fetch_failed {
        return Ok(AttemptResult::Ran(
            Box::new(make_record(
                false,
                seconds,
                &out,
                &parsed,
                None,
                None,
                Some(ErrorInfo::new(ErrorKind::NetworkError)),
            )),
            guard,
            None,
            Some(AttemptExtra {
                why: Some("its result could not be fetched from the other machine".to_owned()),
                session_id: parsed.session_id.clone(),
                reported_model: parsed.model.clone(),
                retry_after_secs: parsed.retry_after_secs,
                reset_at_epoch: parsed.reset_at_epoch,
                ..AttemptExtra::default()
            }),
        ));
    }

    // Job gate: no shell gate; the answer text itself is the gate.
    if opts.answer_gate {
        let pass = !parsed.response.trim().is_empty();
        let answer = if pass {
            Some(parsed.response.clone())
        } else {
            None
        };
        let err = if pass {
            None
        } else {
            Some(ErrorInfo::new(ErrorKind::HarnessError))
        };
        return Ok(AttemptResult::Ran(
            Box::new(make_record(
                pass,
                seconds,
                &out,
                &parsed,
                Some(if pass { "pass".into() } else { "fail".into() }),
                None,
                err,
            )),
            guard,
            None,
            Some(AttemptExtra {
                why: (!pass).then(|| "the answer was empty".to_owned()),
                said: if pass { None } else { last_words(&out.stderr) },
                answer,
                session_id: parsed.session_id.clone(),
                reported_model: parsed.model.clone(),
                retry_after_secs: parsed.retry_after_secs,
                reset_at_epoch: parsed.reset_at_epoch,
            }),
        ));
    }

    // The in-flight intent line above is already fsynced: a signal or crash during the
    // gate leaves it as the record (the attempt is never lost). An interrupted gate
    // surfaces as `Interrupted` below; the completed line follows only on completion.
    match gate::grade_command_guarded(
        &ProcGateRunner {
            cage: opts.cage.as_deref(),
        },
        &opts.gate,
        opts.gate_timeout,
        &opts.dir,
        false,
    ) {
        Ok((Some(signal), _verdict)) => {
            // Signal during the gate: the in-flight journal line above stands; settle
            // unknown and surface the interruption (never die unrecorded).
            Ok(AttemptResult::Interrupted(
                Box::new(make_record(
                    false,
                    seconds,
                    &out,
                    &parsed,
                    None,
                    None,
                    Some(ErrorInfo::new(ErrorKind::KilledBySignal)),
                )),
                guard,
                signal,
            ))
        }
        Ok((None, verdict)) => {
            let gate_label = if verdict.pass { "pass" } else { "fail" }.to_owned();
            Ok(AttemptResult::Ran(
                Box::new(make_record(
                    verdict.pass,
                    seconds,
                    &out,
                    &parsed,
                    Some(gate_label),
                    verdict.exit_code,
                    verdict
                        .timed_out
                        .then_some(ErrorInfo::new(ErrorKind::GateTimedOut)),
                )),
                guard,
                None,
                Some(AttemptExtra {
                    session_id: parsed.session_id.clone(),
                    reported_model: parsed.model.clone(),
                    retry_after_secs: parsed.retry_after_secs,
                    reset_at_epoch: parsed.reset_at_epoch,
                    ..AttemptExtra::default()
                }),
            ))
        }
        Err(failed) => Ok(AttemptResult::Ran(
            Box::new(make_record(
                false,
                seconds,
                &out,
                &parsed,
                None,
                None,
                Some(ErrorInfo::new(ErrorKind::GateStartFailed)),
            )),
            guard,
            None,
            Some(AttemptExtra {
                why: Some(format!("{failed:#}")),
                ..AttemptExtra::default()
            }),
        )),
    }
}

/// One attempt's outcome for job callers: the journal record plus, where they
/// can be told apart, what the harness reported (session id, model it named,
/// retry delay / reset hint) and, for a passing attempt under the answer gate,
/// the answer text. The text is never journaled.
#[derive(Debug)]
pub struct AttemptOutcome {
    pub record: RunRecord,
    /// Why it failed, where more is known than the kind of error in the record. In words of our
    /// own, never the harness's.
    pub why: Option<String>,
    pub answer: Option<String>,
    pub session_id: Option<String>,
    pub reported_model: Option<String>,
    pub retry_after_secs: Option<u64>,
    pub reset_at_epoch: Option<u64>,
}

fn execute_with_backend<B: RunBackend>(
    catalog: &Catalog,
    ledger: &Ledger,
    opts: &RunOptions,
    backend: &mut B,
    mut outcomes: Option<&mut Vec<AttemptOutcome>>,
    mut hooks: Option<&mut dyn AttemptHooks>,
) -> Result<Vec<RunRecord>> {
    // The id becomes part of file names and of commands run by a remote shell.
    let id = opts.order_id.as_str();
    if id.trim().is_empty() {
        bail!("order id must not be empty");
    }
    if opts.cage.is_none()
        && (matches!(id, "." | "..")
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
    {
        bail!("invalid order id {id:?}: only letters, digits, '.', '_' and '-'");
    }
    if opts.slice_id.trim().is_empty() {
        bail!("slice id must not be empty");
    }
    if opts.request_id.is_empty() || opts.request_id.trim() != opts.request_id {
        bail!("request id must not be empty or have leading or trailing space");
    }
    let deadline_epoch = match opts.order.deadline.as_deref() {
        Some(d) => Some(
            caio::time::parse_rfc3339(d)
                .with_context(|| format!("invalid RFC 3339 deadline {d:?}"))?,
        ),
        None => None,
    };
    let brief_text = std::fs::read_to_string(&opts.brief_path)
        .with_context(|| format!("cannot read brief {}", opts.brief_path.display()))?;
    let starter = Starter::new(&opts.harnesses, &opts.launcher_dirs, opts.cage.as_deref());
    // Before anything runs: a finished piece of work that nobody can judge is spent for nothing.
    if !opts.answer_gate
        && let Err(why) = starter.gate()
    {
        bail!(why);
    }
    let (_brief_dir, safe_brief_path) = write_brief_file(&brief_text)?;

    let ctx = AttemptCtx {
        brief_path: &safe_brief_path,
        opts,
        starter: &starter,
        ledger,
        catalog,
    };

    let mut skip: Vec<(String, String)> = Vec::new();
    let mut skip_access: Vec<(String, String, String)> = Vec::new();
    let mut records: Vec<RunRecord> = Vec::new();
    // Offers whose harness never started, and why: the matcher only knows that they were tried.
    let mut not_started: Vec<String> = Vec::new();
    // What was said about offers passed over: each attempt walks past the same ones again.
    let mut said: BTreeSet<String> = BTreeSet::new();
    let mut attempt: u8 = 0;
    let wait_started = now_secs();

    loop {
        let mut here = Here {
            starter: &starter,
            order: &opts.order,
            backend: &mut *backend,
        };
        match select_offer(catalog, &opts.order, &mut here, ledger, &skip, &skip_access)? {
            SelectedDecision::Run {
                offer,
                tier,
                mut passed_over,
            } => {
                passed_over.retain(|offer| !was_tried(offer));
                for line in by_reason(&passed_over) {
                    if said.insert(line.clone()) {
                        opts.say(&format!("passed over: {line}"));
                    }
                }
                let own = match hooks.as_deref_mut() {
                    Some(h) => {
                        let dir = h.folder()?;
                        Some(RunOptions {
                            brief_path: dir.join("brief.md"),
                            dir,
                            ..opts.clone()
                        })
                    }
                    None => None,
                };
                // Held until the attempt is journaled and its slot settled: a SIGINT or
                // SIGTERM must not kill `cai` between the harness and the settlement.
                let sig_guard = proc::SignalGuard::install()?;
                attempt = attempt.saturating_add(1);
                let key = offer_key_of(&offer);
                opts.say(&format!("attempt {attempt}: {key} (tier {tier})"));
                let result = match &own {
                    Some(own) => {
                        let ctx = AttemptCtx {
                            brief_path: &own.brief_path,
                            opts: own,
                            starter: &starter,
                            ledger,
                            catalog,
                        };
                        run_attempt(&offer, &tier, attempt, &ctx)?
                    }
                    None => run_attempt(&offer, &tier, attempt, &ctx)?,
                };
                match result {
                    AttemptResult::Ran(mut rec, guard, exhausted, extra) => {
                        let mut extra = extra.unwrap_or_default();
                        if let Some(h) = hooks.as_deref_mut() {
                            let turned_down = h.judge(&mut rec, &mut extra.answer);
                            extra.why = turned_down.or(extra.why).filter(|_| !rec.pass);
                        }
                        let passed = rec.pass;
                        opts.say(&format!("attempt {attempt}: {}", ended(&rec)));
                        if let Some(said) = &extra.said {
                            opts.say(&format!("attempt {attempt}: it said: {said}"));
                        }
                        // First of all: it ran, and the caller has to know, whatever fails below.
                        if let Some(list) = outcomes.as_deref_mut() {
                            list.push(AttemptOutcome {
                                record: (*rec).clone(),
                                why: extra.why,
                                answer: extra.answer,
                                session_id: extra.session_id,
                                reported_model: extra.reported_model,
                                retry_after_secs: extra.retry_after_secs,
                                reset_at_epoch: extra.reset_at_epoch,
                            });
                        }
                        let append_res = append(&opts.runs_path, &rec);
                        // Before the slot is freed, and whatever became of the journal:
                        // whoever gets the lane next must see the offer as exhausted.
                        let mark_res = exhausted.map_or(Ok(()), |(until_epoch, reason)| {
                            ledger.mark_offer_exhausted(&key, until_epoch, now_secs(), reason)
                        });
                        let settle_res = backend.settle(guard);
                        append_res?;
                        settle_res?;
                        mark_res?;
                        records.push(*rec);
                        if passed {
                            return Ok(records);
                        }
                        if offer.access_id.is_empty() {
                            skip.push((offer.account.clone(), offer.model.clone()));
                        } else {
                            skip_access.push((
                                offer.account.clone(),
                                offer.model.clone(),
                                offer.access_id.clone(),
                            ));
                        }
                    }
                    AttemptResult::Interrupted(rec, guard, signal) => {
                        // Journal the interrupted in-flight attempt first (fsynced), then
                        // settle pools unknown; the attempt is never lost.
                        let _ = append(&opts.runs_path, &rec);
                        if let Some(list) = outcomes.as_deref_mut() {
                            list.push(AttemptOutcome {
                                record: *rec,
                                why: None,
                                answer: None,
                                session_id: None,
                                reported_model: None,
                                retry_after_secs: None,
                                reset_at_epoch: None,
                            });
                        }
                        return Err(settle_interrupted(ledger, guard, signal));
                    }
                    AttemptResult::StartFailed(rec, guard, why) => {
                        // Journal as start_failed, do NOT count as a failed attempt of this
                        // offer in the report (attempt number is rewound), and move to the
                        // next candidate.
                        let _ = append(&opts.runs_path, &rec);
                        let line = format!("{key}: {why}");
                        opts.say(&format!("did not start: {line}"));
                        not_started.push(line);
                        if let Some(guard) = guard {
                            guard.give_back()?;
                        }
                        attempt = attempt.saturating_sub(1);
                        skip_access.push((
                            offer.account.clone(),
                            offer.model.clone(),
                            offer.access_id.clone(),
                        ));
                    }
                    AttemptResult::SlotRefused => {
                        // Busy lane / refused slot race lost under state.lock.
                        // - `now`/`upgrade`: skip this candidate at once, never queue.
                        // - `wait` (ThisTierWait): do NOT permanently skip the offer;
                        //   poll observations and retry — the lane frees when its holder
                        //   settles. Bounded by the same wait budget as the Wait arm.
                        attempt = attempt.saturating_sub(1);
                        if opts.order.order_type == OrderType::ThisTierWait {
                            let signal = proc::pending_signal();
                            if signal != 0 {
                                return Err(InterruptedError { signal }.into());
                            }
                            // Nothing is held now: a signal during the sleep may end `cai`.
                            drop(sig_guard);
                            let now = now_secs();
                            let mut caps: Vec<u64> = Vec::new();
                            if opts.wait_max_secs > 0 {
                                caps.push(wait_started.saturating_add(opts.wait_max_secs));
                            }
                            if let Some(d) = deadline_epoch {
                                caps.push(d);
                            }
                            let end = caps.iter().copied().min();
                            if let Some(end) = end
                                && now >= end
                            {
                                let said = format!(
                                    "wait order lost the lane race on tier {tier} and the wait budget expired (waited {}s)",
                                    now.saturating_sub(wait_started)
                                );
                                if records.is_empty() {
                                    return Err(NoOffer {
                                        said,
                                        retry_at: None,
                                    }
                                    .into());
                                }
                                bail!(said);
                            }
                            let sleep_s = match end {
                                Some(end) => (end - now).clamp(1, POLL_SECS),
                                None => POLL_SECS,
                            };
                            std::thread::sleep(Duration::from_secs(sleep_s));
                            backend.look_again()?;
                        } else {
                            skip_access.push((
                                offer.account.clone(),
                                offer.model.clone(),
                                offer.access_id.clone(),
                            ));
                        }
                    }
                }
                // A signal that came while settling: do not start another attempt. (After
                // the drop above there is nothing pending.)
                let signal = proc::pending_signal();
                if signal != 0 {
                    return Err(InterruptedError { signal }.into());
                }
            }
            SelectedDecision::Wait {
                tier,
                earliest_reset_at,
                reason,
            } => {
                // `wait` waits: with no explicit budget it polls until the deadline, or
                // (no deadline) until the earliest reset, or indefinitely when neither is
                // known — it never bails at once on default flags.
                let now = now_secs();
                let mut caps: Vec<u64> = Vec::new();
                if opts.wait_max_secs > 0 {
                    caps.push(wait_started.saturating_add(opts.wait_max_secs));
                }
                if let Some(d) = deadline_epoch {
                    caps.push(d);
                }
                // A reset time ends the wait only when nothing else does: a budget or a
                // deadline is not cut short by it.
                if caps.is_empty()
                    && let Some(r) = earliest_reset_at
                        .as_deref()
                        .and_then(caio::time::parse_rfc3339)
                    && r > wait_started
                {
                    caps.push(r);
                }
                let end = caps.into_iter().min();
                if let Some(end) = end
                    && now >= end
                {
                    let said = format!(
                        "order decision is wait on tier {tier}: {reason} (earliest_reset_at={}, waited {}s)",
                        earliest_reset_at.as_deref().unwrap_or("unknown"),
                        now.saturating_sub(wait_started)
                    );
                    if records.is_empty() {
                        return Err(NoOffer {
                            said,
                            retry_at: earliest_reset_at,
                        }
                        .into());
                    }
                    bail!(said);
                }
                let sleep_s = match end {
                    Some(end) => (end - now).clamp(1, POLL_SECS),
                    None => POLL_SECS,
                };
                std::thread::sleep(Duration::from_secs(sleep_s));
                backend.look_again()?;
            }
            SelectedDecision::NoEligible { reason } => {
                if records.is_empty() {
                    let mut said =
                        format!("no eligible offer for kind {}: {reason}", opts.order.kind);
                    if !not_started.is_empty() {
                        said.push_str("; did not start: ");
                        said.push_str(&not_started.join("; "));
                    }
                    return Err(NoOffer {
                        said,
                        retry_at: None,
                    }
                    .into());
                }
                return Ok(records);
            }
        }
    }
}

/// Execute `opts` with caller-supplied observation callbacks (allows deterministic testing).
pub fn execute_with_observer<F1, F2>(
    catalog: &Catalog,
    ledger: &Ledger,
    opts: &RunOptions,
    initial_obs: F1,
    refresh_obs: F2,
) -> Result<Vec<RunRecord>>
where
    F1: FnOnce() -> Result<Vec<PoolObservation>>,
    F2: FnMut(&[&str]) -> Result<Vec<PoolObservation>>,
{
    let mut backend = CallbackBackend::new(ledger, initial_obs, refresh_obs);
    execute_with_backend(catalog, ledger, opts, &mut backend, None, None)
}

/// Live execution using shared `state.lock` observation, admission, and one-step settlement.
pub fn execute(
    catalog: &Catalog,
    ledger: &Ledger,
    opts: &RunOptions,
    repo_root: Option<&Path>,
) -> Result<Vec<RunRecord>> {
    let mut backend = LiveBackend::new(
        catalog,
        ledger,
        opts.max_age_secs,
        opts.quota_timeout,
        repo_root,
    );
    execute_with_backend(catalog, ledger, opts, &mut backend, None, None)
}

/// Live execution collecting per-attempt outcomes (answer text for a passing
/// job attempt, session/model/retry hints) alongside the journal records.
pub fn execute_with_outcomes(
    catalog: &Catalog,
    ledger: &Ledger,
    opts: &RunOptions,
    repo_root: Option<&Path>,
    outcomes: &mut Vec<AttemptOutcome>,
    hooks: &mut dyn AttemptHooks,
) -> Result<Vec<RunRecord>> {
    let mut backend = LiveBackend::new(
        catalog,
        ledger,
        opts.max_age_secs,
        opts.quota_timeout,
        repo_root,
    );
    execute_with_backend(
        catalog,
        ledger,
        opts,
        &mut backend,
        Some(outcomes),
        Some(hooks),
    )
}

/// Settings for `cai test run` using the same admission, reservation, and settlement path as `cai job climb`.
#[derive(Debug, Clone)]
pub struct EvalOptions {
    pub account: String,
    pub model: String,
    pub access: Option<String>,
    pub timeout_override: Option<u64>,
    pub results_path: PathBuf,
    pub units: f64,
    pub holder: String,
    pub quota_timeout: Option<u64>,
    pub max_age_secs: u64,
    /// As in [`RunOptions`]: a case hands the harness a folder and a brief like any order.
    pub harnesses: Vec<HarnessCard>,
    pub launcher_dirs: std::collections::BTreeMap<String, PathBuf>,
    pub cage: Option<PathBuf>,
}

/// Summary of running one or more eval cases with admission, reservation, and post-case settlement.
#[derive(Debug)]
pub struct EvalOutcome {
    pub records: Vec<EvalRecord>,
    pub refused: Vec<(String, String)>,
}

fn eval_cases_with_backend<B: RunBackend>(
    catalog: &Catalog,
    ledger: &Ledger,
    cases: &[Case],
    opts: &EvalOptions,
    backend: &mut B,
) -> Result<EvalOutcome> {
    let has_offer = catalog.derive_offers().iter().any(|o| {
        o.account == opts.account
            && o.model == opts.model
            && opts.access.as_deref().is_none_or(|a| o.access_id == a)
    });
    if !has_offer {
        bail!("no derived offer for {}/{}", opts.account, opts.model);
    }

    let starter = Starter::new(&opts.harnesses, &opts.launcher_dirs, opts.cage.as_deref());
    let gate_runner = ProcGateRunner {
        cage: opts.cage.as_deref(),
    };
    let mut records = Vec::new();
    let mut refused = Vec::new();

    for c in cases {
        let holder = format!("{}:{}", opts.holder, c.id);
        let case_order = Order {
            kind: c.bucket.clone(),
            tier: Some("eval".into()),
            order_type: OrderType::ThisTierWait,
            deadline: None,
            zone: if c.private {
                Zone::Private
            } else {
                Zone::Public
            },
            // A measurement is no order to spend: paid work goes through `cai job`, which asks.
            price_limit: PriceLimit::NothingExtra,
            tools: false,
            min_context_tokens: None,
            exclude_makers: Vec::new(),
            not_maker: None,
            runnable_only: true,
            units: opts.units,
            holder: holder.clone(),
        };
        if matches!(c.gate, caib::case::Gate::Command { .. })
            && let Err(why) = starter.gate()
        {
            refused.push((c.id.clone(), why));
            continue;
        }

        let plan = match_target(
            catalog,
            &opts.account,
            &opts.model,
            opts.access.as_deref(),
            &case_order,
            &mut Here {
                starter: &starter,
                order: &case_order,
                backend: &mut *backend,
            },
            ledger,
            &now_secs,
        )?;

        let offer = match plan.decision {
            Decision::Take { .. } => plan
                .chosen_offer
                .context("matcher returned Take without chosen_offer")?,
            Decision::Wait { reason, .. } | Decision::NoEligible { reason } => {
                refused.push((c.id.clone(), reason));
                continue;
            }
            Decision::Upgrade { .. } => {
                refused.push((c.id.clone(), "unexpected upgrade decision for eval".into()));
                continue;
            }
        };

        // Read once: the harness gets the very text its case was prepared with.
        let c = &Case {
            prompt: Some(c.prompt_text()?),
            ..c.clone()
        };
        let offer_view = offer_view(&offer);
        let ready = eval::prepare_case(&offer_view, c, opts.timeout_override).and_then(|case| {
            let start = starter
                .for_order(&offer, &case_order)
                .map_err(anyhow::Error::msg)?;
            if start.launch.remote.is_some() {
                bail!("a case is not sent to another machine");
            }
            let (brief_dir, brief) = write_brief_file(&c.prompt_text()?)?;
            let secs = opts.timeout_override.unwrap_or(start.launch.timeout_secs);
            let dir = case.scratch_path();
            let cage = opts.cage.as_deref();
            let command = StartCommand::new(&start, &offer, &brief, dir, secs, &c.id, cage)?;
            Ok((case, start, brief_dir, secs, command))
        });
        let (prepared, start, _brief_dir, secs, command) = match ready {
            Ok(ready) => ready,
            Err(e) => {
                refused.push((c.id.clone(), format!("{e:#}")));
                continue;
            }
        };

        // Same rule as in `cai job climb`: held from the slot until its settlement.
        let _sig_guard = proc::SignalGuard::install()?;
        let guard = match acquire_offer_slots(
            catalog,
            ledger,
            &offer,
            opts.units,
            &holder,
            "",
            1,
            &case_order.kind,
        )? {
            AcquireOutcome::Granted(g) => g,
            AcquireOutcome::Refused(reason) => {
                let signal = proc::pending_signal();
                if signal != 0 {
                    return Err(InterruptedError { signal }.into());
                }
                refused.push((c.id.clone(), reason));
                continue;
            }
        };

        let done = start_admitted_harness(
            &guard,
            &Spec {
                argv: &command.argv,
                env_unset: &start.card.env_unset,
                cwd: Some(prepared.scratch_path()),
                timeout: Duration::from_secs(secs),
                env: &command.env,
                stdin_file: command.stdin.as_deref(),
            },
            &mut false,
        );
        if let Some(why) = command.refused() {
            guard.give_back()?;
            let signal = proc::pending_signal();
            if signal != 0 {
                return Err(InterruptedError { signal }.into());
            }
            refused.push((c.id.clone(), why));
            continue;
        }
        drop(command);
        let run_res = match done {
            Ok(HarnessOutcome::Completed(out)) => {
                let parsed = harness::parse(
                    harness::Output::from_name(&start.launch.output).unwrap_or_default(),
                    &out.stdout,
                );
                let parsed_view = ParsedView {
                    response: parsed.response.clone(),
                    tokens_in: parsed.tokens_in,
                    tokens_out: parsed.tokens_out,
                    tokens_cached: parsed.tokens_cached,
                    error: parsed.error,
                };
                eval::grade_outcome(
                    &gate_runner,
                    &offer_view,
                    c,
                    &parsed_view,
                    &out,
                    prepared.scratch_path(),
                )
            }
            Ok(HarnessOutcome::Interrupted { signal, .. }) => {
                return Err(settle_interrupted(ledger, guard, signal));
            }
            Err(err) => Err(err),
        };

        // A signal during the gate: what it graded counts for nothing.
        let signal = proc::pending_signal();
        if signal != 0 {
            return Err(settle_interrupted(ledger, guard, signal));
        }

        match run_res {
            Ok(rec) => {
                let append_res = eval::append(&opts.results_path, &rec);
                let settle_res = backend.settle(guard);
                append_res?;
                settle_res?;
                records.push(rec);
            }
            Err(exec_or_gate_err) => {
                // Harness was started: ALWAYS settle (publish OR mark unknown, then release)
                // in one lock step, even when the gate errors after model execution.
                backend.settle(guard)?;
                refused.push((c.id.clone(), format!("{exec_or_gate_err:#}")));
            }
        }
        let signal = proc::pending_signal();
        if signal != 0 {
            return Err(InterruptedError { signal }.into());
        }
    }

    Ok(EvalOutcome { records, refused })
}

/// Run benchmark `cases` through the exact same admission and settlement path as `cai job climb`
/// with caller-supplied observation callbacks (deterministic testing).
pub fn eval_cases_with_observer<F1, F2>(
    catalog: &Catalog,
    ledger: &Ledger,
    cases: &[Case],
    opts: &EvalOptions,
    initial_obs: F1,
    refresh_obs: F2,
) -> Result<EvalOutcome>
where
    F1: FnOnce() -> Result<Vec<PoolObservation>>,
    F2: FnMut(&[&str]) -> Result<Vec<PoolObservation>>,
{
    let mut backend = CallbackBackend::new(ledger, initial_obs, refresh_obs);
    eval_cases_with_backend(catalog, ledger, cases, opts, &mut backend)
}

/// Live `cai test run` execution using shared `state.lock` observation, admission, and settlement.
pub fn eval_cases(
    catalog: &Catalog,
    ledger: &Ledger,
    cases: &[Case],
    opts: &EvalOptions,
    repo_root: Option<&Path>,
) -> Result<EvalOutcome> {
    let mut backend = LiveBackend::new(
        catalog,
        ledger,
        opts.max_age_secs,
        opts.quota_timeout,
        repo_root,
    );
    eval_cases_with_backend(catalog, ledger, cases, opts, &mut backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cai_m::{OrderType, PriceLimit, Zone};
    use caio::ObservationStatus;

    fn test_catalog(dir: &Path, first_cmd: &str, second_cmd: &str, third_cmd: &str) -> Catalog {
        let v = dir.join("v");
        let a = dir.join("a");
        let p = dir.join("p/kinds");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();

        std::fs::write(
            v.join("vend.toml"),
            format!(
                r#"
title = "V"
[[access]]
id = "a1"
path = "h"
output = "claude-json"
timeout_secs = 1800
argv = {first_cmd}
brief_via = "stdin"
[[access]]
id = "a2"
path = "h"
output = "claude-json"
timeout_secs = 1800
argv = {second_cmd}
brief_via = "stdin"
[[access]]
id = "a3"
path = "h"
output = "claude-json"
timeout_secs = 1800
argv = {third_cmd}
brief_via = "stdin"
[[models]]
id = "m1"
maker = "mk1"
access = ["a1"]
quota_group = "g1"
[[models]]
id = "m2"
maker = "mk1"
access = ["a2"]
quota_group = "g1"
[[models]]
id = "m3"
maker = "mk2"
access = ["a3"]
quota_group = "g2"
"#
            ),
        )
        .unwrap();

        std::fs::write(
            a.join("acc1.toml"),
            r#"
title = "A1"
vendor = "vend"
form = "subscription"
zones = ["public"]
enabled_access = ["a1", "a2", "a3"]
[[pools]]
id = "acc1/g1"
quota_groups = ["g1"]
unit = "percent"
capacity = 100.0
protected_reserve = 10.0
[[pools]]
id = "acc1/g2"
quota_groups = ["g2"]
unit = "percent"
capacity = 100.0
protected_reserve = 10.0
"#,
        )
        .unwrap();

        std::fs::write(dir.join("p/order.toml"), "account_order = [\"acc1\"]\n").unwrap();
        std::fs::write(
            p.join("rote.toml"),
            r#"
kind = "rote"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "acc1"
model = "m1"
[[tiers.candidates]]
account = "acc1"
model = "m2"
[[tiers.candidates]]
account = "acc1"
model = "m3"
"#,
        )
        .unwrap();
        Catalog::load(&v, &a, &dir.join("p")).unwrap()
    }

    fn fresh_obs(pool: &str, left: f64, resets_at: Option<&str>) -> PoolObservation {
        PoolObservation {
            account: "acc1".into(),
            vendor: "vend".into(),
            pool: pool.into(),
            unit: "percent".into(),
            capacity: 100.0,
            protected_reserve: 10.0,
            left: Some(left),
            resets_at: resets_at.map(str::to_owned),
            observed_at: caio::time::format_rfc3339(now_secs()),
            age_secs: 0,
            source: "mock".into(),
            status: ObservationStatus::Ok,
            windows: vec![],
            error: None,
        }
    }

    fn sh_copy_cmd(src: &Path, dst: &Path) -> String {
        format!(
            "while IFS= read -r l || [ -n \"$l\" ]; do printf '%s\\n' \"$l\"; done < {} > {}",
            src.display(),
            dst.display()
        )
    }

    /// A card per harness of the catalog, whose launches run each access's own command.
    fn stub_cards(cat: &Catalog) -> Vec<HarnessCard> {
        let template = caih::embedded_cards().unwrap().remove(0);
        let mut cards: Vec<HarnessCard> = Vec::new();
        for offer in cat.derive_offers() {
            if !cards.iter().any(|c| c.harness == offer.harness) {
                let mut card = template.clone();
                card.harness = offer.harness.clone();
                card.launcher = offer.harness.clone();
                card.launches = Vec::new();
                card.env_extra = Vec::new();
                card.env_unset = Vec::new();
                card.review_only = false;
                cards.push(card);
            }
            let card = cards.iter_mut().find(|c| c.harness == offer.harness);
            let mut argv = offer.argv.clone();
            argv.push("{model}".into());
            card.unwrap().launches.push(CardLaunch {
                id: offer.access_id.clone(),
                argv,
                brief_via: BriefViaCard::Stdin,
                output: offer.output.clone(),
                confinement: None,
                sandbox_profile: None,
                timeout_secs: offer.timeout_secs,
                maker: Some(offer.maker.clone()),
                remote: None,
            });
        }
        cards
    }

    fn base_opts(dir: &Path, brief: PathBuf, runs: PathBuf, gate: &str) -> RunOptions {
        RunOptions {
            order: Order {
                kind: "rote".into(),
                tier: Some("fast".into()),
                order_type: OrderType::NowAnyTier,
                deadline: None,
                zone: Zone::Public,
                price_limit: PriceLimit::Any,
                tools: false,
                min_context_tokens: None,
                exclude_makers: vec![],
                not_maker: None,
                runnable_only: true,
                units: 1.0,
                holder: "test".into(),
            },
            brief_path: brief,
            gate: gate.into(),
            dir: dir.to_path_buf(),
            timeout_override: Some(60),
            gate_timeout: 60,
            runs_path: runs,
            quota_timeout: Some(5),
            max_age_secs: 0,
            order_id: "o-test".into(),
            slice_id: "o-test".into(),
            request_id: "r-test".into(),
            harnesses: Vec::new(),
            wait_max_secs: 3,
            launcher_dirs: std::collections::BTreeMap::new(),
            cage: None,
            answer_gate: false,
            progress: None,
        }
    }

    #[test]
    fn last_words_keep_the_reason_and_drop_what_looks_like_a_key() {
        assert_eq!(last_words(" \n\n"), None);
        assert_eq!(
            last_words("a\nb\n\nc: 402 {\"message\":\"no credit\"}\nd\n").as_deref(),
            Some("b | c: 402 {\"message\":\"no credit\"} | d")
        );
        let key = format!("ms-{}", "0a1b2c3d-".repeat(4));
        let said = last_words(&format!(
            "wrong key {key}, model nemotron-3-ultra-550b-a55b\x07"
        ));
        assert_eq!(
            said.as_deref(),
            Some("wrong key [...], model nemotron-3-ultra-550b-a55b")
        );
        assert_eq!(last_words(&"long ".repeat(100)).unwrap().len(), 200);
    }

    #[test]
    fn retry_refreshes_after_both_attempts_and_records_structured_error_only() {
        // Findings 1 & 7 regression:
        // - Attempt 1 fails with Basic auth + echoed brief + 429 -> structured RateLimit only.
        // - Refresh called after attempt 1 AND after attempt 2!
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "SECRET_BRIEF_XYZ").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "echo 'Authorization: Basic dXNlcjpwYXNz' >&2; printf '%s' '{\"error\":{\"code\":429,\"message\":\"SECRET_BRIEF_XYZ customtok_999\"}}'"]"#,
            r#"["sh", "-c", "touch wrong_sibling"]"#,
            r#"["sh", "-c", "touch ok; printf '%s' '{\"result\":\"done\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}'"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        let runs = dir.path().join("runs.jsonl");
        let mut opts = base_opts(dir.path(), brief, runs.clone(), "test -f ok");
        opts.harnesses = stub_cards(&cat);

        let mut refresh_calls: Vec<Vec<String>> = Vec::new();
        let recs = execute_with_observer(
            &cat,
            &ledger,
            &opts,
            || {
                Ok(vec![
                    fresh_obs("acc1/g1", 50.0, None),
                    fresh_obs("acc1/g2", 50.0, None),
                ])
            },
            |refreshed| {
                refresh_calls.push(refreshed.iter().map(|s| (*s).to_owned()).collect());
                Ok(vec![
                    fresh_obs("acc1/g1", 0.0, None),
                    fresh_obs("acc1/g2", 50.0, None),
                ])
            },
        )
        .unwrap();

        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].model, "m1");
        assert!(!recs[0].pass);
        assert_eq!(recs[0].error, Some(ErrorInfo::new(ErrorKind::RateLimit)));
        let raw_jsonl = std::fs::read_to_string(&runs).unwrap();
        assert!(!raw_jsonl.contains("SECRET_BRIEF_XYZ"));
        assert!(!raw_jsonl.contains("dXNlcjpwYXNz"));
        assert!(!raw_jsonl.contains("customtok_999"));

        assert_eq!(recs[1].model, "m3");
        assert!(recs[1].pass);
        assert!(!dir.path().join("wrong_sibling").exists());
        assert!(ledger.list(None).unwrap().is_empty());

        // Refresh MUST have been called after attempt 1 (acc1/g1) AND after attempt 2 (acc1/g2).
        assert_eq!(
            refresh_calls,
            vec![vec!["acc1/g1".to_string()], vec!["acc1/g2".to_string()]]
        );
    }

    #[test]
    fn passing_first_attempt_and_eval_always_refresh_consumed_pools() {
        // Finding 7 regression: successful attempt 1 AND eval MUST refresh consumed pools.
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "do work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "touch ok; printf '%s' '{\"result\":\"done\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}'"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        let runs = dir.path().join("runs.jsonl");
        let mut opts = base_opts(dir.path(), brief, runs, "test -f ok");
        opts.harnesses = stub_cards(&cat);

        let mut refreshed_run: Vec<Vec<String>> = Vec::new();
        let recs = execute_with_observer(
            &cat,
            &ledger,
            &opts,
            || {
                Ok(vec![
                    fresh_obs("acc1/g1", 50.0, None),
                    fresh_obs("acc1/g2", 50.0, None),
                ])
            },
            |pools| {
                refreshed_run.push(pools.iter().map(|s| (*s).to_owned()).collect());
                Ok(vec![
                    fresh_obs("acc1/g1", 49.0, None),
                    fresh_obs("acc1/g2", 50.0, None),
                ])
            },
        )
        .unwrap();
        assert_eq!(recs.len(), 1);
        assert!(recs[0].pass);
        assert_eq!(refreshed_run, vec![vec!["acc1/g1".to_string()]]);

        // Now verify eval refreshes consumed pool after running a case (using full admission path).
        let case = Case::parse(
            "c1",
            dir.path(),
            "bucket = \"rote\"\nprivate = false\nprompt = \"hi\"\n[gate]\nkind = \"command\"\ncommand = \"test -f ok\"\n",
        )
        .unwrap();
        let results_path = dir.path().join("results.jsonl");
        let eval_opts = EvalOptions {
            account: "acc1".into(),
            model: "m1".into(),
            access: None,
            timeout_override: None,
            results_path,
            units: 1.0,
            holder: "eval-test".into(),
            quota_timeout: Some(5),
            max_age_secs: 0,
            harnesses: stub_cards(&cat),
            launcher_dirs: std::collections::BTreeMap::new(),
            cage: None,
        };
        let mut refreshed_eval: Vec<Vec<String>> = Vec::new();
        let ev = eval_cases_with_observer(
            &cat,
            &ledger,
            &[case],
            &eval_opts,
            || Ok(vec![fresh_obs("acc1/g1", 50.0, None)]),
            |pools| {
                refreshed_eval.push(pools.iter().map(|s| (*s).to_owned()).collect());
                Ok(vec![fresh_obs("acc1/g1", 49.0, None)])
            },
        )
        .unwrap();
        assert_eq!(ev.records.len(), 1);
        assert!(ev.records[0].pass);
        assert_eq!(refreshed_eval, vec![vec!["acc1/g1".to_string()]]);
    }

    #[test]
    fn deadline_then_upgrade_wait_decision_does_not_launch_higher_tier() {
        // Finding 10 regression: when match_order decides Wait, execute_with_observer must NOT
        // scan eligible offers and launch a higher tier.
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v");
        let a = dir.path().join("a");
        let p = dir.path().join("p/kinds");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();

        std::fs::write(
            v.join("vend.toml"),
            r#"
title = "V"
[[access]]
id = "a-fast"
path = "h"
output = "claude-json"
timeout_secs = 1800
argv = ["sh", "-c", "touch ran_fast; printf '{\"result\":\"ok\"}'"]
[[access]]
id = "a-std"
path = "h"
output = "claude-json"
timeout_secs = 1800
argv = ["sh", "-c", "touch ran_standard; printf '{\"result\":\"ok\"}'"]
[[models]]
id = "m-fast"
maker = "mk"
access = ["a-fast"]
quota_group = "g1"
[[models]]
id = "m-std"
maker = "mk"
access = ["a-std"]
quota_group = "g2"
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("acc1.toml"),
            r#"
title = "A1"
vendor = "vend"
form = "subscription"
zones = ["public"]
enabled_access = ["a-fast", "a-std"]
[[pools]]
id = "acc1/g1"
quota_groups = ["g1"]
capacity = 100.0
protected_reserve = 10.0
[[pools]]
id = "acc1/g2"
quota_groups = ["g2"]
capacity = 100.0
protected_reserve = 10.0
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("p/order.toml"),
            "account_order = [\"acc1\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("rote.toml"),
            r#"
kind = "rote"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
[[tiers.candidates]]
account = "acc1"
model = "m-fast"
[[tiers]]
id = "standard"
[tiers.settings]
[[tiers.candidates]]
account = "acc1"
model = "m-std"
"#,
        )
        .unwrap();

        let cat = Catalog::load(&v, &a, &dir.path().join("p")).unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let ledger = Ledger::new(dir.path().join("state"));
        let mut opts = base_opts(dir.path(), brief, dir.path().join("runs.jsonl"), "true");
        opts.harnesses = stub_cards(&cat);
        opts.order.order_type = OrderType::DeadlineThenUpgrade;
        let reset_ts = caio::time::format_rfc3339(now_secs() + 3600);
        let deadline_ts = caio::time::format_rfc3339(now_secs() + 7200);
        opts.order.deadline = Some(deadline_ts);

        let err = execute_with_observer(
            &cat,
            &ledger,
            &opts,
            || {
                Ok(vec![
                    fresh_obs("acc1/g1", 0.0, Some(&reset_ts)),
                    fresh_obs("acc1/g2", 100.0, None),
                ])
            },
            |_| {
                Ok(vec![
                    fresh_obs("acc1/g1", 0.0, Some(&reset_ts)),
                    fresh_obs("acc1/g2", 100.0, None),
                ])
            },
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("wait"), "{err:#}");
        assert!(!dir.path().join("ran_fast").exists());
        assert!(!dir.path().join("ran_standard").exists());
    }

    #[test]
    fn declared_slot_take_enforces_account_reserve_and_rejects_undeclared_or_stale() {
        // Findings 3 & 4 regression:
        // - Undeclared pool is rejected.
        // - Stale or missing observation on metered pool fails closed (refused).
        // - Fresh observation enforces account's declared protected_reserve.
        let dir = tempfile::tempdir().unwrap();
        let cat = test_catalog(dir.path(), r#"["true"]"#, r#"["true"]"#, r#"["true"]"#);
        let ledger = Ledger::new(dir.path().join("state"));

        let proc = HolderProcess::current().unwrap();

        // Undeclared pool -> Err.
        assert!(take_declared_slot(&cat, &ledger, "undeclared/pool", 1.0, "h1", proc).is_err());

        // Missing observation on metered pool -> Refused (capacity unknown).
        let res_missing = take_declared_slot(&cat, &ledger, "acc1/g1", 1.0, "h1", proc).unwrap();
        assert!(
            matches!(res_missing, DeclaredTakeOutcome::Refused(ref m) if m.contains("unknown"))
        );

        // Seed stale observation (age 1200s > default 900s) -> Refused!
        let stale_ep = now_secs().saturating_sub(1200);
        let cache = serde_json::json!({
            "schema_version": 2,
            "entries": {
                "acc1/g1": {
                    "observed_epoch": stale_ep,
                    "source": "agy-usage",
                    "status": "ok",
                    "windows": [{"left": 100.0}]
                }
            }
        });
        std::fs::create_dir_all(ledger.state_dir()).unwrap();
        std::fs::write(
            ledger.state_dir().join("observe-cache.json"),
            serde_json::to_string(&cache).unwrap(),
        )
        .unwrap();
        let res_stale = take_declared_slot(&cat, &ledger, "acc1/g1", 1.0, "h1", proc).unwrap();
        assert!(
            matches!(res_stale, DeclaredTakeOutcome::Refused(ref m) if m.contains("exceeds max_age"))
        );

        // Seed fresh observation (left=50, declared reserve=10 -> spendable=40).
        let fresh_ep = now_secs();
        let fresh_cache = serde_json::json!({
            "schema_version": 2,
            "entries": {
                "acc1/g1": {
                    "observed_epoch": fresh_ep,
                    "source": "agy-usage",
                    "status": "ok",
                    "windows": [{"left": 50.0}]
                }
            }
        });
        std::fs::write(
            ledger.state_dir().join("observe-cache.json"),
            serde_json::to_string(&fresh_cache).unwrap(),
        )
        .unwrap();

        // Requesting 41 crosses reserve=10 -> Refused.
        let res_over = take_declared_slot(&cat, &ledger, "acc1/g1", 41.0, "h1", proc).unwrap();
        assert!(matches!(res_over, DeclaredTakeOutcome::Refused(_)));

        // Requesting 40 succeeds!
        let res_ok = take_declared_slot(&cat, &ledger, "acc1/g1", 40.0, "h1", proc).unwrap();
        assert!(matches!(res_ok, DeclaredTakeOutcome::Granted(_)));
    }

    #[test]
    fn run_reserves_all_pools_including_shared_and_refreshes_all() {
        // Finding 8 regression in execution path: multi-pool offer with shared pool must reserve
        // EVERY pool while running and refresh EVERY pool on completion.
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v");
        let a = dir.path().join("a");
        let p = dir.path().join("p/kinds");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();

        let slots_json = state.join("slots.json");
        let seen_slots = dir.path().join("seen_slots.json");
        let cmd = format!(
            "{}; printf '%s' '{{\"result\":\"ok\"}}'",
            sh_copy_cmd(&slots_json, &seen_slots),
        );
        std::fs::write(
            v.join("vend.toml"),
            format!(
                r#"
title = "V"
[[access]]
id = "a1"
path = "h"
output = "claude-json"
timeout_secs = 1800
argv = ["sh", "-c", {cmd:?}]
[[models]]
id = "m1"
maker = "mk"
access = ["a1"]
quota_group = "g1"
"#
            ),
        )
        .unwrap();
        std::fs::write(
            a.join("holder.toml"),
            r#"
title = "Holder"
vendor = "vend"
form = "subscription"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "shared/global"
capacity = 100.0
protected_reserve = 20.0
shared_with = ["member"]
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("member.toml"),
            r#"
title = "Member"
vendor = "vend"
form = "subscription"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "member/local"
quota_groups = ["g1"]
capacity = 100.0
protected_reserve = 10.0
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("p/order.toml"),
            "account_order = [\"holder\", \"member\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("rote.toml"),
            r#"
kind = "rote"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
[[tiers.candidates]]
account = "member"
model = "m1"
"#,
        )
        .unwrap();

        let cat = Catalog::load(&v, &a, &dir.path().join("p")).unwrap();
        let ledger = Ledger::new(state);
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let mut opts = base_opts(dir.path(), brief, dir.path().join("runs.jsonl"), "true");
        opts.harnesses = stub_cards(&cat);

        let mut refreshed: Vec<Vec<String>> = Vec::new();
        let recs = execute_with_observer(
            &cat,
            &ledger,
            &opts,
            || {
                Ok(vec![
                    fresh_obs("member/local", 80.0, None),
                    fresh_obs("shared/global", 70.0, None),
                ])
            },
            |pools| {
                refreshed.push(pools.iter().map(|s| (*s).to_owned()).collect());
                Ok(vec![
                    fresh_obs("member/local", 79.0, None),
                    fresh_obs("shared/global", 69.0, None),
                ])
            },
        )
        .unwrap();

        assert_eq!(recs.len(), 1);
        assert!(recs[0].pass);
        assert_eq!(
            recs[0].pools,
            vec!["member/local".to_string(), "shared/global".to_string()]
        );
        // While harness ran, BOTH pools were active in slots.json!
        let snapshot: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen_slots).unwrap()).unwrap();
        let active_pools: Vec<&str> = snapshot["reservations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["pool"].as_str().unwrap())
            .collect();
        assert_eq!(active_pools, vec!["member/local", "shared/global"]);
        // Both released after completion.
        assert!(ledger.list(None).unwrap().is_empty());
        // Both refreshed after completion.
        assert_eq!(
            refreshed,
            vec![vec![
                "member/local".to_string(),
                "shared/global".to_string()
            ]]
        );
    }

    #[test]
    fn declared_slot_take_refuses_when_reading_expires_while_waiting_for_lock() {
        // Finding 4 regression: reading is fresh before waiting on state.lock, expires while
        // blocked on the lock, and must be refused inside the lock at grant time.
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v");
        let a = dir.path().join("a");
        let p = dir.path().join("p/kinds");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        std::fs::write(
            v.join("vend.toml"),
            r#"
title = "V"
[[access]]
id = "a1"
path = "h"
timeout_secs = 1800
argv = ["true"]
[[models]]
id = "m1"
maker = "mk"
access = ["a1"]
quota_group = "g1"
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("acc1.toml"),
            r#"
title = "A1"
vendor = "vend"
form = "subscription"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "acc1/g1"
quota_groups = ["g1"]
capacity = 100.0
protected_reserve = 10.0
max_age_secs = 2
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("p/order.toml"),
            "account_order = [\"acc1\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("rote.toml"),
            r#"
kind = "rote"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
[[tiers.candidates]]
account = "acc1"
model = "m1"
"#,
        )
        .unwrap();

        let cat = Catalog::load(&v, &a, &dir.path().join("p")).unwrap();
        let observed_ep = now_secs().saturating_sub(1); // age=1s <= max_age=2s right now
        let fresh_cache = serde_json::json!({
            "schema_version": 2,
            "entries": {
                "acc1/g1": {
                    "observed_epoch": observed_ep,
                    "source": "agy-usage",
                    "status": "ok",
                    "windows": [{"left": 80.0}]
                }
            }
        });
        std::fs::write(
            state.join("observe-cache.json"),
            serde_json::to_string(&fresh_cache).unwrap(),
        )
        .unwrap();

        let state_lock = caio::StateLock::acquire(&state).unwrap();

        let state_clone = state.clone();
        let handle = std::thread::spawn(move || {
            let ledger = Ledger::new(state_clone);
            let proc = HolderProcess::current().unwrap();
            take_declared_slot(&cat, &ledger, "acc1/g1", 10.0, "waiter", proc).unwrap()
        });

        // Wait until reading age exceeds max_age_secs=2 while holding state.lock.
        std::thread::sleep(Duration::from_millis(2200));
        drop(state_lock);

        let outcome = handle.join().unwrap();
        assert!(
            matches!(outcome, DeclaredTakeOutcome::Refused(ref msg) if msg.contains("max_age")),
            "expected stale refusal at grant time, got {outcome:?}"
        );
    }

    #[test]
    fn run_refreshes_consumed_pools_even_when_jsonl_append_fails() {
        // Finding 7 regression: a JSONL append failure after harness execution must still refresh
        // consumed pools before returning an error.
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        // Point runs_path at an existing directory so append() fails.
        let bad_runs = dir.path().join("runs_dir_blocker");
        std::fs::create_dir_all(&bad_runs).unwrap();
        let mut opts = base_opts(dir.path(), brief, bad_runs, "true");
        opts.harnesses = stub_cards(&cat);

        let mut refresh_calls: Vec<Vec<String>> = Vec::new();
        let res = execute_with_observer(
            &cat,
            &ledger,
            &opts,
            || Ok(vec![fresh_obs("acc1/g1", 50.0, None)]),
            |pools| {
                refresh_calls.push(pools.iter().map(|s| (*s).to_owned()).collect());
                Ok(vec![fresh_obs("acc1/g1", 49.0, None)])
            },
        );
        assert!(res.is_err(), "expected append failure to propagate");
        assert_eq!(
            refresh_calls,
            vec![vec!["acc1/g1".to_string()]],
            "consumed pool must be refreshed even when runs.jsonl append fails"
        );
        assert!(ledger.list(None).unwrap().is_empty());
    }

    #[test]
    fn reservation_stays_active_until_refresh_publishes_balance() {
        // Finding H2 regression: reservations must remain active in slots.json while refresh_obs
        // is running, blocking any competing taker against the old balance until refresh completes.
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        let mut opts = base_opts(dir.path(), brief, dir.path().join("runs.jsonl"), "true");
        opts.harnesses = stub_cards(&cat);
        opts.order.units = 10.0; // left=20, reserve=10 -> spendable=10 (exactly 1 slot fits)

        let mut saw_active_during_refresh = false;
        let mut competing_refused = false;
        let recs = execute_with_observer(
            &cat,
            &ledger,
            &opts,
            || Ok(vec![fresh_obs("acc1/g1", 20.0, None)]),
            |_| {
                let active = ledger.list(Some("acc1/g1")).unwrap();
                saw_active_during_refresh = !active.is_empty();
                let competing = ledger
                    .take(&TakeRequest {
                        pool: "acc1/g1".into(),
                        units: 1.0,
                        holder: "competitor".into(),
                        capacity: 100.0,
                        protected_reserve: 10.0,
                        max_age_secs: 900,
                        unmetered: false,
                        process: HolderProcess::current().unwrap(),
                        offer_key: String::new(),
                        lanes: 0,
                        order_id: String::new(),
                        attempt: 0,
                        floors: Vec::new(),
                    })
                    .unwrap();
                competing_refused = matches!(competing, cais::TakeOutcome::Refused(_));
                Ok(vec![fresh_obs("acc1/g1", 10.0, None)])
            },
        )
        .unwrap();
        assert_eq!(recs.len(), 1);
        assert!(
            saw_active_during_refresh,
            "reservation was released before refresh_obs completed"
        );
        assert!(
            competing_refused,
            "competing taker succeeded against old balance while refresh was pending"
        );
        assert!(
            ledger.list(None).unwrap().is_empty(),
            "reservation must be released after refresh completes"
        );
    }

    #[test]
    fn eval_enforces_admission_reserve_and_reservations_per_case() {
        // Finding H1 regression: eval must observe, match, and reserve per case on the same path
        // as run — refusing protected/exhausted/unknown/already-reserved pools without ever
        // launching the harness, and stopping subsequent cases once reserve is reached.
        let dir = tempfile::tempdir().unwrap();
        let ran_marker = dir.path().join("harness_ran_count");
        let state = dir.path().join("state");
        let slots_json = state.join("slots.json");
        let seen_slots = dir.path().join("eval_seen_slots.json");
        let cmd = format!(
            "echo 1 >> {}; {}; printf '%s' '{{\"result\":\"ok\"}}'",
            ran_marker.display(),
            sh_copy_cmd(&slots_json, &seen_slots),
        );
        let cmd_json = serde_json::to_string(&vec!["sh", "-c", &cmd]).unwrap();
        let cat = test_catalog(dir.path(), &cmd_json, r#"["true"]"#, r#"["true"]"#);
        let ledger = Ledger::new(state);
        let results_path = dir.path().join("results.jsonl");
        let make_case = |id: &str| {
            Case::parse(
                id,
                dir.path(),
                "bucket = \"rote\"\nprivate = false\nprompt = \"hi\"\n[gate]\nkind = \"command\"\ncommand = \"true\"\n",
            )
            .unwrap()
        };
        let eval_opts = EvalOptions {
            account: "acc1".into(),
            model: "m1".into(),
            access: None,
            timeout_override: None,
            results_path: results_path.clone(),
            units: 1.0,
            holder: "eval-h1".into(),
            quota_timeout: Some(5),
            max_age_secs: 0,
            harnesses: stub_cards(&cat),
            launcher_dirs: std::collections::BTreeMap::new(),
            cage: None,
        };

        // 1. At protected_reserve (left=10.0, reserve=10.0) -> refused without launching harness.
        let ev_reserve = eval_cases_with_observer(
            &cat,
            &ledger,
            &[make_case("c-res")],
            &eval_opts,
            || Ok(vec![fresh_obs("acc1/g1", 10.0, None)]),
            |_| unreachable!("refresh must not run when case was refused before start"),
        )
        .unwrap();
        assert!(ev_reserve.records.is_empty());
        assert_eq!(ev_reserve.refused.len(), 1);
        assert!(
            !ran_marker.exists(),
            "harness launched despite pool being at protected_reserve"
        );

        // 2. Unknown / missing observation -> refused without launching harness.
        let ev_unknown = eval_cases_with_observer(
            &cat,
            &ledger,
            &[make_case("c-unk")],
            &eval_opts,
            || Ok(vec![]),
            |_| unreachable!("refresh must not run when observation is missing"),
        )
        .unwrap();
        assert!(ev_unknown.records.is_empty());
        assert_eq!(ev_unknown.refused.len(), 1);
        assert!(
            !ran_marker.exists(),
            "harness launched with unknown capacity"
        );

        // 3. Two cases with left=11.0 (reserve=10.0, units=1.0 -> room for 1 case only):
        //    Case 1 reserves slot, executes, refreshes to 10.0 (holding slot during refresh),
        //    releases slot; Case 2 sees 10.0 and is refused without launching harness.
        let mut saw_active_during_eval_refresh = false;
        let mut refresh_calls: Vec<Vec<String>> = Vec::new();
        let ev_two = eval_cases_with_observer(
            &cat,
            &ledger,
            &[make_case("c1"), make_case("c2")],
            &eval_opts,
            || Ok(vec![fresh_obs("acc1/g1", 11.0, None)]),
            |pools| {
                refresh_calls.push(pools.iter().map(|s| (*s).to_owned()).collect());
                saw_active_during_eval_refresh = !ledger.list(Some("acc1/g1")).unwrap().is_empty();
                Ok(vec![fresh_obs("acc1/g1", 10.0, None)])
            },
        )
        .unwrap();
        assert_eq!(ev_two.records.len(), 1);
        assert_eq!(ev_two.records[0].case, "c1");
        assert!(ev_two.records[0].pass, "{:?}", ev_two.records[0]);
        assert_eq!(ev_two.refused.len(), 1);
        assert_eq!(ev_two.refused[0].0, "c2");
        assert_eq!(
            std::fs::read_to_string(&ran_marker)
                .unwrap()
                .lines()
                .count(),
            1,
            "only case c1 may launch harness"
        );
        assert!(
            saw_active_during_eval_refresh,
            "eval reservation was released before refresh completed"
        );
        // Verify reservation was active in slots.json WHILE eval harness ran.
        let snap: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen_slots).unwrap()).unwrap();
        assert_eq!(snap["reservations"].as_array().unwrap().len(), 1);
        assert_eq!(snap["reservations"][0]["pool"], "acc1/g1");
        assert_eq!(refresh_calls, vec![vec!["acc1/g1".to_string()]]);
        assert!(ledger.list(None).unwrap().is_empty());
    }

    #[test]
    fn eval_gate_error_and_append_failure_still_refresh_before_releasing() {
        // Finding 7 & H2 regression for eval:
        // 1. When the gate errors after model execution (scratch cwd deleted by harness), eval
        //    MUST still refresh consumed pools while keeping reservations active until refresh finishes.
        // 2. When results.jsonl append fails after model execution, eval MUST still refresh.
        let dir = tempfile::tempdir().unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "rmdir \"$PWD\"; printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["sh", "-c", "printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        let case = Case::parse(
            "c-gate-err",
            dir.path(),
            "bucket = \"rote\"\nprivate = false\nprompt = \"hi\"\n[gate]\nkind = \"command\"\ncommand = \"true\"\n",
        )
        .unwrap();
        let eval_opts = EvalOptions {
            account: "acc1".into(),
            model: "m1".into(),
            access: None,
            timeout_override: None,
            results_path: dir.path().join("results.jsonl"),
            units: 1.0,
            holder: "eval-gate-err".into(),
            quota_timeout: Some(5),
            max_age_secs: 0,
            harnesses: stub_cards(&cat),
            launcher_dirs: std::collections::BTreeMap::new(),
            cage: None,
        };

        let mut gate_err_refreshed = false;
        let mut active_during_refresh = false;
        let ev = eval_cases_with_observer(
            &cat,
            &ledger,
            std::slice::from_ref(&case),
            &eval_opts,
            || Ok(vec![fresh_obs("acc1/g1", 50.0, None)]),
            |pools| {
                assert_eq!(pools, &["acc1/g1"]);
                gate_err_refreshed = true;
                active_during_refresh = !ledger.list(Some("acc1/g1")).unwrap().is_empty();
                Ok(vec![fresh_obs("acc1/g1", 49.0, None)])
            },
        )
        .unwrap();
        assert!(ev.records.is_empty());
        assert_eq!(ev.refused.len(), 1);
        assert!(
            gate_err_refreshed,
            "consumed pool must be refreshed even when eval gate errors after model execution"
        );
        assert!(
            active_during_refresh,
            "reservation must stay active during refresh after eval gate error"
        );
        assert!(ledger.list(None).unwrap().is_empty());

        // Now test eval results.jsonl append failure (results_path is a directory).
        let bad_results = dir.path().join("results_dir_blocker");
        std::fs::create_dir_all(&bad_results).unwrap();
        let mut append_opts = eval_opts;
        append_opts.model = "m2".into();
        append_opts.results_path = bad_results;
        let mut append_err_refreshed = false;
        let res = eval_cases_with_observer(
            &cat,
            &ledger,
            &[case],
            &append_opts,
            || Ok(vec![fresh_obs("acc1/g1", 50.0, None)]),
            |pools| {
                assert_eq!(pools, &["acc1/g1"]);
                append_err_refreshed = true;
                assert!(!ledger.list(Some("acc1/g1")).unwrap().is_empty());
                Ok(vec![fresh_obs("acc1/g1", 49.0, None)])
            },
        );
        assert!(res.is_err(), "expected eval append error to propagate");
        assert!(
            append_err_refreshed,
            "consumed pool must be refreshed even when eval results.jsonl append fails"
        );
        assert!(ledger.list(None).unwrap().is_empty());
    }

    #[test]
    fn panic_or_refresh_error_marks_pool_unknown_before_releasing_reservation() {
        // Finding 7 & H2 regression: when refresh fails or panics after harness start, the guard
        // MUST mark the consumed pool unknown in observe-cache.json strictly BEFORE releasing the
        // reservation in slots.json.
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );

        let seed_fresh = |state_dir: &Path| {
            let now = now_secs();
            let cache = serde_json::json!({
                "schema_version": 2,
                "entries": {
                    "acc1/g1": {
                        "observed_epoch": now,
                        "source": "agy-usage",
                        "status": "ok",
                        "windows": [{"left": 80.0}]
                    }
                }
            });
            std::fs::write(
                state_dir.join("observe-cache.json"),
                serde_json::to_string(&cache).unwrap(),
            )
            .unwrap();
        };

        // Case A: refresh_obs returns Err -> pool is marked unknown before reservation release.
        seed_fresh(&state);
        let ledger = Ledger::new(state.clone());
        let mut opts = base_opts(
            dir.path(),
            brief.clone(),
            dir.path().join("r1.jsonl"),
            "true",
        );
        opts.harnesses = stub_cards(&cat);
        let err = execute_with_observer(
            &cat,
            &ledger,
            &opts,
            || Ok(vec![fresh_obs("acc1/g1", 80.0, None)]),
            |_| anyhow::bail!("simulated refresh failure"),
        );
        assert!(err.is_err());
        let cached = caio::read_cached_pool(&state, "acc1/g1", now_secs())
            .unwrap()
            .expect("unknown marker must be written to cache");
        assert_eq!(cached.status, ObservationStatus::Error);
        assert_eq!(cached.left, None);
        assert!(ledger.list(None).unwrap().is_empty());

        // Case B: panic during refresh_obs while another thread holds state.lock -> proves
        // SlotGuard::drop executes settle_unknown under state.lock (blocking until lock is free,
        // never releasing slots.json before observe-cache.json is marked unknown).
        seed_fresh(&state);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let state_bg = state.clone();
        let dir_bg = dir.path().to_path_buf();
        let brief_bg = brief.clone();
        let worker = std::thread::spawn(move || {
            let cat_bg =
                Catalog::load(&dir_bg.join("v"), &dir_bg.join("a"), &dir_bg.join("p")).unwrap();
            let ledger_bg = Ledger::new(state_bg);
            let mut opts_bg = base_opts(&dir_bg, brief_bg, dir_bg.join("r2.jsonl"), "true");
            opts_bg.harnesses = stub_cards(&cat);
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = execute_with_observer(
                    &cat_bg,
                    &ledger_bg,
                    &opts_bg,
                    || Ok(vec![fresh_obs("acc1/g1", 80.0, None)]),
                    |_| {
                        entered_tx.send(()).unwrap();
                        locked_rx.recv().unwrap();
                        panic!("simulated panic during post-harness refresh");
                    },
                );
            }))
        });

        // Wait until worker entered refresh_obs (after taking slot & finishing harness).
        entered_rx.recv().unwrap();
        let state_lock = caio::StateLock::acquire(&state).unwrap();
        locked_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(150));

        // While state.lock is held, SlotGuard::drop cannot settle yet: slots.json MUST still hold
        // the active reservation!
        let raw_slots: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(state.join("slots.json")).unwrap())
                .unwrap();
        assert_eq!(
            raw_slots["reservations"].as_array().unwrap().len(),
            1,
            "reservation was released while state.lock was held!"
        );

        // Unlock state.lock so settle_unknown completes atomically (mark unknown, then release).
        drop(state_lock);
        let caught = worker.join().unwrap();
        assert!(caught.is_err(), "expected panic to be caught");

        let cached_after = caio::read_cached_pool(&state, "acc1/g1", now_secs())
            .unwrap()
            .expect("unknown marker must be written on panic");
        assert_eq!(cached_after.status, ObservationStatus::Error);
        assert_eq!(cached_after.left, None);
        assert!(
            ledger.list(None).unwrap().is_empty(),
            "reservation must be released after settle_unknown completes"
        );
    }

    #[test]
    fn failed_refresh_and_failed_unknown_write_keeps_reservation_and_errors_in_run_and_eval() {
        // Finding 7 & H2 regression: when observe-cache.json cannot be written during settlement
        // (whether refresh returned Err OR Ok), BOTH `cai job climb` and `cai test run` must return Err
        // (non-zero exit) AND keep the reservation in slots.json instead of releasing it!
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );

        // 1. `cai job climb`: refresh fails AND marking unknown fails (observe-cache.json becomes a dir).
        let state1 = dir.path().join("state1");
        let ledger1 = Ledger::new(state1.clone());
        let mut opts1 = base_opts(
            dir.path(),
            brief.clone(),
            dir.path().join("runs1.jsonl"),
            "true",
        );
        opts1.harnesses = stub_cards(&cat);
        let state1_cb = state1.clone();
        let res1 = execute_with_observer(
            &cat,
            &ledger1,
            &opts1,
            || Ok(vec![fresh_obs("acc1/g1", 50.0, None)]),
            |_| {
                let cp = caio::cache_path(&state1_cb);
                std::fs::remove_file(&cp).unwrap();
                std::fs::create_dir(&cp).unwrap();
                anyhow::bail!("simulated refresh failure");
            },
        );
        assert!(res1.is_err(), "expected settlement failure to return Err");
        assert_eq!(
            ledger1.list(Some("acc1/g1")).unwrap().len(),
            1,
            "reservation must STAY in slots.json when neither balance nor unknown can be written"
        );

        // 2. `cai job climb`: refresh returns Ok, but writing the refreshed balance fails!
        let state2 = dir.path().join("state2");
        let ledger2 = Ledger::new(state2.clone());
        let mut opts2 = base_opts(dir.path(), brief, dir.path().join("runs2.jsonl"), "true");
        opts2.harnesses = stub_cards(&cat);
        let state2_cb = state2.clone();
        let res2 = execute_with_observer(
            &cat,
            &ledger2,
            &opts2,
            || Ok(vec![fresh_obs("acc1/g1", 50.0, None)]),
            |_| {
                let cp = caio::cache_path(&state2_cb);
                std::fs::remove_file(&cp).unwrap();
                std::fs::create_dir(&cp).unwrap();
                Ok(vec![fresh_obs("acc1/g1", 49.0, None)])
            },
        );
        assert!(res2.is_err(), "expected cache write failure to return Err");
        assert_eq!(
            ledger2.list(Some("acc1/g1")).unwrap().len(),
            1,
            "reservation must STAY when publishing refreshed balance fails"
        );

        // 3. `cai test run`: refresh fails AND marking unknown fails -> returns Err & keeps slot!
        let state3 = dir.path().join("state3");
        let ledger3 = Ledger::new(state3.clone());
        let case = Case::parse(
            "c-fail-settle",
            dir.path(),
            "bucket = \"rote\"\nprivate = false\nprompt = \"hi\"\n[gate]\nkind = \"command\"\ncommand = \"true\"\n",
        )
        .unwrap();
        let eval_opts = EvalOptions {
            account: "acc1".into(),
            model: "m1".into(),
            access: None,
            timeout_override: None,
            results_path: dir.path().join("eval-fail.jsonl"),
            units: 1.0,
            holder: "eval-fail".into(),
            quota_timeout: Some(5),
            max_age_secs: 0,
            harnesses: stub_cards(&cat),
            launcher_dirs: std::collections::BTreeMap::new(),
            cage: None,
        };
        let state3_cb = state3.clone();
        let res3 = eval_cases_with_observer(
            &cat,
            &ledger3,
            &[case],
            &eval_opts,
            || Ok(vec![fresh_obs("acc1/g1", 50.0, None)]),
            |_| {
                let cp = caio::cache_path(&state3_cb);
                std::fs::remove_file(&cp).unwrap();
                std::fs::create_dir(&cp).unwrap();
                anyhow::bail!("simulated eval refresh failure");
            },
        );
        assert!(res3.is_err(), "expected eval settlement error to propagate");
        assert_eq!(
            ledger3.list(Some("acc1/g1")).unwrap().len(),
            1,
            "eval reservation must STAY when neither refreshed balance nor unknown can be written"
        );
    }

    #[test]
    fn paused_second_declared_taker_cannot_breach_reserve_after_settlement() {
        // Finding H3 regression at the `cai` admission layer:
        // Pool `acc1/g1` has 26 units left and protected_reserve = 25.
        // Two takers want 1 unit each; Taker 2 pauses between reading the initial balance (26)
        // and calling `take_declared_slot` (acquiring `state.lock`) while Taker 1 takes 1 unit
        // and settles `acc1/g1` to 25. Exactly one grant must succeed.
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v");
        let a = dir.path().join("a");
        let p = dir.path().join("p/kinds");
        let state = dir.path().join("state");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();

        std::fs::write(
            v.join("vend.toml"),
            r#"
title = "V"
[[access]]
id = "a1"
path = "h"
timeout_secs = 1800
argv = ["true"]
[[models]]
id = "m1"
maker = "mk"
access = ["a1"]
quota_group = "g1"
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("acc1.toml"),
            r#"
title = "A1"
vendor = "vend"
form = "subscription"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "acc1/g1"
quota_groups = ["g1"]
capacity = 100.0
protected_reserve = 25.0
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("p/order.toml"),
            "account_order = [\"acc1\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("rote.toml"),
            r#"
kind = "rote"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
[[tiers.candidates]]
account = "acc1"
model = "m1"
"#,
        )
        .unwrap();

        let cat = Catalog::load(&v, &a, &dir.path().join("p")).unwrap();
        let ledger = Ledger::new(state.clone());
        ledger
            .publish_observations(&[fresh_obs("acc1/g1", 26.0, None)])
            .unwrap();

        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();

        let cat_t2 = cat.clone();
        let state_t2 = state.clone();
        let t2 = std::thread::spawn(move || {
            let pre = caio::read_cached_pool(&state_t2, "acc1/g1", now_secs())
                .unwrap()
                .unwrap();
            assert_eq!(pre.left, Some(26.0));
            read_tx.send(()).unwrap();
            resume_rx.recv().unwrap();

            let ledger2 = Ledger::new(state_t2);
            let proc = HolderProcess::current().unwrap();
            take_declared_slot(&cat_t2, &ledger2, "acc1/g1", 1.0, "taker-2", proc).unwrap()
        });

        read_rx.recv().unwrap();

        let proc = HolderProcess::current().unwrap();
        let t1_out = take_declared_slot(&cat, &ledger, "acc1/g1", 1.0, "taker-1", proc).unwrap();
        let DeclaredTakeOutcome::Granted(res1) = t1_out else {
            panic!("expected Taker 1 to be granted, got {t1_out:?}");
        };
        ledger
            .settle_observations(
                &[fresh_obs("acc1/g1", 25.0, None)],
                &["acc1/g1"],
                &[res1.id],
            )
            .unwrap();

        resume_tx.send(()).unwrap();
        let t2_out = t2.join().unwrap();
        assert!(
            matches!(t2_out, DeclaredTakeOutcome::Refused(_)),
            "expected paused Taker 2 to be refused against settled 25.0 balance, got {t2_out:?}"
        );
    }

    #[test]
    fn hang_times_out_and_steps_up_with_journal_fields() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "sleep 5"]"#,
            r#"["sh", "-c", "touch ok; printf '%s' '{\"result\":\"done\",\"usage\":{\"input_tokens\":7,\"output_tokens\":2}}'"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        let runs = dir.path().join("runs.jsonl");
        let mut opts = base_opts(dir.path(), brief, runs.clone(), "test -f ok");
        opts.harnesses = stub_cards(&cat);
        opts.timeout_override = Some(1);
        opts.order_id = "o-hang".into();
        let recs = execute_with_observer(
            &cat,
            &ledger,
            &opts,
            || Ok(vec![fresh_obs("acc1/g1", 50.0, None)]),
            |_| Ok(vec![fresh_obs("acc1/g1", 49.0, None)]),
        )
        .unwrap();
        assert_eq!(recs.len(), 2, "{recs:?}");
        assert_eq!(recs[0].error, Some(ErrorInfo::new(ErrorKind::TimedOut)));
        assert!(recs[0].cost.is_none() && !recs[0].winner);
        assert_eq!(recs[0].order_id, "o-hang");
        assert!(recs[1].pass && recs[1].winner && recs[1].cost.is_none());
        let raw = std::fs::read_to_string(&runs).unwrap();
        let rows: Vec<serde_json::Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // Two attempts: each leaves an in-flight intent line before spawn plus its
        // completed line. `cai result report` collapses intents with completions (tested in cai-u);
        // here assert intents exist and completions carry the gate result.
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert_eq!(rows[0]["inflight"], true);
        assert_eq!(rows[2]["inflight"], true);
        assert_eq!(rows[3]["gate"], "pass");
        assert_eq!(rows[1]["error"]["kind"], "timed_out");
    }

    #[test]
    fn wait_order_polls_until_pool_refills_then_runs() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "touch ok; printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        let mut opts = base_opts(
            dir.path(),
            brief,
            dir.path().join("runs.jsonl"),
            "test -f ok",
        );
        opts.harnesses = stub_cards(&cat);
        opts.order.order_type = OrderType::ThisTierWait;
        opts.order.tier = Some("fast".into());
        opts.wait_max_secs = 20;
        let mut polls = 0usize;
        let recs = execute_with_observer(
            &cat,
            &ledger,
            &opts,
            || {
                Ok(vec![
                    fresh_obs("acc1/g1", 0.0, Some("2099-01-01T00:00:00Z")),
                    fresh_obs("acc1/g2", 0.0, None),
                ])
            },
            |_| {
                polls += 1;
                if polls < 2 {
                    Ok(vec![
                        fresh_obs("acc1/g1", 0.0, Some("2099-01-01T00:00:00Z")),
                        fresh_obs("acc1/g2", 0.0, None),
                    ])
                } else {
                    Ok(vec![
                        fresh_obs("acc1/g1", 50.0, None),
                        fresh_obs("acc1/g2", 50.0, None),
                    ])
                }
            },
        )
        .unwrap();
        assert_eq!(recs.len(), 1);
        assert!(recs[0].pass, "{recs:?}");
        assert!(dir.path().join("ok").exists());
    }
    fn refilled() -> Result<Vec<PoolObservation>> {
        Ok(vec![
            fresh_obs("acc1/g1", 50.0, None),
            fresh_obs("acc1/g2", 50.0, None),
        ])
    }

    #[test]
    fn exhaustion_is_written_before_the_slot_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "printf '%s' '{\"error\":{\"code\":429}}'; exit 1"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );
        let state = dir.path().join("state");
        let ledger = Ledger::new(state.clone());
        let mut opts = base_opts(dir.path(), brief, dir.path().join("runs.jsonl"), "true");
        opts.harnesses = stub_cards(&cat);
        let mut seen = Vec::new();
        let _ = execute_with_observer(&cat, &ledger, &opts, refilled, |_| {
            // The slot is still held while the balance is read again.
            let cache = std::fs::read_to_string(state.join("observe-cache.json")).unwrap();
            seen.push(cache.contains("acc1/m1/a1"));
            refilled()
        });
        assert_eq!(seen.first(), Some(&true), "{seen:?}");
    }

    #[test]
    fn caller_gets_the_retry_hints_and_never_a_past_reset() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "echo '429 rate limit; Retry-After: 120; reset 2001-01-01T00:00:00Z' >&2; exit 1"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        let mut opts = base_opts(dir.path(), brief, dir.path().join("runs.jsonl"), "true");
        opts.harnesses = stub_cards(&cat);
        let mut backend = CallbackBackend::new(&ledger, refilled, |_: &[&str]| refilled());
        let mut outcomes = Vec::new();
        let _ = execute_with_backend(
            &cat,
            &ledger,
            &opts,
            &mut backend,
            Some(&mut outcomes),
            None,
        );
        assert_eq!(outcomes[0].retry_after_secs, Some(120));
        assert_eq!(outcomes[0].reset_at_epoch, None);
    }

    #[test]
    fn a_reset_time_does_not_cut_a_deadline_short() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        let mut opts = base_opts(dir.path(), brief, dir.path().join("runs.jsonl"), "true");
        opts.harnesses = stub_cards(&cat);
        opts.order.order_type = OrderType::ThisTierWait;
        opts.order.deadline = Some(caio::time::format_rfc3339(now_secs() + 30));
        opts.wait_max_secs = 0;
        let reset = caio::time::format_rfc3339(now_secs() + 2);
        let empty = || {
            Ok(vec![
                fresh_obs("acc1/g1", 0.0, Some(&reset)),
                fresh_obs("acc1/g2", 0.0, None),
            ])
        };
        // The pool refills only at the second poll, after the announced reset.
        let mut polls = 0;
        let recs = execute_with_observer(&cat, &ledger, &opts, empty, |used| {
            if used.is_empty() {
                polls += 1;
                if polls < 2 {
                    return empty();
                }
            }
            refilled()
        })
        .unwrap();
        assert!(recs[0].pass, "{recs:?}");
    }

    #[test]
    fn a_poll_does_not_reuse_a_reading_older_than_one_poll() {
        let dir = tempfile::tempdir().unwrap();
        let cat = test_catalog(dir.path(), r#"["true"]"#, r#"["true"]"#, r#"["true"]"#);
        let ledger = Ledger::new(dir.path().join("state"));
        let mut targets = cat.pool_targets();
        targets.truncate(1);
        targets[0].observer = caio::ObserverConfig {
            kind: caio::ObserverKind::AgyUsage,
            provider: None,
            group: Some("G".into()),
            argv: vec![
                "printf".into(),
                "%b".into(),
                "G\tWindow\t50%\t2099-01-01T00:00:00Z\n".into(),
            ],
            timeout_secs: 25,
        };
        let mut old = fresh_obs(&targets[0].pool, 0.0, None);
        old.observed_at = caio::time::format_rfc3339(now_secs() - 1);
        ledger.publish_observations(&[old]).unwrap();
        let mut backend = LiveBackend {
            ledger: &ledger,
            targets,
            max_age_secs: 900,
            quota_timeout: Some(5),
            repo_root: None,
            read: HashMap::new(),
        };
        let pool = [backend.targets[0].pool.clone()];
        assert_eq!(backend.readings(&pool).unwrap()[0].left, Some(0.0));
        backend.look_again().unwrap();
        assert_eq!(backend.readings(&pool).unwrap()[0].left, Some(50.0));
    }

    #[test]
    fn large_wait_timeout_does_not_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("state"));
        let mut opts = base_opts(dir.path(), brief, dir.path().join("runs.jsonl"), "true");
        opts.harnesses = stub_cards(&cat);
        opts.order.order_type = OrderType::ThisTierWait;
        opts.order.deadline = Some(caio::time::format_rfc3339(now_secs() + 10));
        opts.wait_max_secs = u64::MAX;

        // Wait arm: wait_started + u64::MAX must saturate, not panic or wrap into the past.
        let empty = || {
            Ok(vec![
                fresh_obs("acc1/g1", 0.0, None),
                fresh_obs("acc1/g2", 0.0, None),
            ])
        };
        let recs = execute_with_observer(&cat, &ledger, &opts, empty, |_| refilled()).unwrap();
        assert!(recs[0].pass, "{recs:?}");

        // SlotRefused arm: disk cache stays at 0.0 so acquire refuses, deadline reached -> NoOffer.
        ledger
            .publish_observations(&[fresh_obs("acc1/g1", 0.0, None)])
            .unwrap();
        opts.order.deadline = Some(caio::time::format_rfc3339(now_secs()));
        struct StaleCacheBackend;
        impl RunBackend for StaleCacheBackend {
            fn readings(&mut self, _pools: &[String]) -> Result<Vec<PoolObservation>> {
                refilled()
            }
            fn look_again(&mut self) -> Result<()> {
                Ok(())
            }
            fn settle(&mut self, _guard: SlotGuard<'_>) -> Result<()> {
                Ok(())
            }
        }
        let mut backend = StaleCacheBackend;
        let err = execute_with_backend(&cat, &ledger, &opts, &mut backend, None, None).unwrap_err();
        assert!(err.is::<NoOffer>(), "expected NoOffer, got {err:#}");
    }
}

#[cfg(test)]
mod repro_step2b_tests {
    use super::*;
    use cai_m::{AccessPath, Offer};

    fn stub_offer(model: &str, maker: &str) -> Offer {
        Offer {
            model: model.into(),
            label: model.into(),
            vendor: "v".into(),
            account: "acc".into(),
            access_id: "a1".into(),
            access_path: AccessPath::H,
            maker: maker.into(),
            possible_makers: vec![],
            routed_maker: false,
            form: cai_m::BillingForm::Subscription,
            price_label: "subscription".into(),
            price_input_per_mtok: None,
            price_output_per_mtok: None,
            zones: vec![Zone::Public],
            quota_pools: vec!["acc/p".into()],
            tools: true,
            context_tokens: None,
            runnable: true,
            output: "text".into(),
            timeout_secs: 60,
            brief_via: BriefVia::Stdin,
            argv: vec!["true".into()],
            harness: "agy".into(),
            lanes: 1,
            review_only: false,
            retry_after_secs: 300,
            floors: vec![],
            kind: None,
            tier: None,
            status: None,
        }
    }

    #[test]
    fn defect2_unmatched_offer_must_not_fall_back_to_first_launch() {
        let cards = caih::embedded_cards().unwrap();
        let card = cards.iter().find(|c| c.harness == "agy").unwrap();
        let offer = stub_offer("claude-model-without-a-launch", "anthropic");
        let launch = pick_launch(card, &offer);
        assert!(
            launch.is_none(),
            "unmatched offer must refuse, got launch {:?}; a reviewer order would run the wrong maker",
            launch.map(|l| l.id.as_str())
        );
    }

    #[test]
    fn the_launch_named_by_the_access_wins_over_another_pinned_one() {
        let cards = caih::embedded_cards().unwrap();
        let mut card = cards.iter().find(|c| c.harness == "agy").unwrap().clone();
        let launch = |id: &str, model: &str| {
            let mut l = card.launches[0].clone();
            l.id = id.into();
            l.argv = vec!["tool".into(), "--model".into(), model.into()];
            l
        };
        card.launches = vec![launch("other", "m1"), launch("named", "{model}")];
        let mut offer = stub_offer("m1", "google");
        offer.access_id = "named".into();
        assert_eq!(pick_launch(&card, &offer).unwrap().id, "named");
        // Without a launch of that name, the pinned one is still found.
        offer.access_id = "absent".into();
        assert_eq!(pick_launch(&card, &offer).unwrap().id, "other");
    }

    #[test]
    fn defect4_modelscope_free_never_routes_to_longcat_provider() {
        // Review-2 Defect 4: `example-free-b` (`maker = "deepseek"`, `access_id = "claude-free-modelscope"`)
        // must pick `claude-free-modelscope` (`--provider modelscope`), NEVER `claude-free-longcat`.
        let cards = caih::embedded_cards().unwrap();
        let card = cards.iter().find(|c| c.harness == "claude-free").unwrap();
        let mut offer = stub_offer("deepseek-ai/DeepSeek-V4.1-Flash-1017", "deepseek");
        offer.account = "example-free-b".into();
        offer.vendor = "modelscope".into();
        offer.harness = "claude-free".into();
        offer.access_id = "claude-free-modelscope".into();

        let launch = pick_launch(card, &offer).expect("example-free-b must match its launch");
        assert_eq!(
            launch.id, "claude-free-modelscope",
            "example-free-b routed to wrong launch: {:?}",
            launch.argv
        );
        assert!(
            launch.argv.iter().any(|a| a == "modelscope")
                && !launch.argv.iter().any(|a| a == "longcat"),
            "example-free-b must invoke --provider modelscope, not longcat: {:?}",
            launch.argv
        );
    }

    #[test]
    fn ruling1_reviewer_order_never_falls_back_across_all_cards() {
        // Lead Ruling 1 (data-driven across EVERY embedded card, not one named card):
        // A reviewer order (`--not-maker`) NEVER falls back: an offer whose card declares no
        // maker, disagrees with the offer's maker, matches `--not-maker`, or has no launch for
        // the matched model is unusable for it, for EVERY embedded card.
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cards = caih::embedded_cards().unwrap();
        assert!(
            cards.len() >= 8,
            "expected all embedded cards, got {}",
            cards.len()
        );

        // 1. Walk EVERY card and EVERY launch in the embedded cards:
        for card in &cards {
            // (a) Unmatched model + unmatched access_id with an unrelated maker MUST be refused
            // for every card under `--not-maker` (no fallback to launches.first() or wrong maker).
            let mut unmatched = stub_offer("unmatched-model-xyz", "foreign-maker");
            unmatched.harness = card.harness.clone();
            unmatched.access_id = "unmatched-access-xyz".into();
            assert!(
                pick_launch_for_order(card, &unmatched, &["excluded-maker"]).is_none(),
                "card {} fell back on unmatched model/access for reviewer order",
                card.harness
            );

            // (b) Stripping declared maker from the card and all its launches makes EVERY launch
            // on EVERY card unusable for `--not-maker`.
            let mut no_maker_card = card.clone();
            no_maker_card.maker = None;
            for l in &mut no_maker_card.launches {
                l.maker = None;
            }
            for launch in &card.launches {
                let sample_model = launch
                    .argv
                    .iter()
                    .find_map(|a| {
                        if a.contains("{model}") {
                            None
                        } else if let Some((_, tail)) = a.rsplit_once('/') {
                            if tail.contains('-') {
                                Some(tail.to_owned())
                            } else {
                                None
                            }
                        } else if a.starts_with("gemini-")
                            || a.starts_with("claude-")
                            || a.starts_with("deepseek-")
                            || a.starts_with("muse-")
                        {
                            Some(a.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| "test-model".into());

                let mut offer = stub_offer(&sample_model, "any-maker");
                offer.harness = card.harness.clone();
                offer.access_id = launch.id.clone();

                // Stripped card (no declared maker): MUST be unusable for `--not-maker`.
                assert!(
                    pick_launch_for_order(&no_maker_card, &offer, &["excluded"]).is_none(),
                    "card {} launch {} without declared maker must be unusable for --not-maker",
                    card.harness,
                    launch.id
                );

                // Real card:
                match card.effective_maker(launch) {
                    None => {
                        // Card/launch declares no maker (e.g. routed pool or generic passthrough):
                        // MUST be unusable for ANY `--not-maker` reviewer order.
                        assert!(
                            pick_launch_for_order(card, &offer, &["excluded"]).is_none(),
                            "card {} launch {} declares no maker so it must be unusable for --not-maker",
                            card.harness,
                            launch.id
                        );
                    }
                    Some(declared_maker) => {
                        offer.maker = declared_maker.to_owned();
                        // Same maker as `--not-maker`: MUST be refused.
                        assert!(
                            pick_launch_for_order(card, &offer, &[declared_maker]).is_none(),
                            "card {} launch {} matched excluded maker {}",
                            card.harness,
                            launch.id,
                            declared_maker
                        );
                        // Different `--not-maker`, matching offer.maker: MUST pick THIS exact launch.
                        let picked = pick_launch_for_order(card, &offer, &["other-maker"])
                            .unwrap_or_else(|| {
                                panic!(
                                    "card {} launch {} (maker={declared_maker}) should match offer {sample_model}",
                                    card.harness, launch.id
                                )
                            });
                        assert_eq!(
                            picked.id, launch.id,
                            "card {} picked wrong launch {} instead of {}",
                            card.harness, picked.id, launch.id
                        );
                        // Offer claiming a DIFFERENT maker than launch declares: MUST be refused.
                        offer.maker = "mismatched-maker".into();
                        assert!(
                            pick_launch_for_order(card, &offer, &["other-maker"]).is_none(),
                            "card {} launch {} accepted mismatched offer maker",
                            card.harness,
                            launch.id
                        );
                    }
                }
            }
        }

        // 2. Walk EVERY derived offer in the real repo catalog (`v/`, `a/`, `p/`):
        let cat = Catalog::load(&root.join("v"), &root.join("a"), &root.join("p")).unwrap();
        for offer in cat.derive_offers() {
            let Some(card) = cards.iter().find(|c| c.harness == offer.harness) else {
                continue;
            };
            // Excluding the offer's own maker MUST ALWAYS refuse.
            assert!(
                pick_launch_for_order(card, &offer, &[&offer.maker]).is_none(),
                "offer {}/{}/{} bypassed --not-maker {}",
                offer.account,
                offer.model,
                offer.access_id,
                offer.maker
            );
            // Excluding a non-matching maker: whenever usable, the card's declared maker MUST
            // exist, agree with `offer.maker`, and never be routed.
            if let Some(launch) = pick_launch_for_order(card, &offer, &["nonexistent-maker"]) {
                assert!(
                    !offer.routed_maker,
                    "routed offer {}/{} must never be usable for --not-maker",
                    offer.account, offer.model
                );
                let declared = card.effective_maker(launch).unwrap_or_else(|| {
                    panic!(
                        "usable reviewer launch {} on {} had no declared maker",
                        launch.id, card.harness
                    )
                });
                assert!(
                    declared.eq_ignore_ascii_case(&offer.maker),
                    "offer {}/{} (maker={}) matched launch {} with maker={declared}",
                    offer.account,
                    offer.model,
                    offer.maker,
                    launch.id
                );
            }
        }

        // 3. Exact model token check (no substring collision):
        let agy = cards.iter().find(|c| c.harness == "agy").unwrap();
        let mut prefix_offer = stub_offer("gemini-pro", "google");
        prefix_offer.harness = "agy".into();
        prefix_offer.access_id = "agy-cli".into();
        assert!(
            pick_launch(agy, &prefix_offer).is_none(),
            "gemini-pro must not substring-match gemini-pro-orchestrator"
        );
        prefix_offer.model = "gemini-pro-orchestrator".into();
        assert_eq!(
            pick_launch(agy, &prefix_offer).map(|l| l.id.as_str()),
            Some("agy-carbon-team"),
            "gemini-pro-orchestrator must not substring-match gemini-pro-orchestrator-neon"
        );
    }
}

#[cfg(test)]
mod remote_transport_tests {
    use super::*;

    fn stub_transport() -> caih::RemoteTransport {
        caih::RemoteTransport {
            host: "stub-host".into(),
            remote_workdir: "/tmp/cai-review/{order_id}".into(),
            prepare_argv: vec![
                "ssh".into(),
                "{host}".into(),
                "mkdir -p {remote_workdir}".into(),
            ],
            bundle_argv: vec![
                "git".into(),
                "-C".into(),
                "{workdir}".into(),
                "bundle".into(),
                "create".into(),
                "{bundle_file}".into(),
                "HEAD".into(),
            ],
            copy_argv: vec![
                "scp".into(),
                "{bundle_file}".into(),
                "{host}:{remote_workdir}/snapshot.bundle".into(),
            ],
            unpack_argv: vec![
                "ssh".into(),
                "{host}".into(),
                "git clone {remote_workdir}/snapshot.bundle {remote_workdir}/repo".into(),
            ],
            fetch_argv: vec![
                "scp".into(),
                "{host}:{remote_workdir}/repo/verdict.json".into(),
                "{workdir}/verdict.json".into(),
            ],
            cleanup_argv: vec![
                "ssh".into(),
                "{host}".into(),
                "rm -rf {remote_workdir}".into(),
            ],
        }
    }

    #[test]
    fn remote_transport_expands_as_data_with_stub_values() {
        let t = stub_transport();
        let expanded =
            expand_remote_argv(&t.bundle_argv, &t, "/srv/work", "o-42", "/tmp/snap.bundle");
        assert_eq!(expanded[2], "/srv/work");
        assert_eq!(expanded[5], "/tmp/snap.bundle");
        let unpack =
            expand_remote_argv(&t.unpack_argv, &t, "/srv/work", "o-42", "/tmp/snap.bundle");
        assert_eq!(unpack[1], "stub-host");
        assert!(
            unpack[2].contains("/tmp/cai-review/o-42/repo"),
            "{unpack:?}"
        );
        let cleanup =
            expand_remote_argv(&t.cleanup_argv, &t, "/srv/work", "o-42", "/tmp/snap.bundle");
        assert!(
            cleanup[2].contains("rm -rf /tmp/cai-review/o-42"),
            "{cleanup:?}"
        );
    }
}
