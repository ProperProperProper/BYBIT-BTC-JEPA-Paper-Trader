# BTCUSDT Grid Entry Research Candidate

Status: research-only; not promoted to production and not used by paper trading.

## Exact candidate

- Instrument: `BTCUSDT` linear perpetual
- Data: real Bybit candles
- Research window: five days of complete 1-minute candles
- Strategy interval: locally aggregated `7m` candles
- Grid lookback: `22` completed candles
- Grid levels: `3` evenly spaced levels between the prior rolling low and high
- Entry trigger: on a completed candle, the candle open crosses upward through any grid level
- Confirmation: `ATR(14)` on the completed candle is greater than the trailing 50-candle ATR average
- Fill: next candle open, with modeled entry slippage
- Exit: all-in/all-out bracket using `1.25 × ATR(14)` from the entry price
- Stop execution: modeled before target when both are touched in one candle
- Fees: Bybit VIP-0 taker fee, `0.055%` per side
- Slippage: `2 bps` per side
- Position model: one position at a time

## Five-fold result

The five-day sample was divided into five chronological folds:

```text
Fold 1:  -8.33%
Fold 2: +12.94%
Fold 3: +11.94%
Fold 4: -11.78%
Fold 5: +19.13%
```

Reported combined return was approximately `+23.89%` across `31` trades. The median fold return was approximately `+11.94%`.

## Interpretation

This is the strongest tested candidate in the five-day research run by median fold result, but it is not robust: two of five chronological folds lost money. The result may be regime-dependent and must not be treated as a production recommendation without further out-of-sample validation.

## Production protection

This document does not authorize grid entries. The production long bot continues to use its documented causal breakout entry. Grid crossings remain forbidden as production entry triggers until separately approved and validated.
