# BTCUSDT hypothesis research decision

The strategy research loop now evaluates a registered, closed hypothesis
vocabulary rather than only changing numeric parameters. Registered entry
families are Donchian breakout, EMA/momentum breakout, volatility/volume
breakout, and their explicitly gated combinations. Registered exits are fixed
bracket, ATR bracket, ATR trail, and trailing-only.

All hypotheses use completed candles and next-candle execution. The evaluator
includes configured fees and slippage and shares signal evaluation with paper
mode. Paper fills are never a learning trigger. A candidate can be selected
only when its causal replay contains at least one completed profitable trade and
zero losing trades. Drawdown and additional trade count are recorded as
telemetry, not promotion vetoes. A failing or incomplete proposal remains
research-only and cannot replace the active strategy.

Live order placement remains disabled by `PAPER_ONLY` and
`LIVE_MIRROR_ENABLED` policy.
