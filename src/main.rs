use std::collections::BTreeMap;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};

use cai::b::case;
use cai::caif;
use cai::m::{self, Catalog, Order, OrderType, PriceLimit, Zone};
use cai::o;
use cai::run::{self, DeclaredTakeOutcome, EvalOptions, RunOptions};
use cai::s::{self, Ledger};
use cai::start::{self, Starter};
use cai::table;
use cai::u::report;

/// Where cloud AI resources enter: orders, derived offers, observation, slots, and runs.
#[derive(Parser)]
#[command(name = "cai", version)]
struct Cli {
    /// Directory of vendor declarations (`v/`).
    #[arg(long, global = true, default_value = "v")]
    vendors: PathBuf,
    /// Directory of account declarations (`a/`).
    #[arg(long, global = true, default_value = "a")]
    accounts: PathBuf,
    /// Directory of profile declarations (`p/`).
    #[arg(long, global = true, default_value = "p")]
    profiles: PathBuf,
    /// Directory of prompt sheets (default: `prompt` below `--profiles`).
    #[arg(long, global = true, value_name = "DIR")]
    prompt_sheets: Option<PathBuf>,
    /// Directory of benchmark cases (`cases/`).
    #[arg(long, global = true, default_value = "cases")]
    cases: PathBuf,
    /// Path to a free-allowance catalog (default: the catalog embedded in `caif`).
    #[arg(long, global = true)]
    farm: Option<PathBuf>,
    /// Directory of harness reference cards. Without it, the cards embedded in `caih` are used.
    #[arg(long, global = true)]
    harnesses_dir: Option<PathBuf>,
    /// State directory for slot reservations and observation cache (default: $XDG_STATE_HOME/cai).
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    /// Local launcher configuration (NAME -> directory); searched before PATH.
    #[arg(long = "launcher-config", global = true)]
    launcher_config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

/// Who may see what is sent.
#[derive(Clone, Copy, ValueEnum)]
enum CliZone {
    /// Anyone: also free services that keep and use what they are sent
    Public,
    /// Only accounts cleared for private material
    Private,
    /// Only our own machines
    Confidential,
}

/// How the harness of an order is held.
#[derive(Args)]
struct CageArgs {
    /// Program every harness is started through: `PROGRAM <working directory> <harness>
    /// <arguments>`; the gate goes through it too
    #[arg(long, value_name = "PROGRAM", env = "CAI_CAGE")]
    cage: Option<PathBuf>,
    /// Start harnesses without a cage, with every right of this account
    #[arg(long)]
    no_cage: bool,
}

impl From<CliZone> for Zone {
    fn from(z: CliZone) -> Self {
        match z {
            CliZone::Public => Zone::Public,
            CliZone::Private => Zone::Private,
            CliZone::Confidential => Zone::Confidential,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CliOrderType {
    #[value(name = "now-any-tier", alias = "now")]
    NowAnyTier,
    #[value(name = "this-tier-wait", alias = "wait")]
    ThisTierWait,
    #[value(name = "deadline-then-upgrade", alias = "upgrade")]
    DeadlineThenUpgrade,
}

impl From<CliOrderType> for OrderType {
    fn from(t: CliOrderType) -> Self {
        match t {
            CliOrderType::NowAnyTier => OrderType::NowAnyTier,
            CliOrderType::ThisTierWait => OrderType::ThisTierWait,
            CliOrderType::DeadlineThenUpgrade => OrderType::DeadlineThenUpgrade,
        }
    }
}

#[derive(Subcommand)]
enum PromptCmd {
    /// The makers' rules, each with the page it was read on. Reads files only
    Rules {
        /// A model, or the beginning of its name, such as `gemini`
        model: Option<String>,
        /// Only for this kind of work; without a model: only what can be ordered now
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Print derived executable offers (never stored on disk), and whether each can be started
    /// on this machine.
    Offers {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        tier: Option<String>,
        /// The cage orders are started through: an offer it has no settings for cannot start
        #[arg(long, value_name = "PROGRAM", env = "CAI_CAGE")]
        cage: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Read remaining quota across all declared account pools.
    Observe {
        /// Reuse cached readings younger than this many seconds (0 forces live read).
        #[arg(long, default_value_t = 0)]
        max_age: u64,
        /// Per-command timeout override in seconds.
        #[arg(long)]
        timeout: Option<u64>,
        /// Emit the stable v1 JSON schema (defined by `caio`).
        #[arg(long)]
        json: bool,
    },
    /// Manage atomic slot reservations over declared quota pools.
    Slot {
        #[command(subcommand)]
        action: SlotCmd,
    },
    /// Evaluate the root order contract (dry-run shows matching offers and planned slot).
    Order(OrderArgs),
    /// Take one job-request file, run it (through --cage), write one result file.
    Job {
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// Program every harness is started through: `PROGRAM <working directory> <harness> <arguments>`.
        #[arg(long, env = "CAI_CAGE")]
        cage: PathBuf,
        /// Journal of all attempts [default: runs.jsonl in the state directory]
        #[arg(long, alias = "journal")]
        runs: Option<PathBuf>,
        /// Optional JSON file describing `wanted`, `max_calls`, and `max_rounds` for paid approvals.
        #[arg(long)]
        wanted: Option<PathBuf>,
    },
    /// Give an order to the first offer that serves it, judge the result with a gate, and go on
    /// to the next offer until one passes. Nothing is started that costs extra.
    Run(Box<RunArgs>),
    /// Per kind, tier and offer: attempts, first-pass rate, median seconds, cost per passed
    /// gate and per LANDED order, review rounds per order.
    Report {
        /// Journal of all attempts [default: runs.jsonl in the state directory].
        #[arg(long, alias = "journal")]
        runs: Option<PathBuf>,
        /// Eval results journal [default: results.jsonl in the state directory].
        #[arg(long)]
        results: Option<PathBuf>,
        /// Events journal [default: events.jsonl in the state directory].
        #[arg(long)]
        events: Option<PathBuf>,
    },
    /// Append a reviewer verdict (LAND|FIX) for an order; `cai report` joins it.
    Verdict {
        /// Order id (from `cai run` output / journal).
        order_id: String,
        /// LAND or FIX.
        verdict: String,
        /// Reviewer identity recorded on the event (`<login>@<forge host>` in lower case).
        #[arg(long)]
        by: String,
        /// Piece of the order that was reviewed (required by `caie` when an order id is set).
        #[arg(long)]
        slice_id: Option<String>,
        /// Request of the attempt reviewed (required by `caie` when an order id is set).
        #[arg(long)]
        request_id: Option<String>,
        /// Full id of the commit the reviewed change starts from; --base, --tip, --maker and
        /// --session-id come together and with --request-id.
        #[arg(long)]
        base: Option<String>,
        /// Full id of the reviewed commit.
        #[arg(long)]
        tip: Option<String>,
        /// Maker of the model that reviewed.
        #[arg(long)]
        maker: Option<String>,
        /// Session that reviewed.
        #[arg(long)]
        session_id: Option<String>,
        /// Events journal [default: events.jsonl in the state directory].
        #[arg(long)]
        events: Option<PathBuf>,
    },
    /// Record the factory's final outcome of an attempt from its JSON report.
    Outcome {
        /// The report file; standard input when absent or "-".
        #[arg(long, value_name = "FILE")]
        from: Option<PathBuf>,
        /// Events journal [default: events.jsonl in the state directory].
        #[arg(long)]
        events: Option<PathBuf>,
    },
    /// List known-answer benchmark cases (`cases/`).
    Cases,
    /// Run benchmark cases against an account and model; append to `results.jsonl` in the state directory.
    Eval {
        #[arg(long)]
        account: String,
        #[arg(long)]
        model: String,
        #[arg(long)]
        access: Option<String>,
        #[arg(long)]
        case: Option<String>,
        #[arg(long, default_value_t = 1.0)]
        units: f64,
        #[arg(long, default_value = "cai-eval")]
        holder: String,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        quota_timeout: Option<u64>,
        /// Use a quota reading up to this many seconds old
        #[arg(long, default_value_t = 60)]
        max_age: u64,
        #[command(flatten)]
        cage: CageArgs,
        /// Eval results journal [default: results.jsonl in the state directory].
        #[arg(long)]
        results: Option<PathBuf>,
    },
    /// Import and merge models.dev and litellm catalogues as JSON lines.
    Import {
        /// Path to models.dev JSON catalogue.
        models_dev: PathBuf,
        /// Path to litellm JSON catalogue.
        litellm: PathBuf,
        /// Timestamp recorded verbatim on every output row.
        fetched_at: String,
    },
    /// List free AI model allowances from the `caif` catalog.
    Farm {
        /// Filter to entries supporting this kind tag.
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List harness reference cards (embedded in `caih` unless `--harnesses-dir` is given) with binary, model flag, and quota reading.
    /// With `--check`, report every card whose launcher cannot be found (local launcher
    /// config, then PATH) and exit non-zero when any is missing.
    Harnesses {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        check: bool,
    },
    /// List adopted model-work kinds from `p/kinds.toml`.
    Kinds {
        /// Filter to kinds of this shape (generate|understand|embed|predict|act).
        #[arg(long)]
        shape: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// How a model wants to be asked
    Prompt {
        #[command(subcommand)]
        cmd: PromptCmd,
    },
}

#[derive(Subcommand)]
enum SlotCmd {
    /// Atomically reserve units on a declared pool (refused if unknown capacity or crossing
    /// protected_reserve declared in `a/`). Held until released or the holder process exits.
    Take {
        #[arg(long)]
        pool: String,
        #[arg(long)]
        units: f64,
        #[arg(long)]
        holder: String,
        /// OS PID owning this reservation (defaults to the parent process).
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Release a slot reservation by its own id (settling the pool unknown first), or reap dead
    /// reservations by (pool, holder) when their holder process is gone.
    Release {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        pool: Option<String>,
        #[arg(long)]
        holder: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List live slot reservations (reaping dead holders first).
    List {
        #[arg(long)]
        pool: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
struct RunArgs {
    #[arg(long)]
    kind: String,
    #[arg(long)]
    tier: Option<String>,
    /// This model or nothing
    #[arg(long)]
    model: Option<String>,
    #[arg(long = "type", value_enum, default_value_t = CliOrderType::NowAnyTier)]
    order_type: CliOrderType,
    #[arg(long)]
    deadline: Option<String>,
    /// Who may see the brief and the folder
    #[arg(long, value_enum)]
    zone: CliZone,
    /// nothing-extra (free offers and what a plan includes) or free-only
    #[arg(long, default_value = "nothing-extra")]
    price_limit: String,
    /// File holding the brief text (delivered on stdin or via path, never in argv). For a harness
    /// in a cage that takes a path, a copy lies in the folder while it runs.
    #[arg(long)]
    brief: PathBuf,
    /// Shell gate command, run in the folder; exit 0 is a pass.
    #[arg(long)]
    gate: String,
    /// The folder the harness works in
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    #[command(flatten)]
    cage: CageArgs,
    #[arg(long)]
    tools: bool,
    #[arg(long)]
    min_context: Option<u64>,
    #[arg(long = "exclude-maker")]
    exclude_makers: Vec<String>,
    /// Reviewer order: only offers whose maker differs from this maker.
    #[arg(long = "not-maker")]
    not_maker: Option<String>,
    /// Poll budget in seconds for wait orders (0 = until the deadline, if any).
    #[arg(long = "wait-timeout", default_value_t = 0)]
    wait_timeout: u64,
    /// Explicit order id (generated when omitted).
    #[arg(long = "order-id")]
    order_id: Option<String>,
    /// Piece of the order that lands [default: the order id].
    #[arg(long = "slice-id")]
    slice_id: Option<String>,
    /// Request id of this attempt [default: a new r-<seconds>-<pid> per run].
    #[arg(long = "request-id")]
    request_id: Option<String>,
    #[arg(long, default_value_t = 1.0)]
    units: f64,
    #[arg(long, default_value = "cai-run")]
    holder: String,
    #[arg(long)]
    timeout: Option<u64>,
    #[arg(long, default_value_t = 600)]
    gate_timeout: u64,
    #[arg(long)]
    quota_timeout: Option<u64>,
    /// Use a quota reading up to this many seconds old
    #[arg(long, default_value_t = 60)]
    max_age: u64,
    /// Journal of all attempts [default: runs.jsonl in the state directory].
    #[arg(long, alias = "journal")]
    runs: Option<PathBuf>,
}

#[derive(Args)]
struct OrderArgs {
    #[arg(long)]
    kind: String,
    #[arg(long)]
    tier: Option<String>,
    #[arg(long = "type", value_enum, default_value_t = CliOrderType::NowAnyTier)]
    order_type: CliOrderType,
    #[arg(long)]
    deadline: Option<String>,
    /// Who may see what the order would send
    #[arg(long, value_enum)]
    zone: CliZone,
    /// free-only, nothing-extra, included-only, max:N or any
    #[arg(long, default_value = "nothing-extra")]
    price_limit: String,
    #[arg(long)]
    tools: bool,
    #[arg(long)]
    min_context: Option<u64>,
    #[arg(long = "exclude-maker")]
    exclude_makers: Vec<String>,
    #[arg(long = "not-maker")]
    not_maker: Option<String>,
    #[arg(long)]
    include_unrunnable: bool,
    #[arg(long, default_value_t = 1.0)]
    units: f64,
    #[arg(long, default_value = "dry-run")]
    holder: String,
    #[arg(long, default_value_t = 60)]
    max_age: u64,
    #[arg(long)]
    timeout: Option<u64>,
    /// Show eligible offers and the slot that would be taken without taking it.
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn fmt_num(v: f64) -> String {
    let v = if v.abs() < 1e-9 { 0.0 } else { v };
    if v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// The harness cards: those of `--harnesses-dir`, or else the ones built in.
fn cards(dir: Option<&Path>) -> Result<Vec<cai::h::HarnessCard>> {
    match dir {
        Some(dir) => cai::h::load_cards(dir),
        None => cai::h::embedded_cards(),
    }
}

/// The folders launchers are looked for in before PATH.
fn launcher_dirs(config: Option<&Path>) -> Result<BTreeMap<String, PathBuf>> {
    let own = config
        .map(Path::to_path_buf)
        .or_else(cai::h::default_launcher_config);
    match own {
        Some(path) => cai::h::load_launcher_dirs(&path),
        None => Ok(BTreeMap::new()),
    }
}

/// An offer as `cai offers` shows it.
#[derive(serde::Serialize)]
struct ShownOffer {
    /// `runnable` says here whether it can be started on this machine.
    #[serde(flatten)]
    offer: m::Offer,
    #[serde(skip_serializing_if = "Option::is_none")]
    why_not: Option<String>,
}

fn run_cli(cli: Cli) -> Result<ExitCode> {
    let state_dir = s::default_state_dir(cli.state_dir.as_deref());
    let repo_root = cli.vendors.parent().filter(|p| !p.as_os_str().is_empty());

    match cli.command {
        Cmd::Offers {
            kind,
            tier,
            cage,
            json,
        } => {
            let cat = Catalog::load(&cli.vendors, &cli.accounts, &cli.profiles)?;
            let harnesses = cards(cli.harnesses_dir.as_deref())?;
            let dirs = launcher_dirs(cli.launcher_config.as_deref())?;
            let starter = Starter::new(&harnesses, &dirs, cage.as_deref());
            let offers: Vec<ShownOffer> = cat
                .offers_for_profile(kind.as_deref(), tier.as_deref())?
                .into_iter()
                .map(|mut offer| {
                    let why_not = if offer.runnable {
                        starter.here(&offer, &[]).err()
                    } else {
                        Some("its account does not enable it, or nothing starts it".into())
                    };
                    offer.runnable = why_not.is_none();
                    ShownOffer { offer, why_not }
                })
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&offers)?);
                return Ok(ExitCode::SUCCESS);
            }
            let rows: Vec<Vec<String>> = offers
                .iter()
                .map(|ShownOffer { offer: of, why_not }| {
                    vec![
                        of.kind.clone().unwrap_or_else(|| "-".into()),
                        of.tier.clone().unwrap_or_else(|| "-".into()),
                        of.account.clone(),
                        of.vendor.clone(),
                        of.model.clone(),
                        of.access_path.to_string(),
                        of.maker.clone(),
                        of.price_label.clone(),
                        of.zones
                            .iter()
                            .map(|z| z.as_str())
                            .collect::<Vec<_>>()
                            .join(","),
                        if of.quota_pools.is_empty() {
                            "-".into()
                        } else {
                            of.quota_pools.join(",")
                        },
                        yes_no(of.runnable).into(),
                        of.status.clone().unwrap_or_else(|| "unmeasured".into()),
                        why_not.clone().unwrap_or_default(),
                    ]
                })
                .collect();
            print!(
                "{}",
                table::render(
                    &[
                        "kind", "tier", "account", "vendor", "model", "path", "maker", "price",
                        "zones", "pools", "runnable", "status", "why not",
                    ],
                    &rows
                )
            );
        }
        Cmd::Observe {
            max_age,
            timeout,
            json,
        } => {
            let cat = Catalog::load(&cli.vendors, &cli.accounts, &cli.profiles)?;
            let targets = cat.pool_targets();
            let ledger = Ledger::new(state_dir);
            let snap = ledger.observe_all(&targets, max_age, timeout, repo_root)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snap)?);
                return Ok(ExitCode::SUCCESS);
            }
            let rows: Vec<Vec<String>> = snap
                .pools
                .iter()
                .map(|p| {
                    let left = p
                        .left
                        .map(|v| {
                            if p.unit == "percent" {
                                format!("{}%", fmt_num(v))
                            } else {
                                format!("{} {}", fmt_num(v), p.unit)
                            }
                        })
                        .unwrap_or_else(|| match p.status {
                            o::ObservationStatus::Error => {
                                let detail = p
                                    .error
                                    .map(|e| e.to_string())
                                    .unwrap_or_else(|| "failed".into());
                                format!("error: {detail}")
                            }
                            o::ObservationStatus::ActivityOnly => "activity only".into(),
                            o::ObservationStatus::NoMeter => "no meter".into(),
                            o::ObservationStatus::Ok => "-".into(),
                        });
                    vec![
                        p.account.clone(),
                        p.pool.clone(),
                        left,
                        p.resets_at.clone().unwrap_or_else(|| "-".into()),
                        format!("{}s", p.age_secs),
                        p.source.clone(),
                    ]
                })
                .collect();
            print!(
                "{}",
                table::render(
                    &["account", "pool", "left", "resets", "age", "source"],
                    &rows
                )
            );
        }
        Cmd::Slot { action } => {
            let ledger = Ledger::new(state_dir);
            match action {
                SlotCmd::Take {
                    pool,
                    units,
                    holder,
                    pid,
                    json,
                } => {
                    let cat = Catalog::load(&cli.vendors, &cli.accounts, &cli.profiles)?;
                    let process = match pid {
                        Some(p) => s::HolderProcess::for_pid(p)?,
                        None => s::HolderProcess::parent()?,
                    };
                    match run::take_declared_slot(&cat, &ledger, &pool, units, &holder, process)? {
                        DeclaredTakeOutcome::Granted(res) => {
                            if json {
                                println!("{}", serde_json::to_string_pretty(&res)?);
                            } else {
                                println!(
                                    "granted {} on {} ({} units, holder {}, pid {})",
                                    res.id, res.pool, res.units, res.holder, res.pid
                                );
                            }
                        }
                        DeclaredTakeOutcome::Refused(reason) => {
                            if json {
                                println!(
                                    "{}",
                                    serde_json::json!({"granted": false, "reason": reason})
                                );
                            } else {
                                eprintln!("cai: {reason}");
                            }
                            return Ok(ExitCode::from(1));
                        }
                    }
                }
                SlotCmd::Release {
                    id,
                    pool,
                    holder,
                    json,
                } => {
                    if let Some(slot_id) = id {
                        let removed = ledger.release_by_id(&slot_id)?;
                        if json {
                            println!(
                                "{}",
                                serde_json::json!({"id": slot_id, "released": removed})
                            );
                        } else {
                            println!("{}", if removed { "released" } else { "not found" });
                        }
                    } else if let (Some(p), Some(h)) = (pool, holder) {
                        let ids = ledger.release_by_holder(&p, &h)?;
                        if json {
                            println!(
                                "{}",
                                serde_json::json!({"pool": p, "holder": h, "released": ids})
                            );
                        } else {
                            println!("released {} slot(s)", ids.len());
                        }
                    } else {
                        bail!("provide either --id ID or both --pool P and --holder H");
                    }
                }
                SlotCmd::List { pool, json } => {
                    let list = ledger.list(pool.as_deref())?;
                    if json {
                        #[derive(serde::Serialize)]
                        struct ListedSlot<'a> {
                            pool: &'a str,
                            units: f64,
                            holder: &'a str,
                            pid: u32,
                            #[serde(skip_serializing_if = "Option::is_none")]
                            harness_pgid: Option<u32>,
                            acquired_at: u64,
                        }
                        let view: Vec<ListedSlot<'_>> = list
                            .iter()
                            .map(|r| ListedSlot {
                                pool: &r.pool,
                                units: r.units,
                                holder: &r.holder,
                                pid: r.pid,
                                harness_pgid: r.harness_pgid,
                                acquired_at: r.acquired_at,
                            })
                            .collect();
                        println!("{}", serde_json::to_string_pretty(&view)?);
                        return Ok(ExitCode::SUCCESS);
                    }
                    if list.is_empty() {
                        println!("no active slots");
                        return Ok(ExitCode::SUCCESS);
                    }
                    let rows: Vec<Vec<String>> = list
                        .iter()
                        .map(|r| {
                            vec![
                                r.pool.clone(),
                                fmt_num(r.units),
                                r.holder.clone(),
                                r.pid.to_string(),
                            ]
                        })
                        .collect();
                    print!(
                        "{}",
                        table::render(&["pool", "units", "holder", "pid"], &rows)
                    );
                }
            }
        }
        Cmd::Job {
            request,
            out,
            cage,
            runs,
            wanted,
        } => {
            let cat = Catalog::load(&cli.vendors, &cli.accounts, &cli.profiles)?;
            let runs = runs.unwrap_or_else(|| state_dir.join("runs.jsonl"));
            let ledger = Ledger::new(state_dir);
            let harnesses = cards(cli.harnesses_dir.as_deref())?;
            let launcher_dirs = launcher_dirs(cli.launcher_config.as_deref())?;
            let order_id = format!("o-{}-{}", s::now_secs(), std::process::id());
            let args = cai::job::JobArgs {
                request,
                out,
                cage,
                runs,
                wanted,
                catalog: cat,
                ledger,
                harnesses,
                prompt_sheets: cli
                    .prompt_sheets
                    .unwrap_or_else(|| cli.profiles.join("prompt")),
                launcher_dirs,
                repo_root: repo_root.map(PathBuf::from),
                order_id,
            };
            return cai::job::run(args);
        }
        Cmd::Order(args) => {
            if !args.dry_run {
                bail!("pass --dry-run to inspect matches, or use `cai run` to execute");
            }
            let cat = Catalog::load(&cli.vendors, &cli.accounts, &cli.profiles)?;
            let order = Order {
                kind: args.kind,
                tier: args.tier,
                order_type: args.order_type.into(),
                deadline: args.deadline,
                zone: args.zone.into(),
                price_limit: PriceLimit::parse(&args.price_limit)?,
                tools: args.tools,
                min_context_tokens: args.min_context,
                exclude_makers: args.exclude_makers,
                not_maker: args.not_maker,
                runnable_only: !args.include_unrunnable,
                units: args.units,
                holder: args.holder,
            };
            let targets = cat.pool_targets();
            let ledger = Ledger::new(state_dir);
            let snap = ledger.observe_all(&targets, args.max_age, args.timeout, repo_root)?;
            let plan = m::match_order(&cat, &order, &snap.pools, &ledger, s::now_secs())?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&plan)?);
                return Ok(ExitCode::SUCCESS);
            }
            println!(
                "order: kind={} tier={} type={} zone={} price={}",
                plan.order.kind,
                plan.resolved_tier,
                plan.order.order_type,
                plan.order.zone,
                plan.order.price_limit
            );
            println!("decision: {}", serde_json::to_string(&plan.decision)?);
            for slot in &plan.planned_slots {
                println!(
                    "planned slot: pool={} units={} available={} reserved={} reserve={} spendable={} allowed={}",
                    slot.pool,
                    fmt_num(slot.units),
                    fmt_num(slot.available),
                    fmt_num(slot.reserved),
                    fmt_num(slot.protected_reserve),
                    fmt_num(slot.spendable),
                    yes_no(slot.allowed),
                );
            }
            let rows: Vec<Vec<String>> = plan
                .eligible_offers
                .iter()
                .map(|of| {
                    vec![
                        of.tier.clone().unwrap_or_else(|| "-".into()),
                        of.account.clone(),
                        of.model.clone(),
                        of.access_path.to_string(),
                        of.price_label.clone(),
                        of.quota_pools.join(","),
                    ]
                })
                .collect();
            if rows.is_empty() {
                println!("eligible offers: none");
            } else {
                println!("eligible offers (declared order):");
                print!(
                    "{}",
                    table::render(
                        &["tier", "account", "model", "path", "price", "pools"],
                        &rows
                    )
                );
            }
            let unknown_skipped: Vec<_> = plan
                .skipped
                .iter()
                .filter(|s| s.reason.contains("capacity unknown"))
                .collect();
            if !unknown_skipped.is_empty() {
                println!("blocked (unknown capacity):");
                for s in unknown_skipped {
                    println!("  {}/{}/{}  {}", s.tier, s.account, s.model, s.reason);
                }
            }
        }
        Cmd::Run(args) => {
            let RunArgs {
                kind,
                tier,
                model,
                order_type,
                deadline,
                zone,
                price_limit,
                brief,
                gate,
                dir,
                cage,
                tools,
                min_context,
                exclude_makers,
                not_maker,
                wait_timeout,
                order_id,
                slice_id,
                request_id,
                units,
                holder,
                timeout,
                gate_timeout,
                quota_timeout,
                max_age,
                runs,
            } = *args;
            let mut cat = Catalog::load(&cli.vendors, &cli.accounts, &cli.profiles)?;
            let runs = runs.unwrap_or_else(|| state_dir.join("runs.jsonl"));
            let ledger = Ledger::new(state_dir);
            let harnesses = cards(cli.harnesses_dir.as_deref())?;
            let now = s::now_secs();
            let pid = std::process::id();
            let order_id = order_id.unwrap_or_else(|| format!("o-{now}-{pid}"));
            let slice_id = slice_id.unwrap_or_else(|| order_id.clone());
            let request_id = request_id.unwrap_or_else(|| format!("r-{now}-{pid}"));
            let launcher_dirs = launcher_dirs(cli.launcher_config.as_deref())?;
            let price_limit = PriceLimit::parse(&price_limit)?;
            if !matches!(price_limit, PriceLimit::NothingExtra | PriceLimit::FreeOnly) {
                bail!(
                    "`cai run` starts nothing that costs extra (nothing-extra or free-only): paid \
                     work goes through `cai job`, which asks for approval first"
                );
            }
            if let Some(model) = &model {
                let Some(profile) = cat.kinds.get_mut(&kind) else {
                    bail!(run::no_such_kind(&cat, &kind));
                };
                run::only_model(profile, model).map_err(anyhow::Error::msg)?;
            }
            let cage = start::cage_choice(cage.cage, cage.no_cage)?;
            // The cage takes an absolute path that no link leads to.
            let dir = match cage {
                Some(_) => dir
                    .canonicalize()
                    .with_context(|| format!("cannot open {}", dir.display()))?,
                None => dir,
            };
            let opts = RunOptions {
                order_id: order_id.clone(),
                slice_id: slice_id.clone(),
                request_id: request_id.clone(),
                harnesses,
                wait_max_secs: wait_timeout,
                launcher_dirs,
                order: Order {
                    kind,
                    tier,
                    order_type: order_type.into(),
                    deadline,
                    zone: zone.into(),
                    price_limit,
                    tools,
                    min_context_tokens: min_context,
                    exclude_makers,
                    not_maker,
                    runnable_only: true,
                    units,
                    holder,
                },
                brief_path: brief,
                gate,
                dir,
                timeout_override: timeout,
                gate_timeout,
                runs_path: runs,
                quota_timeout,
                max_age_secs: max_age,
                cage,
                answer_gate: false,
                progress: Some("cai run"),
            };
            let records = run::execute(&cat, &ledger, &opts, repo_root)?;
            println!("order {order_id}  slice {slice_id}  request {request_id}");
            for r in &records {
                println!("attempt {}  {}  {}", r.attempt, r.offer, run::ended(r));
            }
            if !records.last().is_some_and(|r| r.pass) {
                return Ok(ExitCode::from(1));
            }
        }
        Cmd::Report {
            runs,
            results,
            events,
        } => {
            let runs = runs.unwrap_or_else(|| state_dir.join("runs.jsonl"));
            let results = results.unwrap_or_else(|| state_dir.join("results.jsonl"));
            let events = events.unwrap_or_else(|| state_dir.join("events.jsonl"));
            let summary = report::summarize_joined(&runs, &results, &events)?;
            for broken in &summary.broken_lines {
                eprintln!(
                    "cai: {}:{}: ignored broken line ({})",
                    broken.path.display(),
                    broken.line,
                    broken.reason
                );
            }
            let rows = summary.rows;
            if rows.is_empty() {
                println!("no runs recorded");
                return Ok(ExitCode::SUCCESS);
            }
            let table_rows: Vec<Vec<String>> = rows
                .iter()
                .map(|r| {
                    let fp = match r.first_pass_rate {
                        Some(pct) => format!("{pct:.0}% ({}/{})", r.first_passes, r.first_attempts),
                        None if r.attempts == 0 && r.runs_in_flight > 0 => "N/A (in flight)".into(),
                        None if r.attempts == 0 => "N/A (never ended)".into(),
                        None => "N/A (retry only)".into(),
                    };
                    let fmt_cost = |v: Option<f64>| match v {
                        Some(c) => format!("{c:.4}"),
                        None => "-".into(),
                    };
                    vec![
                        r.kind.clone(),
                        r.tier.clone(),
                        r.offer.clone(),
                        r.attempts.to_string(),
                        fp,
                        r.median_seconds
                            .map_or_else(|| "-".into(), |s| format!("{s:.1}s")),
                        fmt_cost(r.cost_per_passed_gate),
                        fmt_cost(r.cost_per_landed_when_started_here),
                        r.landed_orders.to_string(),
                        format!("{:.1}", r.review_rounds_per_order),
                    ]
                })
                .collect();
            print!(
                "{}",
                table::render(
                    &[
                        "kind",
                        "tier",
                        "offer",
                        "attempts",
                        "first-pass",
                        "median s",
                        "cost/pass",
                        "cost/landed",
                        "landed",
                        "rounds/order",
                    ],
                    &table_rows
                )
            );
        }
        Cmd::Verdict {
            order_id,
            verdict,
            by,
            slice_id,
            request_id,
            base,
            tip,
            maker,
            session_id,
            events,
        } => {
            let events = events.unwrap_or_else(|| state_dir.join("events.jsonl"));
            let mut event = cai::e::VerdictEvent::new(&verdict, &by, s::now_secs())?;
            event.order_id = Some(order_id.clone());
            event.slice_id = slice_id;
            event.request_id = request_id;
            event.base = base;
            event.tip = tip;
            event.maker = maker;
            event.session_id = session_id;
            let _ = cai::e::append_verdict(&events, &event)?;
            println!("verdict {verdict} for order {order_id} by {by}");
        }
        Cmd::Outcome { from, events } => {
            let events = events.unwrap_or_else(|| state_dir.join("events.jsonl"));
            let text = match from {
                Some(path) if path != std::path::Path::new("-") => {
                    std::fs::read_to_string(&path)
                        .with_context(|| format!("cannot read {}", path.display()))?
                }
                _ => {
                    let mut text = String::new();
                    io::Read::read_to_string(&mut io::stdin(), &mut text)
                        .context("cannot read standard input")?;
                    text
                }
            };
            let report = cai::e::OutcomeEvent::from_report(&text)?;
            let done = match cai::e::record_outcome(&events, &report, s::now_secs())? {
                cai::e::Recorded::Appended => "recorded",
                cai::e::Recorded::AlreadyRecorded => "already recorded",
            };
            println!("outcome of request {} {done}", report.request_id);
        }
        Cmd::Cases => {
            let rows: Vec<Vec<String>> = case::load_all(&cli.cases)?
                .into_iter()
                .map(|c| {
                    let gate = match &c.gate {
                        case::Gate::Command { .. } => "command",
                        case::Gate::Findings { .. } => "findings",
                        case::Gate::Answers { .. } => "answers",
                    };
                    vec![
                        c.id.clone(),
                        c.bucket.clone(),
                        yes_no(c.private).to_string(),
                        gate.to_string(),
                        c.title.clone(),
                    ]
                })
                .collect();
            print!(
                "{}",
                table::render(&["case", "kind", "private", "gate", "title"], &rows)
            );
        }
        Cmd::Eval {
            account,
            model,
            access,
            case: only,
            units,
            holder,
            timeout,
            quota_timeout,
            max_age,
            cage,
            results,
        } => {
            let cat = Catalog::load(&cli.vendors, &cli.accounts, &cli.profiles)?;
            let results = results.unwrap_or_else(|| state_dir.join("results.jsonl"));
            let ledger = Ledger::new(state_dir);
            let cases = match only {
                Some(id) => vec![case::load(&cli.cases, &id)?],
                None => case::load_all(&cli.cases)?,
            };
            if cases.is_empty() {
                bail!("no cases under {}", cli.cases.display());
            }
            let opts = EvalOptions {
                account,
                model,
                access,
                timeout_override: timeout,
                results_path: results,
                units,
                holder,
                quota_timeout,
                max_age_secs: max_age,
                harnesses: cards(cli.harnesses_dir.as_deref())?,
                launcher_dirs: launcher_dirs(cli.launcher_config.as_deref())?,
                cage: start::cage_choice(cage.cage, cage.no_cage)?,
            };
            let ev = run::eval_cases(&cat, &ledger, &cases, &opts, repo_root)?;
            let mut failed = 0usize;
            for rec in &ev.records {
                println!(
                    "{}  {}  {:.1}s  {}{}",
                    rec.case,
                    if rec.pass { "PASS" } else { "FAIL" },
                    rec.seconds,
                    rec.detail,
                    rec.error.map(|e| format!("  [{e}]")).unwrap_or_default()
                );
                if !rec.pass {
                    failed += 1;
                }
            }
            for (cid, reason) in &ev.refused {
                eprintln!("{cid}  not run: {reason}");
            }
            if failed > 0 {
                return Ok(ExitCode::from(1));
            }
            // A case that gave no result is no success, whatever the others did.
            if !ev.refused.is_empty() {
                return Ok(ExitCode::from(2));
            }
        }
        Cmd::Import {
            models_dev,
            litellm,
            fetched_at,
        } => {
            let md_raw = std::fs::read_to_string(&models_dev)
                .with_context(|| format!("cannot read {}", models_dev.display()))?;
            let lt_raw = std::fs::read_to_string(&litellm)
                .with_context(|| format!("cannot read {}", litellm.display()))?;
            let report = cai::i::import_with_report(&md_raw, &lt_raw, &fetched_at)?;
            let stdout = io::stdout();
            let mut out = BufWriter::new(stdout.lock());
            for row in &report.rows {
                serde_json::to_writer(&mut out, row).context("serialize imported model row")?;
                out.write_all(b"\n").context("write imported model row")?;
            }
            out.flush().context("flush imported model rows")?;
        }
        Cmd::Farm { kind, json } => {
            let entries = match &cli.farm {
                Some(path) => caif::load(path)?,
                None => caif::load_embedded()?,
            };
            let filtered = caif::filter_by_kind(&entries, kind.as_deref());
            if json {
                println!("{}", serde_json::to_string_pretty(&filtered)?);
                return Ok(ExitCode::SUCCESS);
            }
            let rows: Vec<Vec<String>> = filtered
                .iter()
                .map(|a| {
                    vec![
                        a.vendor.clone(),
                        a.kinds.join(","),
                        a.renewal.clone(),
                        a.claim.clone(),
                        a.trains_on_prompts.clone(),
                        a.what.clone(),
                        a.limits.clone(),
                    ]
                })
                .collect();
            print!(
                "{}",
                table::render(
                    &[
                        "vendor", "kinds", "renewal", "claim", "trains", "what", "limits"
                    ],
                    &rows
                )
            );
        }
        Cmd::Harnesses { json, check } => {
            let cards = cards(cli.harnesses_dir.as_deref())?;
            if check {
                let launcher_dirs = launcher_dirs(cli.launcher_config.as_deref())?;
                let missing = cai::h::missing_launchers(&cards, &launcher_dirs, None);
                if json {
                    let rows: Vec<_> = missing
                        .iter()
                        .map(|(harness, launcher)| {
                            serde_json::json!({"harness": harness, "launcher": launcher})
                        })
                        .collect();
                    println!("{}", serde_json::to_string_pretty(&rows)?);
                } else if missing.is_empty() {
                    println!("all {} harness launchers found", cards.len());
                } else {
                    for (harness, launcher) in &missing {
                        eprintln!("missing launcher for harness {harness}: {launcher}");
                    }
                }
                return Ok(if missing.is_empty() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                });
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&cards)?);
                return Ok(ExitCode::SUCCESS);
            }
            let rows: Vec<Vec<String>> = cards
                .iter()
                .map(|c| {
                    vec![
                        c.harness.clone(),
                        c.binary.clone(),
                        c.model_flag.clone(),
                        c.quota_reading.clone(),
                    ]
                })
                .collect();
            print!(
                "{}",
                table::render(&["harness", "binary", "model_flag", "quota_reading"], &rows)
            );
        }
        Cmd::Kinds { shape, json } => {
            let vocab = m::load_kinds_vocab(&cli.profiles.join("kinds.toml"))?;
            let filtered = m::filter_kinds_by_shape(&vocab, shape.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&filtered)?);
                return Ok(ExitCode::SUCCESS);
            }
            let rows: Vec<Vec<String>> = filtered
                .iter()
                .map(|k| {
                    vec![
                        k.id.clone(),
                        k.shape.clone(),
                        k.origin.clone(),
                        if k.modalities_in.is_empty() {
                            "-".into()
                        } else {
                            k.modalities_in.join(",")
                        },
                        k.modalities_out.join(","),
                        k.label.clone(),
                    ]
                })
                .collect();
            print!(
                "{}",
                table::render(&["id", "shape", "origin", "in", "out", "label"], &rows)
            );
        }
        Cmd::Prompt {
            cmd: PromptCmd::Rules { model, kind, json },
        } => {
            let cat = Catalog::load(&cli.vendors, &cli.accounts, &cli.profiles)?;
            let dir = cli
                .prompt_sheets
                .unwrap_or_else(|| cli.profiles.join("prompt"));
            let sheets = cai::p::prompt::load_sheets(&dir, &cat.kinds_vocab)?;
            let doc = cai::prompt::query(&cat, &sheets, kind.as_deref(), model.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                print!("{}", cai::prompt::render(&doc));
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run_cli(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("cai: {e:#}");
            if let Some(interrupted) = e.downcast_ref::<run::InterruptedError>() {
                let code = u8::try_from(interrupted.signal).map_or(2, |s| 128u8.saturating_add(s));
                return ExitCode::from(code);
            }
            ExitCode::from(2)
        }
    }
}
