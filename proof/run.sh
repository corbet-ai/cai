#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export CARGO_TARGET_DIR="$ROOT/target"

echo "== cargo fmt --check =="
cargo fmt --check

echo "== cargo clippy --all-targets -- -D warnings =="
cargo clippy --all-targets -- -D warnings

echo "== cargo test =="
cargo test

echo "== cargo build =="
cargo build

CAI="$CARGO_TARGET_DIR/debug/cai"

echo "== cai offers (example accounts + --tier standalone filter) =="
EXAMPLES=(--accounts examples/accounts --profiles examples/profiles)
"$CAI" "${EXAMPLES[@]}" offers --kind agentic-coding >/dev/null
"$CAI" "${EXAMPLES[@]}" offers --kind planning --tier standard --json | python3 -I -c '
import json, sys
offers = json.load(sys.stdin)
assert len(offers) > 0
assert offers[0]["account"] == "example-free", offers[0]
assert any(o["account"] == "example-local" for o in offers)
assert any(o["account"] == "example-metered" for o in offers)
print(f"planning/standard offers: {len(offers)} (free/local/Go first verified)")
'
"$CAI" "${EXAMPLES[@]}" offers --tier deep --json | python3 -I -c '
import json, sys
offers = json.load(sys.stdin)
assert len(offers) > 0
assert all(o["tier"] == "deep" for o in offers), offers
print(f"tier-only deep offers: {len(offers)} verified")
'

echo "== cai admin import, offers free, admin harnesses, kinds =="
"$CAI" admin import tests/fixtures/models_dev.json tests/fixtures/litellm.json 2030-12-20T00:00:00Z | python3 -I -c '
import json, sys
rows = [json.loads(line) for line in sys.stdin if line.strip()]
assert len(rows) > 0 and all(r["fetched_at"] == "2030-12-20T00:00:00Z" for r in rows)
print(f"cai admin import: {len(rows)} JSON lines verified")
'
"$CAI" offers free --kind embedding --json | python3 -I -c '
import json, sys
rows = json.load(sys.stdin)
assert len(rows) > 0 and all("embedding" in r["kinds"] for r in rows)
print(f"cai offers free --kind embedding: {len(rows)} entries verified")
'
"$CAI" admin harnesses --json | python3 -I -c '
import json, sys
cards = json.load(sys.stdin)
assert len(cards) > 0
print(f"cai admin harnesses: {len(cards)} cards verified")
'
"$CAI" kinds --shape act --json | python3 -I -c '
import json, sys
rows = json.load(sys.stdin)
assert len(rows) > 0 and all(r["shape"] == "act" for r in rows)
print(f"cai kinds --shape act: {len(rows)} kinds verified")
'

echo "== cai test list =="
"$CAI" test list

echo "== cai result report (current repository logs) =="
"$CAI" result report

TMP="$(mktemp -d)"
trap 'python3 -c "import shutil,sys; shutil.rmtree(sys.argv[1])" "$TMP"' EXIT

echo "== offline fixture: v, a, p =="
mkdir -p "$TMP/v" "$TMP/a" "$TMP/p/kinds" "$TMP/bin" "$TMP/state"

cat >"$TMP/bin/mock-ok" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
# Prove model was passed and brief arrived on stdin (NEVER in argv).
case "$*" in
  *SECRET_BRIEF_TOKEN_ABC*) echo "brief leaked into argv" >&2; exit 9 ;;
esac
case "$*" in
  *"--model m-fast"*|*"--model m-strong"*) ;;
  *) echo "missing --model m-fast in argv: $*" >&2; exit 8 ;;
esac
BRIEF="$(cat)"
case "$BRIEF" in
  *SECRET_BRIEF_TOKEN_ABC*) ;;
  *) echo "missing brief token on stdin" >&2; exit 7 ;;
esac
python3 - <<'PY'
from pathlib import Path
p = Path("src/lib.rs")
if p.exists():
    t = p.read_text()
    t = t.replace("    Some(total)", "    if total == 0 && input.trim().is_empty() {\n        return None;\n    }\n    Some(total)")
    p.write_text(t)
PY
printf '{"result":"fixed","usage":{"input_tokens":10,"output_tokens":5}}\n'
EOF

cat >"$TMP/bin/mock-noop" <<'EOF'
#!/usr/bin/env bash
cat > /dev/null
printf '{"result":"no change","usage":{"input_tokens":3,"output_tokens":1}}\n'
EOF

cat >"$TMP/bin/mock-obj429" <<'EOF'
#!/usr/bin/env bash
cat > /dev/null
echo "Authorization: Basic dXNlcjpwYXNz customtok_9999999" >&2
printf '{"error":{"code":429,"type":"rate_limit_error","message":"SECRET_BRIEF_TOKEN_ABC Basic dXNlcjpwYXNz"}}\n'
EOF

cat >"$TMP/bin/mock-hang" <<'EOF'
#!/usr/bin/env bash
sleep 30
printf '{"result":"late"}\n'
EOF
chmod +x "$TMP/bin/mock-ok" "$TMP/bin/mock-noop" "$TMP/bin/mock-obj429" "$TMP/bin/mock-hang"

mkdir -p "$TMP/h/cards"
cat >"$TMP/h/cards/mock-ok-h.toml" <<'EOF'
harness = "mock-ok-h"
binary = "mock-ok"
version = "stub"
headless = "stub"
model_flag = "--model"
list_models = "none"
permissions_flag = "none"
environment = []
login = "stub"
quota_reading = "none"
notes = "proof stub card"

[[launches]]
id = "mock-ok-h-fast"
maker = "alpha"
argv = ["mock-ok", "--model", "m-fast"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 60

[[launches]]
id = "mock-ok-h-strong"
maker = "beta"
argv = ["mock-ok", "--model", "m-strong"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 60

[[launches]]
id = "run-ok"
argv = ["mock-ok", "--model", "{model}"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 60

[usage]
tokens = "stub"

[output]
flag = "json"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[exit_codes]
headless_run = "unverified"

[origin]
binary = "unverified"
version = "unverified"
headless = "unverified"
model_flag = "unverified"
list_models = "unverified"
permissions_flag = "unverified"
environment = "unverified"
login = "unverified"
quota_reading = "unverified"
notes = "unverified"

[origin.output]
flag = "unverified"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[origin.exit_codes]
headless_run = "unverified"
EOF

mkdir -p "$TMP/h/cards"
cat >"$TMP/h/cards/mock-noop-h.toml" <<'EOF'
harness = "mock-noop-h"
binary = "mock-noop"
version = "stub"
headless = "stub"
model_flag = "--model"
list_models = "none"
permissions_flag = "none"
environment = []
login = "stub"
quota_reading = "none"
notes = "proof stub card"

[[launches]]
id = "mock-noop-h-run"
argv = ["mock-noop", "--model", "{model}"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 60

[usage]
tokens = "stub"

[output]
flag = "json"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[exit_codes]
headless_run = "unverified"

[origin]
binary = "unverified"
version = "unverified"
headless = "unverified"
model_flag = "unverified"
list_models = "unverified"
permissions_flag = "unverified"
environment = "unverified"
login = "unverified"
quota_reading = "unverified"
notes = "unverified"

[origin.output]
flag = "unverified"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[origin.exit_codes]
headless_run = "unverified"
EOF

mkdir -p "$TMP/h/cards"
cat >"$TMP/h/cards/mock-429-h.toml" <<'EOF'
harness = "mock-429-h"
binary = "mock-obj429"
version = "stub"
headless = "stub"
model_flag = "--model"
list_models = "none"
permissions_flag = "none"
environment = []
login = "stub"
quota_reading = "none"
notes = "proof stub card"

[[launches]]
id = "mock-429-h-run"
argv = ["mock-obj429", "--model", "{model}"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 60

[usage]
tokens = "stub"

[output]
flag = "json"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[exit_codes]
headless_run = "unverified"

[origin]
binary = "unverified"
version = "unverified"
headless = "unverified"
model_flag = "unverified"
list_models = "unverified"
permissions_flag = "unverified"
environment = "unverified"
login = "unverified"
quota_reading = "unverified"
notes = "unverified"

[origin.output]
flag = "unverified"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[origin.exit_codes]
headless_run = "unverified"
EOF

mkdir -p "$TMP/h/cards"
cat >"$TMP/h/cards/mock-hang-h.toml" <<'EOF'
harness = "mock-hang-h"
binary = "mock-hang"
version = "stub"
headless = "stub"
model_flag = "--model"
list_models = "none"
permissions_flag = "none"
environment = []
login = "stub"
quota_reading = "none"
notes = "proof stub card"

[[launches]]
id = "mock-hang-h-run"
argv = ["mock-hang", "--model", "{model}"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 60

[usage]
tokens = "stub"

[output]
flag = "json"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[exit_codes]
headless_run = "unverified"

[origin]
binary = "unverified"
version = "unverified"
headless = "unverified"
model_flag = "unverified"
list_models = "unverified"
permissions_flag = "unverified"
environment = "unverified"
login = "unverified"
quota_reading = "unverified"
notes = "unverified"

[origin.output]
flag = "unverified"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[origin.exit_codes]
headless_run = "unverified"
EOF

cat >"$TMP/v/pool.toml" <<'EOF'
title = "Mock pool"
[[access]]
id = "run-ok"
harness = "mock-ok-h"
path = "h"
tools = true
output = "claude-json"
timeout_secs = 1800
argv = ["mock-ok", "--model", "{model}"]
brief_via = "stdin"
[[access]]
id = "run-noop"
harness = "mock-noop-h"
path = "h"
tools = true
output = "claude-json"
timeout_secs = 1800
argv = ["mock-noop", "--model", "{model}"]
brief_via = "stdin"
[[access]]
id = "run-429"
harness = "mock-429-h"
path = "h"
tools = true
output = "claude-json"
timeout_secs = 1800
argv = ["mock-obj429", "--model", "{model}"]
brief_via = "stdin"
[[access]]
id = "run-hang"
harness = "mock-hang-h"
path = "h"
tools = true
output = "claude-json"
argv = ["mock-hang", "--model", "{model}"]
brief_via = "stdin"
timeout_secs = 30
[[models]]
id = "auto"
maker = "routed"
possible_makers = ["any"]
context_tokens = 128000
access = ["run-ok", "run-noop", "run-429", "run-hang"]
EOF

cat >"$TMP/v/priv.toml" <<'EOF'
title = "Mock private vendor"
[[access]]
id = "priv-ok"
harness = "mock-ok-h"
path = "h"
tools = true
output = "claude-json"
timeout_secs = 1800
argv = ["mock-ok", "--model", "{model}"]
brief_via = "stdin"
[[models]]
id = "m-fast"
maker = "alpha"
context_tokens = 200000
access = ["priv-ok"]
quota_group = "g1"
[[models]]
id = "m-strong"
maker = "beta"
context_tokens = 1000000
access = ["priv-ok"]
quota_group = "g2"
EOF

cat >"$TMP/a/free-acc.toml" <<'EOF'
title = "Free pool"
vendor = "pool"
form = "free"
zones = ["public"]
enabled_access = ["run-ok", "run-noop", "run-429", "run-hang"]
[[pools]]
id = "free-acc/pool"
lanes = 1
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = true
[pools.observer]
kind = "none"
EOF

cat >"$TMP/a/priv-acc.toml" <<'EOF'
title = "Private account"
vendor = "priv"
form = "subscription"
zones = ["public", "private"]
enabled_access = ["priv-ok"]
[[pools]]
id = "priv-acc/g1"
quota_groups = ["g1"]
unit = "percent"
capacity = 100.0
protected_reserve = 20.0
[pools.observer]
kind = "agy-usage"
group = "Gemini Models"
argv = ["printf", "%b", "Gemini Models\talice@example.com secret\t50%\t2030-12-27T00:00:00Z\nClaude and GPT models\tFive Hour\t0%\tinvalid-reset-secret\n"]
[[pools]]
id = "priv-acc/g2"
quota_groups = ["g2"]
unit = "percent"
capacity = 100.0
protected_reserve = 10.0
[pools.observer]
kind = "agy-usage"
group = "Claude and GPT models"
argv = ["printf", "%b", "Gemini Models\talice@example.com secret\t50%\t2030-12-27T00:00:00Z\nClaude and GPT models\tFive Hour\t0%\tinvalid-reset-secret\n"]
EOF

cat >"$TMP/a/race-acc.toml" <<'EOF'
title = "Declared race account"
vendor = "priv"
form = "subscription"
zones = ["public"]
enabled_access = ["priv-ok"]
[[pools]]
id = "race-acc/shared"
quota_groups = ["g1"]
unit = "percent"
capacity = 100.0
protected_reserve = 30.0
max_age_secs = 900
[pools.observer]
kind = "agy-usage"
group = "Race Pool"
argv = ["printf", "%b", "Race Pool\tWindow\t100%\t2030-12-27T00:00:00Z\n"]
EOF

cat >"$TMP/p/order.toml" <<'EOF'
account_order = ["free-acc", "priv-acc", "race-acc"]
EOF

cat >"$TMP/p/kinds/act.toml" <<'EOF'
kind = "act"
default_tier = "fast"

[[tiers]]
id = "fast"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "free-acc"
model = "auto"
access = "run-429"
[[tiers.candidates]]
account = "free-acc"
model = "auto"
access = "run-noop"
[[tiers.candidates]]
account = "free-acc"
model = "auto"
access = "run-hang"
[[tiers.candidates]]
account = "priv-acc"
model = "m-fast"

[[tiers]]
id = "standard"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "priv-acc"
model = "m-strong"
EOF

echo "== offline cai quota --json schema & label/reset hygiene check =="
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$TMP/state" quota --json | python3 -I -c '
import json, sys
raw = sys.stdin.read()
assert "alice@example.com" not in raw, raw
assert "invalid-reset-secret" not in raw, raw
d = json.loads(raw)
assert d["schema_version"] == 1
assert "generated_at" in d
pools = {p["pool"]: p for p in d["pools"]}
assert pools["priv-acc/g1"]["left"] == 50.0
assert pools["priv-acc/g1"]["windows"][0]["label"] == "priv-acc/g1#1", pools["priv-acc/g1"]
assert pools["priv-acc/g2"]["left"] == 0.0
assert pools["priv-acc/g2"]["resets_at"] is None, pools["priv-acc/g2"]
assert pools["free-acc/pool"]["status"] == "no_meter"
for p in d["pools"]:
    for k in ["account","vendor","pool","unit","capacity","protected_reserve","left","resets_at","observed_at","age_secs","source","status","windows"]:
        assert k in p, (k, p)
    assert p["observed_at"] <= d["generated_at"], (p["observed_at"], d["generated_at"])
print("observe schema v1 + hygiene: ok")
'

echo "== offline parallel slot race test (declared pool race-acc/shared, cap 100, reserve 30, units 10 -> 7 wins) =="
RACE_STATE="$TMP/race"
RESULTS="$TMP/race.out"
# Undeclared pool and CLI reserve override must both be rejected.
if "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" \
  quota take --pool undeclared/pool --units 10 --holder p0 --pid "$$" >/dev/null 2>&1; then
  echo "FAIL: undeclared pool was accepted" >&2; exit 1
fi
if "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" \
  quota take --pool race-acc/shared --units 10 --holder p0 --reserve 0 --pid "$$" >/dev/null 2>&1; then
  echo "FAIL: --reserve override was accepted" >&2; exit 1
fi
# Before observe, metered pool has unknown capacity and must refuse slot take.
if "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" \
  quota take --pool race-acc/shared --units 10 --holder p0 --pid "$$" >/dev/null 2>&1; then
  echo "FAIL: missing observation granted a slot" >&2; exit 1
fi

# Populate fresh observation cache for race-acc/shared (left=100%, declared reserve=30%).
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" quota --json >/dev/null

for i in $(seq 1 12); do
  (
    if OUT="$("$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" \
      quota take --pool race-acc/shared --units 10 --holder "p$i" --pid "$$" --json 2>/dev/null)"; then
      printf '%s\n' "$OUT" | python3 -I -c 'import json,sys; d=json.load(sys.stdin); print(d["id"], d["holder"])' > "$TMP/race.win.$i"
      echo "WIN" >> "$RESULTS"
    else
      echo "LOSE" >> "$RESULTS"
    fi
  ) &
done
wait
WINS="$(grep -c '^WIN$' "$RESULTS" || true)"
LOSES="$(grep -c '^LOSE$' "$RESULTS" || true)"
echo "race: wins=$WINS loses=$LOSES"
test "$WINS" -eq 7
test "$LOSES" -eq 5
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" quota list --json | python3 -I -c '
import json, sys
rows = json.load(sys.stdin)
assert len(rows) == 7, len(rows)
assert all("id" not in r for r in rows), rows
total = sum(r["units"] for r in rows)
assert abs(total - 70.0) < 1e-9, total
print("parallel slot ledger (declared pool & reserve): no double spend verified")
'
read -r FIRST_ID FIRST_HOLDER < "$(ls "$TMP"/race.win.* | head -n1)"
# Releasing a live holder by --pool/--holder must be refused.
if "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" \
  quota release --pool race-acc/shared --holder "$FIRST_HOLDER" >/dev/null 2>&1; then
  echo "FAIL: live holder release by --pool/--holder was accepted" >&2; exit 1
fi
BEFORE_REL="$("$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" quota list --json | python3 -I -c 'import json,sys; print(len(json.load(sys.stdin)))')"
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" quota release --id "$FIRST_ID" >/dev/null
AFTER_REL="$("$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" quota list --json | python3 -I -c 'import json,sys; print(len(json.load(sys.stdin)))')"
test "$AFTER_REL" -eq "$((BEFORE_REL - 1))"
# A release frees the slot. Its units stay off the pool until the plan is asked again: an immediate
# retake MUST be refused.
if "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" \
  quota take --pool race-acc/shared --units 10 --holder "repl" --pid "$$" >/dev/null 2>&1; then
  echo "FAIL: slot take succeeded after explicit release without a new reading" >&2; exit 1
fi
# A reading of the same second still counts as one of before the release.
sleep 1
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" quota --json >/dev/null
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$RACE_STATE" \
  quota take --pool race-acc/shared --units 10 --holder "repl" --pid "$$" >/dev/null
echo "slot release + observe + retake (declared reserve): ok"

echo "== offline fail-closed stale observation check =="
mkdir -p "$TMP/stale_state"
python3 -I -c '
import json, sys, time
old = int(time.time()) - 1800
cache = {
  "schema_version": 2,
  "entries": {
    "priv-acc/g1": {
      "observed_epoch": old,
      "source": "agy-usage",
      "status": "ok",
      "windows": [{"left": 90.0}]
    },
    "priv-acc/g2": {
      "observed_epoch": old,
      "source": "agy-usage",
      "status": "ok",
      "windows": [{"left": 90.0}]
    }
  }
}
open(sys.argv[1], "w").write(json.dumps(cache))
' "$TMP/stale_state/observe-cache.json"
if "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$TMP/stale_state" \
  quota take --pool priv-acc/g1 --units 1 --holder h1 --pid "$$" >/dev/null 2>&1; then
  echo "FAIL: stale observation granted a slot" >&2; exit 1
fi
# An order does not go by it either. Whatever age it was told to accept, it asks a plan again whose
# account takes no reading that old.
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$TMP/stale_state" \
  job plan --kind act --zone private --max-age 3600 --json | python3 -I -c '
import json, sys, time
d = json.load(sys.stdin)
assert d["decision"]["action"] == "take", d["decision"]
kept = json.load(open(sys.argv[1]))["entries"]["priv-acc/g1"]
assert time.time() - kept["observed_epoch"] < 60, kept
print("stale observation: no slot, and an order reads anew: ok")
' "$TMP/stale_state/observe-cache.json"

echo "== offline legacy v1 cache discard check =="
mkdir -p "$TMP/v1_state"
python3 -I -c '
import json, sys, time
now = int(time.time())
now_ts = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now))
cache = {
  "schema_version": 1,
  "entries": {
    "priv-acc/g1": {
      "observed_epoch": now,
      "obs": {
        "account": "priv-acc", "vendor": "priv", "pool": "priv-acc/g1",
        "unit": "percent", "capacity": 100.0, "protected_reserve": 20.0,
        "left": 99.0, "resets_at": "legacy-secret-reset",
        "observed_at": now_ts, "age_secs": 0,
        "source": "agy-usage", "status": "ok",
        "windows": [{"label": "Weekly legacy-secret-label", "left": 99.0, "resets_at": "legacy-secret-reset"}]
      }
    }
  }
}
open(sys.argv[1], "w").write(json.dumps(cache))
' "$TMP/v1_state/observe-cache.json"
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$TMP/v1_state" \
  quota --max-age 3600 --json | python3 -I -c '
import json, sys
raw = sys.stdin.read()
assert "legacy-secret-label" not in raw, raw
assert "legacy-secret-reset" not in raw, raw
d = json.loads(raw)
pools = {p["pool"]: p for p in d["pools"]}
assert pools["priv-acc/g1"]["left"] == 50.0, pools["priv-acc/g1"]
assert pools["priv-acc/g1"]["windows"][0]["label"] == "priv-acc/g1#1", pools["priv-acc/g1"]
disk = json.load(open(sys.argv[1]))
assert disk["schema_version"] == 2, disk
print("legacy v1 cache discarded + v2 read-out derivation: ok")
' "$TMP/v1_state/observe-cache.json"

echo "== offline cai job plan checks =="
# Exclude-maker must reject routed pool `free-acc/auto`.
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$TMP/state" \
  job plan --kind act --zone public --exclude-maker alpha --json | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
assert not any(o["routed_maker"] for o in d["eligible_offers"]), d["eligible_offers"]
assert d["decision"]["action"] in ("wait", "no_eligible"), d["decision"]
print("exclude-maker routed rejection: ok")
'

# this-tier-wait with private zone and alpha excluded -> no_eligible.
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$TMP/state" \
  job plan --kind act --zone private --type this-tier-wait --exclude-maker alpha --json | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
assert d["decision"]["action"] == "no_eligible", d["decision"]
print("order this-tier-wait: ok")
'

# deadline-then-upgrade with exhausted fast tier (fresh observations!).
mkdir -p "$TMP/wait_state"
python3 -I -c '
import json, sys, time
now = int(time.time())
reset_ep = now + 86400
cache = {
  "schema_version": 2,
  "entries": {
    "priv-acc/g1": {
      "observed_epoch": now,
      "source": "agy-usage",
      "status": "ok",
      "windows": [{"left": 0.0, "resets_at_epoch": reset_ep}]
    },
    "priv-acc/g2": {
      "observed_epoch": now,
      "source": "agy-usage",
      "status": "ok",
      "windows": [{"left": 80.0, "resets_at_epoch": reset_ep}]
    }
  }
}
open(sys.argv[1], "w").write(json.dumps(cache))
' "$TMP/wait_state/observe-cache.json"
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$TMP/wait_state" \
  job plan --kind act --zone private --type deadline-then-upgrade --deadline 2020-01-01T00:00:00Z --max-age 900 --json | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
assert d["decision"]["action"] == "upgrade", d["decision"]
assert d["decision"]["to_tier"] == "standard", d["decision"]
print("order deadline-then-upgrade (upgrade): ok")
'
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$TMP/wait_state" \
  job plan --kind act --zone private --type deadline-then-upgrade --deadline 2030-12-28T00:00:00Z --max-age 900 --json | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
assert d["decision"]["action"] == "wait", d["decision"]
print("order deadline-then-upgrade (wait): ok")
'

# Price limit free-only must pick free-acc/auto (unmetered pool).
"$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --state-dir "$TMP/state" \
  job plan --kind act --zone public --price-limit free-only --json | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
assert d["chosen_offer"]["account"] == "free-acc", d
assert d["planned_slot"]["allowed"] is True
print("price-limit free-only (unmetered): ok")
'

echo "== offline cai job climb check (429 structured error + no free text + step-up + pinned gate) =="
printf "SECRET_BRIEF_TOKEN_ABC: Fix src/lib.rs so cargo test passes.\n" >"$TMP/brief.txt"
cp -r "$ROOT/cases/rote-fix-duration/crate" "$TMP/w1"
GATE="printf '%s\n' '7525744b8b25c67c71f3a437c70003e658a97f89d6bcbd87133c01718f6615ef  Cargo.toml' '05dd763187f73d821b9af473c8d53ba1976afc34abb5891e3f596c7d40cbe978  tests/duration.rs' | sha256sum -c --status && cargo test --offline --test duration --quiet"
RUNS="$TMP/runs.jsonl"
RUN_OUT="$(CAI_PATH="$TMP/bin" "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --harnesses-dir "$TMP/h/cards" --state-dir "$TMP/state" \
  job climb --zone public --no-cage --kind act --brief "$TMP/brief.txt" --gate "$GATE" --dir "$TMP/w1" --runs "$RUNS" --max-age 900 --timeout 2 --order-id o-proof-1)"
printf '%s\n' "$RUN_OUT"

python3 -I -c '
import json, sys
text = open(sys.argv[1]).read()
stdout = sys.argv[2]
for blob in (text, stdout):
    for forbidden in ("dXNlcjpwYXNz", "customtok", "SECRET_BRIEF_TOKEN_ABC"):
        assert forbidden not in blob, (forbidden, blob)
all_rows = [json.loads(l) for l in text.splitlines() if l.strip()]
first_line = stdout.splitlines()[0].split()
assert first_line[0] == "order" and first_line[1] == "o-proof-1", first_line
assert first_line[2] == "slice" and first_line[3] == "o-proof-1", first_line
assert first_line[4] == "request" and first_line[5].startswith("r-"), first_line
req_id = first_line[5]
for r in all_rows:
    assert r["order_id"] == "o-proof-1" and r["slice_id"] == "o-proof-1" and r["request_id"] == req_id, r
rows = [r for r in all_rows if not r.get("inflight")]
assert len(rows) == 4, rows
assert rows[0]["attempt"] == 1 and rows[0]["pass"] is False and rows[0]["error"] == {"kind": "rate_limit", "http_status": 429}, rows[0]
assert rows[1]["gate"] == "fail" and rows[1]["pass"] is False, rows[1]
assert rows[2]["error"] == {"kind": "timed_out"} and rows[2]["pass"] is False, rows[2]
assert rows[3]["attempt"] == 4 and rows[3]["pass"] is True and rows[3]["account"] == "priv-acc", rows[3]
for r in rows:
    assert r["order_id"] == "o-proof-1" and r["offer"] and r["maker"] and r["started_at"], r
    assert r["cost"] is None, ("cost must be null when harness reports none", r)
    assert r["winner"] == r["pass"], r
assert rows[3]["winner"] is True and rows[3]["tokens_in"] == 10, rows[3]
print("run step-up (429, gate fail, hang timeout), journal fields, pinned gate: ok")
' "$RUNS" "$RUN_OUT"

echo "== offline cai test run quota admission check (exhausted pool refused, funded pool runs) =="
mkdir -p "$TMP/cases/eval-smoke"
cat >"$TMP/cases/eval-smoke/case.toml" <<'EOF'
title = "Eval smoke"
bucket = "act"
private = false
prompt = "SECRET_BRIEF_TOKEN_ABC: eval smoke"
[gate]
kind = "command"
command = "true"
EOF
EVAL_RES="$TMP/eval-results.jsonl"
# priv-acc/g2 has 0% left -> eval MUST refuse m-strong (exit 2) without writing results.
if CAI_PATH="$TMP/bin" "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" \
  --cases "$TMP/cases" --harnesses-dir "$TMP/h/cards" --state-dir "$TMP/state" \
  test run --no-cage --account priv-acc --model m-strong --case eval-smoke --results "$EVAL_RES" >/dev/null 2>&1; then
  echo "FAIL: eval ran on exhausted pool priv-acc/g2" >&2; exit 1
fi
test ! -f "$EVAL_RES"
# priv-acc/g1 has 50% left (reserve 20%) -> eval MUST run m-fast and succeed.
CAI_PATH="$TMP/bin" "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" \
  --cases "$TMP/cases" --harnesses-dir "$TMP/h/cards" --state-dir "$TMP/state" \
  test run --no-cage --account priv-acc --model m-fast --case eval-smoke --results "$EVAL_RES"
python3 -I -c '
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1]).read().splitlines() if l.strip()]
assert len(rows) == 1 and rows[0]["pass"] is True and rows[0]["model"] == "m-fast", rows
print("eval quota admission & protected reserve enforcement: ok")
' "$EVAL_RES"

echo "== offline cai result add + report join (cost per landed order, rounds) =="
EVENTS="$TMP/events.jsonl"
SLICE_ID="$(printf '%s\n' "$RUN_OUT" | python3 -I -c 'import sys; print(sys.stdin.readline().split()[3])')"
REQUEST_ID="$(printf '%s\n' "$RUN_OUT" | python3 -I -c 'import sys; print(sys.stdin.readline().split()[5])')"
BASE_COMMIT="1111111111111111111111111111111111111111"
TIP_COMMIT="2222222222222222222222222222222222222222"
LANDED_COMMIT="3333333333333333333333333333333333333333"
"$CAI" result add --order-id o-proof-1 --verdict FIX --by reviewer@git.example.org --slice-id "$SLICE_ID" --request-id "$REQUEST_ID" \
  --base "$BASE_COMMIT" --tip "$TIP_COMMIT" --maker beta --session-id s-proof-1 --events "$EVENTS"
"$CAI" result add --order-id o-proof-1 --verdict LAND --by reviewer@git.example.org --slice-id "$SLICE_ID" --request-id "$REQUEST_ID" \
  --base "$BASE_COMMIT" --tip "$TIP_COMMIT" --maker beta --session-id s-proof-2 --events "$EVENTS"
if "$CAI" result add --order-id o-proof-1 --verdict MAYBE --by reviewer@git.example.org --slice-id "$SLICE_ID" --request-id "$REQUEST_ID" --events "$EVENTS" >/dev/null 2>&1; then
  echo "FAIL: invalid verdict accepted" >&2; exit 1
fi
printf '{"version":1,"order_id":"o-proof-1","slice_id":"%s","request_id":"%s","landed_commit":"%s"}\n' \
  "$SLICE_ID" "$REQUEST_ID" "$LANDED_COMMIT" | "$CAI" result add --events "$EVENTS"
REPORT_OUT="$("$CAI" result report --runs "$RUNS" --results "$TMP/none.jsonl" --events "$EVENTS")"
printf '%s\n' "$REPORT_OUT"
printf '%s' "$REPORT_OUT" | python3 -I -c '
import sys
out = sys.stdin.read()
assert "list $/pass" in out and "list $/landed" in out and "rounds/order" in out, out
# Offer rows only; the last two columns are `landed` and `rounds/order`.
rows = [r for r in (l.split() for l in out.splitlines()) if len(r) > 3 and r[2].count("/") >= 2]
assert len(rows) == 4, out
by_offer = {r[2]: r[-2:] for r in rows}
winner_key = [k for k in by_offer if "priv-acc/m-fast/" in k]
assert len(winner_key) == 1 and by_offer[winner_key[0]] == ["1", "0.0"], out
assert by_offer["free-acc/auto/run-429"] == ["0", "2.0"], out
others = [v for k, v in by_offer.items() if k not in (winner_key[0], "free-acc/auto/run-429")]
assert others == [["0", "0.0"], ["0", "0.0"]], out
print("report verdict + outcome join (landed=1 on winner, rounds/order=2.0 on starter): ok")
'
python3 -I -c '
import sys
sys.path.insert(0, ".")
' 
"$CAI" result report --runs "$RUNS" --results "$TMP/none.jsonl" --events "$EVENTS" >/dev/null

echo "== offline busy lane skipped, not queued (lanes=1 free pool) =="
# Background run occupies the free-acc/auto/run-ok lane via mock-hang-offer: use kind act tier fast
# first candidate run-429 fails fast, so instead hold the lane by running the hang candidate
# directly through a dedicated kind profile.
mkdir -p "$TMP/w2" "$TMP/w3"
cat >"$TMP/p/kinds/planning.toml" <<'EOF'
kind = "planning"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "free-acc"
model = "auto"
access = "run-hang"
[[tiers.candidates]]
account = "priv-acc"
model = "m-fast"
EOF
# `busy` below names the lane, not a kind of work: the kind must be one that exists.
BUSY_RUNS="$TMP/busy-runs.jsonl"
CAI_PATH="$TMP/bin" "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --harnesses-dir "$TMP/h/cards" --state-dir "$TMP/state" \
  job climb --zone public --no-cage --kind planning --brief "$TMP/brief.txt" --gate "true" --dir "$TMP/w2" --runs "$BUSY_RUNS" --timeout 6 &
BG_PID=$!
sleep 2
FG_RUNS="$TMP/busy-fg.jsonl"
CAI_PATH="$TMP/bin" "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --harnesses-dir "$TMP/h/cards" --state-dir "$TMP/state" \
  job climb --zone public --no-cage --kind planning --brief "$TMP/brief.txt" --gate "true" --dir "$TMP/w3" --runs "$FG_RUNS" --timeout 20 --order-id o-busy-fg
wait "$BG_PID"
python3 -I -c '
import json, sys
fg = [r for r in (json.loads(l) for l in open(sys.argv[1]).read().splitlines() if l.strip()) if not r.get("inflight")]
# Foreground must skip the busy hang offer (no journal line for it) and pass on m-fast.
assert all("run-hang" not in r["offer"] for r in fg), fg
assert fg and fg[-1]["pass"] is True and fg[-1]["account"] == "priv-acc", fg
bg = [r for r in (json.loads(l) for l in open(sys.argv[2]).read().splitlines() if l.strip()) if not r.get("inflight")]
# Background hang attempt times out at 20s (--timeout) then steps up and passes; the point is
# the foreground run did not wait for it (skipped the busy lane at once).
assert bg and bg[0]["error"] == {"kind": "timed_out"} and bg[-1]["pass"] is True, bg
print("busy lane skipped to next candidate, background attempt unaffected: ok")
' "$FG_RUNS" "$BUSY_RUNS"

echo "== offline not-maker reviewer order (never the builder maker) =="
NM_RUNS="$TMP/nm-runs.jsonl"
# m-fast is maker alpha on a funded pool (g1 50%); --not-maker alpha must skip it and
# run a different maker's offer (m-strong/beta on g2 is at 0% in this fixture, so fund it
# by refreshing the cache to a funded g2 reading first via observe against the fixture).
NM_STATE="$TMP/nm-state"
mkdir -p "$NM_STATE"
python3 -I -c '
import json, sys, time
now = int(time.time())
cache = {
  "schema_version": 2,
  "entries": {
    "priv-acc/g1": {"observed_epoch": now, "source": "agy-usage", "status": "ok", "windows": [{"left": 50.0}]},
    "priv-acc/g2": {"observed_epoch": now, "source": "agy-usage", "status": "ok", "windows": [{"left": 50.0}]}
  }
}
open(sys.argv[1], "w").write(json.dumps(cache))
' "$NM_STATE/observe-cache.json"
CAI_PATH="$TMP/bin" "$CAI" --vendors "$TMP/v" --accounts "$TMP/a" --profiles "$TMP/p" --harnesses-dir "$TMP/h/cards" --state-dir "$NM_STATE" \
  job climb --zone public --no-cage --kind act --tier standard --not-maker alpha --max-age 900 --brief "$TMP/brief.txt" --gate "true" --dir "$TMP/w3" --runs "$NM_RUNS" --timeout 5 --order-id o-nm
python3 -I -c '
import json, sys
rows = [r for r in (json.loads(l) for l in open(sys.argv[1]).read().splitlines() if l.strip()) if not r.get("inflight")]
assert rows, "reviewer order must journal at least one completed attempt"
assert all(r["maker"] != "alpha" for r in rows), rows
assert rows[-1]["pass"] is True, rows
print(f"not-maker reviewer order ran {len(rows)} attempt(s), never maker alpha: ok")
' "$NM_RUNS"

echo "== offline cai result report (attempt-1 first-pass rate) =="
"$CAI" result report --runs "$RUNS" --results "$TMP/none.jsonl"
echo "proof/run.sh: ok"
