# Bybit BTC Migration Handoff

Updated: 2026-12-09, latest audit

## Scope

Two standalone projects are being migrated to clean Bybit BTCUSDT applications:

- Long: `/Users/local.local/Projects/BYBIT-BTC-Long-Alpha-Momentum-Trader`
- Short: `/Users/local.local/Projects/BYBIT-BTC-Short-Alpha-Momentum-Trader`

The current execution contract is 4-minute causal trading, completed-candle decisions only, real Bybit BTCUSDT data, one position, shared local `PaperOrderEngine`, paper-only operation, and disabled live order placement.

## Completed

- Shared `PaperOrderEngine` is used by paper, backtest, replay, and optimizer paths.
- Direct event-stream parity tests exist for order placement, TP1, stop, breakeven, trailing, cancellation, EOD, and restart/orphan reconciliation.
- Long and short workspace tests, formatting, check, clippy with warnings denied, and release builds have passed during prior validation.
- Active JEPA/AI/Yahoo/Congress execution paths are removed or disabled.
- Generated site artifacts and stale Congress/demo content were removed.
- QFEX data provider was removed from the long project and active symbol normalization migrated to Bybit-only normalization.
- SMA optimizer variation and stale PGRID/SMA chart injection were removed.

## Current migration still in progress

Agents are performing a deliberate broad deletion/migration. Remaining surfaces reported by the last audit include:

- generic demo/sample broker/account/portfolio UI and related broker modules;
- legacy `TradeDirection::Short` or long-only equivalents where inappropriate;
- legacy `ExitMode`, grid, SMA, and old serialized strategy fields;
- compatibility backtest/unified-replay wrappers;
- optimizer `ai_mask`/TECHNICAL naming and obsolete direction branches;
- generic storage interfaces and old schema paths;
- remaining Congress/QFEX/DRBT text and demo assets.

Do not claim cleanup complete until these are either deleted or explicitly replaced with current Bybit-specific code, and the full validation suite passes.

## Latest blocker audit

The agents attempted the broad deletion pass and confirmed that direct deletion currently breaks active callers. The long project still has these dependency groups:

- `app/src/app/demo.rs` account state is used by `app.rs`, `trading.rs`, `broker.rs`, `panels.rs`, `portfolio_view.rs`, and chart reconciliation.
- `crates/broker/src/demo.rs` supplies account/order/portfolio types used by those callers.
- `crates/broker/src/sample.rs` and `crates/data/src/sample.rs` are still used by broker/data helpers and tests.
- Legacy strategy types are referenced across bot, backtest, optimizer, storage, UI, and parity tests: `TradeDirection`, `ExitMode`, grid fields, SMA fields, unified replay wrappers, and `ai_mask`/`TECHNICAL` names.

The next model must migrate those callers to minimal BTC-specific types before deleting the modules. Do not use aliases that preserve the old generic paths. Fresh-start schema migration is authorized. After migration, delete the generic modules and run the complete validation list below.

## Agent instructions

Long agent: finish the migration in the long project and run `rg` audits, `cargo fmt --all`, `cargo check --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo build --workspace --release`.

Short agent: perform the same migration and validation in the short project. Ensure it has a valid standalone repository/build layout.

Preserve only the current BTC strategy, real Bybit data, persistence/restart handling, shared paper order emulator, charting, tests, packaging, and disabled live-order implementation. Fresh-start schema migration is authorized; old compatibility state does not need to be preserved.

## Final verification required

1. Run `rg` for `QFEX|DRBT|Congress|Yahoo|JEPA|AI|ai_mask|ExitMode|SMA|PGRID|grid entry|pivot` and inspect every hit.
2. Confirm no active generic or legacy execution path remains.
3. Run all validation commands in both projects.
4. Rebuild and redeploy both macOS apps only after validation.
5. Confirm paper-only guards and no live order placement.
6. Report retained compatibility items with exact file and reason; do not call the project clean if active stale paths remain.
