# BTCUSDT hypothesis research decision

The production strategy loop evaluates a registered, closed hypothesis
vocabulary rather than only changing numeric parameters. Registered entry
families are Donchian breakout, EMA/momentum breakout, volatility/volume
breakout, and their explicitly gated combinations. Registered exits are fixed
bracket and ATR bracket. The separate staged JEPA runner also researches
alternative grid, exit, ratchet, and bounded-equation structures, but those
structures are not paper-compatible until the production adapter executes the
same state.

All canonical hypotheses use completed candles and next-candle execution on the
trailing five-day scored window, with real indicator warmup. The staged runner
uses the same data contract and preserves an untouched final OOS segment. A
BTC staged candidate requires at least 20 OOS campaigns, positive net return,
profit factor at least 1, drawdown at most 20%, strict baseline improvement,
and exact paper-executor compatibility. A failing, incomplete, or structurally
incompatible proposal remains research-only and cannot replace the active
strategy.

Live order placement remains disabled by `PAPER_ONLY` and
`LIVE_MIRROR_ENABLED` policy.
