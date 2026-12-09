# Bybit BTC Migration Handoff

Updated: 2026-12-10, migration pass completed

## Scope

This handoff applies only to:

`/Users/local.local/Projects/BYBIT-BTC-Long-Alpha-Momentum-Trader`

The current execution contract is long-only 4-minute causal trading,
completed-candle decisions only, real Bybit BTCUSDT data, one position, shared
local `PaperOrderEngine`, paper-only operation, and disabled live order
placement.

## Completed

- Shared `PaperOrderEngine` is used by paper, backtest, replay, and optimizer paths.
- Direct event-stream parity tests exist for order placement, TP1, stop, breakeven, trailing, cancellation, EOD, and restart/orphan reconciliation.
- Long workspace tests, formatting, check, clippy with warnings denied, and release builds have passed during prior validation.
- Active JEPA/AI/Yahoo/Congress execution paths are removed or disabled.
- Generated site artifacts and stale Congress/demo content were removed.
- QFEX data provider was removed from the long project and active symbol normalization migrated to Bybit-only normalization.
- SMA optimizer variation and stale PGRID/SMA chart injection were removed.
- The desktop app's active account/order/portfolio callers now use the BTC account boundary in `app/src/app/btc_account.rs`.
- Remaining direct broker references are limited to the explicitly retained `BrokerClient`/throttle adapter used for optional live reconciliation and order placement.
- Paper-account tests use the local paper account rather than the old generic sample portfolio.
- The long macOS bundle was rebuilt, signed, copied to `/Applications`, and verified with `codesign`.

## Retained compatibility surface

The following are intentionally retained because the desktop shell still needs their stable model and local-paper behavior:

- `app/src/app/btc_account.rs`: a narrow BTC-specific facade over the broker model, local paper book, and order types.
- `crates/broker/src/demo.rs`: the local paper-account implementation used by the app; it is not a live execution path.
- `crates/broker/src/sample.rs`: broker-library test fixtures only; no active app caller uses it.
- `tr_broker::BrokerClient`: retained as disabled/optional live adapter code; the current app remains paper-only.

These are compatibility implementation details, not alternate strategy execution paths.

## Current migration status

- The caller migration was performed directly in this project.
- The project retains its own application/data root.
- Active app broker-model callers route through the BTC facade; the live client
  remains isolated behind the retained disabled adapter.
- The local demo account remains because it is the paper-order implementation
  used by the desktop shell. Generic sample fixtures remain test-only.
- Compatibility strategy fields remain only where required for persisted schema
  and regression fixtures; the active long strategy does not consult them for
  entries or exits.

These retained surfaces are documented compatibility code, not alternate
strategy authorities.

## Final verification completed

1. `cargo fmt --all` passed in this project.
2. `cargo test --workspace --quiet` passed in this project.
3. `cargo clippy --workspace --all-targets -- -D warnings` passed in this project.
4. `cargo build --workspace --release` passed in this project.
5. The long bundle was rebuilt and deployed to `/Applications` after confirming no old Bybit app process was running.
6. `codesign --verify --deep --strict` passed for both installed bundles.
7. Paper-only guards remain enabled; live order code is retained behind the explicit live adapter and is not enabled by this migration.
