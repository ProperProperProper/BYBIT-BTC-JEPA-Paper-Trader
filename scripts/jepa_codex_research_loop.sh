#!/usr/bin/env bash
set -euo pipefail
umask 077

# Autonomous research worker. It may change strategy/code, but every iteration
# must leave a tested, paper-only build and an auditable git commit.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DATA_ROOT="$HOME/Library/Application Support/Bybit BTC Unified Grid Trader"
if [[ -n "${BYBIT_BTC_GRID_DATA_DIR:-}" && "${BYBIT_BTC_GRID_DATA_DIR}" != "$DATA_ROOT" ]]; then
  echo "Refusing unsafe data root override: $BYBIT_BTC_GRID_DATA_DIR" >&2
  exit 1
fi
RESEARCH_DIR="$DATA_ROOT/jepa-research"
REPORT_ARCHIVE_DIR="$RESEARCH_DIR/archive"
REPORT_DB="$RESEARCH_DIR/jepa_reports.sqlite3"
QUEUE_DB="$RESEARCH_DIR/research_tasks.sqlite3"
MODEL="${CODEX_MODEL:-}"
ROUNDS="${JEPA_CODEX_ROUNDS:-1}"
PAUSE_SECONDS="${JEPA_CODEX_PAUSE_SECONDS:-900}"
REPO_SYNC_SECONDS=3600
last_repo_sync=0
current_task_id=""

cd "$ROOT"
mkdir -p "$RESEARCH_DIR"
LOCK_DIR="$RESEARCH_DIR/worker.lock"
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
  owner_pid="$(cat "$LOCK_DIR/pid" 2>/dev/null || true)"
  if [[ "$owner_pid" =~ ^[0-9]+$ ]] && kill -0 "$owner_pid" 2>/dev/null; then
    echo "JEPA/Codex worker already running: $LOCK_DIR (pid $owner_pid)" >&2
    exit 0
  fi
  # No live owner means the process died or the machine restarted. Remove only
  # this exact abandoned lock, then acquire it normally.
  rm -rf "$LOCK_DIR"
  mkdir "$LOCK_DIR"
fi
printf '%s\n' "$$" > "$LOCK_DIR/pid"
BUILD_LOCK="$RESEARCH_DIR/release-build.lock"

finish_current_task_on_exit() {
  if [[ -n "$current_task_id" ]]; then
    "$ROOT/scripts/research_queue.py" --db "$QUEUE_DB" finish "$current_task_id" failed "worker exited before completion" >/dev/null 2>&1 || true
    current_task_id=""
  fi
}
fail_current_task() {
  if [[ -n "$current_task_id" ]]; then
    "$ROOT/scripts/research_queue.py" --db "$QUEUE_DB" finish "$current_task_id" failed "$1" >/dev/null 2>&1 || true
    current_task_id=""
  fi
}
cleanup_locks() {
  if [[ -f "$LOCK_DIR/pid" ]] && [[ "$(cat "$LOCK_DIR/pid" 2>/dev/null || true)" == "$$" ]]; then
    rm -rf "$LOCK_DIR"
  fi
  if [[ -f "$BUILD_LOCK/pid" ]] && [[ "$(cat "$BUILD_LOCK/pid" 2>/dev/null || true)" == "$$" ]]; then
    rm -rf "$BUILD_LOCK"
  fi
}
trap 'finish_current_task_on_exit; cleanup_locks' EXIT
trap 'exit 75' INT TERM

acquire_build_lock() {
  if [[ -d "$BUILD_LOCK" ]]; then
    local owner
    owner="$(cat "$BUILD_LOCK/pid" 2>/dev/null || true)"
    if [[ "$owner" =~ ^[0-9]+$ ]] && kill -0 "$owner" 2>/dev/null; then
      echo "release build already owned by pid $owner; skipping this cycle" >&2
      return 1
    fi
    rm -rf "$BUILD_LOCK"
  fi
  mkdir "$BUILD_LOCK"
  printf '%s\n' "$$" > "$BUILD_LOCK/pid"
  return 0
}

release_build() {
  # A concurrent release build is not a successful cycle.  Returning success
  # here allowed the worker to continue and report a completed cycle without
  # having verified the artifact it was responsible for releasing.
  acquire_build_lock || return 75
  local status=0
  cargo fmt --all || status=$?
  (( status == 0 )) && cargo test --workspace || status=$?
  (( status == 0 )) && cargo build --release --bin bybit-btc-trader || status=$?
  (( status == 0 )) && cargo xtask bundle-macos --bin target/release/bybit-btc-trader || status=$?
  (( status == 0 )) && ./scripts/verify-macos.sh 'target/release/Bybit BTC JEPA Paper Trader.app' target/release/bybit-btc-trader || status=$?
  (( status == 0 )) && git diff --check || status=$?
  if [[ -f "$BUILD_LOCK/pid" ]] && [[ "$(cat "$BUILD_LOCK/pid" 2>/dev/null || true)" == "$$" ]]; then
    rm -rf "$BUILD_LOCK"
  fi
  return "$status"
  # Deployment and GUI restarts belong exclusively to the app supervisor and
  # health check. The research worker never deploys or restarts the GUI,
  # preventing build/deploy races and AppKit
  # duplicate-instance crashes.
}

archive_previous_reports() {
  local stamp
  stamp="$(date -u +%Y%m%dT%H%M%SZ)"
  mkdir -p "$REPORT_ARCHIVE_DIR"
  python3 - "$REPORT_DB" "$RESEARCH_DIR" "$stamp" <<'PY'
import pathlib
import sqlite3
import sys

db_path = pathlib.Path(sys.argv[1])
report_dir = pathlib.Path(sys.argv[2])
cycle = sys.argv[3]
files = ("jepa-research.md", "jepa-audit.md", "nvidia-jepa-observer.md", "nvidia-jepa-error.log")
conn = sqlite3.connect(db_path)
conn.execute("""CREATE TABLE IF NOT EXISTS jepa_reports (
    id INTEGER PRIMARY KEY,
    cycle TEXT NOT NULL,
    report_name TEXT NOT NULL,
    content TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(cycle, report_name)
)""")
for name in files:
    path = report_dir / name
    if path.is_file():
        conn.execute(
            "INSERT OR REPLACE INTO jepa_reports(cycle, report_name, content) VALUES (?, ?, ?)",
            (cycle, name, path.read_text(errors="replace")),
        )
conn.commit()
conn.close()
PY
  for report in jepa-research.md jepa-audit.md nvidia-jepa-observer.md nvidia-jepa-error.log; do
    if [[ -f "$RESEARCH_DIR/$report" ]]; then
      rm -f "$RESEARCH_DIR/$report"
    fi
  done
  # The SQLite history is authoritative; old loose archives are disposable.
  find "$REPORT_ARCHIVE_DIR" -mindepth 1 -maxdepth 1 -type d -exec rm -rf {} + 2>/dev/null || true
}

sync_repository_if_due() {
  local now
  now="$(date +%s)"
  (( now - last_repo_sync < REPO_SYNC_SECONDS )) && return 0
  last_repo_sync="$now"
  if [[ -n "$(git status --short)" ]]; then
    # Stage tracked source/docs only. Runtime data lives outside the repository
    # and is never included in an autonomous commit.
    git add -u
    if ! git diff --cached --quiet; then
      git commit -m "autonomous JEPA maintenance $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    fi
  fi
}

for ((round=1; round<=ROUNDS; round++)); do
  # Queue every bounded research cycle before invoking any model.  The queue
  # is authoritative for recovery and prevents a second active backtest even
  # if this shell process is accidentally started twice.
  task_json="$(python3 - "$round" <<'PY'
import json, sys, time
round_no = int(sys.argv[1])
print(json.dumps({
    "task_id": f"jepa-{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}-{round_no}",
    "symbol": "BTCUSDT", "interval": 4, "window_days": 5,
    "kind": "bounded_jepa_hypothesis", "max_candidates": 200000,
    "causal": True, "paper_only": True,
}))
PY
)"
  "$ROOT/scripts/research_queue.py" --db "$QUEUE_DB" enqueue "$task_json" >/dev/null
  claim_json="$($ROOT/scripts/research_queue.py --db "$QUEUE_DB" claim "$$" || true)"
  if [[ -z "$claim_json" ]]; then
    echo "JEPA research queue is busy; leaving the queued task for the next cycle" >&2
    exit 0
  fi
  current_task_id="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["task_id"])' <<<"$claim_json")"
  "$ROOT/scripts/research_queue.py" --db "$QUEUE_DB" progress "$current_task_id" 0.05
  sync_repository_if_due
  archive_previous_reports
  change_request="$(cat "$HOME/Library/Application Support/Bybit BTC Unified Grid Trader/jepa_change_request.json" 2>/dev/null || true)"
  evidence="$(git log -8 --oneline; git status --short; printf '%s' "$change_request"; printf '\n--- JEPA report ---\n'; cat "$RESEARCH_DIR/jepa-research.md" 2>/dev/null || true; printf '\n--- audit report ---\n'; cat "$RESEARCH_DIR/jepa-audit.md" 2>/dev/null || true; printf '\n--- worker errors ---\n'; tail -80 "$RESEARCH_DIR/launchd.err.log" 2>/dev/null || true)"
  prompt=$(cat <<EOF
You are the implementation and release engineer for this repository.
Work only in $ROOT. This is BTCUSDT paper research; never enable live order
placement, expose credentials, or add Yahoo/internet data dependencies.

JEPA is the sole strategy proposer. Do not invent an alternative strategy or
override JEPA. Implement only the proposal and evidence supplied by JEPA and
the independent audit below. Backtest, paper, and
future live execution must share the same causal state machine and cost model.

Required for every hypothesis:
- no lookahead; signal only on completed candles, fill next candle;
- full continuous trailing-five-day replay with real warmup, fees and slippage;
- the only production interval is 4 minutes aggregated from 1-minute BTCUSDT data;
  any 7-minute, 5-minute, or other interval in a proposal/report is stale
  evidence and must be traced to its source and regenerated before acceptance;
- compare in-sample, validation, and untouched final results;
- promotion requires at least one completed profitable trade and zero losing trades;
- run nearby-parameter and cost-sensitivity checks;
- add or update tests for every changed behavior.
- production contract: no grid entries and no unvalidated SMA/pivot/reversal/
  trailing/partial exits; the active promoted strategy uses the shared causal
  100%-quantity ATR bracket/OCO engine only;
- research may test pivot, reversal, trailing, or partial-exit hypotheses only
  as explicitly labelled candidates, using completed candles, continuous
  five-day replay, real costs/slippage, nearby-parameter checks, and paper/
  backtest ledger parity before any promotion;
- never generate a production entry from grid metadata or compatibility fields;
- never stitch different candidate/fold accounts into a reported result;
- paper-only is mandatory: live order placement must remain disabled.

If the JEPA proposal passes validation, implement it in the shared strategy module,
wire all backtest/paper paths to it, update documentation, run the full test
suite, and commit the change. Do not merely report a suggestion.

Treat every JEPA/audit/worker error in the evidence as an actionable defect:
diagnose it, fix it in the repository, add a regression test where appropriate,
rerun the relevant tests and release build. Do not launch, restart, deploy, or
modify any application, launch agent, or external service.
Never leave a known compile, test, stale-lock, report-capture, or dashboard-data
fault unresolved while claiming the cycle completed.
HARD RULE: every red/unresolved audit finding must be fixed, tested, and
re-audited. Do not accept, suppress, downgrade, or merely report an actionable
finding. If a dependency or quota temporarily prevents repair, record the exact
blocker and retry the same repair on the next cycle; never treat the cycle as
clean or complete.

Current evidence:
$evidence
EOF
)

  researcher_prompt="Act as a JEPA observer only. Inspect the completed trailing-five-day replay, the fixed 4-minute interval in crates/data/src/bybit.rs and crates/strategy/src/optimizer.rs, and crates/strategy/src/jepa.rs. The production interval is exactly 4 minutes aggregated from 1-minute BTCUSDT candles; if any persisted evidence says 7 minutes or another interval, identify it as stale, trace the source, and recommend regeneration rather than treating it as current. Promotion hard rule: at least one completed profitable trade and zero losing trades. Return a concise, evidence-based report containing the current bounded proposal, parameters, timestamps, data range, trade count, PnL, drawdown, and why it should or should not be researched further. Do not invent a new strategy and do not edit files; your response is captured by the worker."
  auditor_prompt="Act as an independent MCP/agent auditor only. Review the JEPA proposal report supplied in the prompt and audit causality, backtest/paper parity, fees, slippage, and implementation risk. Return concrete findings and required checks in your response. Do not invent or select a strategy and do not edit files; your response is captured by the worker."
  if [[ -n "$MODEL" ]]; then
    if ! codex -C "$ROOT" -m "$MODEL" -c model_reasoning_effort=low -s read-only exec --skip-git-repo-check "$researcher_prompt" > "$RESEARCH_DIR/jepa-research.md"; then
      echo "JEPA paused: Codex unavailable or usage-limited; retrying in ${PAUSE_SECONDS}s" | tee "$RESEARCH_DIR/codex-paused.txt" >&2
      fail_current_task "JEPA observer unavailable"
      sleep "$PAUSE_SECONDS"; continue
    fi
    if ! codex -C "$ROOT" -m "$MODEL" -c model_reasoning_effort=low -s read-only exec --skip-git-repo-check "$auditor_prompt" > "$RESEARCH_DIR/jepa-audit.md"; then
      echo "JEPA paused: Codex audit unavailable or usage-limited; retrying in ${PAUSE_SECONDS}s" | tee "$RESEARCH_DIR/codex-paused.txt" >&2
      fail_current_task "audit unavailable"
      sleep "$PAUSE_SECONDS"; continue
    fi
  else
    if ! codex -C "$ROOT" -c model_reasoning_effort=low -s read-only exec --skip-git-repo-check "$researcher_prompt" > "$RESEARCH_DIR/jepa-research.md"; then
      echo "JEPA paused: Codex unavailable or usage-limited; retrying in ${PAUSE_SECONDS}s" | tee "$RESEARCH_DIR/codex-paused.txt" >&2
      fail_current_task "JEPA observer unavailable"
      sleep "$PAUSE_SECONDS"; continue
    fi
    if ! codex -C "$ROOT" -c model_reasoning_effort=low -s read-only exec --skip-git-repo-check "$auditor_prompt" > "$RESEARCH_DIR/jepa-audit.md"; then
      echo "JEPA paused: Codex audit unavailable or usage-limited; retrying in ${PAUSE_SECONDS}s" | tee "$RESEARCH_DIR/codex-paused.txt" >&2
      fail_current_task "audit unavailable"
      sleep "$PAUSE_SECONDS"; continue
    fi
  fi
  "$ROOT/scripts/research_queue.py" --db "$QUEUE_DB" progress "$current_task_id" 0.30
  research_report="$(cat "$RESEARCH_DIR/jepa-research.md" 2>/dev/null || true)"
  audit_report="$(cat "$RESEARCH_DIR/jepa-audit.md" 2>/dev/null || true)"
  observer_status=0
  if [[ -x "$ROOT/scripts/nvidia_jepa_observer.sh" ]]; then
    printf '%s\n\nJEPA proposal:\n%s\n\nAudit:\n%s' "$evidence" "$research_report" "$audit_report" \
      | "$ROOT/scripts/nvidia_jepa_observer.sh" > "$RESEARCH_DIR/nvidia-jepa-observer.md" 2> "$RESEARCH_DIR/nvidia-jepa-error.log" || observer_status=$?
    if (( observer_status != 0 )); then
      # NVIDIA is an optional second opinion.  Preserve the exact failure in
      # the durable report archive, but do not block JEPA/Codex or mark the
      # research cycle successful because of an unavailable free endpoint.
      printf 'NVIDIA_STATUS: unavailable\nNVIDIA_ERROR_STATUS: %s\n\nThe NVIDIA advisory model was unavailable; no NVIDIA opinion was used.\n' \
        "$observer_status" > "$RESEARCH_DIR/nvidia-jepa-observer.md"
      echo "NVIDIA observer unavailable (status $observer_status); continuing without its advisory" >&2
    fi
  fi
  nvidia_report="$(cat "$RESEARCH_DIR/nvidia-jepa-observer.md" 2>/dev/null || true)"
  prompt="$prompt\n\nIndependent JEPA research report:\n$research_report\n\nIndependent parity audit:\n$audit_report\n\nOptional NVIDIA second opinion (non-authoritative):\n$nvidia_report"

  if [[ -n "$MODEL" ]]; then
    codex -C "$ROOT" -m "$MODEL" -c model_reasoning_effort=low --ask-for-approval never -s workspace-write \
      exec --skip-git-repo-check "$prompt"
  else
    codex -C "$ROOT" -c model_reasoning_effort=low --ask-for-approval never -s workspace-write \
      exec --skip-git-repo-check "$prompt"
  fi
  "$ROOT/scripts/research_queue.py" --db "$QUEUE_DB" progress "$current_task_id" 0.80

  if ! release_build; then
    echo "JEPA cycle did not complete: release verification was skipped or failed" >&2
    "$ROOT/scripts/research_queue.py" --db "$QUEUE_DB" finish "$current_task_id" failed "release verification failed" || true
    exit 75
  fi
  "$ROOT/scripts/research_queue.py" --db "$QUEUE_DB" finish "$current_task_id" completed "research cycle completed and release verified"
  current_task_id=""
  sync_repository_if_due
  # launchd/app_supervisor.sh is the sole owner of the GUI process. Do not
  # terminate or launch a second copy here; concurrent AppKit registration
  # causes macOS SIGABRT crashes. The supervisor owns deployment and restarts.
  git status --short
done
