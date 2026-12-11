# BTCUSDT hypothesis research decision

The strategy research loop now evaluates a registered, closed hypothesis
vocabulary rather than only changing numeric parameters. Registered entry
families are Donchian breakout, EMA/momentum breakout, volatility/volume
breakout, and their explicitly gated combinations. Registered exits are fixed
bracket, ATR bracket, ATR trail, and trailing-only.

All hypotheses use completed candles and next-candle execution on the complete
trailing five-day scored window, with real indicator warmup. The evaluator
includes the production taker fee and slippage model and shares execution state
with paper mode. Paper fills are never a learning trigger. A candidate can be
selected only when its causal replay contains at least one completed profitable
trade and zero losing trades; this is the required minimum promotion rule, not
a robustness claim. In-sample, validation, and a never-reused final holdout,
plus nearby-parameter and cost-sensitivity checks, are required evidence. A
failing or incomplete proposal remains research-only and cannot replace the
active strategy.

Live order placement remains disabled by `PAPER_ONLY` and
`LIVE_MIRROR_ENABLED` policy.
