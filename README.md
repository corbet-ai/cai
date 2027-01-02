# cai

The root of `corbet-ai`: where cloud AI resources enter the stack.

Tools above `cai` place an **order** (kind, tier, order type, zone, price limit) instead of naming a
model. An executable **offer** (`model x vendor x account x access path x quota pools x price x
zones`) is always derived at runtime from what is declared.

One Rust crate, one binary `cai`. The library crates (`caib`, `caie`, `caih`, `caii`, `cai-m`,
`caio`, `caip`, `cais`, `caiu`, `caif`, `caic`) live in their own repositories and are pulled as
pinned git dependencies.

## What is declared, and where

What is the same for everybody comes with the program; an option names other files instead:

| What | From | Option |
|---|---|---|
| Vendors: models, makers, ways to reach them | [`caiv`](https://git.corbet.ch/corbet-ai/caiv) | `--vendors DIR` |
| Kinds of work | [`caip`](https://git.corbet.ch/corbet-ai/caip) | `kinds.toml` in the folder of the profiles adds further ones |
| Prompt sheets: how a model wants to be asked | `caip` | `--prompt-sheets DIR`, or `prompt` in the folder of the profiles |
| Harness cards: how a program is started | [`caih`](https://git.corbet.ch/corbet-ai/caih) | `--harnesses-dir DIR` |
| Free allowances on the market | [`caif`](https://git.corbet.ch/corbet-ai/caif) | `--farm FILE` |
| Test cases whose answer is known | `cases/` here | `--cases DIR` |

Who has an account, and who is tried for which work, nobody can know but you. `cai` looks for both
in `$XDG_CONFIG_HOME/cai` (usually `~/.config/cai`); `examples/` holds a set to start from:

| Folder | Option | What it says |
|---|---|---|
| `accounts/<account>.toml` | `--accounts DIR` | The vendor, how it is paid (`free`, `subscription`, `metered`, `credits`), who may see what is sent there, its quotas, the reserve that is never touched, and how the rest of a quota is read |
| `profiles/order.toml` | `--profiles DIR` | The order in which accounts are tried |
| `profiles/kinds/<kind>.toml` | | Who is tried for a kind of work, tier by tier |

## Build and checks

```sh
CARGO_TARGET_DIR=./target cargo fmt --check
CARGO_TARGET_DIR=./target cargo clippy --all-targets -- -D warnings
CARGO_TARGET_DIR=./target cargo test
proof/run.sh
```

## Commands

One form: `cai`, then the thing, then what you want to know or do. `--help` says everything
about each of them.

```sh
cai kinds                                  # the kinds of work
cai models                                 # the models we have: what each can do, price, sellers
cai models NAME                            # one model with everyone who sells it or gives it away
cai models --writes image --reads text     # the whole market, searched by what a model can do
cai offers [--kind K]                      # who can do one, in the order they are tried
cai offers free                            # free allowances on the market
cai job --kind K --zone Z --brief FILE     # have a piece of work done
cai job --request FILE --out DIR           # the same, for programs
cai job plan --kind K --zone Z             # who would get it now; starts nothing
cai job climb --kind K --zone Z --brief FILE --gate CMD    # offer after offer until CMD passes
cai job schema [job-request|receipt|result|outcome]        # the form of the messages
cai quota                                  # what is left of every plan
cai quota take|release|list                # keep a part of one for work outside cai
cai result add PATH...                     # record how pieces of work turned out
cai result report                          # see it, per offer and per model
cai test list
cai test run --account A --model M         # try a model on cases whose answer is known
cai prompt rules [MODEL] [--kind K]        # how a model wants to be asked
cai admin harnesses [--check]
cai admin import MODELS_DEV LITELLM TIME
```

The journals `runs.jsonl`, `results.jsonl`, `events.jsonl` and `quota.jsonl` (every reading of a
quota that was taken) lie in the state directory (`--state-dir`, usually `$XDG_STATE_HOME/cai`).

### The market

`cai models` is the one view of what there is: every model of the public lists of models.dev and
LiteLLM, what it reads and writes, whether it can use tools, what it costs, who sells it, who gives it away
(the farm of `cai offers free`), and which of our accounts have it. Without a question it shows those we
have; with one it searches the whole market (`--reads`, `--writes`, `--tools`, words of the name): ours
first, then what is given away, then the cheapest. One model alone is shown with every seller, and with what
the quality gates said of its work for us.

- A price is what the maker of the model asks, in US dollars for a million tokens read / written, or for the
  piece (a picture, a second of film). Where the maker names none it is that of the seller in the middle,
  marked `~`.
- The lists are fetched whole by `curl`, at most once a day and by this command alone, so nobody outside
  learns which model was asked for. What is made of them is kept as `market.json` in the state directory;
  without the network the old copy serves.
- `cai offers` shows the same price beside each offer (`list $`), for comparing what a plan or a free offer
  replaces. It reads the kept copy only. Where an offer calls a tool that makes the picture, no price is
  shown: that of the model which calls it would mislead.
- A model of ours is found on the lists by `listed_as` in its vendor's sheet (`caiv`).

### An order

```sh
cai job --kind text-generation --zone public --brief order.md
cai job --kind text-to-image --zone public --brief hat.md --want image/png --aspect 3:4 --out hat
cai job --kind automatic-speech-recognition --zone confidential --input talk.mp3 --language de
cai job --kind text-to-speech --zone public --brief tale.txt --want audio/flac --voice kore --out tale
```

`--zone` says who may see the brief and the files that go with it; nobody guesses it. `--input
FILE=ROLE` adds files for the model; work on a picture (`image-text-to-text`, `image-text-to-image`)
or a recording is refused without one. `--language` says what is spoken in the recording; a model
that has to guess it may guess wrong. Where a model takes no text there is no brief to give.
Of a text that is to be spoken the brief is that text, and every word in it is heard: how it should
sound goes into `--manner`, in a few words. `--voice` names who speaks (`caig voices` lists the
names); for a talk it is given for each as `SPEAKER=NAME`, and every turn of the text begins with
its speaker and a colon. A text longer than the model can speak in one go is refused before
anything runs, since the model would leave out sentences without a word about it: give it in parts.
`--model` asks for that model or nothing, `--tier` for a tier of the kind.
Without `--out` the answer is printed and nothing stays but the lines in the journal; standard error
then ends with the model and the id of the request, which is what a quality gate names when it
judges the answer.

A program that keeps ids and hashes of its own sends a job request of the work contract instead
(`cai job schema`). Flags are made into the same request, so both forms pass the same checks. A
request that breaks a rule is refused with one line per wrong field.

Everything runs through `--cage`, or the program `CAI_CAGE` names. The first attempt works in
`DIR/work`, each further one in a fresh `DIR/work2`, `DIR/work3`, ...: the brief (with a list of
the inputs added) as `brief.md` and the inputs below `inputs/`, copied after their hashes check
out, so no attempt sees what an earlier one left. Beside them lies `order.json`, the same as data
(`kind`, `brief`, `inputs`, `want`, `seed`), for a program whose model takes no instructions, such
as one that writes down speech or speaks a text: there the brief stands as it came, with nothing
added. The answer of a completed job lands in
`DIR/answer.txt`, what is to be said about it in `DIR/result.json`. The journal records every
attempt with the request's `order_id`, `slice_id` and `request_id`, and never the answer. Free and
plan offers come first; paid work needs a person's yes (below). Work in a repository, an unknown
kind or an unknown tier get a `no_offer` result. No tier, or an empty one, is the default tier of
the kind. The result names the model and the usage of the last attempt; the journal has them all.
Exit 0 when completed, 1 when a result was written with anything else, 2 when nothing ran and
there is no result.

A result that is not `completed` says why in `reason`: one line in our own words, the same that
goes to standard error. After failed attempts it names what each of them missed, with the measured
value and the wanted one (`aspect: 864x1152, wanted 4:5; min_width: 864, wanted 1080`). When
nobody took the order it says first whether that is about now or about the order, then what speaks
against each offer. "Not now" has a `retry_after` and the `failure_class` `quota` (used up, or
busy) or `transport` (what is left could not be read); `none` means that nobody here can do the
order as it stands. An order that waits says once what for and until when. Nothing a model or its harness
wrote is repeated there. Standard error has more for the person who reads it: after a failed
attempt the last words of the harness (`it said: ...`), without what looks like a key. Of one that
did its work only the lines are passed on that start with `note: `: a part of a recording, say,
that could not be made out.
`failure_class` says what helps: `quota` (a limit is reached) and `transport` (the line or the
provider is down) go away with time, `auth` needs a login, `refused` (a filter turned it down)
needs another order, and `harness` is everything else.

Paid work: a request with a `price_limit` for which no free or plan offer is left becomes a
question to an approval service (`CAI_APPROVAL_URL`, this computer only; the caller's secret in
the file `CAI_CALLER_FILE` names). `cai job` prints the link to the question, waits without any
model running, and starts nothing before a person has said yes there. No flag, brief or request
field counts as a yes. The service calls the provider and books the cost; `price_limit` can only
lower what the person allowed. A call with an unclear end is never repeated. Whoever gives up
after a yes ends the approval. `--wanted` describes the work for the price (kind of output, size,
number of calls). Without `CAI_APPROVAL_URL` paid work is `no_offer`.

### Directly or through a harness

A question that brings all it needs goes to the provider directly: seconds, and a few hundred
tokens. A harness is a program around the model with tools to read, run and write; it first tells
the model its own rules, some 12,000 tokens. `cai job` takes a harness where tools are needed:

- the kind of work asks for them (`tools = true` in its profile);
- something else is wanted than words or one file that is text (a page, a drawing in SVG, JSON);
- a file comes along that no model reads by itself, such as an archive, sound or film, or the
  files are more than 20 MB or more than any model can read at once. Where the kind of work is
  about recordings, every file that is no text, picture or PDF is one, a film too, and goes to a
  model that listens (`inputs = ["audio"]` in its sheet), however large it is.

The order does not name the way and the result looks the same. A model that can be asked both ways
has the direct one first in its vendor sheet. A picture or a PDF goes only to a model that reads
it (`inputs` in the sheet). How much a model must be able to read at once is reckoned from the
brief and the files, about three bytes for a token, so nothing is sent where it does not fit.
Where a provider cannot be reached, its other models are passed over in this order.

### Files instead of an answer

A request with `want` (`--want`) orders files. A kind that makes nothing but pictures, sound or
films is refused without it: the words of its model would pass for the picture. The brief gets a
short section saying what is wanted (and `seed`, when given; for text jobs `seed` is appended on its
own) and where it goes. A model with tools puts the finished files into `files/`; those are the
answer, with or without words. A model that is asked directly gives the file as its answer; a code
fence around it, or talk before and after a single block that fits, is left out. An attempt fails,
and the next offer is tried, unless `files/` holds exactly `count` plain files (no links, no
folders), or the answer is one, that are of one of the `media_types`:

| Told by | Types |
|---|---|
| their first bytes | PNG, JPEG, WebP, MP3, WAV, FLAC, OGG, MP4, WebM, PDF |
| how the text begins | SVG, HTML, WebVTT |
| reading it whole | JSON |
| the wish, for any other text in UTF-8 | Markdown, CSV, CSS, plain text |

Checked besides: for pictures `aspect` (within 1%), `min_width`, `width` and `height` from the
file's header; for WAV and FLAC `seconds` (within 5%). `seed`, `tempo`, `sound`, `language`,
`voice`, `speakers`, `manner`, the size of a drawing or a film and the length of MP3, OGG, MP4 and
WebM are asked for in words only and not checked. On a completed job, every wish that was not checked is named on
standard error, one line each (`cai job: not checked: <name>`), as the result contract has no
field for it. What a model can never make is not tried: where its prompt sheet lists the shapes it
makes, and their sizes, an order for another shape or for other pixels passes that offer over, and
is `no_offer` at once when none is left. The same holds for a brief of more characters than the
sheet allows, and for `seconds` where the sheet says that a length cannot be set. A limit that is not known holds nobody back. Three
models that leave the same wrong number of files did what the brief says, against the wish: the
order ends there with that reason, instead of asking everybody. Accepted files land in
`DIR/files/` under plain names and are listed in `outputs` with what was measured. If none of
`media_types` can be recognised, the answer is `no_offer`. `seed` is put into the brief,
but no harness reports one yet, so no result claims it. Where a model has its pictures drawn by
another service, left no file and says that this service failed, the attempt is journaled as the
failure of a provider (`provider_error`) and not as bad work of the model.

### The cage

A harness is a program with the rights of the account that starts it, and the model behind it may
belong to anybody. The cage is a program that starts it with nothing but its folder and its own
login: `PROGRAM <work folder> <harness argv...>`, as the `cage` of `caih` does. `cai job` always
needs one. `cai job climb` and `cai test run` take it from `--cage` or `CAI_CAGE`, and start without
one only when told `--no-cage`. The gate goes through it too (as `sh -c CMD`): it runs what the model wrote.
A harness that takes the brief as a file finds a copy in its folder while it runs, fresh for each
attempt and gone before the gate looks; no file of the caller's is written over for it.

What `cai` keeps only while it works lies in one folder of the temporary directory, closed to other
accounts: copies of the brief and, without `--out`, the whole work. It goes when the command is
over, and also when the command is killed: a second process waits for its end and clears the
folder. A folder named with `--out` is the caller's. The brief stays in it, as `work/brief.md` and in
`work/order.json`, also where nothing was done; whoever sends confidential text removes it.

`SIGINT` and `SIGTERM` are passed on to the harness with all that belongs to it. What has not ended
after two seconds is killed, and the order is written down as `cancelled`. Before an attempt has
begun the command simply ends.

An offer that cannot be started on this machine is passed over before it gets a slot or a reading
of its quota: its harness has no card for the model, its launcher is not installed, or the cage has
no settings for it (`PROGRAM --list` names those it knows; a cage that does not answer speaks
against nobody). `cai offers` shows the reason under "why not", and an order says it on standard
error. Where a cage starts nothing after all, it writes why into the file `CAGE_REFUSAL`
names. That is journaled as `start_failed`, which counts against no model.

### Climbing: work in a folder, judged by a command

`cai job climb` gives one order to offer after offer until a command of yours passes. It starts
nothing that costs extra. While it runs it says on standard error which offers it passes over and
why, and how each attempt starts and ends.

Every worker starts from a harness card, offers are matched in declared order (as `order.toml`
declares it; a review-only account is never used for builds). Each offer declares parallel lanes as
data; a busy offer is skipped, never queued behind (except order type `this-tier-wait`, which polls
its named tier). The quota of an offer is read when its turn comes, not those of all accounts
beforehand. Every attempt reserves its slot(s) and lane through the slot ledger before the harness
starts, and they end with it; gate failure, harness death, or timeout steps up to the next
candidate. One JSON line per attempt lands in the journal (`--runs`, default `runs.jsonl` in the
state directory): order id, slice id (default: the order id), request id (default: a new
`r-<seconds>-<pid>` per run), kind, tier, offer, harness, maker, start, seconds, exit, gate result,
tokens and cost when the harness reports them (`null` when it does not, never invented), and the
winning attempt marked. The first line of the output names order, slice and request.

## Results

`cai result add PATH...` records how pieces of work turned out: what quality gates say (one JSON
object per piece, the form is that of `caie`), events of the media family, and the factory's
reports of how an attempt ended (`landed_commit` is what makes a piece count as landed). They may
stand mixed in files, in folders of `.json` files or on standard input. What cannot be read is
named, the rest is recorded, and the exit status is 1. Handing the same in twice does no harm.

A review of an order comes in flags: `cai result add --order-id O --slice-id S --request-id R
--verdict LAND|FIX --by <login@host>`, with `--base --tip --maker --session-id` where it is bound to
a commit range (bound verdicts count toward `rounds/order` on the starting offer).

`cai result report` answers two questions: what each offer did for the orders it got, and which
model makes which kind of piece well, by the word of the gates. The two are joined by the
`request_id` alone. Nothing is ranked here: these are the counts that statistics need.
What a quality gate asks of a model is ordered with `"step": "review"`; the report names those
attempts under the table, so that they can be watched apart from the work itself.

Its costs (`list $`) are what the tokens of a run cost those who pay by use, at the prices of `cai models`.
They compare offers fairly though none of them may cost us anything. The figure a harness gives is not used:
Claude Code counts every model it does not know as if it were a Claude.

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

No timer runs inside `cai`. A plan is asked by `cai quota`, and by an order that has to know what is
left when the last reading no longer tells: it is older than five minutes (`--max-age`), or what
ended since might have used up a tenth of what was free. Asking takes 3 to 23 seconds and more on a
busy machine; the order waits for it. After an error the plan is asked once more. If that fails too,
nobody knows what is left, and for a minute no order goes to this plan.

Many an answer takes less time than asking the plan. So nobody asks when a run has ended: what it
may have drawn is taken off until the next reading. Readings are kept with their age in
`<state_dir>/observe-cache.json`. The JSON schema is defined by `caio` and is the single interface
for desktop bars, web dashboards, and the separate optimiser.

How a plan is read is said in its account file, under `[pools.observer]`. The README of `caio` tells
which ways there are.

## Security invariants

- **No briefs in argv:** `{brief}` is rejected at load time. Prompts are written to a mode-0600
  temp file outside the working directory and delivered via stdin or `{brief_file}`. In a cage
  `{brief_file}` is a copy in the working directory, which is all the harness sees.
- **Who may see it is said each time:** `--zone` has no default. An order whose zone was only
  assumed could hand private text to a free service that keeps what it is sent.
- **Minimal environment and clean `PATH`:** subprocesses start with `env_clear()`, a small allowlist
  of non-secret variables, and a `PATH` with every empty or relative component stripped.
- **No free text in records, cache, results, or stdout:** errors are structured enums (`kind` plus optional
  `exit_code` or `length` for `unparsable`), window labels come solely from declared pool ids, and
  reset times are strictly parsed as RFC 3339 timestamps or dropped. No heuristic redaction is used.
- **Account-declared reserves and fail-closed capacity:** `protected_reserve`, `max_age_secs`
  (default 900s), and `unmetered` come solely from the file of the account. Stale, missing, or failed observations mean
  unknown capacity and grant no slot or match except on pools declared `unmetered = true`.
- **Single state lock, per-pool sequence order, and liveness-based reservations:** ONE exclusive
  lock (`state.lock`) guards both `observe-cache.json` and `slots.json`. `take` reads the newest
  balance from cache, checks its age, takes off what is held and what ended since, checks the
  declared reserve, and grants under that lock. Publish order is a per-pool sequence number (`seq`).
  Reservations record holder PID and process start time and never expire while their holder lives.
  Where the provider said that a limit is reached, the reading is void before the slots are free.
- **Strict harness parsing:** object-valued `error` fields and malformed promised JSON always
  produce an error and never pass silently.
- **Safe maker exclusion:** routed pool offers declare `maker = "routed"` and
  `possible_makers = ["any"]` and are excluded whenever `--exclude-maker` is requested. Any other
  offer needs a certain maker: the one its launch declares, or, for a launch that starts whatever
  model it is given, the one beside the model in the vendor sheet.
- **Pinned test gates:** the duration fixture pins both `Cargo.toml` and `tests/duration.rs` and
  invokes the named test target (`cargo test --offline --test duration`).

## Not here

No optimiser, no dynamic ranking, no credential storage, no background polling daemon.
