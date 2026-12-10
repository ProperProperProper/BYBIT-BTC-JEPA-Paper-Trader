# BTCUSDT hypothesis research decision

The strategy research loop now evaluates a registered, closed hypothesis
vocabulary rather than only changing numeric parameters. Registered entry
families are Donchian breakout, EMA/momentum breakout, volatility/volume
breakout, and their explicitly gated combinations. Registered exits are fixed
bracket, ATR bracket, ATR trail, and trailing-only.

All hypotheses use completed candles and next-candle execution. The evaluator
includes configured fees and slippage and shares signal evaluation with paper
mode. Paper fills are never a learning trigger. A candidate can be selected
only when its causal replay beats baseline, has at least 20 trades, stays
within the drawdown gate, survives nearby-parameter and zero/baseline/stressed
cost checks, and passes chronological validation plus an untouched final
holdout. Repeated candidate searches must not reuse the final holdout; the
validation/test replay remains promotion authority. A failing or incomplete
proposal remains research-only and cannot replace the active strategy.

Live order placement remains disabled by `PAPER_ONLY` and
`LIVE_MIRROR_ENABLED` policy.
