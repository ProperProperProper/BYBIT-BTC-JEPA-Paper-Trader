# Live/Paper/Backtest Parity Worklist

This is the audit worklist for making backtesting and optimization accurately reproduce the live paper-trading scenario. No implementation changes are implied by this document.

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
