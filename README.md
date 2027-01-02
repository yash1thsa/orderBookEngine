# orderBookEngine

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Crates.io](https://img.shields.io/crates/v/orderBookEngine)](https://crates.io/crates/orderBookEngine)
[![Build Status](https://github.com/yash1thsa/orderBookEngine/workflows/CI/badge.svg)](https://github.com/yash1thsa/orderBookEngine/actions)
[![Rust](https://img.shields.io/badge/rust-1.70%2B-orange.svg)](https://www.rust-lang.org)

A high-performance ITCH protocol parser for NASDAQ order book data written in Rust.

## Overview

This library provides efficient parsing of NASDAQ ITCH (Integrated Trading and Clearing House) protocol messages, which are used to disseminate real-time market data. The parser is optimized for performance using memory mapping and zero-copy techniques.

## Features

- **High-performance parsing**: Uses memory mapping for efficient file processing
- **Zero-copy design**: Minimizes memory allocations during parsing
- **Comprehensive message support**: Handles all major ITCH message types
- **Columnar output**: Exports parsed data to Arrow IPC or Parquet for efficient analytics
- **Batch processing**: Configurable batch sizes for memory-efficient processing

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
orderBookEngine = "0.2.1"
```

## Library Usage

### Basic Parsing

```rust
use orderBookEngine::parser::L3Parser;
use orderBookEngine::schema::itchformat::ItchMessage;

// Read ITCH file
let file = std::fs::File::open("data.itch")?;
let mmap = unsafe { memmap2::MmapOptions::new().map(&file)? };
let buffer: &[u8] = &mmap;

// Parse messages
let mut parser = L3Parser::new(&buffer);
while let Some(msg) = parser.parse_next() {
    match msg {
        ItchMessage::SystemEvent(event) => {
            println!("System event: {:?}", event);
        }
        ItchMessage::AddOrder(order) => {
            println!("Add order: {:?}", order);
        }
        // Handle other message types...
        _ => {}
    }
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

### Writing to Columnar Files

```rust
use orderBookEngine::parser::L3Parser;
use orderBookEngine::utils::{L3Writer, OutputFormat};

let file = std::fs::File::open("data.itch")?;
let mmap = unsafe { memmap2::MmapOptions::new().map(&file)? };
let buffer: &[u8] = &mmap;

let mut parser = L3Parser::new(&buffer);
let output_path = "./output"; // Configure your output path here
let mut writer = L3Writer::new(
    output_path.to_string(),
    3_000_000,               // batch size
    true,                    // include_info — also write trade/regulatory stream
    false,                   // full_schema — extra non-essential columns
    OutputFormat::Parquet,   // Arrow or Parquet
);

while let Some(msg) = parser.parse_next() {
    writer.add_message(msg);
}

writer.flush_remaining();
# Ok::<(), Box<dyn std::error::Error>>(())
```

### Collecting Statistics

```rust
use orderBookEngine::parser::L3Parser;
use orderBookEngine::utils::StatsCollector;

let mut parser = L3Parser::new(&buffer);
let mut stats = StatsCollector::new();

while let Some(msg) = parser.parse_next() {
    stats.process_message(&msg);
}

stats.report();
```

## CLI Usage

The library also includes a CLI tool for quick parsing. Exactly one output format flag is required:

```bash
cargo build --release
./target/release/orderBookEngine <input_file> <output_path> <--arrow|--parquet> [--info] [--full]
```

Examples:
```bash
# Parquet output (ZSTD) — book + info streams
./target/release/orderBookEngine data.itch ./output --parquet --info

# Arrow IPC output (LZ4) — book stream only, full schema
./target/release/orderBookEngine data.itch ./output --arrow --full
```

> **Note:** the Rust CLI expects a decompressed binary feed. Gzipped input (`.gz`) is handled automatically by the Python bindings only.

```bash
gzip -dc data.itch.gz > data.itch
./target/release/orderBookEngine data.itch ./output --parquet --info
```

## Python Usage

Python bindings are provided via [PyO3](https://pyo3.rs) and [maturin](https://www.maturin.rs). The entire parse → Arrow pipeline runs in Rust; Python only receives parsing statistics.

### Install

```bash
pip install maturin
python3 -m venv .venv && source .venv/bin/activate
maturin develop --release
```

Or build a wheel:

```bash
maturin build --release   # produces dist/*.whl
```

> **Note:** the bindings are gated behind the `python` cargo feature. Plain `cargo build` / `cargo test` are unaffected. To build the extension manually on macOS:
>
> ```bash
> cargo rustc --release --features python --lib -- -C link-arg=-Wl,-undefined,dynamic_lookup
> cp target/release/liborderBookEngine.dylib ./orderbook.so
> ```

### Usage

```python
import orderbook

stats = orderbook.parse_to_arrow(
    "data.ITCH",          # plain or .gz — gzip is auto-detected
    "./output",
    "parquet",            # required: "arrow" or "parquet"
    batch_size=3_000_000,
    include_info=True,    # also write the trade/regulatory stream
    full_schema=False,    # extra non-essential book columns
)
print(stats)
# {'total_messages': ..., 'book_rows': ..., 'info_rows': ...,
#  'unknown_count': ..., 'max_unknown_streak': ...,
#  'timestamp_regressions': ..., 'elapsed_seconds': ..., 'unknown_types': {...}}
```

### Output files

Two columnar files are written under `output_dir`, each **in original feed order** (no `seq` column needed — row order *is* message order):

- `book.parquet` / `book.arrow` — order lifecycle + session context (AddOrder, executions, cancels, deletes, replaces, StockDirectory, SystemEvent, OrderPriorityUpdateY) — everything needed for L3 book reconstruction
- `info.parquet` / `info.arrow` — trade prints + regulatory messages (Trade, CrossTrade, StockTradingAction, NOII, MPP), written only when `include_info` / `--info` is set

`book` uses the wide schema with the full ITCH field set: `order_reference_number`, `buy_sell_indicator`, decoded `symbol`, `mpid`, `price`, `shares`, `executed_shares`, `cancelled_shares`, `match_number`, etc. Pass `full_schema` / `--full` for additional non-essential columns (`event_code`, `market_category`, `round_lot_size`, `printable`, raw `payload`).

### Querying with DuckDB

Both formats are readable directly — no import step:

```python
import duckdb

duckdb.sql("""
    SELECT message_type, count(*)
    FROM './output/book.parquet'
    GROUP BY 1 ORDER BY 2 DESC
""").show()
```

`price` is raw ITCH fixed-point (4 decimals — divide by 10000 for dollars); `timestamp` is nanoseconds since midnight.

## Supported ITCH Message Types

- System Event
- Stock Directory
- Stock Trading Action
- Add Order
- Add Order with MPID
- Order Executed
- Order Executed with Price
- Order Cancel
- Order Delete
- Order Replace
- Trade
- Cross Trade
- Order Priority Update
- Net Order Imbalance Indicator
- Market Participant Position

## Output Format

Parsed data is written as two columnar streams in feed order:

- `book.{arrow,parquet}` — order lifecycle + session context
- `info.{arrow,parquet}` — trade prints + regulatory messages (opt-in)

`--arrow` produces LZ4-compressed Arrow IPC; `--parquet` produces ZSTD-compressed Parquet with 1M-row groups and page statistics (better for selective SQL queries via DuckDB/Spark).

## Performance

The parser is designed for high throughput:
- Memory-mapped file I/O for efficient reading
- Zero-copy parsing to minimize allocations
- Batch writing to Arrow format for efficient serialization

## Dependencies

- `memmap2` - Memory mapping for efficient file I/O
- `flate2` - Gzip decompression
- `arrow` - Apache Arrow for columnar data format
- `parquet` - Apache Parquet support
- `chrono` - Date and time handling

## License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

## Contributing

Contributions are welcome! Please see the [CONTRIBUTING.md](CONTRIBUTING.md) file for guidelines.

## Code of Conduct

This project adheres to a code of conduct - see [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) for details.

## Acknowledgments

Built for efficient parsing of NASDAQ ITCH market data feeds.
