# Retired grid-regime document

This file is retained only as a migration marker. Grid entries, grid regimes,
grid crossings, and grid-based exits are not part of the BTCUSDT strategy.

The active contract is documented in [`README.md`](README.md),
[`RULES.md`](RULES.md), and [`ENTRY_EXIT_STRATEGY.md`](ENTRY_EXIT_STRATEGY.md):

- Bybit BTCUSDT linear perpetual only.
- Four-minute candles, locally aggregated from persisted real one-minute data.
- Five trailing scored days plus indicator warmup.
- Completed-candle causal breakout entries; execution on the next candle.
- Paper-only execution; live order placement is disabled.
- No grid, SMA, pivot, reversal, or after-the-fact entry logic.

Do not use this file as a strategy specification.
