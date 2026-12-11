# JEPA Agent Research and Backtester Rebuild Specification

## Purpose

The isolated agent runner is a research-only system. It generates complete entry/grid/exit/ratchet strategies, replays every candidate on the same completed-candle data, and writes an auditable result ledger. It does not alter paper configuration and does not promote winners.

The app rebuild must reproduce this behavior exactly before connecting JEPA research to the desktop workflow.

## Current runner and app boundary

Entry point:

```text
cargo run -p tr-strategy --example jepa_randomized_research
```

Optional environment variables:

```text
JEPA_RESEARCH_SEED=<u64>
JEPA_RESEARCH_CANDIDATES=<usize>
```

The runner loads BTCUSDT 4-minute data from the authoritative local cache, selects the exact trailing five-day window, generates seeded candidates, replays every candidate, ranks exit families, and persists JSON under the runtime `research` directory.

The desktop app now runs the staged protocol and persists both the JEPA
research report and the authoritative staged-backtest report. The current
paper loop executes canonical `StrategyParams`; therefore the alternative-grid
and equation executors remain research-only. They must not be projected into a
canonical paper config merely because their metrics pass a research gate.

## Data contract

- Symbol: `BTCUSDT`.
- Timeframe: 4 minutes.
- Window: exactly 1,800 completed candles (`5 * 24 * 15`).
- The forming/current candle is excluded.
- Candles must be chronological, finite, gap-free, and duplicate-free.
- The report records `start_ts`, `end_ts`, candle count, and an FNV-1a data hash.
- Any data mismatch fails closed; no synthetic candles are substituted.

The app must use the same window resolver and hash before allowing a research run to proceed.

## Candidate generation

The candidate is a complete strategy object, not a loose parameter vector:

```text
entry
grid construction
grid level count
tranche sizing
grid activation
exit family
exit parameters
ratchet parameters, when applicable
```

Sampling is deterministic SplitMix64 using the recorded seed. Candidates are validated, serialized, deduplicated, and sampled until the requested unique count is reached or the bounded attempt limit is exhausted.

The same seed and bounds must produce byte-identical candidate ordering.

## Entry families

### EMA cross

Enter long when the fast EMA crosses above the slow EMA on a completed candle:

```text
EMA_fast[i-1] <= EMA_slow[i-1]
EMA_fast[i]   >  EMA_slow[i]
```

### Breakout

Enter when the completed close exceeds the prior lookback high plus a buffer:

```text
close[i] > max(high[i-lookback .. i-1]) * (1 + buffer_pct)
```

### EMA slope

Enter when the close is above the EMA and the EMA has risen by the minimum slope over the configured number of completed candles:

```text
close[i] > EMA[i]
EMA[i] / EMA[i-slope_bars] - 1 >= min_slope_pct
```

All entry signals queue an order for candle `i+1` open. No signal may fill on the signal candle.

## Grid construction

### Percentage

Grid spacing is a fixed percentage of entry price.

### ATR-spaced

Grid spacing is the signal-candle ATR multiplied by an independently sampled multiplier.

### Volatility-adaptive

Spacing is a base percentage scaled by current ATR percentage relative to a causal rolling ATR baseline and clamped between minimum and maximum factors.

## Grid activation

- `Always`: grid is active after entry.
- `AtrBand`: grid is active only while ATR/close remains inside the sampled band.
- `RangeCompression`: grid is active only when recent range and ATR remain below sampled limits for the required confirmation count.

Activation is evaluated only with information available at the completed signal candle.

## Tranche sizing

- `EqualQuantity`: initial quantity divided equally across grid levels.
- `EqualDollar`: each tranche targets equal quote-currency notional; quantity changes with target price.

Rounding uses the exchange execution quantity step. The final tranche is capped to remaining quantity.

## Exit families

- `Ladder`: take equal tranches at successive grid levels.
- `CrossDownFull`: a bearish EMA cross closes the profitable remainder; a losing cross consumes the first stop tranche.
- `AtrTrailing`: a causal ATR trailing stop is updated from prior completed information.
- `TimedProfit`: closes after the sampled maximum hold when the minimum profit condition is met.
- `Ratchet`: monotonic protective stop with configurable activation, step, offset, ATR/percentage mode, and cross-down override.

Ratchet variants must include:

- no ratchet;
- percentage ratchet;
- ATR ratchet;
- activation after first profit;
- activation after partial exits;
- fixed and volatility-scaled offsets;
- `None`, `FullTakeProfit`, and `FirstStopTranche` cross-down overrides.

A ratchet may move only in the protective direction. It must never loosen because of a later candle or recalculated indicator.

## Execution and accounting

Every replay must use:

- completed-candle signal formation;
- next-candle open execution;
- shared `PaperOrderEngine` order/event state;
- taker commission;
- configured slippage;
- isolated leverage and quantity rounding;
- protective stop handling;
- end-of-data closure;
- trade-level entry fee allocation and exit accounting.

Ambiguous intrabar conditions must resolve adverse protection first. No future candle may influence an earlier signal, grid, ratchet, or exit decision.

## JEPA’s role

The current runner does not use a predictive neural model to directly place orders. JEPA is the research coordinator and proposal generator:

1. It receives causal completed-candle observations and state/features.
2. It proposes a bounded categorical/parameter strategy object.
3. The bounded sampler expands the proposal space.
4. The deterministic backtester is the authority on execution and results.
5. JEPA may rank or refine proposals only from prior completed results.
6. Promotion remains outside the runner and requires independent OOS evidence.

The app rebuild must preserve this separation. JEPA may propose structure; it may not bypass validation, replay, or the order engine.

## Report schema

Each report must include:

```text
kind
metadata:
  symbol
  interval_minutes
  candle_count / expected_candle_count
  start_ts / end_ts
  seed
  requested_candidates / unique_candidates
  capital / allocation / slippage_bps / commission
  data hash
  bounds
  execution flags
evaluations[]:
  candidate_index
  entry_family
  grid_family
  exit_family
  complete strategy parameters
  complete BacktestResult
  full trade ledger
exit_rankings[]
```

Reports must be append-only timestamped artifacts. Never retain only the winner. The exact candidate that produced every displayed metric must be recoverable from the report.

## Validation and promotion

The current exploratory runner evaluates the full window and does not claim OOS validity. The app rebuild must add a second stage:

1. Reserve an untouched final OOS segment before ranking.
2. Select using earlier walk-forward folds only.
3. Replay the selected candidates on untouched OOS candles.
4. Require sufficient campaign count, positive net return, profit factor, drawdown, and baseline improvement.
5. Require the complete candidate report and data hash.
6. Persist a promotion decision separately from the research report.
7. Only then make a paper strategy eligible if the candidate's exact executor
   and persisted paper configuration match; otherwise fail closed.

The previous exploratory result (+75.59% with four trades and PF 0.00) demonstrates why full-window ranking alone is not promotion evidence.

## Required staged research protocol

The research questions must remain distinguishable. Do not report one combined sweep as if it answered both the entry and exit questions.

### Stage 1: entry-signal search

Hold the grid construction, sizing, activation, stop, and exit policy at a declared baseline. Randomize and evaluate only entry families and entry parameters. Rank entries by walk-forward validation metrics, while retaining every candidate record. The output is a set of entry finalists, not a promoted strategy.

### Stage 2: exit and ratchet search

For each entry finalist—or for the declared best entry finalist—hold the entry fixed and independently test:

- ladder exits;
- cross-down exits;
- ATR trailing exits;
- timed-profit exits;
- no ratchet;
- percentage ratchet;
- ATR ratchet;
- ratchet activation timing;
- ratchet step and offset;
- ratchet cross-down overrides;
- grid partial-close behavior.

This stage must report exit-family rankings separately. An exit result must identify the entry it was tested against, so an exit cannot be credited with an entry change.

### Stage 3: entry × exit combination search

Combine the retained entry finalists with the retained exit finalists and then vary grid geometry, activation, sizing, and stop parameters. Every complete combination is a new candidate with a new ID. The combination stage determines whether the improvements survive interaction effects; it must not overwrite the staged results.

### Stage 4: untouched OOS confirmation

Use only earlier walk-forward folds to choose finalists. Replay the final entry/exit/grid combinations once on untouched OOS candles. Record both staged metrics and final combined OOS metrics. No candidate is promotable from Stage 1, Stage 2, or full-window exploratory results alone.

Every report must include `research_stage`, `parent_entry_candidate_id`, `parent_exit_candidate_id`, and `combination_id` where applicable.

## Required rebuild tests

- Same seed produces identical candidate JSON.
- Different seeds produce different candidate sets.
- Entry, grid, exit, ratchet, and sizing dimensions all vary.
- With-ratchet and no-ratchet candidates both exist.
- Every candidate is evaluated exactly once.
- Candidate parameters in the report equal parameters used by replay.
- Future-candle mutation cannot change earlier signals or fills.
- Ratchets never loosen.
- Entry always fills no earlier than the next candle.
- Fees/slippage/order events match the shared engine.
- Missing/gapped/short data fails closed.
- OOS selection cannot inspect final OOS results.
- Losing, low-sample, high-drawdown, or incomplete candidates cannot promote.

## Current known result

The 512-candidate exploratory run used 1,800 completed 4-minute candles. Its best full-window candidate was a 64-bar breakout with percentage grid spacing, equal-dollar two-level grid, range-compression activation, and ATR ratchet with cross-down full-TP override. It returned +75.59%, but had only four trades and PF 0.00. Zero candidates were OOS-qualified or promotable.
