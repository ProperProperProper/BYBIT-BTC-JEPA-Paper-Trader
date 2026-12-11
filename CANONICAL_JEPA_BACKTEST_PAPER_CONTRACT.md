# Canonical JEPA, Backtest, and Paper Contract

JEPA, research, backtesting, paper trading, restart recovery, and parity tests must use one deterministic strategy engine. JEPA may generate a serializable strategy specification, but it must not implement a second signal or accounting path.

## Canonical pipeline

```text
validated 1-minute candles
  -> exact 9,200-bar source window
  -> completed 4-minute aggregation
  -> 256-candle warm-up
  -> 1,800-candle scored campaign
  -> 1,200-candle development / 600-candle untouched OOS split
  -> deterministic JEPA strategy generation
  -> canonical replay engine
  -> promotion gate
  -> canonical event stream
  -> paper executor
```

The production replay API is:

```rust
tr_strategy::canonical::replay(
    strategy_spec,
    validated_4m_candles,
    replay_range,
) -> ReplayResult
```

`StrategySpec` is the only strategy input accepted by the canonical engine;
JEPA serializes and submits it, staged research evaluates it, and paper
execution consumes the resulting `AlternativeGridEvent` stream. The replay
returns `event_hash` and `final_state_hash` (SHA-256 over canonical JSON), so
parity is a byte-level contract rather than a rounded-PnL comparison.

The implementation lives in `crates/strategy/src/canonical.rs`. The staged
backtester and `AlternativePaperAdapter` both call this function; they do not
call the underlying signal/accounting loop directly. The legacy `Trade`
projection remains available for reports, but is never a second execution
implementation.

The result must contain the event stream, trades, final state, metrics, and input/spec hashes. JEPA, the optimizer, the backtester, paper trading, restart recovery, and parity tests call this same replay implementation.

## Immutable execution rules

- Only completed 4-minute candles are inputs.
- Signals are formed on candle `n` and execute on candle `n + 1`.
- Fees, slippage, leverage, margin, quantity rounding, grid sizing, ratchets, partial exits, and end-of-data handling come from the shared engine.
- The campaign origin and activation timestamp are persisted.
- Historical warm-up events may initialize indicators, but cannot create paper fills before activation.
- Restart persists the position, replay cursor `(timestamp, ordinal)`, campaign origin, activation boundary, cash, fees, and PnL.
- Missing, malformed, duplicate, gapped, stale, off-grid, or forming candles fail closed.

## Deterministic JEPA generation

Candidate generation is deterministic from:

```text
hash(candle_data_hash, strategy_space_hash, jepa_version, campaign_id)
```

Every candidate stores its complete entry, exit, grid, ratchet, equation, bounds, seed, input hash, warm-up boundary, development boundary, and OOS boundary. Selection uses stable tie-breakers: OOS eligibility, return, profit factor, lower drawdown, trade count, then candidate ID.

## Promotion and parity

Promotion requires exact symbol, interval, strategy specification, replay evidence, campaign origin, activation boundary, untouched OOS evidence, positive return, PF at least 1, and drawdown no greater than 30%. A single completed campaign is allowed; the other gates remain mandatory.

Parity is proven only when the research and paper streams and final states match:

```text
hash(research_event_stream) == hash(paper_event_stream)
research_final_state == paper_final_state
```

The final state includes position quantity, entry price, remaining grid levels, ratchet state, balance, realized PnL, fees, slippage, cursor, origin, and activation timestamp. Legacy strategy paths cannot activate BTC paper trading.
