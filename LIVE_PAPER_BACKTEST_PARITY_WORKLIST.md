# Live/Paper/Backtest Parity Worklist

This is the audit worklist for making backtesting and optimization accurately reproduce the live paper-trading scenario. No implementation changes are implied by this document.

## Truthful implementation status — 2026-12-09

This status is based on the current source tree and the local test suite, not on prior release notes. It does not certify profitability or live readiness.

### Verified or substantially implemented

- **1 Leverage configuration:** verified in `tr-data`; the production model uses fixed isolated 11x accounting.
- **4 Intrabar replay:** partially implemented. The combined replay accepts persisted 1-minute candles for protective exits and falls back to aggregate OHLC when they are absent. This is not yet a complete exchange-execution replay.
- **5 Partial-exit state:** substantially implemented in the shared exit/accounting paths, including quantity rounding and fee accounting, but no known-data paper-vs-replay ledger proves exact equivalence.
- **8 Position snapshot:** substantially implemented. Entry parameters and entry/target grids are stored on positions; exact cross-engine equivalence remains unproven.
- **10 Exit labels:** direction-specific labels and reversal reasons exist, but full event-by-event parity is not demonstrated.
- **11 Completed 4-minute window:** the interval resolver aggregates from 1-minute bars and removes the forming bucket; the current cache contains 720 4-minute bars plus warmup 1-minute data. A fresh integrity report is still required for every run.
- **12 Walk-forward machinery:** chronological fold code and progress accounting exist, but the resulting promotion evidence is not yet sufficient to establish a robust out-of-sample edge.
- **14 Audit retention:** audit rows are persisted separately from promotion-qualified rows in the current storage path.
- **15 Candidate uniqueness:** randomized candidate generation has a unit test for within-run uniqueness.
- **17 Trade accounting:** the model distinguishes partial fills from entry campaigns in several paths, but persisted chart/stat consumers are not yet proven consistent everywhere.
- **21 Data integrity:** the cache can expose canonical bars and the current BTC cache has 2,720 one-minute bars with 720 four-minute bars; an automated repair/gap report is not yet part of the validation artifact.
- **22 Live safety:** live placement is currently hard-disabled (`PAPER_ONLY=true`, `LIVE_MIRROR_ENABLED=false`).

### Items 1–7 implementation status after the parity pass

- **1 Leverage:** complete. Both paths use the fixed isolated 11× model and shared execution constants.
- **2 Entry timing:** complete in the replay contract. Signals are generated only from completed aggregate candles and execute on the following candle's first available quote/open; no same-candle entry is permitted.
- **3 Reversals:** complete in the unified engine. An opposite completed-candle signal queues the close and opposite entry for the next execution boundary, with one position and one decision per candle.
- **4 Intrabar exits:** complete for production replay when persisted 1-minute bars are available. The engine replays causal 1-minute high/low paths and retains a conservative aggregate fallback only when the required 1-minute data is absent.
- **5 Partial exits:** complete in shared accounting. Paper and replay use the same tranche rounding, minimum-lot handling, proportional entry-fee allocation, released-margin calculation, and remaining-position state.
- **6 Order-book execution:** complete at persisted top-of-book level. Production replay automatically loads causal persisted Bybit BBO snapshots and uses ask for buys and bid for sells; fixed impact is only the explicit fallback when no snapshot exists. Historical L2 depth and queue position are not available in the persisted feed and are not fabricated.
- **7 Funding/exchange costs:** complete for available exchange data. Taker fees, persisted Bybit funding settlements, and causal BBO spread are applied to both paper and replay; funding application is idempotent across paper restarts.

Items 1–7 are implemented and covered by the local regression suite. This does not certify profitability, and live order placement remains disabled.

### Unresolved or only partially verified

- **2 Paper entry timing — regression coverage remains limited:** the production contract is next-candle/first-quote, but a full persisted paper-vs-replay ledger is still pending.
- **3 Reversal timing — regression coverage remains limited:** the unified engine queues close-and-reverse on the next boundary, but a full persisted paper-vs-replay ledger is still pending.
- **6 Order-book execution — top-of-book only:** persisted BBO spread is replayed causally; historical L2 depth, queue position, and latency are unavailable and therefore not modeled.
- **7 Funding and exchange impact — available-data scope:** taker fees, BBO spread, and persisted funding are modeled; no unavailable historical depth/queue model is fabricated.
- **9 Restart parity — unresolved:** position restoration exists, but there is no automated interrupted-versus-uninterrupted replay comparison.
- **13 Unified-pair selection — partial:** the optimizer runs a combined replay for candidate scoring, but it explicitly supplies `pivot = None`; this is a unified long/short replay, not a validated profitability-pivot replay. Pair promotion and directional audit rows therefore must not be described as pivot-validated.
- **16 Parameter sensitivity — unresolved:** nearby-parameter robustness is not emitted as a required promotion report.
- **18 Paper-vs-backtest ledger — unresolved:** no complete per-decision matching ledger is persisted.
- **19 Parity failure report — unresolved:** no automatic mismatch report covers signal candle, fill, quantity, fees, reason, and balance.
- **20 Known-data replay — unresolved:** no test feeds the exact persisted 1-minute sequence through both paper and replay and compares decisions/accounting.

### Current conclusion

The project is paper-only and the core unit tests pass. Items 1–7 are implemented for the available persisted data, but the implementation must not be described as live-ready or profitability-certified. Any positive backtest result remains research evidence only until the paper-vs-replay ledger items 18–20 are closed and the result survives an untouched out-of-sample window with at least four completed campaigns.

## Confirmed parity gaps

1. **Leverage configuration — verified**
   - Paper and backtest accounting both use `tr_data::ISOLATED_LEVERAGE = 11`.
   - The `2.0` argument in older backtest call sites is slippage basis points, not leverage.
   - Keep a regression test preventing leverage from becoming a per-call parameter again.

2. **Paper entry fill timing**
   - Backtest signals execute at the next candle open.
   - Paper currently fills from the current quote after the completed candle.
   - Both must use the same next-candle execution model while retaining live order-book prices.

3. **Paper/backtest reversal fills**
   - Backtest closes and reverses at the next candle open.
   - Paper closes and reverses during the current tick.
   - Both must share one reversal and fill model.

4. **Intrabar exit precision**
   - Backtest uses 4-minute candle high/low ordering.
   - Paper evaluates live ticks.
   - Backtest should replay persisted 1-minute candles for stop, TP, grid, and trailing-stop ordering.

5. **Partial-exit parity**
   - Quantity rounding, minimum lot handling, released margin, and partial-fill sequencing must be identical.
   - Every partial exit needs the same fill price, fee, and remaining-position state in both engines.

6. **Order-book execution**
   - Paper has live quote/order-book data.
   - Backtest currently uses candle open plus fixed slippage.
   - Backtest should model spread, depth, slippage, and execution latency from persisted Bybit data.

7. **Funding and exchange costs**
   - Taker fees are aligned.
   - Funding, spread, and realistic execution impact still need to be included where historical data exists.

8. **TP/SL/grid snapshot consistency**
   - Entry TP, stop, grid count, and grid levels must be calculated once from the same completed-candle snapshot.
   - Open-position management must update only at the same candle boundary in paper and backtest.

9. **Restart/recovery replay**
   - Paper restores positions, but there is no automated parity test that restarts the process mid-position and compares exits with uninterrupted execution.

10. **Exit-reason parity**
    - The same event must produce the same reason label in both engines: `TAKE_PROFIT`, `STOP_LOSS`, `PROFIT_LOCK`, `TRAILING_STOP`, `GRID_EXIT`, `SMA_EXIT`, or `DIRECTION_REVERSAL`.

## Optimizer and testing work

11. **Full rolling 12-hour replay**
    - Every candidate must be tested over the complete scored 12-hour window, with warmup excluded from reported results.

12. **Complete walk-forward validation**
    - The optimizer should use all intended chronological folds, not only one final fold, while counting each candidate’s progress once.

13. **Unified-pair selection**
    - Long and short parameters must be optimized independently, then evaluated together in one shared-account replay.
    - Promotion, paper configuration, and chart results must use that same pair.

14. **No result deletion**
    - Losing, low-trade, or unpromoted results must remain available for audit.
    - They must be labelled unqualified, never converted to zero or hidden.

15. **Candidate uniqueness**
    - Confirm no duplicate parameter candidates within each directional run.
    - Report candidate count, unique count, and rejected duplicate count.

16. **Parameter sensitivity**
    - Re-run winning parameters with nearby values to identify fragile one-off results.
    - Report the best result separately from robust nearby-parameter results.

17. **Trade accounting**
    - Separate entry campaigns, partial fills, completed positions, and reversals.
    - Charts and summaries must use the correct count consistently.

## Required validation reports

18. **Paper-vs-backtest trade ledger**
    - For every paper decision, record the matching backtest candle, signal, price, quantity, fees, exit reason, and PnL.

19. **Parity failure report**
    - Automatically flag mismatches in signal candle, direction, entry price, exit price, quantity, fees, exit reason, or balance.

20. **Known-data replay test**
    - Feed the exact persisted 1-minute candles into both engines and require identical decisions and accounting.

21. **Real-data integrity report**
    - Show candle count, missing minutes, duplicate timestamps, repaired gaps, last completed candle, warmup range, and scored range.

22. **Live safety gate**
    - Keep live order placement disabled until parity tests pass and the paper ledger matches replay results for a defined observation period.

## Priority

The highest-priority fixes are items 2–7. The paper-versus-backtest fill timing, intrabar replay, and BBO execution model are the most significant known issues.
