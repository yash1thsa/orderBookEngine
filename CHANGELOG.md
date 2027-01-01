# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- **Pipeline redesign**: `L3Writer` now emits two Arrow IPC files instead of
  15+ per-type files — `book.arrow` (order lifecycle + session context:
  SystemEvent, StockDirectory, AddOrder, AddOrderMPID, OrderExecuted,
  OrderExecutedWithPrice, OrderCancel, OrderDelete, OrderReplace,
  OrderPriorityUpdateY) and `info.arrow` (Trade, CrossTrade,
  StockTradingAction, NetOrderImbalanceIndicator, MarketParticipantPosition).
  Rows within each file are in original feed order; the `seq` column is removed.
- Unified wide schemas capture the full ITCH field set per message type
  (order/match reference numbers, buy/sell indicator, MPID attribution,
  symbol decoded to UTF-8) — previously many fields were dropped.
- IPC output is ZSTD-compressed (`ipc_compression` feature on `arrow`).

## [0.2.1] - 2026-12-31

### Changed
- Added author name/email metadata for crates.io and PyPI
- CI: dropped retired `macos-13` runner from Python wheel matrix

## [0.2.0] - 2026-12-31

### Added
- Python bindings via PyO3 (`orderbook` module on PyPI)
  - `parse_to_arrow()`: batch-parse ITCH file to Arrow IPC files entirely in Rust
  - Transparent gzip decompression (`.gz` inputs)
  - Packaged with maturin (`pyproject.toml`)
- `seq` column (UInt64) in every Arrow output file — global message sequence
  number in file/parse order for exact reconstruction across per-type files
- Public getters on `StatsCollector` (`max_unknown_streak`,
  `timestamp_regressions`, `unknown_count`, `unknown_types`)

### Changed
- `L3Writer` buffers now track per-message sequence numbers alongside columns

## [0.1.2] - 2026-08-24

### Changed
- Made output path configurable via command-line argument
- Updated CLI usage to accept `<input_file> <output_path>`
- Updated examples to use configurable output path
- Fixed borrow error in basic_parsing example

## [0.1.1] - 2026-08-24

### Added
- Open source release with MIT license
- Complete documentation (README, CONTRIBUTING, CODE_OF_CONDUCT, SECURITY, CHANGELOG)
- GitHub CI/CD workflow with multi-platform builds
- Issue and PR templates for community contributions
- Proper Cargo.toml metadata for crates.io publishing

### Fixed
- Resolved all clippy warnings with appropriate allowances
- Fixed integration test type mismatch
- Updated GitHub Actions to v4 (cache, upload-artifact)
- Added success condition to artifact uploads in CI
- Fixed code formatting with cargo fmt
- Removed unused imports in main.rs

### Changed
- Updated repository URLs to actual GitHub repository
- Added clippy allowances for packed structs and module structure
- Improved CI workflow error handling

## [0.1.0] - 2026-08-24

### Added
- Initial release
- Core parsing functionality
- Arrow/Parquet integration
- Basic CLI interface
