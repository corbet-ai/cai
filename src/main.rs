use std::collections::BTreeMap;
use std::io::{self, BufWriter, IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::builder::PossibleValuesParser;
use clap::{Args, Parser, Subcommand, ValueEnum};

use cai::ask::Ask;
use cai::b::case;
use cai::caif;
use cai::job::JobOrder;
use cai::m::{self, Catalog, Order, OrderType, PriceLimit, Zone};
use cai::market::{self, Held, Market};
use cai::o;
use cai::passing::Passing;
use cai::run::{self, DeclaredTakeOutcome, EvalOptions, RunOptions};
use cai::s::{self, Ledger};
use cai::start::{self, Starter};
use cai::table;
use cai::u::{judged, report};

const EXAMPLES: &str = "\
Examples:
  cai kinds                            the kinds of work there are
  cai models --writes video            every model that makes films: price, sellers, ours first
  cai offers --kind text-generation    who can do one of them, in the order they are tried
  cai job --kind text-generation --zone public --brief order.md
                                       have it done; the answer is printed
  cai quota                            what is left of every plan
  cai result report                    how good the work of each offer was";

const JOB_USAGE: &str = "\
cai job --kind KIND --zone ZONE --brief FILE [OPTIONS]
       cai job --request FILE --out DIR [OPTIONS]
       cai job <COMMAND>";

const JOB_HELP: &str = "\
Order a piece of work. The first offer that can do it gets it, free ones first; if it fails, the
next one is tried.

In flags, for a single piece. The answer is printed, or kept in a new folder with --out:
  cai job --kind text-generation --zone public --brief order.md
  cai job --kind text-to-image --zone public --brief hat.md --want image/png --aspect 3:4 --out hat

As a file, for a program that keeps ids and hashes of its own (`cai job schema` prints its form):
  cai job --request request.json --out result

The folder holds result.json (who did it, or why nobody did) and answer.txt or files/.
Exit status: 0 done, 1 not done (the reason is said on standard error), 2 the order was refused.";

/// Where cloud AI enters: who can do which work, orders for it, what is left of every plan, and
/// how good the results were
#[derive(Parser)]
#[command(name = "cai", version, after_help = EXAMPLES)]
struct Cli {
    #[command(flatten)]
    places: Places,
    #[command(subcommand)]
    command: Cmd,
}

/// Where the declarations and the state lie. What is the same for everybody is built in; the
/// accounts are one's own, and so is who is tried for which work.
#[derive(Args)]
#[command(next_help_heading = "Where things lie")]
struct Places {
    /// Account declarations [default: $XDG_CONFIG_HOME/cai/accounts]
    #[arg(long, global = true, hide_short_help = true, value_name = "DIR")]
    accounts: Option<PathBuf>,
    /// Who is tried for which kind of work [default: $XDG_CONFIG_HOME/cai/profiles]
    #[arg(long, global = true, hide_short_help = true, value_name = "DIR")]
    profiles: Option<PathBuf>,
    /// Vendor declarations [default: those built in]
    #[arg(long, global = true, hide_short_help = true, value_name = "DIR")]
    vendors: Option<PathBuf>,
    /// Prompt sheets [default: `prompt` below --profiles, or else those built in]
    #[arg(long, global = true, hide_short_help = true, value_name = "DIR")]
    prompt_sheets: Option<PathBuf>,
    /// Test cases with known answers [default: those built in]
    #[arg(long, global = true, hide_short_help = true, value_name = "DIR")]
    cases: Option<PathBuf>,
    /// Catalogue of free allowances [default: the one built in]
    #[arg(long, global = true, hide_short_help = true, value_name = "FILE")]
    farm: Option<PathBuf>,
    /// Harness cards [default: those built in]
    #[arg(long, global = true, hide_short_help = true, value_name = "DIR")]
    harnesses_dir: Option<PathBuf>,
    /// Journals, slots and readings of quotas [default: $XDG_STATE_HOME/cai]
    #[arg(long, global = true, hide_short_help = true, value_name = "DIR")]
    state_dir: Option<PathBuf>,
    /// Launcher names and their folders, searched before PATH
    #[arg(long, global = true, hide_short_help = true, value_name = "FILE")]
    launcher_config: Option<PathBuf>,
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
    /// Program every harness and the gate are started through: `PROGRAM <folder> <command...>`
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
        /// JSON, for programs
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// The kinds of work that can be ordered
    Kinds {
        /// Only kinds of this shape: generate, understand, embed, predict or act
        #[arg(long)]
        shape: Option<String>,
        /// JSON, for programs
        #[arg(long)]
        json: bool,
    },
    /// Every model anyone sells: what it can do, what it costs, who sells it, and which we have
    ///
    /// Without anything to look for: those we have. A model alone is shown with everyone who sells
    /// it or gives it away, and with what the quality gates said of its work for us. The lists are
    /// public ones, those of models.dev and LiteLLM, fetched once a day.
    Models(ModelsArgs),
    /// Who can do the work, in the order they are tried, and what keeps an offer from starting here
    #[command(args_conflicts_with_subcommands = true)]
    Offers {
        #[command(subcommand)]
        what: Option<OffersCmd>,
        /// Only for this kind of work
        #[arg(long)]
        kind: Option<String>,
        /// Only on this tier of the kind
        #[arg(long)]
        tier: Option<String>,
        /// The cage orders are started through: an offer it has no settings for cannot start
        #[arg(long, value_name = "PROGRAM", env = "CAI_CAGE")]
        cage: Option<PathBuf>,
        /// JSON, for programs
        #[arg(long)]
        json: bool,
    },
    /// Order a piece of work
    #[command(long_about = JOB_HELP, override_usage = JOB_USAGE)]
    Job(Box<JobCmd>),
    /// What is left of every plan and free allowance
    #[command(args_conflicts_with_subcommands = true)]
    Quota {
        #[command(subcommand)]
        what: Option<QuotaCmd>,
        /// Use a reading up to this many seconds old [default: read anew]
        #[arg(
            long,
            value_name = "SECS",
            default_value_t = 0,
            hide_default_value = true
        )]
        max_age: u64,
        /// Longest time one reading may take, in seconds
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// The form other programs read (its schema is that of `caio`)
        #[arg(long)]
        json: bool,
    },
    /// How good the work was: record it, and see it per offer and model
    Result {
        #[command(subcommand)]
        what: ResultCmd,
    },
    /// Try a model on cases whose answer is known
    Test {
        #[command(subcommand)]
        what: TestCmd,
    },
    /// How a model wants to be asked
    Prompt {
        #[command(subcommand)]
        cmd: PromptCmd,
    },
    /// Upkeep of cai itself
    Admin {
        #[command(subcommand)]
        what: AdminCmd,
    },
}

#[derive(Args)]
struct ModelsArgs {
    /// Parts of its name, such as `opus 5.5`
    name: Vec<String>,
    /// Only models that read all of these: text, image, pdf, audio, video
    #[arg(long, value_name = "WHAT", value_delimiter = ',', value_parser = PossibleValuesParser::new(["text", "image", "pdf", "audio", "video"]), hide_possible_values = true)]
    reads: Vec<String>,
    /// Only models that make this: text, image, video, audio or embedding
    #[arg(long, value_name = "WHAT", value_parser = PossibleValuesParser::new(["text", "image", "video", "audio", "embedding"]), hide_possible_values = true)]
    writes: Option<String>,
    /// Only models that can use tools
    #[arg(long)]
    tools: bool,
    /// Only models we have
    #[arg(long)]
    ours: bool,
    /// All that fit, not only the first 40; with nothing to look for: the whole market
    #[arg(long)]
    all: bool,
    /// JSON, for programs: all that fit, each with everyone who sells it
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum OffersCmd {
    /// Free allowances on the market, whether we hold an account or not
    Free {
        /// Only those for this kind of work
        #[arg(long)]
        kind: Option<String>,
        /// JSON, for programs
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct JobCmd {
    #[command(subcommand)]
    action: Option<JobAction>,
    /// New folder for the result
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,
    /// Program every harness is started through: `PROGRAM <folder> <harness> <arguments>`
    #[arg(long, value_name = "PROGRAM", env = "CAI_CAGE", required = true)]
    cage: Option<PathBuf>,
    /// Journal of all attempts [default: runs.jsonl in the state directory]
    #[arg(long, alias = "journal", value_name = "FILE")]
    runs: Option<PathBuf>,
    #[command(flatten)]
    ask: AskArgs,
    #[command(flatten)]
    file: FileArgs,
}

#[derive(Args)]
#[command(next_help_heading = "The order as a file")]
struct FileArgs {
    /// A job request of the work contract
    #[arg(long, value_name = "FILE", requires = "out")]
    request: Option<PathBuf>,
    /// For paid work: a JSON file with `wanted`, `max_calls` and `max_rounds`, shown to the person
    /// who is asked
    #[arg(long, value_name = "FILE", requires = "request")]
    wanted: Option<PathBuf>,
}

#[derive(Args)]
#[group(multiple = true, conflicts_with = "request")]
#[command(next_help_heading = "The order in flags")]
struct AskArgs {
    /// Kind of work, one of `cai kinds`
    #[arg(long, required_unless_present = "request")]
    kind: Option<String>,
    /// Who may see the brief and the files that go with it
    #[arg(long, value_enum, required_unless_present = "request")]
    zone: Option<CliZone>,
    /// File that says what is to be done; "-" is standard input. Not needed where the model takes
    /// no text, as for automatic-speech-recognition
    #[arg(long, value_name = "FILE")]
    brief: Option<PathBuf>,
    /// A file the model gets with it, and what for: --input 'photo.png=the face to keep'.
    /// Repeatable
    #[arg(long = "input", value_name = "FILE[=ROLE]")]
    inputs: Vec<String>,
    /// What is spoken in the recording that comes with it, or in the sound or film of --want, such
    /// as de or de-CH
    #[arg(long, value_name = "LANGUAGE")]
    language: Option<String>,
    /// How good it has to be, one of the tiers in `cai offers` [default: that of the kind]
    #[arg(long)]
    tier: Option<String>,
    /// This model or nothing
    #[arg(long)]
    model: Option<String>,
    /// No model of this maker. Repeatable
    #[arg(long = "exclude-maker", value_name = "MAKER")]
    exclude_makers: Vec<String>,
    /// Start value, for a model that takes one
    #[arg(long, value_name = "NUMBER")]
    seed: Option<u64>,
    /// Files are to come back instead of text: their media type, such as image/png. Of several,
    /// separated by commas, any will do
    #[arg(long, value_name = "TYPE", value_delimiter = ',', requires = "out")]
    want: Vec<String>,
    /// How many files [default: 1]
    #[arg(long, value_name = "NUMBER")]
    count: Option<u64>,
    /// Shape of a picture, width:height, such as 16:9
    #[arg(long, value_name = "W:H")]
    aspect: Option<String>,
    /// Fewest pixels a picture has to be wide
    #[arg(long, value_name = "PIXELS")]
    min_width: Option<u64>,
    /// Who speaks, by a name in `caig voices`. For a talk give it for each as SPEAKER=NAME; every
    /// turn of the brief then begins with its speaker and a colon
    #[arg(long, value_name = "NAME")]
    voice: Vec<String>,
    /// How a text is spoken, in a few words. Not in the brief: that is the text, and every word of
    /// it is heard
    #[arg(long, value_name = "WORDS")]
    manner: Option<String>,
}

#[derive(Subcommand)]
enum JobAction {
    /// Who would get an order now, and what is left there. Starts nothing
    Plan(Box<PlanArgs>),
    /// Work in a folder until a command of yours passes: offer after offer, none that costs extra
    Climb(Box<ClimbArgs>),
    /// The form of a request file, or of another message, as JSON Schema
    Schema {
        /// The message: what an order asks for (job-request), or what is written about it
        #[arg(
            value_parser = PossibleValuesParser::new(
                caic::work_contract::SCHEMAS.map(|(name, _)| name)
            ),
            default_value = "job-request"
        )]
        message: String,
    },
}

#[derive(Subcommand)]
enum ResultCmd {
    /// Record how a piece of work turned out
    ///
    /// PATH holds JSON objects: what a quality gate says about a piece, events of the media family,
    /// or reports of how an attempt ended, also mixed. Each names the `request_id` of its order, so
    /// it can be joined to the model that did the work. What is recorded already writes nothing.
    Add(Box<AddArgs>),
    /// How each offer did, and what the quality gates say about each model
    Report {
        /// JSON, for programs
        #[arg(long)]
        json: bool,
        /// Journal of all attempts [default: runs.jsonl in the state directory]
        #[arg(long, alias = "journal", value_name = "FILE")]
        runs: Option<PathBuf>,
        /// Journal of `cai test run` [default: results.jsonl in the state directory]
        #[arg(long, value_name = "FILE")]
        results: Option<PathBuf>,
        /// Journal of `cai result add` [default: events.jsonl in the state directory]
        #[arg(long, value_name = "FILE")]
        events: Option<PathBuf>,
    },
}

#[derive(Args)]
struct AddArgs {
    /// Files, or folders of .json files; "-" is standard input
    #[arg(value_name = "PATH", conflicts_with = "Review")]
    paths: Vec<PathBuf>,
    /// The journal [default: events.jsonl in the state directory]
    #[arg(long, value_name = "FILE")]
    events: Option<PathBuf>,
    #[command(flatten)]
    review: Review,
}

/// What a person or a program says who looked at a change.
#[derive(Args)]
#[command(next_help_heading = "A review of an order, instead of files")]
struct Review {
    /// What the reviewer says: LAND or FIX
    #[arg(long, value_name = "LAND|FIX", requires_all = ["order_id", "by"])]
    verdict: Option<String>,
    /// Order that was reviewed
    #[arg(long, requires = "verdict")]
    order_id: Option<String>,
    /// Who reviewed it, as <login>@<forge host> in lower case
    #[arg(long, requires = "verdict")]
    by: Option<String>,
    /// Piece of the order that was reviewed
    #[arg(long, requires = "verdict")]
    slice_id: Option<String>,
    /// Attempt that was reviewed
    #[arg(long, requires = "verdict")]
    request_id: Option<String>,
    /// Full id of the commit the change starts from; --base, --tip, --maker and --session-id come
    /// together
    #[arg(long, requires = "verdict")]
    base: Option<String>,
    /// Full id of the reviewed commit
    #[arg(long, requires = "verdict")]
    tip: Option<String>,
    /// Maker of the model that reviewed
    #[arg(long, requires = "verdict")]
    maker: Option<String>,
    /// Session that reviewed
    #[arg(long, requires = "verdict")]
    session_id: Option<String>,
}

#[derive(Subcommand)]
enum TestCmd {
    /// The cases there are
    List,
    /// Give cases to one model and write down how it did (results.jsonl in the state directory)
    Run(Box<TestArgs>),
}

#[derive(Args)]
struct TestArgs {
    /// Account the model is offered by, as in `cai offers`
    #[arg(long)]
    account: String,
    /// The model, as in `cai offers`
    #[arg(long)]
    model: String,
    /// Way to the model, where the account has several
    #[arg(long)]
    access: Option<String>,
    /// Only this case
    #[arg(long)]
    case: Option<String>,
    #[command(flatten)]
    cage: CageArgs,
    /// How much of a plan one case takes, in the unit of the plan
    #[arg(long, value_name = "NUMBER", default_value_t = 1.0)]
    units: f64,
    /// Name its part of the plan is held under
    #[arg(long, default_value = "cai-test")]
    holder: String,
    /// Longest time of one case, in seconds [default: that of the case]
    #[arg(long, value_name = "SECS")]
    timeout: Option<u64>,
    /// Longest time of one reading of a quota, in seconds
    #[arg(long, value_name = "SECS")]
    quota_timeout: Option<u64>,
    /// Use a quota reading up to this many seconds old
    #[arg(long, value_name = "SECS", default_value_t = run::READING_SECS)]
    max_age: u64,
    /// The journal [default: results.jsonl in the state directory]
    #[arg(long, value_name = "FILE")]
    results: Option<PathBuf>,
}

#[derive(Subcommand)]
enum AdminCmd {
    /// The harness cards: program, model flag and where the quota is read
    Harnesses {
        /// JSON, for programs
        #[arg(long)]
        json: bool,
        /// Name every card whose launcher is not installed here, and end with 1 if there is one
        #[arg(long)]
        check: bool,
    },
    /// Merge the catalogues of models.dev and litellm into JSON lines
    Import {
        /// JSON catalogue of models.dev
        models_dev: PathBuf,
        /// JSON catalogue of litellm
        litellm: PathBuf,
        /// When they were fetched, written on every line as it stands
        fetched_at: String,
    },
}

#[derive(Subcommand)]
enum QuotaCmd {
    /// Keep a part of a plan for work outside cai, until it is released or its holder ends
    ///
    /// Refused when nobody knows what is left, or when it would touch the reserve the account
    /// declares.
    Take {
        /// The limit it is taken from, as in the column `pool` of `cai quota`
        #[arg(long)]
        pool: String,
        /// How much, in the unit of the pool: most plans count in percent
        #[arg(long, value_name = "NUMBER")]
        units: f64,
        /// A name of your choice, under which it is listed and given back
        #[arg(long, value_name = "NAME")]
        holder: String,
        /// Process the part belongs to [default: the one that called cai]
        #[arg(long)]
        pid: Option<u32>,
        /// JSON, for programs
        #[arg(long)]
        json: bool,
    },
    /// Give a part back: by its id, or all that ended processes of a holder left behind
    Release {
        /// The part, by the id that `cai quota take` printed
        #[arg(long)]
        id: Option<String>,
        /// With --holder: the pool the parts were taken from
        #[arg(long)]
        pool: Option<String>,
        /// With --pool: the name they were taken under
        #[arg(long, value_name = "NAME")]
        holder: Option<String>,
        /// JSON, for programs
        #[arg(long)]
        json: bool,
    },
    /// The parts taken now
    List {
        /// Only this pool
        #[arg(long)]
        pool: Option<String>,
        /// JSON, for programs
        #[arg(long)]
        json: bool,
    },
}

/// What an order asks of an offer.
#[derive(Args)]
struct Wish {
    /// Kind of work, one of `cai kinds`
    #[arg(long)]
    kind: String,
    /// How good it has to be, one of the tiers in `cai offers` [default: that of the kind]
    #[arg(long)]
    tier: Option<String>,
    /// Who may see the brief and the folder
    #[arg(long, value_enum)]
    zone: CliZone,
    /// When the tier is busy: go on to any other, wait for it, or wait until the deadline and then
    /// go up
    #[arg(long = "type", value_name = "TYPE", value_enum, default_value_t = CliOrderType::NowAnyTier)]
    order_type: CliOrderType,
    /// How long an order may wait, as in 2030-01-31T18:00:00Z
    #[arg(long, value_name = "TIME")]
    deadline: Option<String>,
    /// nothing-extra (free offers and what a plan includes) or free-only; to look at prices also
    /// included-only, max:N and any
    #[arg(long, value_name = "LIMIT", default_value = "nothing-extra")]
    price_limit: String,
    /// Only models that can use tools
    #[arg(long)]
    tools: bool,
    /// Fewest tokens a model has to be able to read at once
    #[arg(long, value_name = "TOKENS")]
    min_context: Option<u64>,
    /// No model of this maker. Repeatable
    #[arg(long = "exclude-maker", value_name = "MAKER")]
    exclude_makers: Vec<String>,
    /// A review of what a model of this maker did: only models of others
    #[arg(long, value_name = "MAKER")]
    not_maker: Option<String>,
    /// How much of a plan it takes, in the unit of the plan
    #[arg(long, value_name = "NUMBER", default_value_t = 1.0)]
    units: f64,
    /// Name its part of the plan is held under
    #[arg(long, default_value = "cai")]
    holder: String,
    /// Use a quota reading up to this many seconds old
    #[arg(long, value_name = "SECS", default_value_t = run::READING_SECS)]
    max_age: u64,
}

impl Wish {
    fn order(self) -> Result<Order> {
        Ok(Order {
            kind: self.kind,
            tier: self.tier,
            order_type: self.order_type.into(),
            deadline: self.deadline,
            zone: self.zone.into(),
            price_limit: PriceLimit::parse(&self.price_limit)?,
            tools: self.tools,
            min_context_tokens: self.min_context,
            inputs: Vec::new(),
            exclude_makers: self.exclude_makers,
            not_maker: self.not_maker,
            runnable_only: true,
            units: self.units,
            holder: self.holder,
        })
    }
}

#[derive(Args)]
struct PlanArgs {
    #[command(flatten)]
    wish: Wish,
    /// Also offers that nothing starts
    #[arg(long)]
    include_unrunnable: bool,
    /// Longest time one reading of a quota may take, in seconds
    #[arg(long, value_name = "SECS")]
    timeout: Option<u64>,
    /// JSON, for programs
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct ClimbArgs {
    /// File that says what is to be done. The harness gets it on its input or by name, never among
    /// its arguments; in a cage a copy lies in the folder while it runs
    #[arg(long, value_name = "FILE")]
    brief: PathBuf,
    /// Shell command, run in the folder after each attempt: status 0 says that the work is good
    #[arg(long, value_name = "COMMAND")]
    gate: String,
    /// The folder the harness works in
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// This model or nothing
    #[arg(long)]
    model: Option<String>,
    #[command(flatten)]
    wish: Wish,
    #[command(flatten)]
    cage: CageArgs,
    /// How long an order that waits asks again, in seconds; 0 is until its deadline
    #[arg(long, value_name = "SECS", default_value_t = 0)]
    wait_timeout: u64,
    /// Longest time of one attempt, in seconds [default: that of the harness]
    #[arg(long, value_name = "SECS")]
    timeout: Option<u64>,
    /// Longest time of the gate, in seconds
    #[arg(long, value_name = "SECS", default_value_t = 600)]
    gate_timeout: u64,
    /// Longest time of one reading of a quota, in seconds
    #[arg(long, value_name = "SECS")]
    quota_timeout: Option<u64>,
    /// Id of the order [default: a new one]
    #[arg(long)]
    order_id: Option<String>,
    /// Id of the piece of the order that is made here [default: that of the order]
    #[arg(long)]
    slice_id: Option<String>,
    /// Id of this try at the piece [default: a new one]
    #[arg(long)]
    request_id: Option<String>,
    /// Journal of all attempts [default: runs.jsonl in the state directory]
    #[arg(long, alias = "journal", value_name = "FILE")]
    runs: Option<PathBuf>,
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

fn or_dash(text: Option<String>) -> String {
    text.unwrap_or_else(|| "-".into())
}

fn print_json(value: &impl serde::Serialize) -> Result<ExitCode> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(ExitCode::SUCCESS)
}

fn print_table(header: &[&str], rows: &[Vec<String>]) -> Result<ExitCode> {
    print!("{}", table::render(header, rows));
    Ok(ExitCode::SUCCESS)
}

impl Places {
    /// What is declared, with the cards the harnesses are really started from: an offer is
    /// runnable where they have a launch for it.
    fn catalog(&self) -> Result<Catalog> {
        let accounts = usual(self.accounts.as_ref(), "accounts");
        let declared = Catalog::declared(
            self.vendors.as_deref(),
            accounts.as_deref(),
            self.profiles().as_deref(),
        )?;
        Ok(declared.with_cards(self.cards()?))
    }

    /// The same for a command that cannot do without an account. A fresh installation has none.
    fn catalog_with_accounts(&self) -> Result<Catalog> {
        let catalog = self.catalog()?;
        if catalog.accounts.is_empty() {
            let usual = settings("accounts").context("--accounts is missing")?;
            let dir = self.accounts.as_ref().unwrap_or(&usual);
            bail!(
                "no account is declared in {}; examples: https://git.corbet.ch/corbet-ai/cai, \
                 folder examples",
                dir.display()
            );
        }
        Ok(catalog)
    }

    fn profiles(&self) -> Option<PathBuf> {
        usual(self.profiles.as_ref(), "profiles")
    }

    /// The harness cards: those of `--harnesses-dir`, or else the ones built in.
    fn cards(&self) -> Result<Vec<cai::h::HarnessCard>> {
        match &self.harnesses_dir {
            Some(dir) => cai::h::load_cards(dir),
            None => cai::h::embedded_cards(),
        }
    }

    /// The folders launchers are looked for in before PATH.
    fn launcher_dirs(&self) -> Result<BTreeMap<String, PathBuf>> {
        let own = self.launcher_config.clone();
        match own.or_else(cai::h::default_launcher_config) {
            Some(path) => cai::h::load_launcher_dirs(&path),
            None => Ok(BTreeMap::new()),
        }
    }

    /// The folder of the prompt sheets, where there is one.
    fn prompt_sheets(&self) -> Option<PathBuf> {
        let below = || self.profiles().map(|dir| dir.join("prompt"));
        let own = self.prompt_sheets.clone();
        own.or_else(|| below().filter(|dir| dir.is_dir()))
    }

    /// The test cases, or the one that is asked for: those of `--cases`, or else the ones built
    /// in, which work from a folder that goes away with the second value.
    fn cases(&self, id: Option<&str>) -> Result<(Vec<case::Case>, Option<tempfile::TempDir>)> {
        let (dir, unpacked) = match &self.cases {
            Some(dir) => (dir.clone(), None),
            None => {
                let unpacked = cai::cases::unpack()?;
                (unpacked.path().to_owned(), Some(unpacked))
            }
        };
        let cases = match id {
            Some(id) if unpacked.is_some() && !dir.join(id).is_dir() => {
                bail!("no such case: {id}; `cai test list` shows those built in")
            }
            Some(id) => vec![case::load(&dir, id)?],
            None => case::load_all(&dir)?,
        };
        if cases.is_empty() {
            bail!("no cases under {}", dir.display());
        }
        Ok((cases, unpacked))
    }

    fn state_dir(&self) -> PathBuf {
        s::default_state_dir(self.state_dir.as_deref())
    }

    fn ledger(&self) -> Ledger {
        Ledger::new(self.state_dir())
    }

    /// The free allowances on the market: those of `--farm`, or else the ones built in.
    fn free(&self) -> Result<Vec<caif::Allowance>> {
        match &self.farm {
            Some(path) => caif::load(path),
            None => caif::load_embedded(),
        }
    }

    /// A journal: the file that was named, or the one of that name in the state directory.
    fn journal(&self, named: Option<PathBuf>, usual: &str) -> PathBuf {
        named.unwrap_or_else(|| self.state_dir().join(usual))
    }
}

/// The folder that was named, or the one of that name among the settings of `cai`, if there is one.
fn usual(named: Option<&PathBuf>, name: &str) -> Option<PathBuf> {
    named
        .cloned()
        .or_else(|| settings(name).filter(|dir| dir.is_dir()))
}

/// Where something of that name lies among the settings: beside the file of the launchers.
fn settings(name: &str) -> Option<PathBuf> {
    cai::h::default_launcher_config().map(|file| file.with_file_name(name))
}

/// An offer as `cai offers` shows it.
#[derive(serde::Serialize)]
struct ShownOffer {
    /// `runnable` says here whether it can be started on this machine.
    #[serde(flatten)]
    offer: m::Offer,
    #[serde(skip_serializing_if = "Option::is_none")]
    why_not: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    list_price: Option<ListPrice>,
}

/// What the same model costs those who pay by use.
#[derive(serde::Serialize)]
struct ListPrice {
    #[serde(flatten)]
    price: cai::i::Price,
    /// Else it is that of the seller in the middle.
    by_maker: bool,
}

impl ListPrice {
    fn of(model: &cai::i::Model) -> Option<Self> {
        Some(Self {
            price: model.price.clone()?,
            by_maker: model.price_by_maker,
        })
    }

    fn text(&self) -> String {
        let middle = if self.by_maker { "" } else { "~" };
        format!("{middle}{}", market::price_text(&self.price))
    }
}

/// A model as `cai models` shows it.
#[derive(serde::Serialize)]
struct ShownModel {
    #[serde(flatten)]
    model: cai::i::Model,
    ours: Vec<Held>,
    /// Who gives it away.
    free: Vec<caif::Allowance>,
    /// What the quality gates said of its work for us.
    judged: Vec<judged::JudgedRow>,
}

impl ShownModel {
    fn new(model: cai::i::Model, ours: Vec<Held>) -> Self {
        Self {
            model,
            ours,
            free: Vec::new(),
            judged: Vec::new(),
        }
    }

    /// Whether a gate means this model by `said`: what `cai` calls it, or its public name.
    fn is_called(&self, said: &str) -> bool {
        self.ours.iter().any(|held| held.model == said)
            || cai::i::tail(said) == cai::i::tail(&self.model.name)
    }
}

fn show_kinds(places: &Places, shape: Option<&str>, json: bool) -> Result<ExitCode> {
    let vocab = match places.profiles() {
        Some(dir) => cai::p::load_kinds(&dir)?,
        None => cai::p::built_in_kinds()?,
    };
    let kinds = m::filter_kinds_by_shape(&vocab, shape)?;
    if json {
        return print_json(&kinds);
    }
    let rows: Vec<Vec<String>> = kinds
        .iter()
        .map(|k| {
            vec![
                k.id.clone(),
                k.shape.clone(),
                k.origin.clone(),
                listed(&k.modalities_in),
                k.modalities_out.join(","),
                k.label.clone(),
            ]
        })
        .collect();
    print_table(&["id", "shape", "origin", "in", "out", "label"], &rows)
}

const NO_LIST_PRICES: &str = "no list prices here yet; `cai models` fetches them";

/// The most lines of a list nobody asked to see whole: an agent pays for each of them.
const MODELS_SHOWN: usize = 40;

fn show_models(places: &Places, wanted: &ModelsArgs) -> Result<ExitCode> {
    let market = Market::fresh(&places.state_dir(), |said| eprintln!("cai: {said}"))?;
    let catalog = places.catalog()?;
    let made_by_tools = match &wanted.writes {
        Some(what) => market::made_by_tools(&catalog, &market, what)?,
        None => Vec::new(),
    };
    let (day, on_the_market) = (market.day(), market.models.len());
    let mut held = market::ours(&catalog);
    let mut models: Vec<ShownModel> = market
        .models
        .into_iter()
        .map(|model| {
            let ours = held.remove(&model.name).unwrap_or_default();
            ShownModel::new(model, ours)
        })
        .collect();
    // What we have and no list knows, such as a model of our own.
    for (name, ours) in held {
        let (reads, writes) = market::by_its_work(&catalog, &ours)?;
        let unknown = cai::i::Model {
            name,
            reads,
            writes,
            tools: None,
            context_tokens: None,
            price: None,
            price_by_maker: false,
            sellers: Vec::new(),
        };
        models.push(ShownModel::new(unknown, ours));
    }

    let words: Vec<String> = wanted.name.iter().map(|w| cai::i::squeezed(w)).collect();
    let nothing_asked = words.is_empty()
        && wanted.reads.is_empty()
        && wanted.writes.is_none()
        && !wanted.tools
        && !wanted.all;
    let only_ours = wanted.ours || nothing_asked;
    models.retain(|ShownModel { model, ours, .. }| {
        // Also by the name `cai` has for it, which is that of the plan or the pool.
        let names = std::iter::once(&model.name).chain(ours.iter().map(|held| &held.model));
        let is_named = names
            .map(|name| cai::i::squeezed(name))
            .any(|name| words.iter().all(|word| name.contains(word)));
        is_named
            && wanted.reads.iter().all(|what| model.reads.contains(what))
            && wanted.writes.iter().all(|what| model.writes.contains(what))
            && (!wanted.tools || model.tools == Some(true))
            && (!only_ours || !ours.is_empty())
    });
    if models.is_empty() {
        bail!("no model fits, among {on_the_market} on the market on {day}");
    }
    let mut free = market::given_away(&places.free()?);
    for shown in &mut models {
        let given = free.get_mut(&cai::i::tail(&shown.model.name));
        shown.free = given.cloned().unwrap_or_default();
    }
    // Ours first, then what somebody gives away, then the cheapest; at the end those of unknown
    // price.
    models.sort_by(|a, b| {
        let by_price = match (&a.model.price, &b.model.price) {
            (Some(a), Some(b)) => a.compare(b),
            (a, b) => b.is_some().cmp(&a.is_some()),
        };
        (a.ours.is_empty().cmp(&b.ours.is_empty()))
            .then(a.free.is_empty().cmp(&b.free.is_empty()))
            .then(by_price)
    });
    let fitting = models.len();
    let name = words.concat();
    let is_it = |m: &ShownModel| cai::i::tail(&m.model.name) == name;
    if !wanted.all && models.iter().filter(|m| is_it(m)).count() == 1 {
        // The whole name was given: that one is meant, and none of those that are named after it.
        models.retain(is_it);
    }
    let [runs, results, events] =
        ["runs.jsonl", "results.jsonl", "events.jsonl"].map(|usual| places.journal(None, usual));
    for row in judged::judged(&runs, &results, &[&events])?.rows {
        // Where a gate did not know who made the piece, it says nothing about a model.
        let Some(said) = row.model.as_deref() else {
            continue;
        };
        if let Some(model) = models.iter_mut().find(|m| m.is_called(said)) {
            model.judged.push(row);
        }
    }
    if wanted.json {
        return print_json(&models);
    }
    if !wanted.all && !only_ours {
        models.truncate(MODELS_SHOWN);
    }

    if let [model] = models.as_slice() {
        show_model(model);
    } else {
        let header = [
            "model", "reads", "writes", "tools", "context", "price", "sellers", "free at", "ours",
        ];
        let rows: Vec<Vec<String>> = models.iter().map(model_row).collect();
        print!("{}", table::render(&header, &rows));
    }
    println!();
    if nothing_asked {
        println!(
            "These are ours. {on_the_market} are on the market: name one, say what it is to read \
             or write, or add --all."
        );
    } else if fitting > models.len() {
        println!("{} more fit: add --all.", fitting - models.len());
    }
    for line in made_by_tools {
        println!("{line}");
    }
    println!(
        "Prices in US dollars, for a million tokens read / written where nothing else is said. \
         ~ is no price\nof the maker but that of the seller in the middle. From models.dev and \
         LiteLLM, {day}."
    );
    Ok(ExitCode::SUCCESS)
}

fn listed(what: &[String]) -> String {
    match what {
        [] => "-".to_owned(),
        some => some.join(","),
    }
}

/// `google-main (subscription)`, each account once.
fn held_by(ours: &[Held]) -> String {
    let accounts: std::collections::BTreeSet<String> = ours
        .iter()
        .map(|held| format!("{} ({})", held.account, held.form))
        .collect();
    listed(&Vec::from_iter(accounts))
}

/// How many sell it. A cloud with an offer for each of its regions is one.
fn sellers(model: &cai::i::Model) -> usize {
    let names = model.sellers.iter().map(|offer| &offer.seller);
    names.collect::<std::collections::BTreeSet<_>>().len()
}

fn model_row(shown: &ShownModel) -> Vec<String> {
    let model = &shown.model;
    vec![
        model.name.clone(),
        listed(&model.reads),
        listed(&model.writes),
        or_dash(model.tools.map(|t| yes_no(t).to_owned())),
        or_dash(model.context_tokens.map(|t| t.to_string())),
        or_dash(ListPrice::of(model).map(|p| p.text())),
        sellers(model).to_string(),
        or_dash(
            Some(shown.free.len())
                .filter(|n| *n > 0)
                .map(|n| n.to_string()),
        ),
        held_by(&shown.ours),
    ]
}

/// One model with everyone who sells it.
fn show_model(shown: &ShownModel) {
    let model = &shown.model;
    println!("{}", model.name);
    let price = ListPrice::of(model).map(|p| p.text());
    let names: Vec<String> = shown
        .ours
        .iter()
        .map(|held| format!("{} as {} ({})", held.account, held.model, held.form))
        .collect();
    let judged: Vec<String> = shown
        .judged
        .iter()
        .map(|row| {
            let target = row.target.iter().map(|target| format!(" for {target}"));
            format!(
                "{} {}{}: {} of {} passed",
                row.place,
                row.piece_type,
                target.collect::<String>(),
                row.passed,
                row.passed + row.failed
            )
        })
        .collect();
    for (what, value) in [
        ("reads", listed(&model.reads)),
        ("writes", listed(&model.writes)),
        ("tools", or_dash(model.tools.map(|t| yes_no(t).to_owned()))),
        (
            "context",
            or_dash(model.context_tokens.map(|t| format!("{t} tokens"))),
        ),
        ("price", or_dash(price)),
        ("ours", names.join("\n           ")),
        ("judged", judged.join("\n           ")),
    ] {
        println!("  {what:<9}{}", if value.is_empty() { "-" } else { &value });
    }
    if !shown.free.is_empty() {
        let header = ["free at", "renewed", "how to get it", "limits", "page"];
        let rows: Vec<Vec<String>> = shown
            .free
            .iter()
            .map(|a| {
                [&a.vendor, &a.renewal, &a.claim, &a.limits, &a.url]
                    .map(String::clone)
                    .into()
            })
            .collect();
        print!("\n{}", table::render(&header, &rows));
    }
    // One line for all that costs the same at one seller: a cloud has an offer for each region.
    let mut offers: Vec<(&cai::i::Seller, String, usize)> = Vec::new();
    for offer in &model.sellers {
        let price = or_dash(offer.price.as_ref().map(market::price_text));
        let known = offers
            .iter_mut()
            .find(|(first, asks, _)| first.seller == offer.seller && *asks == price);
        match known {
            Some((_, _, more)) => *more += 1,
            None => offers.push((offer, price, 0)),
        }
    }
    let rows: Vec<Vec<String>> = offers
        .into_iter()
        .map(|(offer, price, more)| {
            let name = match more {
                0 => offer.model.clone(),
                _ => format!("{} and {more} more", offer.model),
            };
            vec![
                offer.seller.clone(),
                name,
                price,
                or_dash(offer.page.clone()),
            ]
        })
        .collect();
    let header = ["seller", "calls it", "price", "page"];
    print!("\n{}", table::render(&header, &rows));
}

fn show_offers(
    places: &Places,
    kind: Option<&str>,
    tier: Option<&str>,
    cage: Option<&Path>,
    json: bool,
) -> Result<ExitCode> {
    let catalog = places.catalog_with_accounts()?;
    let harnesses = places.cards()?;
    let dirs = places.launcher_dirs()?;
    let starter = Starter::new(&harnesses, &dirs, cage);
    // However old the copy is: whoever asks for offers must not wait for the network.
    let market = Market::kept(&places.state_dir());
    let offers: Vec<ShownOffer> = catalog
        .offers_for_profile(kind, tier)?
        .into_iter()
        .map(|mut offer| {
            let why_not = if offer.runnable {
                starter.here(&offer, &[]).err()
            } else {
                Some("its account does not enable it, or nothing starts it".into())
            };
            offer.runnable = why_not.is_none();
            let model = market.as_ref().and_then(|m| m.worker_of(&catalog, &offer));
            ShownOffer {
                list_price: model.and_then(ListPrice::of),
                offer,
                why_not,
            }
        })
        .collect();
    if json {
        return print_json(&offers);
    }
    let rows: Vec<Vec<String>> = offers
        .into_iter()
        .map(|shown| {
            let (of, why_not) = (shown.offer, shown.why_not);
            let zones: Vec<&str> = of.zones.iter().map(|z| z.as_str()).collect();
            vec![
                or_dash(of.kind),
                or_dash(of.tier),
                of.account,
                of.vendor,
                of.model,
                of.access_path.to_string(),
                of.maker,
                of.price_label,
                or_dash(shown.list_price.map(|p| p.text())),
                zones.join(","),
                if of.quota_pools.is_empty() {
                    "-".into()
                } else {
                    of.quota_pools.join(",")
                },
                yes_no(of.runnable).into(),
                of.status.unwrap_or_else(|| "unmeasured".into()),
                why_not.unwrap_or_default(),
            ]
        })
        .collect();
    let header = [
        "kind", "tier", "account", "vendor", "model", "path", "maker", "price", "list $", "zones",
        "pools", "runnable", "status", "why not",
    ];
    print!("{}", table::render(&header, &rows));
    match market {
        Some(market) => println!(
            "list $: what a million tokens read / written cost those who pay by use, on {} (see `cai models`)",
            market.day()
        ),
        None => eprintln!("cai: {NO_LIST_PRICES}"),
    }
    Ok(ExitCode::SUCCESS)
}

fn show_free(places: &Places, kind: Option<&str>, json: bool) -> Result<ExitCode> {
    let entries = places.free()?;
    let free = caif::filter_by_kind(&entries, kind);
    if json {
        return print_json(&free);
    }
    let rows: Vec<Vec<String>> = free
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
    print_table(
        &[
            "vendor", "kinds", "renewal", "claim", "trains", "what", "limits",
        ],
        &rows,
    )
}

fn job(places: &Places, job: JobCmd) -> Result<ExitCode> {
    match job.action {
        Some(JobAction::Plan(args)) => return plan(places, *args),
        Some(JobAction::Climb(args)) => return climb(places, *args),
        Some(JobAction::Schema { message }) => {
            let known = caic::work_contract::SCHEMAS.iter();
            let schema = known.filter(|(name, _)| *name == message).map(|(_, s)| s);
            schema.for_each(|text| print!("{text}"));
            return Ok(ExitCode::SUCCESS);
        }
        None => {}
    }
    let order = match (job.file.request, job.ask) {
        (Some(file), _) => JobOrder::File(file),
        (None, ask) => {
            let missing = "is missing, as the arguments should have said";
            JobOrder::Asked(Box::new(Ask {
                kind: ask.kind.context(missing)?,
                zone: ask.zone.context(missing)?.into(),
                brief: ask.brief,
                inputs: ask.inputs,
                tier: ask.tier,
                model: ask.model,
                exclude_makers: ask.exclude_makers,
                seed: ask.seed,
                want: ask.want,
                count: ask.count,
                aspect: ask.aspect,
                min_width: ask.min_width,
                language: ask.language,
                voice: ask.voice,
                manner: ask.manner,
            }))
        }
    };
    cai::job::run(cai::job::JobArgs {
        order,
        passing: Passing::new()?,
        out: job.out,
        cage: job.cage.context("--cage or CAI_CAGE is missing")?,
        runs: places.journal(job.runs, "runs.jsonl"),
        wanted: job.file.wanted,
        catalog: places.catalog_with_accounts()?,
        ledger: places.ledger(),
        harnesses: places.cards()?,
        prompt_sheets: places.prompt_sheets(),
        launcher_dirs: places.launcher_dirs()?,
        order_id: format!("o-{}-{}", s::now_secs(), std::process::id()),
    })
}

fn plan(places: &Places, args: PlanArgs) -> Result<ExitCode> {
    let catalog = places.catalog_with_accounts()?;
    let max_age = args.wish.max_age;
    let order = Order {
        runnable_only: !args.include_unrunnable,
        ..args.wish.order()?
    };
    // Only the plans this order could draw on are asked: some take a minute to answer.
    let mut targets = catalog.pool_targets();
    targets.retain(|target| {
        let tiers = catalog.kinds.get(&order.kind).map(|kind| &kind.tiers);
        let mut candidates = tiers
            .into_iter()
            .flatten()
            .flat_map(|tier| &tier.candidates);
        candidates.any(|candidate| candidate.account == target.account)
            && catalog.accounts[&target.account]
                .zones
                .contains(&order.zone)
    });
    let ledger = places.ledger();
    let snap = ledger.observe_all(&targets, max_age, args.timeout)?;
    let plan = m::match_order(&catalog, &order, &snap.pools, &ledger, s::now_secs())?;
    if args.json {
        return print_json(&plan);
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
                or_dash(of.tier.clone()),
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
        let header = ["tier", "account", "model", "path", "price", "pools"];
        print!("{}", table::render(&header, &rows));
    }
    if !plan.skipped.is_empty() {
        println!("passed over:");
        for line in run::by_reason(&plan.skipped) {
            println!("  {line}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn climb(places: &Places, args: ClimbArgs) -> Result<ExitCode> {
    let mut catalog = places.catalog_with_accounts()?;
    let ledger = places.ledger();
    let now = s::now_secs();
    let pid = std::process::id();
    let order_id = args.order_id.unwrap_or_else(|| format!("o-{now}-{pid}"));
    let slice_id = args.slice_id.unwrap_or_else(|| order_id.clone());
    let request_id = args.request_id.unwrap_or_else(|| format!("r-{now}-{pid}"));
    let max_age_secs = args.wish.max_age;
    let mut order = args.wish.order()?;
    // The gate looks at the folder, and only a model with tools leaves anything there: one that is
    // asked directly would answer well and fail all the same.
    order.tools = true;
    if !matches!(
        order.price_limit,
        PriceLimit::NothingExtra | PriceLimit::FreeOnly
    ) {
        bail!(
            "`cai job climb` starts nothing that costs extra (nothing-extra or free-only): paid \
             work goes through `cai job --request`, which asks for approval first"
        );
    }
    if let Some(model) = &args.model {
        let Some(profile) = catalog.kinds.get_mut(&order.kind) else {
            bail!(catalog.unserved(&order.kind));
        };
        run::only_model(profile, model).map_err(anyhow::Error::msg)?;
    }
    let cage = start::cage_choice(args.cage.cage, args.cage.no_cage)?;
    // The cage takes an absolute path that no link leads to.
    let dir = match cage {
        Some(_) => args
            .dir
            .canonicalize()
            .with_context(|| format!("cannot open {}", args.dir.display()))?,
        None => args.dir,
    };
    let opts = RunOptions {
        order_id: order_id.clone(),
        slice_id: slice_id.clone(),
        request_id: request_id.clone(),
        step: None,
        harnesses: places.cards()?,
        wait_max_secs: args.wait_timeout,
        launcher_dirs: places.launcher_dirs()?,
        named_model: args.model.is_some(),
        order,
        brief_path: args.brief,
        gate: args.gate,
        dir,
        timeout_override: args.timeout,
        gate_timeout: args.gate_timeout,
        runs_path: places.journal(args.runs, "runs.jsonl"),
        quota_timeout: args.quota_timeout,
        max_age_secs,
        cage,
        answer_gate: false,
        progress: Some("cai job climb"),
    };
    let _passing = Passing::new()?;
    let records = run::execute(&catalog, &ledger, &opts)?;
    println!("order {order_id}  slice {slice_id}  request {request_id}");
    for r in &records {
        println!("attempt {}  {}  {}", r.attempt, r.offer, run::ended(r));
    }
    Ok(match records.last() {
        Some(last) if last.pass => ExitCode::SUCCESS,
        _ => ExitCode::from(1),
    })
}

fn show_quota(places: &Places, max_age: u64, timeout: Option<u64>, json: bool) -> Result<ExitCode> {
    let targets = places.catalog_with_accounts()?.pool_targets();
    let snap = places.ledger().observe_all(&targets, max_age, timeout)?;
    if json {
        return print_json(&snap);
    }
    let left = |p: &o::PoolObservation| match (p.left, p.status) {
        (Some(v), _) if p.unit == "percent" => format!("{}%", fmt_num(v)),
        (Some(v), _) => format!("{} {}", fmt_num(v), p.unit),
        (None, o::ObservationStatus::Error) => {
            let detail = p.error.map(|e| e.to_string());
            format!("error: {}", detail.unwrap_or_else(|| "failed".into()))
        }
        (None, o::ObservationStatus::ActivityOnly) => "activity only".into(),
        (None, o::ObservationStatus::NoMeter) => "no meter".into(),
        (None, o::ObservationStatus::Ok) => "-".into(),
    };
    let rows: Vec<Vec<String>> = snap
        .pools
        .iter()
        .map(|p| {
            vec![
                p.account.clone(),
                p.pool.clone(),
                left(p),
                or_dash(p.resets_at.clone()),
                format!("{}s", p.age_secs),
                p.source.clone(),
            ]
        })
        .collect();
    let done = print_table(
        &["account", "pool", "left", "resets", "age", "source"],
        &rows,
    )?;
    if !snap.said.is_empty() {
        println!();
    }
    for (pool, why) in &snap.said {
        println!("{pool}: {why}");
    }
    Ok(done)
}

/// A part of a plan kept for work outside `cai`.
fn hold_quota(places: &Places, what: QuotaCmd) -> Result<ExitCode> {
    let ledger = places.ledger();
    match what {
        QuotaCmd::Take {
            pool,
            units,
            holder,
            pid,
            json,
        } => {
            let process = match pid {
                Some(p) => s::HolderProcess::for_pid(p)?,
                None => s::HolderProcess::parent()?,
            };
            let catalog = places.catalog()?;
            match run::take_declared_slot(&catalog, &ledger, &pool, units, &holder, process)? {
                DeclaredTakeOutcome::Granted(res) if json => print_json(&res),
                DeclaredTakeOutcome::Granted(res) => {
                    println!(
                        "granted {} on {} ({} units, holder {}, pid {})",
                        res.id, res.pool, res.units, res.holder, res.pid
                    );
                    Ok(ExitCode::SUCCESS)
                }
                DeclaredTakeOutcome::Refused(reason) => {
                    if json {
                        let refused = serde_json::json!({"granted": false, "reason": reason});
                        println!("{refused}");
                    } else {
                        eprintln!("cai: {reason}");
                    }
                    Ok(ExitCode::from(1))
                }
            }
        }
        QuotaCmd::Release {
            id,
            pool,
            holder,
            json,
        } => {
            match (id, pool, holder) {
                (Some(id), ..) => {
                    let removed = ledger.release_by_id(&id)?;
                    if json {
                        println!("{}", serde_json::json!({"id": id, "released": removed}));
                    } else {
                        println!("{}", if removed { "released" } else { "not found" });
                    }
                }
                (None, Some(pool), Some(holder)) => {
                    let ids = ledger.release_by_holder(&pool, &holder)?;
                    if json {
                        let released =
                            serde_json::json!({"pool": pool, "holder": holder, "released": ids});
                        println!("{released}");
                    } else {
                        println!("released {} slot(s)", ids.len());
                    }
                }
                _ => bail!("provide either --id ID or both --pool P and --holder H"),
            }
            Ok(ExitCode::SUCCESS)
        }
        QuotaCmd::List { pool, json } => {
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
                return print_json(&view);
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
            print_table(&["pool", "units", "holder", "pid"], &rows)
        }
    }
}

fn add_result(places: &Places, args: AddArgs) -> Result<ExitCode> {
    let events = places.journal(args.events, "events.jsonl");
    let now = s::now_secs();
    let review = args.review;
    if let (Some(verdict), Some(order_id), Some(by)) = (review.verdict, review.order_id, review.by)
    {
        let mut event = cai::e::VerdictEvent::new(&verdict, &by, now)?;
        event.order_id = Some(order_id.clone());
        event.slice_id = review.slice_id;
        event.request_id = review.request_id;
        event.base = review.base;
        event.tip = review.tip;
        event.maker = review.maker;
        event.session_id = review.session_id;
        let _ = cai::e::append_verdict(&events, &event)?;
        println!("verdict {verdict} for order {order_id} by {by}");
        return Ok(ExitCode::SUCCESS);
    }
    let mut paths = args.paths;
    if paths.is_empty() {
        if io::stdin().is_terminal() {
            bail!("name a file or a folder with results, or send them on standard input");
        }
        paths.push("-".into());
    }
    let (mut recorded, mut already, mut refused) = (0, 0, 0);
    for path in &paths {
        let taken = cai::e::take(&events, Some(path), now)?;
        recorded += taken.recorded;
        already += taken.already;
        refused += taken.refused.len();
        for why in &taken.refused {
            eprintln!("cai: {}: not recorded: {why}", path.display());
        }
    }
    println!("{recorded} recorded, {already} already recorded");
    Ok(ExitCode::from(u8::from(refused > 0)))
}

fn show_report(
    places: &Places,
    runs: &Path,
    results: &Path,
    events: &Path,
    json: bool,
) -> Result<ExitCode> {
    let market = Market::kept(&places.state_dir())
        .map(|market| anyhow::Ok((market, places.catalog()?)))
        .transpose()?;
    let offers = report::summarize_priced(runs, results, events, |used| {
        let (market, catalog) = market.as_ref()?;
        market.cost_of(catalog, used)
    })?;
    let day = market.map(|(market, _)| market.day());
    let pieces = judged::judged(runs, results, &[events])?;
    // Both read the same journals, so a broken line is named once.
    for broken in &offers.broken_lines {
        eprintln!(
            "cai: {}:{}: ignored broken line ({})",
            broken.path.display(),
            broken.line,
            broken.reason
        );
    }
    if json {
        return print_json(&serde_json::json!({
            "offers": offers.rows,
            "judged": pieces.rows,
            "judged_unknown_requests": pieces.unknown_requests,
            "list_prices_of": day,
        }));
    }
    if offers.rows.is_empty() && pieces.rows.is_empty() {
        println!("no runs recorded");
        return Ok(ExitCode::SUCCESS);
    }
    let cost = |v: Option<f64>| or_dash(v.map(market::dollars));
    let rows: Vec<Vec<String>> = offers
        .rows
        .iter()
        .map(|r| {
            let first_pass = match r.first_pass_rate {
                Some(pct) => format!("{pct:.0}% ({}/{})", r.first_passes, r.first_attempts),
                None if r.attempts == 0 && r.runs_in_flight > 0 => "N/A (in flight)".into(),
                None if r.attempts == 0 => "N/A (never ended)".into(),
                None => "N/A (retry only)".into(),
            };
            vec![
                r.kind.clone(),
                r.tier.clone(),
                r.offer.clone(),
                r.attempts.to_string(),
                first_pass,
                or_dash(r.median_seconds.map(|s| format!("{s:.1}s"))),
                cost(r.cost_per_passed_gate),
                cost(r.cost_per_landed_when_started_here),
                r.landed_orders.to_string(),
                format!("{:.1}", r.review_rounds_per_order),
            ]
        })
        .collect();
    if !rows.is_empty() {
        let header = [
            "kind",
            "tier",
            "offer",
            "attempts",
            "first-pass",
            "median s",
            "list $/pass",
            "list $/landed",
            "landed",
            "rounds/order",
        ];
        print!("{}", table::render(&header, &rows));
        match day {
            Some(day) => println!(
                "list $: what the tokens cost those who pay by use, at the prices of {day}. Free \
                 offers and plans cost nothing extra."
            ),
            None => eprintln!("cai: {NO_LIST_PRICES}"),
        }
        let asked: Vec<String> = offers
            .rows
            .iter()
            .filter(|r| r.review_runs > 0)
            .map(|r| format!("{} {} ({})", r.review_runs, r.kind, r.offer))
            .collect();
        if !asked.is_empty() {
            println!(
                "Attempts ordered to look at other work (step review): {}",
                asked.join(", ")
            );
        }
    }
    if !pieces.rows.is_empty() {
        println!("\nWhat the quality gates say:");
        print!("{}", judged::render(&pieces.rows));
    }
    if pieces.unknown_requests > 0 {
        println!(
            "{} of these lines name a request that is in no journal here.",
            pieces.unknown_requests
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn list_cases(places: &Places) -> Result<ExitCode> {
    let (cases, _unpacked) = places.cases(None)?;
    let rows: Vec<Vec<String>> = cases
        .into_iter()
        .map(|c| {
            let gate = match &c.gate {
                case::Gate::Command { .. } => "command",
                case::Gate::Findings { .. } => "findings",
                case::Gate::Answers { .. } => "answers",
            };
            vec![
                c.id,
                c.bucket,
                yes_no(c.private).to_string(),
                gate.to_string(),
                c.title,
            ]
        })
        .collect();
    print_table(&["case", "kind", "private", "gate", "title"], &rows)
}

fn run_cases(places: &Places, args: TestArgs) -> Result<ExitCode> {
    let (cases, _unpacked) = places.cases(args.case.as_deref())?;
    let opts = EvalOptions {
        account: args.account,
        model: args.model,
        access: args.access,
        timeout_override: args.timeout,
        results_path: places.journal(args.results, "results.jsonl"),
        units: args.units,
        holder: args.holder,
        quota_timeout: args.quota_timeout,
        max_age_secs: args.max_age,
        harnesses: places.cards()?,
        launcher_dirs: places.launcher_dirs()?,
        cage: start::cage_choice(args.cage.cage, args.cage.no_cage)?,
    };
    let _passing = Passing::new()?;
    let done = run::eval_cases(
        &places.catalog_with_accounts()?,
        &places.ledger(),
        &cases,
        &opts,
    )?;
    for rec in &done.records {
        println!(
            "{}  {}  {:.1}s  {}{}",
            rec.case,
            if rec.pass { "PASS" } else { "FAIL" },
            rec.seconds,
            rec.detail,
            rec.error.map(|e| format!("  [{e}]")).unwrap_or_default()
        );
    }
    for (case, reason) in &done.refused {
        eprintln!("{case}  not run: {reason}");
    }
    // A case that gave no result is no success, whatever the others did.
    Ok(if done.records.iter().any(|rec| !rec.pass) {
        ExitCode::from(1)
    } else if !done.refused.is_empty() {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

fn show_rules(places: &Places, what: PromptCmd) -> Result<ExitCode> {
    let PromptCmd::Rules { model, kind, json } = what;
    let catalog = places.catalog()?;
    let sheets = cai::prompt::sheets(places.prompt_sheets().as_deref(), &catalog.kinds_vocab)?;
    let doc = cai::prompt::query(&catalog, &sheets, kind.as_deref(), model.as_deref())?;
    if json {
        return print_json(&doc);
    }
    print!("{}", cai::prompt::render(&doc));
    Ok(ExitCode::SUCCESS)
}

fn show_harnesses(places: &Places, json: bool, check: bool) -> Result<ExitCode> {
    let cards = places.cards()?;
    if check {
        let missing = cai::h::missing_launchers(&cards, &places.launcher_dirs()?, None);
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
        return Ok(ExitCode::from(u8::from(!missing.is_empty())));
    }
    if json {
        return print_json(&cards);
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
    print_table(&["harness", "binary", "model_flag", "quota_reading"], &rows)
}

fn import(models_dev: &Path, litellm: &Path, fetched_at: &str) -> Result<ExitCode> {
    let read = |path: &Path| {
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
    };
    let report = cai::i::import_with_report(&read(models_dev)?, &read(litellm)?, fetched_at)?;
    let mut out = BufWriter::new(io::stdout().lock());
    for row in &report.rows {
        serde_json::to_writer(&mut out, row).context("serialize imported model row")?;
        out.write_all(b"\n").context("write imported model row")?;
    }
    out.flush().context("flush imported model rows")?;
    Ok(ExitCode::SUCCESS)
}

fn run_cli(cli: Cli) -> Result<ExitCode> {
    let places = &cli.places;
    match cli.command {
        Cmd::Kinds { shape, json } => show_kinds(places, shape.as_deref(), json),
        Cmd::Models(wanted) => show_models(places, &wanted),
        Cmd::Offers {
            what: Some(OffersCmd::Free { kind, json }),
            ..
        } => show_free(places, kind.as_deref(), json),
        Cmd::Offers {
            what: None,
            kind,
            tier,
            cage,
            json,
        } => show_offers(
            places,
            kind.as_deref(),
            tier.as_deref(),
            cage.as_deref(),
            json,
        ),
        Cmd::Job(args) => job(places, *args),
        Cmd::Quota {
            what: Some(what), ..
        } => hold_quota(places, what),
        Cmd::Quota {
            what: None,
            max_age,
            timeout,
            json,
        } => show_quota(places, max_age, timeout, json),
        Cmd::Result {
            what: ResultCmd::Add(args),
        } => add_result(places, *args),
        Cmd::Result {
            what:
                ResultCmd::Report {
                    json,
                    runs,
                    results,
                    events,
                },
        } => show_report(
            places,
            &places.journal(runs, "runs.jsonl"),
            &places.journal(results, "results.jsonl"),
            &places.journal(events, "events.jsonl"),
            json,
        ),
        Cmd::Test {
            what: TestCmd::List,
        } => list_cases(places),
        Cmd::Test {
            what: TestCmd::Run(args),
        } => run_cases(places, *args),
        Cmd::Prompt { cmd } => show_rules(places, cmd),
        Cmd::Admin {
            what: AdminCmd::Harnesses { json, check },
        } => show_harnesses(places, json, check),
        Cmd::Admin {
            what:
                AdminCmd::Import {
                    models_dev,
                    litellm,
                    fetched_at,
                },
        } => import(&models_dev, &litellm, &fetched_at),
    }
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

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::{Command, CommandFactory};

    /// Whoever reads `--help` knows nothing else about an option.
    #[test]
    fn every_command_and_option_says_what_it_is() {
        fn collect(cmd: &Command, above: &str, silent: &mut Vec<String>) {
            let path = format!("{above} {}", cmd.get_name());
            if cmd.get_about().is_none() {
                silent.push(path.clone());
            }
            for arg in cmd.get_arguments() {
                if arg.get_help().is_none() && arg.get_long_help().is_none() {
                    silent.push(format!("{path} {}", arg.get_id()));
                }
            }
            for sub in cmd.get_subcommands() {
                collect(sub, &path, silent);
            }
        }
        let mut silent = Vec::new();
        collect(&Cli::command(), "", &mut silent);
        assert!(silent.is_empty(), "without a description: {silent:#?}");
    }
}
