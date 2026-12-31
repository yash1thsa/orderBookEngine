//! Python bindings for orderBookEngine via PyO3.
//!
//! Exposes `parse_to_arrow()`: batch-parse an ITCH file into Arrow IPC files
//! (same output format as the CLI), returning parsing statistics.
//!
//! Gzip-compressed inputs (`.gz`, magic bytes `1f 8b`) are decompressed transparently.

use std::io::Read;

use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::parser::L3Parser;
use crate::utils::{L3Writer, StatsCollector};

enum Buffer {
    Mmap(memmap2::Mmap),
    Vec(Vec<u8>),
}

impl Buffer {
    fn as_slice(&self) -> &[u8] {
        match self {
            Buffer::Mmap(m) => m,
            Buffer::Vec(v) => v,
        }
    }
}

/// Memory-maps `path`, transparently decompressing it first if it is gzip data.
fn load_buffer(path: &str) -> PyResult<Buffer> {
    let file = std::fs::File::open(path)?;
    // SAFETY: same guarantees as the CLI in src/main.rs — the file handle is valid
    // and memmap2 handles mapping bounds/alignment and lifetime.
    let mmap = unsafe { memmap2::MmapOptions::new().map(&file)? };

    if mmap.len() >= 2 && mmap[0] == 0x1f && mmap[1] == 0x8b {
        let mut decoder = flate2::read::GzDecoder::new(&mmap[..]);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out)?;
        Ok(Buffer::Vec(out))
    } else {
        Ok(Buffer::Mmap(mmap))
    }
}

/// Batch-parse an ITCH file into Arrow IPC files (equivalent to the CLI).
///
/// The entire parse → write pipeline runs in Rust; Python only receives a
/// dict of parsing statistics. Output files are written per message type
/// (e.g. `AddOrder_000000.arrow`, `Trade_000000.arrow`) under `output_dir`.
///
/// ```python
/// import orderbook
///
/// stats = orderbook.parse_to_arrow("data.ITCH", "./output", batch_size=3_000_000)
/// print(stats["total_messages"])
/// ```
#[pyfunction]
#[pyo3(signature = (input_path, output_dir, batch_size=3_000_000))]
fn parse_to_arrow<'py>(
    py: Python<'py>,
    input_path: &str,
    output_dir: &str,
    batch_size: usize,
) -> PyResult<Bound<'py, PyDict>> {
    let start = std::time::Instant::now();
    let buffer = load_buffer(input_path)?;

    let mut parser = L3Parser::new(buffer.as_slice());
    let mut writer = L3Writer::new(output_dir.to_string(), batch_size);
    let mut stats = StatsCollector::new();

    while let Some(msg) = parser.parse_next() {
        stats.process_message(&msg);
        writer.add_message(msg);
    }
    writer.flush_remaining();

    let elapsed = start.elapsed().as_secs_f64();

    let dict = PyDict::new(py);
    dict.set_item("total_messages", stats.total_messages())?;
    dict.set_item("unknown_count", stats.unknown_count())?;
    dict.set_item("max_unknown_streak", stats.max_unknown_streak())?;
    dict.set_item("timestamp_regressions", stats.timestamp_regressions())?;
    dict.set_item("elapsed_seconds", elapsed)?;

    let unknown_types = PyDict::new(py);
    for (&msg_type, &count) in stats.unknown_types() {
        let key = (msg_type as char).to_string();
        unknown_types.set_item(key, count)?;
    }
    dict.set_item("unknown_types", unknown_types)?;

    Ok(dict)
}

#[pymodule]
fn orderbook(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(parse_to_arrow, m)?)?;
    Ok(())
}
