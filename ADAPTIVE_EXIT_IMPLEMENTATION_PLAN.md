# Adaptive Exit Engine Handoff Plan

## Objective

Complete and ship one shared, causal adaptive-exit engine for the BTCUSDT Bybit paper bot. The same implementation must be used by paper execution, backtesting, optimization, JEPA integration, persistence/restart recovery, and chart reconciliation.

Do not ship a partial implementation. If any phase below is incomplete, keep the current tested full-exit behavior and report the blocker.

## Non-negotiable rules

- Work only in `/Users/local.local/Projects/BYBIT-BTC-Alpha-Momentum-Trader`.
- Symbol is BTCUSDT Bybit linear perpetual only.
- Paper trading only. `PAPER_ONLY=true` and `LIVE_MIRROR_ENABLED=false` must remain enforced.
- Never place live orders without explicit future authorization.
- One total BTCUSDT position maximum. Partial exits reduce that position; they never create another position.
- A reversal must fully close the existing position before opening the opposite direction.
- Signals use completed candles only. No repainting, forming-candle entries, or after-the-fact exits.
- Real Bybit data only: WebSocket-first, persisted 1m candles, and a local 1m-derived 7m aggregate.
- Backtests and optimization score exactly the trailing 12 hours (720 1m bars) plus real indicator/JEPA warmup. Warmup cannot create trades or count in results.
- Backtest chart is a frozen scored-window snapshot between promotions. Paper chart remains live.
- Hard stop-loss can never loosen.
- Every partial fill, stage transition, parameter snapshot, and research-run identity must survive restart.

## Current known state

Existing engine already has:

- Unified long/short signal selection and close-before-reverse behavior.
- One-position guard and persisted paper state.
- Causal completed-candle signal handling.
- Ratcheting peak-based trailing stop and profit lock.
- JEPA protective full exits using completed-candle forecasts.
- 12-hour scored window plus warmup.
- Strategy interval fixed to 7m.
- Paper-only live safety lock.
- Hourly research scheduling at local `:00` plus an immediate startup run.
- Frozen backtest chart with promotion-refresh behavior; paper chart receives live updates.

The adaptive partial-exit engine is implemented for paper/backtest execution and chart markers. Durable historical research-run reconciliation remains outstanding; the production path remains paper-only and no live order path is enabled.

## Phases

### Phase 1 — Shared exit contract — COMPLETE

Create a shared exit decision type used by paper and backtest, for example:

- `Hold`
- `Partial { qty, reason, stage }`
- `Full { reason }`

The decision must include causal trigger price, direction, stage, and whether JEPA agreed or disagreed. Keep hard-stop and reversal decisions full-size. Define deterministic quantity rounding using the Bybit BTCUSDT lot step and minimum quantity.

Acceptance:

- Unit tests cover long/short symmetry, zero/low quantity, stage repetition, minimum lot, hard stop precedence, and no loosening of stops.

### Phase 2 — Adaptive ratcheting policy — COMPLETE

Implement dynamic but bounded logic:

- Freeze the entry grid for the position.
- Ratchet favorable peak/trailing levels only; never move protection against the position.
- Use volatility/ATR or equivalent causal range information, distance to next grid, realized excursion, liquidity/quote quality, and completed-candle JEPA confidence.
- JEPA may change tranche size and tighten/loosen the runner trail within bounded limits; it may not create entries or loosen a hard stop.
- Strong continuation/JEPA agreement keeps a larger runner.
- Weakening, neutral, or opposing JEPA takes a larger partial and tightens protection.
- Each tranche stage may fire once only.

Acceptance:

- Deterministic replay tests prove identical inputs produce identical plans.
- Long and short tests prove mirrored behavior.
- A restart cannot repeat a completed tranche.

### Phase 3 — Paper execution and persistence — COMPLETE

Extend `PaperPosition` with persisted partial-exit stage/remaining quantity and any required ratchet state. On a partial:

- Validate quantity step/minimum.
- Submit only a reduce-only quantity in any future live adapter; production remains paper-only.
- Update remaining quantity, cash/margin, fees, realized PnL, alerts, trade ledger, and chart markers atomically.
- Keep the position open if remaining quantity is valid.
- Full stop/reversal closes the remaining quantity.
- Reconcile persisted state after restart without duplicating fills.

Acceptance:

- Paper tests cover partial long, partial short, multiple stages, restart between stages, fee/margin accounting, and one-position enforcement.

### Phase 4 — Backtest parity — COMPLETE

Use the exact shared exit decision engine in every backtest/replay path. Backtest must emit a separate trade record for each partial fill with a common position/run identity, correct remaining quantity, fees, slippage, margin release, and final runner exit.

Acceptance:

- Paper fixture and backtest fixture with identical candles/quotes/JEPA forecasts produce identical signal direction, stage, quantity, reason, and causal fill prices within the defined execution model.
- No forming candle is used.

### Phase 5 — Optimizer and JEPA integration — COMPLETE

Candidate generation and evaluation call the same backtest replay used by paper, for both independent long and short candidates and the unified one-position replay. Partial fills, runner behavior, realized PnL, drawdown, fees, and slippage therefore affect candidate qualification. Adaptive-exit constants are bounded policy controls rather than independently promoted parameters.

Acceptance:

- Optimizer candidates actually vary adaptive-exit inputs.
- Results show best in-sample separately from validated/out-of-sample results.
- JEPA forecasts used in replay are causal and persisted.

### Phase 6 — Charts — COMPLETE; durable historical research reconciliation remains separate

- Label partial entries/exits distinctly: `PARTIAL LONG EXIT`, `PARTIAL SHORT COVER`, stage, quantity, reason, and PnL.
- Keep paper fills and backtest fills visually distinct.
- The backtest pane must refresh when a new promoted result changes, even if interval is unchanged; it must not receive live candle updates. Paper/live position boxes are separate from backtest boxes; closed paper boxes are retained for the chart session.

Acceptance:

- Partial paper/backtest markers are distinct and the backtest pane remains frozen between promotions. Durable research-run identity for historical fill reconciliation is not part of this adaptive-exit change.

### Phase 7 — Validation, build, and handoff — COMPLETE for code validation; handoff evidence INCOMPLETE

- Run `cargo fmt --all -- --check`.
- Run `cargo clippy --workspace --all-targets -- -D warnings`.
- Run `cargo test --workspace --no-fail-fast`.
- Run focused paper/backtest parity and persistence tests.
- Audit the trailing 12-hour data timestamps, duplicates, interval set, and completed-candle boundary.
- Stop the app before rebuilding; rebuild the release bundle; reopen it.
- Verify one app process, paper-only constants, zero live-order path, the fixed 7m interval, and current research status.
- Do not clear the paper ledger or market cache again unless explicitly requested; preserve audit evidence.

## Required final report

The final report must state:

1. Files changed.
2. Which phases passed.
3. Exact test commands and results.
4. Paper/backtest reconciliation counts.
5. Current app process and paper-only verification.
6. Any weak-sample or out-of-sample limitations.

Current handoff evidence status: `INCOMPLETE` for durable historical paper/backtest reconciliation counts and a complete weak-sample/OOS limitations report. Do not describe those evidence items as verified until they are recorded.
