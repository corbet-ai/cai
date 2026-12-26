# cai

The root of `corbet-ai`: where cloud AI resources enter the stack.

Tools above `cai` place an **order** (kind, tier, order type, zone, price limit) instead of naming a
model. An executable **offer** (`model x vendor x account x access path x quota pools x price x
zones`) is always derived at runtime from declared data under `v/`, `a/`, and `p/`.

One Rust workspace, one binary `cai`, and one directory per signed letter so any letter can later
split out into its own repository:

| Letter | Kind | What lives here |
|---|---|---|
| bare (`.`) | crate (`cai`) | Root order CLI, `cai run` with post-attempt refresh and one step-up, `proof/run.sh` |
| `v/` | data | Vendors (`v/<vendor>.toml`): models, makers, context limits, access paths (`g`, `h`, `j`, `r`), argv templates |
| `a/` | data | Accounts and entitlements (`a/<account>.toml`): billing form (`free`, `subscription`, `metered`, `credits`), zones, quota pools, protected reserves, observers |
| `p/` | data | Profiles (`p/order.toml`, `p/kinds/<kind>.toml`): declared account order, per-kind tier ladders, unmeasured settings |
| `o/` | crate (`cai-o`) | Observation readers (`codexbar`, `agy-usage`, `opencode-stats`, `ccusage`), age-tracked cache, `o/SCHEMA.md` |
| `s/` | crate (`cai-s`) | Atomic file-locked slot reservation ledger (process-liveness holders, protected reserves, one-step settlement under shared `state.lock`) |
| `i/` | crate (`caii`) | Model and price catalogue importer (`cai import`: `models.dev` + `litellm` snapshots to JSON lines) |
| `m/` | crate (`cai-m`) | Strict `v`/`a`/`p` loader, offer derivation, order contract, and declared-order matching (no ranking logic) |
| `h` | crate (`caih`, external git dependency) | Harness cards (embedded in `caih`; binary, argv launch, brief delivery, model choice, timeout, token/cost reading; never a key), safe subprocess execution, structured errors, strict JSON parsing. `cai::h` is a re-export of `caih` |
| `u/` | crate (`cai-u`) | Usage journal (`u/runs.jsonl`, one line per attempt) and reporting per kind/tier/offer with verdict join |
| `e/` | crate (`cai-e`) | Verdict events (`u/events.jsonl`): `cai verdict <order> LAND\|FIX --by <reviewer>` |
| `b/` | crate (`cai-b`) | Known-answer benchmark cases (`b/cases/`), mechanical gates, eval runner, `b/results.jsonl` |

## Build and checks

```sh
CARGO_TARGET_DIR=./target cargo fmt --check
CARGO_TARGET_DIR=./target cargo clippy --all-targets -- -D warnings
CARGO_TARGET_DIR=./target cargo test
proof/run.sh
```

## Commands

Global flags: `--vendors DIR` (`v`), `--accounts DIR` (`a`), `--profiles DIR` (`p`),
`--cases DIR` (`b/cases`), `--state-dir DIR` (defaults to `$XDG_STATE_HOME/cai`).

```sh
cai offers [--kind K] [--tier T] [--json]
cai observe [--max-age SECS] [--timeout SECS] [--json]
cai slot take --pool P --units N --holder H [--pid PID] [--json]
cai slot release (--id ID | --pool P --holder H) [--json]
cai slot list [--pool P] [--json]
cai order --kind K [--tier T] [--type now-any-tier|this-tier-wait|deadline-then-upgrade] \
          [--deadline RFC3339] [--zone public|private|confidential] \
          [--price-limit free-only|included-only|any|max:N] \
          [--tools] [--min-context N] [--exclude-maker M] --dry-run [--json]
cai run --kind K [--tier T] [--type now|wait|upgrade|now-any-tier|this-tier-wait|deadline-then-upgrade] \
          [--not-maker M] [--wait-timeout SECS] [--order-id ID] [--price-limit P] \
          --brief FILE --gate 'CMD' [--dir D] [--zone Z]
cai verdict <order-id> LAND|FIX --by <reviewer> [--events u/events.jsonl]
cai report [--runs u/runs.jsonl] [--results b/results.jsonl] [--events u/events.jsonl]
cai cases
cai eval --account A --model M [--access ID] [--case ID] [--results b/results.jsonl]
cai job --request FILE --out DIR --cage PROGRAM [--runs FILE]
```

`cai job` takes one job-request file (a work-contract message), runs it through
`--cage`, or the program `CAI_CAGE` names (every harness start is `PROGRAM <DIR/work> <harness argv...>`, working
directory `DIR/work`), and writes one result file `DIR/result.json`. The brief
and its inputs are copied to `DIR/work/brief.md` (with a list of the inputs added) and
`DIR/work/inputs/` after their hashes check out; the answer of a completed run lands in `DIR/answer.txt`. The
journal (`runs.jsonl` in the state directory) records every attempt and never the answer. Only requests without a price limit run, and only free or
plan offers are used; paid work and work in a repository get a `no_offer`
result. The result names the model and the usage of the last attempt; the
journal has them all. Exit 0 when completed, 1 when a result was written with
anything else, 2 when nothing ran and there is no result.

`cai run` starts every worker from a harness card, matching offers in declared order
(as `p/order.toml` declares it; a review-only account is never used for builds).
Each offer declares parallel lanes as data; a busy offer is skipped, never queued behind (except
order type `wait`, which polls its named tier). Every attempt reserves its slot(s) and lane through
the slot ledger before the harness starts and settles them when it ends; gate failure, harness
death, or timeout steps up to the next candidate. One JSON line per attempt lands in the journal
(`--runs`/`--journal`, default `u/runs.jsonl`): order id, kind, tier, offer, harness, maker, start,
seconds, exit, gate result, tokens and cost when the harness reports them (`null` when it does
not, never invented), and the winning attempt marked. `cai verdict` appends `LAND`/`FIX` events
that `cai report` joins per order (cost per landed order, review rounds per order).

## Observation

No timer runs inside `cai`. `cai observe --json` reads on demand (and `cai run` refreshes the used
pool after attempt 1 before selecting a retry), caching readings with their age in
`<state_dir>/observe-cache.json`. The JSON contract is documented in `o/SCHEMA.md` and is the
single interface for desktop bars, web dashboards, and the separate optimiser.

`cai-o` uses `CodexBarCLI` (when installed via `CAI_CODEXBAR_BIN`, `.tools/codexbar/CodexBarCLI`,
or `PATH`) for `claude`, `codex`, and `opencodego`, and falls back to native `agy usage` for the
Google plan's two separate quota pools (`Gemini Models` and `Claude and GPT models`).

## Security invariants

- **No briefs in argv:** `{brief}` is rejected at load time. Prompts are written to a mode-0600
  temp file outside the working directory and delivered via stdin or `{brief_file}`.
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
