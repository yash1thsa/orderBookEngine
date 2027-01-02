//! Reconstruct the limit order book from `book.parquet` and write the
//! closing depth snapshot to `depth.parquet`.
//!
//! Usage: reconstruct <book.parquet> <output_dir> [--until <seconds>]
//!
//! `--until` stops applying book events once the feed timestamp (nanoseconds
//! since midnight) exceeds the given number of seconds — used to snapshot the
//! book before end-of-day order purge messages empty it.

use std::fs::File;
use std::time::Instant;

use arrow::array::{Array, DictionaryArray, Int32Array, StringArray, UInt32Array, UInt64Array};
use arrow::datatypes::Int32Type;
use orderBookEngine::lob::{write_depth_parquet, BookEvent, LobEngine, Side};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

/// Typed column views for one record batch.
struct Cols<'a> {
    msg_type: &'a DictionaryArray<Int32Type>,
    timestamp: &'a arrow::array::Int64Array,
    locate: &'a Int32Array,
    symbol: &'a StringArray,
    order_ref: &'a UInt64Array,
    orig_ref: &'a UInt64Array,
    new_ref: &'a UInt64Array,
    side_ind: &'a Int32Array,
    price: &'a UInt32Array,
    shares: &'a UInt32Array,
    exec_shares: &'a UInt32Array,
    cancel_shares: &'a UInt32Array,
}

fn col<'a, T: 'static>(batch: &'a arrow::record_batch::RecordBatch, name: &str) -> &'a T {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<T>())
        .unwrap_or_else(|| panic!("missing or wrong-typed column: {name}"))
}

/// Decode the dictionary-encoded message_type at row `i`.
fn mt_str<'a>(dict: &'a DictionaryArray<Int32Type>, i: usize) -> &'a str {
    let key = dict.keys().value(i) as usize;
    dict.values()
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("message_type dictionary is not Utf8")
        .value(key)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("Usage: {} <book.parquet> <output_dir>", args[0]);
        std::process::exit(1);
    }
    let input = &args[1];
    let out_dir = &args[2];
    let until_ns = args
        .iter()
        .position(|a| a == "--until")
        .and_then(|i| args.get(i + 1))
        .map(|s| {
            s.parse::<f64>()
                .expect("--until expects seconds since midnight")
                * 1e9
        });
    let start = Instant::now();

    let file = File::open(input)?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
    let reader = builder.build()?;

    let mut engine = LobEngine::new();
    let mut malformed: u64 = 0;
    let mut rows_seen: u64 = 0;

    'batches: for batch in reader {
        let batch = batch?;
        let n = batch.num_rows();
        if n == 0 {
            continue;
        }
        let cols = Cols {
            msg_type: col(&batch, "message_type"),
            timestamp: col(&batch, "timestamp"),
            locate: col(&batch, "stock_locate"),
            symbol: col(&batch, "symbol"),
            order_ref: col(&batch, "order_reference_number"),
            orig_ref: col(&batch, "original_order_reference_number"),
            new_ref: col(&batch, "new_order_reference_number"),
            side_ind: col(&batch, "buy_sell_indicator"),
            price: col(&batch, "price"),
            shares: col(&batch, "shares"),
            exec_shares: col(&batch, "executed_shares"),
            cancel_shares: col(&batch, "cancelled_shares"),
        };

        for i in 0..n {
            rows_seen += 1;
            let mt = mt_str(cols.msg_type, i);
            // Only book-mutating types are subject to the cutoff — other
            // message types can carry garbage timestamps (e.g. OPU-Y).
            if until_ns.is_some()
                && matches!(
                    mt,
                    "StockDirectory" | "AddOrder" | "AddOrderMPID" | "OrderExecuted"
                        | "OrderExecutedWithPrice" | "OrderCancel" | "OrderDelete"
                        | "OrderReplace"
                )
                && cols.timestamp.value(i) as f64 > until_ns.unwrap()
            {
                break 'batches;
            }
            let locate = cols.locate.value(i) as u16;
            let ev = match mt {
                "StockDirectory" => {
                    if cols.symbol.is_null(i) {
                        malformed += 1;
                        continue;
                    }
                    Some(BookEvent::SetSymbol {
                        locate,
                        symbol: cols.symbol.value(i).to_string(),
                    })
                }
                "AddOrder" | "AddOrderMPID" => {
                    if cols.order_ref.is_null(i) || cols.side_ind.is_null(i)
                        || cols.price.is_null(i) || cols.shares.is_null(i)
                    {
                        malformed += 1;
                        continue;
                    }
                    let Some(side) = Side::from_indicator(cols.side_ind.value(i) as u8) else {
                        engine.stats.skipped_events += 1;
                        continue;
                    };
                    Some(BookEvent::Add {
                        locate,
                        order_ref: cols.order_ref.value(i),
                        side,
                        price: cols.price.value(i),
                        shares: cols.shares.value(i) as u64,
                    })
                }
                "OrderExecuted" | "OrderExecutedWithPrice" => {
                    if cols.order_ref.is_null(i) || cols.exec_shares.is_null(i) {
                        malformed += 1;
                        continue;
                    }
                    Some(BookEvent::Reduce {
                        locate,
                        order_ref: cols.order_ref.value(i),
                        shares: cols.exec_shares.value(i) as u64,
                    })
                }
                "OrderCancel" => {
                    if cols.order_ref.is_null(i) || cols.cancel_shares.is_null(i) {
                        malformed += 1;
                        continue;
                    }
                    Some(BookEvent::Reduce {
                        locate,
                        order_ref: cols.order_ref.value(i),
                        shares: cols.cancel_shares.value(i) as u64,
                    })
                }
                "OrderDelete" => {
                    if cols.order_ref.is_null(i) {
                        malformed += 1;
                        continue;
                    }
                    Some(BookEvent::Delete {
                        locate,
                        order_ref: cols.order_ref.value(i),
                    })
                }
                "OrderReplace" => {
                    if cols.orig_ref.is_null(i) || cols.new_ref.is_null(i)
                        || cols.price.is_null(i) || cols.shares.is_null(i)
                    {
                        malformed += 1;
                        continue;
                    }
                    Some(BookEvent::Replace {
                        locate,
                        old_ref: cols.orig_ref.value(i),
                        new_ref: cols.new_ref.value(i),
                        price: cols.price.value(i),
                        shares: cols.shares.value(i) as u64,
                    })
                }
                // SystemEvent, OrderPriorityUpdateY — no book state
                _ => {
                    engine.stats.skipped_events += 1;
                    None
                }
            };
            if let Some(ev) = ev {
                engine.apply(ev);
            }
        }
    }

    let rows = engine.depth_rows();
    std::fs::create_dir_all(out_dir)?;
    let depth_path = format!("{out_dir}/depth.parquet");
    let depth_rows = write_depth_parquet(&rows, &depth_path)?;

    println!("rows_seen={} depth_rows={}", rows_seen, depth_rows);
    println!("LOB stats: {:?}", engine.stats);
    println!(
        "live_orders={} active_symbols={} malformed={} elapsed={:.1}s",
        engine.live_orders(),
        engine.active_symbols(),
        malformed,
        start.elapsed().as_secs_f64()
    );
    Ok(())
}
