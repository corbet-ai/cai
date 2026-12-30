# cai

The root of `corbet-ai`: where cloud AI resources enter the stack.

Tools above `cai` place an **order** (kind, tier, order type, zone, price limit) instead of naming a
model. An executable **offer** (`model x vendor x account x access path x quota pools x price x
zones`) is always derived at runtime from declared data under `v/`, `a/`, and `p/`.

One Rust crate, one binary `cai`, and declared data under `v/`, `a/`, `p/`, and `cases/`. The
library crates (`caib`, `caie`, `caih`, `caii`, `cai-m`, `caio`, `cais`, `caiu`, `caif`, `caic`)
live in their own repositories and are pulled as pinned git dependencies:

| Path | Kind | What lives here |
|---|---|---|
| bare (`.`) | crate (`cai`) | Root order CLI, `cai run` with post-attempt refresh and step-up, `cai job`, `proof/run.sh` |
| `v/` | data | Vendors (`v/<vendor>.toml`): models, makers, context limits, access paths (`g`, `h`, `j`, `r`), argv templates |
| `a/` | data | Accounts and entitlements (`a/<account>.toml`): billing form (`free`, `subscription`, `metered`, `credits`), zones, quota pools, protected reserves, observers |
| `p/` | data | Profiles (`p/order.toml`, `p/kinds/<kind>.toml`): declared account order, per-kind tier ladders, unmeasured settings |
| `cases/` | data | Known-answer benchmark cases used by `cai cases` and `cai eval` |

## Build and checks

```sh
CARGO_TARGET_DIR=./target cargo fmt --check
CARGO_TARGET_DIR=./target cargo clippy --all-targets -- -D warnings
CARGO_TARGET_DIR=./target cargo test
proof/run.sh
```

## Commands

Global flags: `--vendors DIR` (`v`), `--accounts DIR` (`a`), `--profiles DIR` (`p`),
`--prompt-sheets DIR` (default: `prompt` below `--profiles`), `--cases DIR` (`cases`),
`--state-dir DIR` (defaults to `$XDG_STATE_HOME/cai`).
Journal flags default to `runs.jsonl`, `results.jsonl`, and `events.jsonl` in the state directory.

```sh
cai offers [--kind K] [--tier T] [--cage PROGRAM] [--json]
cai observe [--max-age SECS] [--timeout SECS] [--json]
cai slot take --pool P --units N --holder H [--pid PID] [--json]
cai slot release (--id ID | --pool P --holder H) [--json]
cai slot list [--pool P] [--json]
cai order --kind K --zone public|private|confidential \
          [--tier T] [--type now-any-tier|this-tier-wait|deadline-then-upgrade] [--deadline RFC3339] \
          [--price-limit nothing-extra|free-only|included-only|any|max:N] \
          [--tools] [--min-context N] [--exclude-maker M] --dry-run [--json]
cai run --kind K --zone Z --brief FILE --gate 'CMD' (--cage PROGRAM | --no-cage) [--dir D] \
          [--model M] [--tier T] [--price-limit nothing-extra|free-only] [--not-maker M] \
          [--type now|wait|upgrade|now-any-tier|this-tier-wait|deadline-then-upgrade] \
          [--wait-timeout SECS] [--order-id ID] [--slice-id ID] [--request-id ID] [--runs FILE]
cai verdict <order-id> LAND|FIX --by <login@host> --slice-id ID --request-id ID \
            [--base SHA --tip SHA --maker M --session-id SID] [--events FILE]
cai outcome [--from FILE] [--events FILE]
cai report [--runs FILE] [--results FILE] [--events FILE]
cai cases
cai eval --account A --model M (--cage PROGRAM | --no-cage) [--access ID] [--case ID] [--results FILE]
cai job --request FILE --out DIR --cage PROGRAM [--runs FILE] [--wanted FILE]
cai prompt rules [MODEL] [--kind K] [--json]
```

`cai job` takes one job-request file (a work-contract message), runs it through
`--cage`, or the program `CAI_CAGE` names (every harness start is `PROGRAM <work folder>
<harness argv...>`, working directory that folder), and writes one result file
`DIR/result.json`. The first attempt works in `DIR/work`, each further one in a fresh
`DIR/work2`, `DIR/work3`, ...: the brief (with a list of the inputs added) as `brief.md` and
the inputs below `inputs/`, copied after their hashes check out, so no attempt sees what an
earlier one left. The answer of a completed run lands in `DIR/answer.txt`. The journal
(`runs.jsonl` in the state directory) records every attempt with the request's `order_id`,
`slice_id`, and `request_id`, and never the answer. Free
and plan offers come first; paid work needs a person's yes (below). Work in
a repository, an unknown kind or an unknown tier get a `no_offer` result. No tier, or an empty
one, is the default tier of the kind. `model` asks for
that model or `no_offer`. The result names the model and the usage of the last attempt; the
journal has them all. Exit 0 when completed, 1 when a result was written with
anything else, 2 when nothing ran and there is no result.

A result that is not `completed` says why in `reason`: one line in our own words, the same that
goes to standard error. Without an offer it names what speaks against each one, after failed
attempts what each of them missed, with the measured value and the wanted one
(`aspect: 864x1152, wanted 4:5; min_width: 864, wanted 1080`). Nothing a model or its harness
wrote is repeated there.

Paid work: a request with a `price_limit` for which no free or plan offer is left becomes a
question to an approval service (`CAI_APPROVAL_URL`, this computer only; the caller's secret in
the file `CAI_CALLER_FILE` names). `cai job` prints the link to the question, waits without any
model running, and starts nothing before a person has said yes there. No flag, brief or request
field counts as a yes. The service calls the provider and books the cost; `price_limit` can only
lower what the person allowed. A call with an unclear end is never repeated. Whoever gives up
after a yes ends the approval. `--wanted` describes the work for the price (kind of output, size,
number of calls). Without `CAI_APPROVAL_URL` paid work is `no_offer`.

A request with `want` orders files. The brief gets a short section saying what is wanted (and
`seed`, when given; for text jobs `seed` is appended on its own) and
that the finished files go into `files/`. Those files are the answer, with or without words.
An attempt fails, and the next offer is tried, unless `files/` holds exactly `count` plain
files (no links, no folders) whose first bytes show one of `media_types` (PNG, JPEG, WebP,
MP3, WAV, FLAC, OGG, MP4, WebM). Checked besides: for pictures `aspect` (within 1%),
`min_width`, `width` and `height` from the file's header; for WAV and FLAC `seconds` (within
5%). `seed`, `tempo`, `sound`, `language`, `voice`, the size of film and the length of MP3, OGG,
MP4 and WebM are asked for in words only and not checked. On a completed job, every wish that
was not checked is named on standard error, one line each (`cai job: not checked: <name>`), as
the result contract has no field for it. What a model can never make is not tried: where its
prompt sheet lists the shapes it makes, and their sizes, an order for another shape or for other
pixels passes that offer over, and is `no_offer` at once when none is left. A limit that is not
known holds nobody back. Accepted files land in `DIR/files/` under plain
names and are listed in `outputs` with what was measured. If none of `media_types` can be
recognised, the answer is `no_offer`. `seed` is put into the brief, but no harness reports one
yet, so no result claims it. The failure class `refused` is not produced yet: no harness answer
is recognised as a content filter's.

### The cage

A harness is a program with the rights of the account that starts it, and the model behind it may
belong to anybody. The cage is a program that starts it with nothing but its folder and its own
login: `PROGRAM <work folder> <harness argv...>`, as the `cage` of `caih` does. `cai job` always
needs one. `cai run` and `cai eval` take it from `--cage` or `CAI_CAGE`, and start without one only
when told `--no-cage`. The gate goes through it too (as `sh -c CMD`): it runs what the model wrote.
A harness that takes the brief as a file finds a copy in its folder while it runs, fresh for each
attempt and gone before the gate looks; no file of the caller's is written over for it.

An offer that cannot be started on this machine is passed over before it gets a slot or a reading
of its quota: its harness has no card for the model, its launcher is not installed, or the cage has
no settings for it (`PROGRAM --list` names those it knows; a cage that does not answer speaks
against nobody). `cai offers` shows the reason under "why not", and `cai run` and `cai job` say it on
standard error. Where a cage starts nothing after all, it writes why into the file `CAGE_REFUSAL`
names. That is journaled as `start_failed`, which counts against no model.

### Orders with a gate

`cai run` starts nothing that costs extra. While it runs it says on standard error which offers it
passes over and why, and how each attempt starts and ends.

`cai run` starts every worker from a harness card, matching offers in declared order
(as `p/order.toml` declares it; a review-only account is never used for builds).
Each offer declares parallel lanes as data; a busy offer is skipped, never queued behind (except
order type `wait`, which polls its named tier). The quota of an offer is read when its turn comes,
not those of all accounts beforehand. Every attempt reserves its slot(s) and lane through
the slot ledger before the harness starts and settles them when it ends; gate failure, harness
death, or timeout steps up to the next candidate. One JSON line per attempt lands in the journal
(`--runs`/`--journal`, default `runs.jsonl` in the state directory): order id, slice id (default:
the order id), request id (default: a new `r-<seconds>-<pid>` per run), kind, tier, offer,
harness, maker, start, seconds, exit, gate result, tokens and cost when the harness reports them
(`null` when it does not, never invented), and the winning attempt marked. `cai run` prints order,
slice, and request on its first output line so they can be passed to `cai verdict` and
`cai outcome`. `cai verdict` appends `LAND`/`FIX` events (bound verdicts count toward
`rounds/order` on the starting offer); `cai outcome` records the factory's final outcome
(`landed_commit` is what makes `cai report` count a piece as landed).

## Prompt rules

`cai prompt rules gemini` prints how the makers want their models to be asked, each rule with
the page it was read on. The rules are the files of `caip` (`prompt/<reader>.toml`). It reads
files only: no model is started, no quota read, nothing written.

`MODEL` is a model or the beginning of its name. `--kind K` alone answers another question: who
can do this kind of work now, in the order `cai` would try them. `--json` is for programs. There
`model` is the name to put into an order and `reader` the model that reads the text in the end;
the two differ where a driver hands the text on. `offered` says whether an offer leads there.
`limits` are the known ones only, among them `aspects`, the shapes a picture can have, and
`sizes`, the pixels a shape comes in. No rules is an empty list; an unknown kind or model ends with exit 2.

## Observation

No timer runs inside `cai`. `cai observe --json` reads on demand (and `cai run` refreshes the used
pool after attempt 1 before selecting a retry), caching readings with their age in
`<state_dir>/observe-cache.json`. The JSON schema is defined by `caio` and is the
single interface for desktop bars, web dashboards, and the separate optimiser.

`caio` uses `CodexBarCLI` (when installed via `CAI_CODEXBAR_BIN`, `.tools/codexbar/CodexBarCLI`,
or `PATH`) for `claude`, `codex`, and `opencodego`, and falls back to native `agy usage` for the
Google plan's two separate quota pools (`Gemini Models` and `Claude and GPT models`).

## Security invariants

- **No briefs in argv:** `{brief}` is rejected at load time. Prompts are written to a mode-0600
  temp file outside the working directory and delivered via stdin or `{brief_file}`. In a cage
  `{brief_file}` is a copy in the working directory, which is all the harness sees.
- **Who may see it is said each time:** `--zone` has no default. An order whose zone was only
  assumed could hand private text to a free service that keeps what it is sent.
- **Minimal environment and clean `PATH`:** subprocesses start with `env_clear()`, a small allowlist
  of non-secret variables, and a `PATH` with every empty or relative component stripped.
- **No free text in records, cache, or stdout:** errors are structured enums (`kind` plus optional
  `exit_code` or `length` for `unparsable`), window labels come solely from declared pool ids, and
  reset times are strictly parsed as RFC 3339 timestamps or dropped. No heuristic redaction is used.
- **Account-declared reserves and fail-closed capacity:** `protected_reserve`, `max_age_secs`
  (default 900s), and `unmetered` come solely from `a/`. Stale, missing, or failed observations mean
  unknown capacity and grant no slot or match except on pools declared `unmetered = true`.
- **Single state lock, per-pool sequence order, and liveness-based reservations:** ONE exclusive
  lock (`state.lock`) guards both `observe-cache.json` and `slots.json`. `take` reads the newest
  balance from cache, checks age, subtracts live reservations, checks the declared reserve, and
  grants under that lock. Publish order is a per-pool sequence number (`seq`). Reservations record
  holder PID and process start time and never expire while their holder lives; settlement publishes
  the refreshed balance OR marks the pool unknown before releasing in one lock step.
- **Strict harness parsing:** object-valued `error` fields and malformed promised JSON always
  produce an error and never pass silently.
- **Safe maker exclusion:** routed pool offers declare `maker = "routed"` and
  `possible_makers = ["any"]` and are excluded whenever `--exclude-maker` is requested.
- **Pinned test gates:** the duration fixture pins both `Cargo.toml` and `tests/duration.rs` and
  invokes the named test target (`cargo test --offline --test duration`).

## Not here

No optimiser, no dynamic ranking, no credential storage, no background polling daemon.
