//! How an order (`cai job`, `cai job climb`) and a test case (`cai test run`) get a slot, run and end.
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
//! - A quota is read for a candidate whose turn has come, never for all of them beforehand, and
//!   never after a run: one plan's own command takes up to 23 seconds, longer than many an answer.
//! - Once a harness was started, its slots end with it, and their units stay off the plan until it
//!   is asked again (`cais`). If that cannot be written, the command exits non-zero and the slots
//!   stay. Where nothing ran, nothing was drawn: the slots are given back.
//! - A gate runs what the harness wrote, so with a cage it runs in the cage as well.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use cai_m::{
    BriefVia, Catalog, Decision, Hurdle, KindProfile, Offer, Order, OrderType, PriceLimit, Site,
    SkippedOffer, Zone, about, match_first, match_target, offer_key_of,
};
use caib::case::Case;
use caib::eval::{self, Record as EvalRecord, write_brief_file};
use caib::gate::{self, GateRunner, RunCompletion, RunOutcome, RunSpec};
use caib::model::{BriefVia as OfferBriefVia, OfferView, ParsedView};
use caih::error::{ErrorInfo, ErrorKind, classify_outcome};
use caih::harness;
use caih::proc::{self, HarnessOutcome, Spec};
use caih::{BriefViaCard, CardLaunch, HarnessCard};
use caio::{PoolObservation, PoolTarget};
use cais::{DeclaredPool, HolderProcess, Ledger, TakeManyOutcome, TakeRequest};
use caiu::{RunRecord, Step, append};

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
        zones: offer.zones.clone(),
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
    /// See [`step_of`].
    pub(crate) step: Option<Step>,
    pub(crate) offer: String,
    pub(crate) harness: String,
    pub(crate) maker: &'a str,
    pub(crate) zone: Zone,
    pub(crate) named_model: bool,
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

/// The journal's word for the `step` of an order. Work that makes something has none, as always:
/// with one, a run without a gate would no longer count as judged. What a quality gate asks must
/// be told from it, because its use is watched.
pub(crate) fn step_of(word: &str) -> Option<Step> {
    match word {
        "review" => Some(Step::Review),
        "plan" => Some(Step::Other),
        _ => None,
    }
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
        step: input.step,
        reviews: String::new(),
        offer: input.offer,
        harness: input.harness,
        maker: input.maker.to_owned(),
        zone: input.zone.as_str().to_owned(),
        named: input.named_model,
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
    /// The order names its model, and the catalogue was cut down to it ([`only_model`]).
    pub named_model: bool,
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
    /// What the order is for, where that is not making something: kept in the journal.
    pub step: Option<Step>,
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
        say(self.progress, line);
    }
}

/// A line on standard error for whoever ordered, if somebody listens.
fn say(who: Option<&str>, line: &str) {
    if let Some(who) = who {
        eprintln!("{who}: {line}");
    }
}

/// Outcome of a declared-pool `cai quota take` operation.
pub use cais::DeclaredTakeOutcome;

/// Reserve `units` on a declared pool using ONLY what the file of its account declares. Everything
/// (reading the newest cached balance, checking its age, taking off what is held and what ended
/// since, checking `protected_reserve`, and granting) runs under `state.lock`.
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
        .with_context(|| format!("unknown pool {pool:?}: no account declares it"))?;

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

/// The slots of an admitted launch. Dropped without a word (an error on the way, a panic), they end
/// like those of a run: something may have been drawn on them.
struct SlotGuard<'a> {
    ledger: &'a Ledger,
    ids: Vec<String>,
}

impl SlotGuard<'_> {
    /// What ran on them has ended. `limit_reached`: the provider said that nothing is left.
    /// Where that cannot be written the slots stay, and dropping the guard would only fail again.
    fn end(mut self, limit_reached: bool) -> Result<()> {
        self.ledger
            .end(&std::mem::take(&mut self.ids), limit_reached)
    }

    /// Nothing was started on them, so nothing was drawn.
    fn give_back(mut self) -> Result<()> {
        self.ledger.give_back(&std::mem::take(&mut self.ids))
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        if !self.ids.is_empty() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = self.ledger.end(&self.ids, false);
            }));
        }
    }
}

/// Returned when `cai job climb` or `cai test run` was interrupted by `SIGINT` or `SIGTERM` after
/// forwarding the signal to the harness's process group, waiting for it, and ending its slots.
#[derive(Debug, Clone, Copy)]
pub struct InterruptedError {
    pub signal: i32,
}

impl fmt::Display for InterruptedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "interrupted by signal {}", self.signal)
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

/// Returned when an order ends before any harness started: nobody took it, or the time it may
/// wait ran out.
#[derive(Debug, Clone)]
pub struct NoOffer {
    /// What it comes to and what helps, in whole sentences.
    pub said: String,
    /// What speaks against each offer.
    pub offers: Vec<String>,
    /// What stands in the way where that passes by itself, so that the same order may be taken
    /// later; of several, what passes first. `None`: nobody here can do it.
    pub later: Option<Hurdle>,
    /// When to give the order again, where that is known.
    pub retry_at: Option<String>,
}

/// The sentences, and below them a line for each offer.
impl fmt::Display for NoOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.said)?;
        self.offers
            .iter()
            .try_for_each(|line| write!(f, "\n  {line}"))
    }
}

/// How soon it is worth giving an order again when a model was busy or a plan could not be read.
const AGAIN_SECS: u64 = 60;

/// What is said when nobody takes an order: whether it is about now or about the order itself, and
/// what helps. "No offer" alone sounds as if nobody could do it, also where we only failed to look.
fn nobody(
    kind: &str,
    skipped: &[SkippedOffer],
    free_again_at: Option<String>,
    not_started: &[String],
    now: u64,
) -> NoOffer {
    let mut skipped: Vec<SkippedOffer> =
        skipped.iter().filter(|o| !was_tried(o)).cloned().collect();
    // First what it takes to be taken after all.
    skipped.sort_by_key(|offer| !offer.hurdle.passes());
    let later = waits_for(&skipped);
    let said = match later {
        Some(Hurdle::UsedUp) => {
            let when = match free_again_at.as_deref() {
                Some(at) => format!("after {}", at_and_in(at, now)),
                None => "later; `cai quota` shows what is left".to_owned(),
            };
            format!("not now: the plan for it is used up. Order it again {when}.")
        }
        Some(Hurdle::Unread) => "not now: what is left of the plan could not be read, so nobody \
                                 was asked. Order it again in a minute."
            .to_owned(),
        Some(_) => "not now: who could do it is busy. Order it again in a minute.".to_owned(),
        None if skipped.is_empty() && not_started.is_empty() => {
            format!("nobody is named for {kind} in the settings.")
        }
        None => format!(
            "nobody here can take this order. `cai offers --kind {kind}` shows who does such work."
        ),
    };
    let mut offers = by_reason(&skipped);
    offers.extend(
        not_started
            .iter()
            .map(|line| format!("did not start: {line}")),
    );
    NoOffer {
        said,
        offers,
        later,
        retry_at: match later {
            Some(Hurdle::UsedUp) => free_again_at,
            Some(_) => Some(caio::time::format_rfc3339(now + AGAIN_SECS)),
            None => None,
        },
    }
}

/// The offers a waiting order waits for, and what stands in the way of each.
fn waiting_for(skipped: &[SkippedOffer]) -> Vec<(String, Hurdle)> {
    let passing = skipped.iter().filter(|o| o.hurdle.passes());
    let mut offers: Vec<(String, Hurdle)> = passing
        .map(|o| (format!("{}/{}", o.account, o.model), o.hurdle))
        .collect();
    offers.sort();
    offers.dedup();
    offers
}

/// What a waiting order says of itself: what it waits for, until when, and that nobody has to do
/// anything.
fn waiting(
    skipped: &[SkippedOffer],
    free_again_at: Option<&str>,
    end: Option<u64>,
    now: u64,
) -> String {
    let mut line = match (waits_for(skipped), free_again_at) {
        (Some(Hurdle::UsedUp), Some(at)) => {
            format!(
                "waiting for the plan to fill up, after {}",
                at_and_in(at, now)
            )
        }
        (Some(Hurdle::UsedUp), None) => {
            "waiting for the plan to fill up; it does not say when".to_owned()
        }
        _ => "waiting until who can do it is free".to_owned(),
    };
    line.push_str(". It goes ahead by itself");
    if let Some(end) = end {
        let end = caio::time::format_rfc3339(end);
        line.push_str(&format!(", or gives up at {}", at_and_in(&end, now)));
    }
    line.push('.');
    let passing: Vec<SkippedOffer> = skipped
        .iter()
        .filter(|o| o.hurdle.passes())
        .cloned()
        .collect();
    for reason in by_reason(&passing) {
        line.push_str(&format!("\n  {reason}"));
    }
    line
}

/// What an order would have to wait for: of all that passes by itself, what passes first.
fn waits_for(skipped: &[SkippedOffer]) -> Option<Hurdle> {
    let passing = skipped.iter().map(|o| o.hurdle).filter(|h| h.passes());
    passing.min()
}

/// `2027-01-03T15:00:00Z, in 3 days`: the time for a program or a calendar, and what it means.
fn at_and_in(at: &str, now: u64) -> String {
    match caio::time::parse_rfc3339(at).and_then(|epoch| epoch.checked_sub(now)) {
        Some(secs) => format!("{at}, in {}", about(secs)),
        None => at.to_owned(),
    }
}

impl std::error::Error for NoOffer {}

/// What `cai job` adds to the attempts: a working folder of its own for each, and a look at
/// what an attempt that ran has left behind.
pub trait AttemptHooks {
    /// The folder the attempt at `offer` runs in, with its `brief.md`: what a model has to be
    /// told depends on whether it has tools.
    fn folder(&mut self, offer: &Offer) -> Result<PathBuf>;
    /// May turn an attempt that ran into a failed one, or an empty answer into a pass.
    /// Where it turned one down: why, in words of our own.
    fn judge(&mut self, record: &mut RunRecord, answer: &mut Option<String>) -> Option<String>;
    /// Whether what was turned down so far shows that the order cannot be met by anybody.
    fn hopeless(&self) -> bool;
}

/// Single entry point in the workspace for starting a model harness. Requires an admitted
/// `SlotGuard` whose reservations record the harness's process group and end after it.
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

fn end_interrupted(guard: SlotGuard<'_>, signal: i32) -> anyhow::Error {
    let interrupted = anyhow::Error::new(InterruptedError { signal });
    match guard.end(false) {
        Ok(()) => interrupted,
        Err(e) => interrupted.context(format!(
            "interrupted by signal {signal}, and its slots could not be freed: {e:#}"
        )),
    }
}

/// Sleep between two looks of an order that waits for a model to be free: our own ledger tells,
/// which costs next to nothing.
const POLL_SECS: u64 = 5;

/// The same for an order that waits for a plan to fill up. Each look asks the plan's own program,
/// seconds of work for the machine, and a plan fills up after hours.
const PLAN_POLL_SECS: u64 = 60;

/// How long a plan is asked in silence. Most answer within seconds; on a machine under load it
/// takes minutes, and whoever ordered would believe that nothing happens.
const SILENT_SECS: u64 = 10;

/// Do `work`, and `late` as well if it is not done after so many seconds.
fn with_word<T>(secs: u64, late: impl FnOnce() + Send, work: impl FnOnce() -> T) -> T {
    let (done, end) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            // The other end is dropped, never written to: that ends the wait at once.
            if end.recv_timeout(Duration::from_secs(secs)) == Err(RecvTimeoutError::Timeout) {
                late();
            }
        });
        let result = work();
        drop(done);
        result
    })
}

/// How old the last reading of a plan may be for an order, in seconds, as long as what ended since
/// cannot have used up much of what was free (`cais` keeps count). Asking takes 3 seconds
/// (`claude-go usage`) to 23 (`agy usage`), longer than many an answer.
pub const READING_SECS: u64 = 300;

/// Tells what is left of these pools, and asks the plans whose last reading is older than so many
/// seconds or no longer serves.
type Look<'a> = Box<dyn FnMut(&[PoolTarget], u64) -> Result<Vec<PoolObservation>> + 'a>;

/// What a run knows about what is left of the plans, and how it finds out more.
struct Readings<'a> {
    targets: Vec<PoolTarget>,
    /// How old a reading may be; 0 = none is good enough.
    max_age_secs: u64,
    look: Look<'a>,
    /// How long a waiting order pauses between two looks at a plan.
    pause_secs: u64,
    /// What was read for the attempt that is being chosen, by pool.
    read: HashMap<String, PoolObservation>,
}

impl<'a> Readings<'a> {
    fn new(catalog: &Catalog, max_age_secs: u64, look: Look<'a>) -> Self {
        Self {
            targets: catalog.pool_targets(),
            max_age_secs,
            look,
            pause_secs: PLAN_POLL_SECS,
            read: HashMap::new(),
        }
    }

    /// Readings of the plans themselves, by the commands their accounts declare.
    fn live(
        catalog: &Catalog,
        ledger: &'a Ledger,
        max_age_secs: u64,
        quota_timeout: Option<u64>,
    ) -> Self {
        let look = move |targets: &[PoolTarget], max_age_secs| {
            let seen = ledger.observe_all(targets, max_age_secs, quota_timeout)?;
            Ok(seen.pools)
        };
        Self::new(catalog, max_age_secs, Box::new(look))
    }

    /// The newest reading of each of `pools`, as far as there is one.
    fn of(&mut self, pools: &[String]) -> Result<Vec<PoolObservation>> {
        let mut missing = self.targets.clone();
        missing.retain(|t| pools.contains(&t.pool) && !self.read.contains_key(&t.pool));
        if !missing.is_empty() {
            let seen = (self.look)(&missing, self.max_age_secs)?;
            self.read
                .extend(seen.into_iter().map(|o| (o.pool.clone(), o)));
        }
        Ok(pools
            .iter()
            .filter_map(|pool| self.read.get(pool).cloned())
            .collect())
    }

    /// An attempt has ended: the next one hears anew what is left.
    fn next_attempt(&mut self) {
        self.read.clear();
    }

    /// A waiting order looks again, to see a refill. From here on no reading of before the wait is
    /// good enough, however young it is.
    fn look_again(&mut self) {
        self.read.clear();
        self.max_age_secs = 0;
    }
}

/// Accounts whose provider could not be reached during this order, with the attempt that found
/// it out.
type Away = BTreeMap<String, u8>;

/// An attempt that ended for want of a connection within this time never had one: the starters
/// give up after 20 seconds at most. One that took longer was connected, and then a single model
/// kept silent; the other models behind the same address may well answer.
const NO_CONNECTION_SECS: f64 = 30.0;

/// Whether the attempt says that the provider is away, and not only this model of it.
fn found_away(record: &RunRecord) -> bool {
    let kind = record.error.as_ref().map(|error| error.kind);
    kind == Some(ErrorKind::NetworkError) && record.seconds < NO_CONNECTION_SECS
}

/// This machine, as the matcher asks about it: can the offer be started here, and what is left
/// on its pools.
struct Here<'h, 'c, 'r> {
    starter: &'h Starter<'c>,
    order: &'h Order,
    readings: &'h mut Readings<'r>,
    away: &'h Away,
    /// Who speaks on standard error; `None` keeps silent.
    who: Option<&'static str>,
}

impl Site for Here<'_, '_, '_> {
    fn refuses(&mut self, offer: &Offer) -> Option<String> {
        // Without this an order asks a pool that is away once for each of its models, and each
        // of them gets a failed attempt into the journal.
        if let Some(attempt) = self.away.get(&offer.account) {
            return Some(format!(
                "its provider could not be reached in attempt {attempt}"
            ));
        }
        self.starter.for_order(offer, self.order).err()
    }

    fn readings(&mut self, pools: &[String]) -> Result<Vec<PoolObservation>> {
        let who = self.who;
        let late = || {
            say(
                who,
                &format!(
                    "still asking what is left of {}; it takes longer than usual",
                    pools.join(", ")
                ),
            );
        };
        with_word(SILENT_SECS, late, || self.readings.of(pools))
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
        TakeManyOutcome::Granted(list) => Ok(AcquireOutcome::Granted(SlotGuard {
            ledger,
            ids: list.into_iter().map(|r| r.id).collect(),
        })),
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
        earliest_reset_at: Option<String>,
        /// What stands in the way of each offer.
        skipped: Vec<SkippedOffer>,
    },
    NoEligible {
        skipped: Vec<SkippedOffer>,
        /// When the first of those whose plan is used up is back, where one says so.
        free_again_at: Option<String>,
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
            earliest_reset_at, ..
        } => Ok(SelectedDecision::Wait {
            earliest_reset_at,
            skipped: plan.skipped,
        }),
        Decision::NoEligible { .. } => Ok(SelectedDecision::NoEligible {
            skipped: plan.skipped,
            free_again_at: plan.free_again_at,
        }),
    }
}

/// Whether the matcher left an offer out because this order has tried it. What came of that is
/// said elsewhere.
fn was_tried(offer: &SkippedOffer) -> bool {
    offer.hurdle == Hurdle::Tried
}

/// An account and those of its models that one reason is about.
type OfAccount<'a> = (&'a str, Vec<&'a str>);

/// What spoke against the offers, each reason once and behind the offers it is about: a kind has
/// a dozen candidates, and often one reason for half of them. An account that is named with more
/// than two models stands for all of them, or the reason would end up behind a page of names.
pub fn by_reason(skipped: &[SkippedOffer]) -> Vec<String> {
    let mut reasons: Vec<(&str, Vec<OfAccount>)> = Vec::new();
    for offer in skipped {
        let at = reasons.iter().position(|(why, _)| *why == offer.reason);
        let at = at.unwrap_or_else(|| {
            reasons.push((&offer.reason, Vec::new()));
            reasons.len() - 1
        });
        let accounts = &mut reasons[at].1;
        match accounts.iter_mut().find(|(name, _)| *name == offer.account) {
            // The same offer may stand on two tiers.
            Some((_, models)) if models.contains(&offer.model.as_str()) => {}
            Some((_, models)) => models.push(&offer.model),
            None => accounts.push((&offer.account, vec![&offer.model])),
        }
    }
    let of_account = |(account, models): OfAccount| match models.len() {
        1 | 2 => models
            .iter()
            .map(|model| format!("{account}/{model}"))
            .collect::<Vec<_>>()
            .join(", "),
        n => format!("{account} ({n} models)"),
    };
    reasons
        .into_iter()
        .map(|(why, accounts)| {
            let names: Vec<String> = accounts.into_iter().map(of_account).collect();
            format!("{}: {why}", names.join(", "))
        })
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

/// What a program says about an answer that is there all the same, such as a part of a recording it
/// could not make out: its lines that start with `note: `. What else it wrote is of no interest once
/// the work is done.
fn noted(text: &str) -> Option<String> {
    let notes = text.lines().filter(|line| line.starts_with("note: "));
    last_words(&notes.collect::<Vec<_>>().join("\n"))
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

/// The launch of `card` for an offer ([`cai_m::launch_for`]) that keeps away from the makers in
/// `excluded` (`--not-maker`, `--exclude-maker`, `exclude_makers` of a request).
///
/// Such an order wants a second opinion, so the maker has to be certain. It is what the card
/// declares for the launch, and has to agree with the offer. A launch that starts whatever model
/// it is given can declare none; there the model itself is certain, and its maker stands in the
/// vendor's sheet. Nothing else will do: a card that says `routed` or `pool`, a launch for one
/// model whose maker nobody wrote down, an offer that picks its model itself.
pub fn pick_launch_for_order<'c>(
    card: &'c HarnessCard,
    offer: &Offer,
    excluded: &[&str],
) -> Option<&'c CardLaunch> {
    let launch = cai_m::launch_for(card, &offer.access_id, &offer.model)?;
    if excluded.is_empty() {
        return Some(launch);
    }
    let declares_none = launch.maker.is_none() && card.maker.is_none();
    let takes_any_model = launch.argv.iter().any(|arg| arg.contains("{model}"));
    let maker = match card.effective_maker(launch) {
        Some(declared) if declared.eq_ignore_ascii_case(&offer.maker) => declared,
        None if declares_none && takes_any_model && !offer.routed_maker => &offer.maker,
        _ => return None,
    };
    let is_excluded = excluded.iter().any(|m| maker.eq_ignore_ascii_case(m));
    (!is_excluded).then_some(launch)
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
            step: opts.step,
            offer: offer_key_of(offer),
            harness: harness_id.clone(),
            maker: &offer.maker,
            zone: opts.order.zone,
            named_model: opts.named_model,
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

    // Acquire ALL pools atomically under state.lock. The guard goes back to the caller, who
    // journals the attempt before the slots end.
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
    // A staging failure cleans up local/remote staging, hands the slot back, and records
    // `start_failed` (never counted as the offer's failed attempt).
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
            // Journal the in-flight attempt BEFORE its slots end: a signalled attempt that ran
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
                said: if pass {
                    noted(&out.stderr)
                } else {
                    last_words(&out.stderr)
                },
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
            // Signal during the gate: the in-flight journal line above stands; end the slots
            // and surface the interruption (never die unrecorded).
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

fn execute_with(
    catalog: &Catalog,
    ledger: &Ledger,
    opts: &RunOptions,
    readings: &mut Readings<'_>,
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
    let mut away = Away::new();
    let mut attempt: u8 = 0;
    let wait_started = now_secs();
    // What a waiting order was last said to wait for.
    let mut waits: Vec<(String, Hurdle)> = Vec::new();

    loop {
        let mut here = Here {
            starter: &starter,
            order: &opts.order,
            readings: &mut *readings,
            away: &away,
            who: opts.progress,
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
                        let dir = h.folder(&offer)?;
                        Some(RunOptions {
                            brief_path: dir.join("brief.md"),
                            dir,
                            ..opts.clone()
                        })
                    }
                    None => None,
                };
                // Held until the attempt is journaled and its slots are free: a SIGINT or
                // SIGTERM must not kill `cai` between the end of the harness and theirs.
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
                        let hit = exhausted.is_some();
                        let mark_res = exhausted.map_or(Ok(()), |(until_epoch, reason)| {
                            ledger.mark_offer_exhausted(&key, until_epoch, now_secs(), reason)
                        });
                        let end_res = guard.end(hit);
                        readings.next_attempt();
                        append_res?;
                        end_res?;
                        mark_res?;
                        if found_away(&rec) {
                            away.insert(offer.account.clone(), attempt);
                        }
                        records.push(*rec);
                        if passed || hooks.as_deref().is_some_and(|h| h.hopeless()) {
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
                        // end its slots; the attempt is never lost.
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
                        return Err(end_interrupted(guard, signal));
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
                        //   poll observations and retry — the lane frees when what its holder
                        //   runs has ended. Bounded by the same wait budget as the Wait arm.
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
                                    "waited {} in vain; not now: others were faster each time. \
                                     Order it again in a minute.",
                                    about(now.saturating_sub(wait_started))
                                );
                                if records.is_empty() {
                                    return Err(NoOffer {
                                        said,
                                        offers: Vec::new(),
                                        later: Some(Hurdle::Busy),
                                        retry_at: Some(caio::time::format_rfc3339(
                                            now + AGAIN_SECS,
                                        )),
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
                            readings.next_attempt();
                        } else {
                            skip_access.push((
                                offer.account.clone(),
                                offer.model.clone(),
                                offer.access_id.clone(),
                            ));
                        }
                    }
                }
                // A signal that came after the harness: do not start another attempt. (After
                // the drop above there is nothing pending.)
                let signal = proc::pending_signal();
                if signal != 0 {
                    return Err(InterruptedError { signal }.into());
                }
            }
            SelectedDecision::Wait {
                earliest_reset_at,
                skipped,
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
                    let kind = &opts.order.kind;
                    let mut none = nobody(kind, &skipped, earliest_reset_at, &not_started, now);
                    let waited = about(now.saturating_sub(wait_started));
                    none.said = format!("waited {waited} in vain; {}", none.said);
                    if records.is_empty() {
                        return Err(none.into());
                    }
                    bail!("{none}");
                }
                // Said once, and again only when something else stands in the way: the numbers in
                // the reasons move with every look.
                let for_what = waiting_for(&skipped);
                if for_what != waits {
                    opts.say(&waiting(&skipped, earliest_reset_at.as_deref(), end, now));
                    waits = for_what;
                }
                let fills_up = waits_for(&skipped) == Some(Hurdle::UsedUp);
                let pause = if fills_up {
                    readings.pause_secs
                } else {
                    POLL_SECS
                };
                let sleep_s = end.map_or(pause, |end| (end - now).clamp(1, pause));
                std::thread::sleep(Duration::from_secs(sleep_s));
                if fills_up {
                    readings.look_again();
                } else {
                    readings.next_attempt();
                }
            }
            SelectedDecision::NoEligible {
                skipped,
                free_again_at,
            } => {
                if records.is_empty() {
                    let kind = &opts.order.kind;
                    let none = nobody(kind, &skipped, free_again_at, &not_started, now_secs());
                    return Err(none.into());
                }
                return Ok(records);
            }
        }
    }
}

/// Carry out one order.
pub fn execute(catalog: &Catalog, ledger: &Ledger, opts: &RunOptions) -> Result<Vec<RunRecord>> {
    let mut readings = Readings::live(catalog, ledger, opts.max_age_secs, opts.quota_timeout);
    execute_with(catalog, ledger, opts, &mut readings, None, None)
}

/// The same for a job: with what each attempt brought besides its record in the journal (the answer
/// of the one that passed, session, model, when to try again).
pub fn execute_with_outcomes(
    catalog: &Catalog,
    ledger: &Ledger,
    opts: &RunOptions,
    outcomes: &mut Vec<AttemptOutcome>,
    hooks: &mut dyn AttemptHooks,
) -> Result<Vec<RunRecord>> {
    let mut readings = Readings::live(catalog, ledger, opts.max_age_secs, opts.quota_timeout);
    execute_with(
        catalog,
        ledger,
        opts,
        &mut readings,
        Some(outcomes),
        Some(hooks),
    )
}

/// Settings for `cai test run`, whose cases get their slots like the attempts of an order.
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

/// What became of the cases of one `cai test run`.
#[derive(Debug)]
pub struct EvalOutcome {
    pub records: Vec<EvalRecord>,
    pub refused: Vec<(String, String)>,
}

fn eval_cases_with(
    catalog: &Catalog,
    ledger: &Ledger,
    cases: &[Case],
    opts: &EvalOptions,
    readings: &mut Readings<'_>,
) -> Result<EvalOutcome> {
    let has_offer = catalog.derive_offers().iter().any(|o| {
        o.account == opts.account
            && o.model == opts.model
            && opts.access.as_deref().is_none_or(|a| o.access_id == a)
    });
    if !has_offer {
        bail!(
            "account {:?} offers no model {:?} this way; `cai offers` lists what there is",
            opts.account,
            opts.model
        );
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
            // Without tools a model sees neither the files of the case nor changes what the
            // command of the gate looks at.
            tools: !c.files.is_empty() || matches!(c.gate, caib::case::Gate::Command { .. }),
            min_context_tokens: None,
            inputs: Vec::new(),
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
                readings: &mut *readings,
                away: &Away::new(),
                who: None,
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

        // Same rule as in `cai job climb`: held as long as the slot.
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
                return Err(end_interrupted(guard, signal));
            }
            Err(err) => Err(err),
        };

        // A signal during the gate: what it graded counts for nothing.
        let signal = proc::pending_signal();
        if signal != 0 {
            return Err(end_interrupted(guard, signal));
        }

        match run_res {
            Ok(rec) => {
                let append_res = eval::append(&opts.results_path, &rec);
                let end_res = guard.end(false);
                append_res?;
                end_res?;
                records.push(rec);
            }
            Err(exec_or_gate_err) => {
                // The harness ran, so its slots end whatever became of the gate.
                guard.end(false)?;
                refused.push((c.id.clone(), format!("{exec_or_gate_err:#}")));
            }
        }
        readings.next_attempt();
        let signal = proc::pending_signal();
        if signal != 0 {
            return Err(InterruptedError { signal }.into());
        }
    }

    Ok(EvalOutcome { records, refused })
}

/// Run test cases with one offer, each let in like an order.
pub fn eval_cases(
    catalog: &Catalog,
    ledger: &Ledger,
    cases: &[Case],
    opts: &EvalOptions,
) -> Result<EvalOutcome> {
    let mut readings = Readings::live(catalog, ledger, opts.max_age_secs, opts.quota_timeout);
    eval_cases_with(catalog, ledger, cases, opts, &mut readings)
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
            p.join("act.toml"),
            r#"
kind = "act"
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

    /// Readings from two functions: one for the first look, one for every look after that, which is
    /// told whose plans are asked for.
    fn seen_by<'a, F1, F2>(
        catalog: &Catalog,
        ledger: &'a Ledger,
        first: F1,
        mut later: F2,
    ) -> Readings<'a>
    where
        F1: FnOnce() -> Result<Vec<PoolObservation>> + 'a,
        F2: FnMut(&[&str]) -> Result<Vec<PoolObservation>> + 'a,
    {
        let mut first = Some(first);
        let look = move |targets: &[PoolTarget], _: u64| {
            let pools: Vec<&str> = targets.iter().map(|t| t.pool.as_str()).collect();
            let read = first
                .take()
                .map_or_else(|| later(&pools), |first| first())?;
            ledger.publish_observations(&read)?;
            Ok(read)
        };
        Readings {
            // A plan of the tests fills up at once.
            pause_secs: 1,
            ..Readings::new(catalog, 0, Box::new(look))
        }
    }

    #[test]
    fn a_word_comes_only_where_the_work_takes_long() {
        let quick = with_word(3600, || panic!("said though it was quick"), || 7);
        assert_eq!(quick, 7);
        // The work ends only once the word was said.
        let (said, heard) = mpsc::channel();
        let slow = with_word(
            0,
            || said.send(()).unwrap(),
            || heard.recv_timeout(Duration::from_secs(60)),
        );
        assert_eq!(slow, Ok(()));
    }

    #[test]
    fn a_reason_is_said_once_and_an_account_with_many_models_named_once() {
        let offer = |account: &str, model: &str, reason: &str| SkippedOffer {
            account: account.into(),
            model: model.into(),
            tier: "fast".into(),
            hurdle: Hurdle::Unfit,
            reason: reason.into(),
        };
        let skipped = [
            offer("free", "a", "may not see it"),
            offer("free", "b", "may not see it"),
            offer("own", "x", "reads no pdf"),
            offer("free", "c", "may not see it"),
            offer("plan", "y", "may not see it"),
            offer("plan", "z", "may not see it"),
            // On another tier as well.
            offer("plan", "y", "may not see it"),
        ];
        assert_eq!(
            by_reason(&skipped),
            [
                "free (3 models), plan/y, plan/z: may not see it",
                "own/x: reads no pdf"
            ]
        );
    }

    #[test]
    fn a_waiting_order_says_what_it_waits_for_and_until_when() {
        let offer = |model: &str, hurdle, reason: &str| SkippedOffer {
            account: "acc1".into(),
            model: model.into(),
            tier: "fast".into(),
            hurdle,
            reason: reason.into(),
        };
        let (now, hour) = (1_800_000_000, 3600);
        let at = |secs| caio::time::format_rfc3339(now + secs);
        let mut offers = vec![
            offer("m1", Hurdle::UsedUp, "used up"),
            offer("m2", Hurdle::Unfit, "may not see it"),
        ];
        assert_eq!(
            waiting(&offers, Some(&at(3 * hour)), Some(now + 5 * hour), now),
            format!(
                "waiting for the plan to fill up, after {}, in 3 hours. It goes ahead by itself, \
                 or gives up at {}, in 5 hours.\n  acc1/m1: used up",
                at(3 * hour),
                at(5 * hour)
            )
        );
        // Of several what is over first counts, and that is a model that is busy.
        offers.push(offer("m3", Hurdle::Busy, "busy"));
        assert_eq!(
            waiting(&offers, None, None, now),
            "waiting until who can do it is free. It goes ahead by itself.\n  acc1/m1: used up\n  \
             acc1/m3: busy"
        );
    }

    fn execute_seen_by<'a, F1, F2>(
        catalog: &Catalog,
        ledger: &'a Ledger,
        opts: &RunOptions,
        first: F1,
        later: F2,
    ) -> Result<Vec<RunRecord>>
    where
        F1: FnOnce() -> Result<Vec<PoolObservation>> + 'a,
        F2: FnMut(&[&str]) -> Result<Vec<PoolObservation>> + 'a,
    {
        let mut readings = seen_by(catalog, ledger, first, later);
        execute_with(catalog, ledger, opts, &mut readings, None, None)
    }

    fn eval_cases_seen_by<'a, F1, F2>(
        catalog: &Catalog,
        ledger: &'a Ledger,
        cases: &[Case],
        opts: &EvalOptions,
        first: F1,
        later: F2,
    ) -> Result<EvalOutcome>
    where
        F1: FnOnce() -> Result<Vec<PoolObservation>> + 'a,
        F2: FnMut(&[&str]) -> Result<Vec<PoolObservation>> + 'a,
    {
        let mut readings = seen_by(catalog, ledger, first, later);
        eval_cases_with(catalog, ledger, cases, opts, &mut readings)
    }

    /// One run on one unit of `acc1/g1` has ended: its slot is free, the reading of before it
    /// still stands, and the unit is off it.
    fn one_run_ended(ledger: &Ledger) {
        assert!(ledger.list(None).unwrap().is_empty());
        let kept = caio::read_cached_pool(ledger.state_dir(), "acc1/g1", now_secs()).unwrap();
        assert_eq!(kept.unwrap().status, ObservationStatus::Ok);
        assert_eq!(ledger.active_reserved("acc1/g1").unwrap(), 1.0);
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
            named_model: false,
            order: Order {
                kind: "act".into(),
                tier: Some("fast".into()),
                order_type: OrderType::NowAnyTier,
                deadline: None,
                zone: Zone::Public,
                price_limit: PriceLimit::Any,
                tools: false,
                min_context_tokens: None,
                inputs: Vec::new(),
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
            step: None,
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
        // Of work that is done only what is said about it.
        let said = "loading\nnote: a part is missing\n  note: not this one\ndone\n";
        assert_eq!(noted(said).as_deref(), Some("note: a part is missing"));
        assert_eq!(noted("loading\ndone\n"), None);
    }

    #[test]
    fn an_attempt_that_hits_a_limit_makes_the_order_look_again() {
        // Attempt 1 fails with a password, the echoed brief and a 429: the journal has the kind of
        // error only. Half of the plan is left, but a limit was hit, so the plan is asked again
        // before another of its models gets the order.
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

        let mut looks: Vec<Vec<String>> = Vec::new();
        let recs = execute_seen_by(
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
                looks.push(pools.iter().map(|s| (*s).to_owned()).collect());
                let kept = caio::read_cached_pool(ledger.state_dir(), "acc1/g1", now_secs());
                let status = kept.unwrap().unwrap().status;
                assert_eq!(status, ObservationStatus::Error, "the limit made it void");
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
        // The number stays, for it tells later why nothing came. The words around it do not.
        let error = recs[0].error.as_ref().expect("the attempt failed");
        assert_eq!(error.kind, ErrorKind::RateLimit);
        assert_eq!(error.http_status, Some(429));
        let raw_jsonl = std::fs::read_to_string(&runs).unwrap();
        assert!(!raw_jsonl.contains("SECRET_BRIEF_XYZ"));
        assert!(!raw_jsonl.contains("dXNlcjpwYXNz"));
        assert!(!raw_jsonl.contains("customtok_999"));

        assert_eq!(recs[1].model, "m3");
        assert!(recs[1].pass);
        assert!(!dir.path().join("wrong_sibling").exists());
        assert!(ledger.list(None).unwrap().is_empty());

        assert_eq!(looks, [["acc1/g1"]]);
    }

    #[test]
    fn a_run_ends_without_asking_the_plan_and_its_units_stay_off_it() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "do work").unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "touch ok; printf '%s' '{\"result\":\"done\"}'"]"#,
            r#"["true"]"#,
            r#"["true"]"#,
        );
        let mut opts = base_opts(dir.path(), brief, dir.path().join("runs"), "test -f ok");
        opts.harnesses = stub_cards(&cat);
        let case = Case::parse(
            "c1",
            dir.path(),
            "bucket = \"act\"\nprivate = false\nprompt = \"hi\"\n[gate]\nkind = \"command\"\ncommand = \"test -f ok\"\n",
        )
        .unwrap();
        let eval_opts = EvalOptions {
            account: "acc1".into(),
            model: "m1".into(),
            access: None,
            timeout_override: None,
            results_path: dir.path().join("results.jsonl"),
            units: 1.0,
            holder: "eval-test".into(),
            quota_timeout: Some(5),
            max_age_secs: 0,
            harnesses: stub_cards(&cat),
            launcher_dirs: std::collections::BTreeMap::new(),
            cage: None,
        };
        let seen = || Ok(vec![fresh_obs("acc1/g1", 12.0, None)]);
        let not_again = |_: &[&str]| unreachable!("a plan is not asked after a run");

        let ledger = Ledger::new(dir.path().join("run"));
        let recs = execute_seen_by(&cat, &ledger, &opts, seen, not_again).unwrap();
        assert!(recs[0].pass);
        one_run_ended(&ledger);

        let ledger = Ledger::new(dir.path().join("eval"));
        let ev = eval_cases_seen_by(&cat, &ledger, &[case], &eval_opts, seen, not_again).unwrap();
        assert!(ev.records[0].pass);
        one_run_ended(&ledger);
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
            p.join("act.toml"),
            r#"
kind = "act"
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

        let err = execute_seen_by(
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
    fn an_offer_holds_all_its_pools_while_it_runs() {
        // An offer with a pool of its own and a shared one holds both while it runs.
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
            p.join("act.toml"),
            r#"
kind = "act"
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

        let recs = execute_seen_by(
            &cat,
            &ledger,
            &opts,
            || {
                let shared = PoolObservation {
                    protected_reserve: 20.0,
                    ..fresh_obs("shared/global", 25.0, None)
                };
                Ok(vec![fresh_obs("member/local", 80.0, None), shared])
            },
            |_| unreachable!("a plan is not asked after a run"),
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
        // Both are free afterwards, and what the run may have drawn is off both.
        assert!(ledger.list(None).unwrap().is_empty());
        for pool in active_pools {
            assert_eq!(ledger.active_reserved(pool).unwrap(), 1.0);
        }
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
            p.join("act.toml"),
            r#"
kind = "act"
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
    fn a_run_that_cannot_be_journaled_ends_all_the_same() {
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

        let res = execute_seen_by(
            &cat,
            &ledger,
            &opts,
            || Ok(vec![fresh_obs("acc1/g1", 15.0, None)]),
            |_| unreachable!("a plan is not asked after a run"),
        );
        assert!(res.is_err(), "expected append failure to propagate");
        one_run_ended(&ledger);
    }

    #[test]
    fn eval_enforces_admission_reserve_and_reservations_per_case() {
        // Each case is let in like an order: no harness starts on a pool that is at its reserve or
        // unknown, and once the reserve is reached the cases after that are refused.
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
                "bucket = \"act\"\nprivate = false\nprompt = \"hi\"\n[gate]\nkind = \"command\"\ncommand = \"true\"\n",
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
        let ev_reserve = eval_cases_seen_by(
            &cat,
            &ledger,
            &[make_case("c-res")],
            &eval_opts,
            || Ok(vec![fresh_obs("acc1/g1", 10.0, None)]),
            |_| unreachable!("a refused case asks once"),
        )
        .unwrap();
        assert!(ev_reserve.records.is_empty());
        assert_eq!(ev_reserve.refused.len(), 1);
        assert!(
            !ran_marker.exists(),
            "harness launched despite pool being at protected_reserve"
        );

        // 2. Unknown / missing observation -> refused without launching harness.
        let ev_unknown = eval_cases_seen_by(
            &cat,
            &ledger,
            &[make_case("c-unk")],
            &eval_opts,
            || Ok(vec![]),
            |_| unreachable!("a refused case asks once"),
        )
        .unwrap();
        assert!(ev_unknown.records.is_empty());
        assert_eq!(ev_unknown.refused.len(), 1);
        assert!(
            !ran_marker.exists(),
            "harness launched with unknown capacity"
        );

        // 3. Two cases with left=11.0 (reserve=10.0, units=1.0 -> room for 1 case only): the look
        //    before case 2 finds 10.0, and it is refused.
        let mut looks: Vec<Vec<String>> = Vec::new();
        let ev_two = eval_cases_seen_by(
            &cat,
            &ledger,
            &[make_case("c1"), make_case("c2")],
            &eval_opts,
            || Ok(vec![fresh_obs("acc1/g1", 11.0, None)]),
            |pools| {
                looks.push(pools.iter().map(|s| (*s).to_owned()).collect());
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
        // Verify reservation was active in slots.json WHILE eval harness ran.
        let snap: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen_slots).unwrap()).unwrap();
        assert_eq!(snap["reservations"].as_array().unwrap().len(), 1);
        assert_eq!(snap["reservations"][0]["pool"], "acc1/g1");
        assert_eq!(looks, [["acc1/g1"]]);
        assert!(ledger.list(None).unwrap().is_empty());
    }

    #[test]
    fn a_case_whose_gate_or_result_fails_ends_all_the_same() {
        // The gate cannot run (the harness removed its folder), or the result cannot be written:
        // the model has worked all the same.
        let dir = tempfile::tempdir().unwrap();
        let cat = test_catalog(
            dir.path(),
            r#"["sh", "-c", "rmdir \"$PWD\"; printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["sh", "-c", "printf '%s' '{\"result\":\"ok\"}'"]"#,
            r#"["true"]"#,
        );
        let ledger = Ledger::new(dir.path().join("gate"));
        let case = Case::parse(
            "c-gate-err",
            dir.path(),
            "bucket = \"act\"\nprivate = false\nprompt = \"hi\"\n[gate]\nkind = \"command\"\ncommand = \"true\"\n",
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

        let ev = eval_cases_seen_by(
            &cat,
            &ledger,
            std::slice::from_ref(&case),
            &eval_opts,
            || Ok(vec![fresh_obs("acc1/g1", 15.0, None)]),
            |_| unreachable!("a plan is not asked after a run"),
        )
        .unwrap();
        assert!(ev.records.is_empty());
        assert_eq!(ev.refused.len(), 1);
        one_run_ended(&ledger);

        // Now test eval results.jsonl append failure (results_path is a directory).
        let ledger = Ledger::new(dir.path().join("result"));
        let bad_results = dir.path().join("results_dir_blocker");
        std::fs::create_dir_all(&bad_results).unwrap();
        let mut append_opts = eval_opts;
        append_opts.model = "m2".into();
        append_opts.results_path = bad_results;
        let res = eval_cases_seen_by(
            &cat,
            &ledger,
            &[case],
            &append_opts,
            || Ok(vec![fresh_obs("acc1/g1", 15.0, None)]),
            |_| unreachable!("a plan is not asked after a run"),
        );
        assert!(res.is_err(), "expected eval append error to propagate");
        one_run_ended(&ledger);
    }

    #[test]
    fn a_panic_ends_the_slots() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let cat = test_catalog(dir.path(), r#"["true"]"#, r#"["true"]"#, r#"["true"]"#);
        let ledger = Ledger::new(state.clone());
        ledger
            .publish_observations(&[fresh_obs("acc1/g1", 80.0, None)])
            .unwrap();
        let process = HolderProcess::current().unwrap();
        let taken = take_declared_slot(&cat, &ledger, "acc1/g1", 1.0, "h", process).unwrap();
        let DeclaredTakeOutcome::Granted(slot) = taken else {
            panic!("{taken:?}");
        };

        let of_worker = Ledger::new(state);
        let worker = std::thread::spawn(move || {
            let _guard = SlotGuard {
                ledger: &of_worker,
                ids: vec![slot.id],
            };
            panic!("simulated panic after the harness ran");
        });
        assert!(worker.join().is_err());
        one_run_ended(&ledger);
    }

    #[test]
    fn an_order_says_so_where_its_slots_could_not_be_freed() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("brief.txt");
        std::fs::write(&brief, "work").unwrap();
        let state = dir.path().join("state");
        // While the harness runs a folder takes the place of the cache.
        let cache = caio::cache_path(&state);
        let command = format!(
            "rm {0} && mkdir {0} && printf '%s' '{{\"result\":\"ok\"}}'",
            cache.display()
        );
        let command = serde_json::to_string(&["sh", "-c", &command]).unwrap();
        let cat = test_catalog(dir.path(), &command, r#"["true"]"#, r#"["true"]"#);
        let seen = || Ok(vec![fresh_obs("acc1/g1", 15.0, None)]);
        let not_again = |_: &[&str]| unreachable!("a plan is not asked after a run");

        let ledger = Ledger::new(state.clone());
        let mut opts = base_opts(dir.path(), brief, dir.path().join("runs.jsonl"), "true");
        opts.harnesses = stub_cards(&cat);
        assert!(execute_seen_by(&cat, &ledger, &opts, seen, not_again).is_err());
        std::fs::remove_dir(&cache).unwrap();
        assert_eq!(ledger.list(Some("acc1/g1")).unwrap().len(), 1);

        std::fs::remove_dir_all(&state).unwrap();
        let case = Case::parse(
            "c",
            dir.path(),
            "bucket = \"act\"\nprivate = false\nprompt = \"hi\"\n[gate]\nkind = \"command\"\ncommand = \"true\"\n",
        )
        .unwrap();
        let eval_opts = EvalOptions {
            account: "acc1".into(),
            model: "m1".into(),
            access: None,
            timeout_override: None,
            results_path: dir.path().join("results.jsonl"),
            units: 1.0,
            holder: "eval-fail".into(),
            quota_timeout: Some(5),
            max_age_secs: 0,
            harnesses: stub_cards(&cat),
            launcher_dirs: std::collections::BTreeMap::new(),
            cage: None,
        };
        let cases = [case];
        assert!(eval_cases_seen_by(&cat, &ledger, &cases, &eval_opts, seen, not_again).is_err());
        std::fs::remove_dir(&cache).unwrap();
        assert_eq!(ledger.list(Some("acc1/g1")).unwrap().len(), 1);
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
        let recs = execute_seen_by(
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
        let recs = execute_seen_by(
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
    fn the_next_look_finds_the_offer_exhausted() {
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
        let _ = execute_seen_by(&cat, &ledger, &opts, refilled, |_| {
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
        let mut readings = seen_by(&cat, &ledger, refilled, |_| refilled());
        let mut outcomes = Vec::new();
        let _ = execute_with(
            &cat,
            &ledger,
            &opts,
            &mut readings,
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
        let recs = execute_seen_by(&cat, &ledger, &opts, empty, |_| {
            polls += 1;
            if polls < 2 { empty() } else { refilled() }
        })
        .unwrap();
        assert!(recs[0].pass, "{recs:?}");
    }

    #[test]
    fn a_waiting_order_asks_the_plan_however_young_its_last_reading_is() {
        let dir = tempfile::tempdir().unwrap();
        let cat = test_catalog(dir.path(), r#"["true"]"#, r#"["true"]"#, r#"["true"]"#);
        let ledger = Ledger::new(dir.path().join("state"));
        ledger
            .publish_observations(&[fresh_obs("acc1/g1", 0.0, None)])
            .unwrap();
        // The plan itself says that 77 are left by now.
        let mut readings = Readings::live(&cat, &ledger, READING_SECS, Some(5));
        readings.targets.retain(|t| t.pool == "acc1/g1");
        readings.targets[0].observer = caio::ObserverConfig {
            kind: caio::ObserverKind::AgyUsage,
            provider: None,
            group: Some("G".into()),
            argv: ["printf", "%b", "G\tWindow\t77%\t2099-01-01T00:00:00Z\n"]
                .map(str::to_owned)
                .to_vec(),
            timeout_secs: 25,
        };
        let pool = ["acc1/g1".to_owned()];
        assert_eq!(readings.of(&pool).unwrap()[0].left, Some(0.0));
        readings.look_again();
        assert_eq!(readings.of(&pool).unwrap()[0].left, Some(77.0));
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
        let recs = execute_seen_by(&cat, &ledger, &opts, empty, |_| refilled()).unwrap();
        assert!(recs[0].pass, "{recs:?}");

        // SlotRefused arm: disk cache stays at 0.0 so acquire refuses, deadline reached -> NoOffer.
        ledger
            .publish_observations(&[fresh_obs("acc1/g1", 0.0, None)])
            .unwrap();
        opts.order.deadline = Some(caio::time::format_rfc3339(now_secs()));
        let mut readings = Readings::new(&cat, 0, Box::new(|_, _| refilled()));
        let err = execute_with(&cat, &ledger, &opts, &mut readings, None, None).unwrap_err();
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
            listed_as: None,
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
            inputs: Vec::new(),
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

    /// Whether an order that wants none of the makers in `excluded` may start `offer` on `card`.
    fn allowed(card: &HarnessCard, offer: &Offer, excluded: &[&str]) -> bool {
        pick_launch_for_order(card, offer, excluded).is_some()
    }

    /// For every launch of every card that is built in: an order that keeps away from a maker
    /// gets it only where the maker is certain.
    #[test]
    fn an_order_that_excludes_makers_starts_only_what_has_a_certain_one() {
        let cards = caih::embedded_cards().unwrap();
        for (card, launch) in cards
            .iter()
            .flat_map(|card| card.launches.iter().map(move |launch| (card, launch)))
        {
            let at = format!("{} {}", card.harness, launch.id);
            let takes_any = launch.argv.iter().any(|arg| arg.contains("{model}"));
            // What is started here is the launch named by the access, whichever model it is for.
            let model = if takes_any {
                "any-model"
            } else {
                launch.argv.last().unwrap()
            };
            let mut only = card.clone();
            only.launches = vec![launch.clone()];
            let mut offer = stub_offer(model, "its-maker");
            offer.access_id = launch.id.clone();
            let declared = card.effective_maker(launch);
            if let Some(maker) = declared {
                assert!(!allowed(&only, &offer, &["other"]), "{at}: two makers");
                offer.maker = maker.to_owned();
            }
            if declared.is_some() || takes_any {
                assert!(
                    allowed(&only, &offer, &["other"]),
                    "{at}: the maker is known"
                );
            }
            let own = offer.maker.to_uppercase();
            assert!(!allowed(&only, &offer, &["other", &own]), "{at}: excluded");
        }
    }

    #[test]
    fn a_maker_that_nobody_wrote_down_is_not_certain() {
        let cards = caih::embedded_cards().unwrap();
        let mut card = cards.into_iter().find(|c| c.harness == "agy").unwrap();
        card.maker = None;
        card.launches.truncate(1);
        card.launches[0].maker = None;
        let mut offer = stub_offer("m1", "mk1");
        offer.access_id = card.launches[0].id.clone();
        let with = |card: &HarnessCard, argv: &[&str], maker: Option<&str>| {
            let mut card = card.clone();
            card.launches[0].argv = argv.iter().map(|&word| word.to_owned()).collect();
            card.launches[0].maker = maker.map(str::to_owned);
            card
        };
        // A launch that takes the model it is given: its maker stands beside the model.
        let any = with(&card, &["tool", "{model}"], None);
        assert!(allowed(&any, &offer, &["mk2"]));
        assert!(!allowed(&any, &offer, &["mk1"]));
        // A launch for one model, and the card says nothing.
        let one = with(&card, &["tool", "m1"], None);
        assert!(!allowed(&one, &offer, &["mk2"]));
        assert!(allowed(&one, &offer, &[]));
        // A card that says so itself.
        for word in ["routed", "pool", "unknown", "any"] {
            let routed = with(&card, &["tool", "{model}"], Some(word));
            assert!(!allowed(&routed, &offer, &["mk2"]), "{word}");
        }
        // An offer that picks its model by itself.
        offer.routed_maker = true;
        assert!(!allowed(&any, &offer, &["mk2"]));
    }

    /// The same for every offer of the example accounts.
    #[test]
    fn no_declared_offer_escapes_an_excluded_maker() {
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let (accounts, profiles) = (examples.join("accounts"), examples.join("profiles"));
        let cards = caih::embedded_cards().unwrap();
        let cat = Catalog::declared(None, Some(&accounts), Some(&profiles)).unwrap();
        let mut seen = 0;
        for offer in cat.derive_offers() {
            let Some(card) = cards.iter().find(|c| c.harness == offer.harness) else {
                continue;
            };
            seen += 1;
            let at = format!("{}/{}/{}", offer.account, offer.model, offer.access_id);
            assert!(!allowed(card, &offer, &[&offer.maker]), "{at}");
            assert!(
                !offer.routed_maker || !allowed(card, &offer, &["nobody"]),
                "{at}"
            );
        }
        assert!(seen > 0);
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
