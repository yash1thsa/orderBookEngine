//! Limit order book (LOB) reconstruction engine.
//!
//! `LobEngine` replays book-mutating events in feed order and maintains one
//! resting book per `stock_locate`. Each book is a map of live orders keyed
//! by `order_reference_number`; price-level aggregates are derived lazily at
//! output time (see [`LobEngine::depth_rows`]).
//!
//! The engine is message-agnostic: callers convert parsed ITCH messages or
//! `book.parquet` rows into [`BookEvent`]s and feed them via [`LobEngine::apply`].
//!
//! Known limitations:
//! - `OrderPriorityUpdateY` is queue-position only — ignored (no FIFO queues
//!   are tracked; depth aggregates are unaffected).
//! - References never seen (orders added before feed start, hidden flow) are
//!   counted in [`LobStats::unknown_refs`] and skipped.

use std::collections::HashMap;
use std::fs::File;
use std::sync::Arc;

use arrow::array::{ArrayRef, StringArray, UInt16Array, UInt32Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::WriterProperties;

/// Order side.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Side {
    Bid,
    Ask,
}

impl Side {
    /// Decode an ITCH buy/sell indicator.
    /// 'B'/'I' → bid, 'S'/'O' → ask; anything else → None.
    pub fn from_indicator(indicator: u8) -> Option<Side> {
        match indicator {
            b'B' | b'I' => Some(Side::Bid),
            b'S' | b'O' => Some(Side::Ask),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Side::Bid => "B",
            Side::Ask => "S",
        }
    }
}

/// A single resting order.
#[derive(Clone, Copy, Debug)]
pub struct Order {
    pub price: u32,
    pub remaining: u64,
    pub side: Side,
}

/// One symbol's book — the live orders resting for a single stock_locate.
#[derive(Default)]
pub struct SymbolBook {
    pub orders: HashMap<u64, Order>,
}

impl SymbolBook {
    /// Insert an order. If the ref is somehow already live, it is replaced.
    fn add(&mut self, order_ref: u64, side: Side, price: u32, shares: u64) {
        self.orders.insert(
            order_ref,
            Order {
                price,
                remaining: shares,
                side,
            },
        );
    }

    /// Reduce an order's remaining shares; removes it at zero.
    /// Returns true if the order was found.
    fn reduce(&mut self, order_ref: u64, shares: u64) -> bool {
        let Some(order) = self.orders.get_mut(&order_ref) else {
            return false;
        };
        order.remaining = order.remaining.saturating_sub(shares);
        if order.remaining == 0 {
            self.orders.remove(&order_ref);
        }
        true
    }

    /// Remove an order entirely. Returns true if found.
    fn remove(&mut self, order_ref: u64) -> bool {
        self.orders.remove(&order_ref).is_some()
    }
}

/// Book-mutating event, decoupled from any wire/file format.
#[derive(Clone, Debug)]
pub enum BookEvent {
    /// Learn/refresh the locate → symbol mapping (StockDirectory).
    SetSymbol { locate: u16, symbol: String },
    /// New resting order (AddOrder / AddOrderMPID).
    Add {
        locate: u16,
        order_ref: u64,
        side: Side,
        price: u32,
        shares: u64,
    },
    /// Shares removed from a resting order — execution or cancel
    /// (OrderExecuted / OrderExecutedWithPrice / OrderCancel).
    Reduce {
        locate: u16,
        order_ref: u64,
        shares: u64,
    },
    /// Order removed entirely (OrderDelete).
    Delete { locate: u16, order_ref: u64 },
    /// Order replaced: old ref removed, new ref inserted with new
    /// price/shares and the original order's side (OrderReplace).
    Replace {
        locate: u16,
        old_ref: u64,
        new_ref: u64,
        price: u32,
        shares: u64,
    },
}

/// Counters exposed for reporting / tests.
#[derive(Default, Debug)]
pub struct LobStats {
    pub orders_added: u64,
    pub orders_removed: u64,
    pub events_applied: u64,
    pub unknown_refs: u64,
    pub skipped_events: u64,
}

/// Reconstructs resting books for every symbol in the feed.
pub struct LobEngine {
    books: HashMap<u16, SymbolBook>,
    symbols: HashMap<u16, String>, // stock_locate -> symbol (from StockDirectory)
    pub stats: LobStats,
}

impl LobEngine {
    pub fn new() -> Self {
        Self {
            books: HashMap::new(),
            symbols: HashMap::new(),
            stats: LobStats::default(),
        }
    }

    /// Apply one book event.
    pub fn apply(&mut self, ev: BookEvent) {
        match ev {
            BookEvent::SetSymbol { locate, symbol } => {
                self.symbols.insert(locate, symbol);
            }
            BookEvent::Add {
                locate,
                order_ref,
                side,
                price,
                shares,
            } => {
                self.book_mut(locate).add(order_ref, side, price, shares);
                self.stats.orders_added += 1;
                self.stats.events_applied += 1;
            }
            BookEvent::Reduce {
                locate,
                order_ref,
                shares,
            } => {
                let found = self
                    .books
                    .get_mut(&locate)
                    .map_or(false, |b| b.reduce(order_ref, shares));
                if found {
                    self.stats.events_applied += 1;
                } else {
                    self.stats.unknown_refs += 1;
                }
            }
            BookEvent::Delete { locate, order_ref } => {
                let found = self
                    .books
                    .get_mut(&locate)
                    .map_or(false, |b| b.remove(order_ref));
                if found {
                    self.stats.orders_removed += 1;
                    self.stats.events_applied += 1;
                } else {
                    self.stats.unknown_refs += 1;
                }
            }
            BookEvent::Replace {
                locate,
                old_ref,
                new_ref,
                price,
                shares,
            } => {
                let Some(book) = self.books.get_mut(&locate) else {
                    self.stats.unknown_refs += 1;
                    return;
                };
                // OrderReplace carries no side — inherit from the original.
                let Some(old) = book.orders.remove(&old_ref) else {
                    self.stats.unknown_refs += 1;
                    return;
                };
                book.add(new_ref, old.side, price, shares);
                self.stats.orders_added += 1;
                self.stats.events_applied += 1;
            }
        }
    }

    fn book_mut(&mut self, locate: u16) -> &mut SymbolBook {
        self.books.entry(locate).or_default()
    }

    /// Total live orders across all books.
    pub fn live_orders(&self) -> usize {
        self.books.values().map(|b| b.orders.len()).sum()
    }

    /// Number of symbols with a non-empty book.
    pub fn active_symbols(&self) -> usize {
        self.books.values().filter(|b| !b.orders.is_empty()).count()
    }

    /// Borrow the book for a locate (for tests / inspection).
    #[cfg(test)]
    pub fn book(&self, locate: u16) -> Option<&SymbolBook> {
        self.books.get(&locate)
    }

    /// Aggregated depth rows for the closing snapshot.
    /// One row per (locate, side, price) with live orders.
    pub fn depth_rows(&self) -> Vec<DepthRow> {
        let mut rows = Vec::new();
        let mut locates: Vec<u16> = self.books.keys().copied().collect();
        locates.sort_unstable();
        for locate in locates {
            let book = &self.books[&locate];
            if book.orders.is_empty() {
                continue;
            }
            // Aggregate orders by (side, price)
            let mut agg: HashMap<(Side, u32), (u64, u32)> = HashMap::new();
            for order in book.orders.values() {
                let e = agg.entry((order.side, order.price)).or_default();
                e.0 += order.remaining;
                e.1 += 1;
            }
            let mut levels: Vec<((Side, u32), (u64, u32))> = agg.into_iter().collect();
            // bids: best (highest) price first; asks: best (lowest) first
            levels.sort_by(|a, b| match (a.0 .0, b.0 .0) {
                (Side::Bid, Side::Bid) => b.0 .1.cmp(&a.0 .1),
                (Side::Ask, Side::Ask) => a.0 .1.cmp(&b.0 .1),
                (Side::Bid, Side::Ask) => std::cmp::Ordering::Less,
                (Side::Ask, Side::Bid) => std::cmp::Ordering::Greater,
            });
            let symbol = self.symbols.get(&locate).cloned().unwrap_or_default();
            for ((side, price), (shares, count)) in levels {
                rows.push(DepthRow {
                    symbol: symbol.clone(),
                    locate,
                    side,
                    price,
                    total_shares: shares,
                    order_count: count,
                });
            }
        }
        rows
    }
}

/// One row of the closing depth snapshot.
#[derive(Debug)]
pub struct DepthRow {
    pub symbol: String,
    pub locate: u16,
    pub side: Side,
    pub price: u32,
    pub total_shares: u64,
    pub order_count: u32,
}

/// Write depth rows to `path` as a ZSTD-compressed Parquet file.
/// Returns the number of rows written.
pub fn write_depth_parquet(rows: &[DepthRow], path: &str) -> Result<usize, parquet::errors::ParquetError> {
    let schema: SchemaRef = Arc::new(Schema::new(vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("stock_locate", DataType::UInt16, false),
        Field::new("side", DataType::Utf8, false),
        // raw ITCH fixed-point price (4 decimals) — divide by 10000 for dollars
        Field::new("price", DataType::UInt32, false),
        Field::new("total_shares", DataType::UInt64, false),
        Field::new("order_count", DataType::UInt32, false),
    ]));

    let cols: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.symbol.as_str()))),
        Arc::new(UInt16Array::from_iter_values(rows.iter().map(|r| r.locate))),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.side.label()))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|r| r.price))),
        Arc::new(UInt64Array::from_iter_values(rows.iter().map(|r| r.total_shares))),
        Arc::new(UInt32Array::from_iter_values(rows.iter().map(|r| r.order_count))),
    ];
    let batch = RecordBatch::try_new(schema.clone(), cols).expect("Failed to create depth batch");

    let file = File::create(path).map_err(|e| {
        parquet::errors::ParquetError::General(format!("Failed to create {path}: {e}"))
    })?;
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::default()))
        .build();
    let mut writer = ArrowWriter::try_new(file, schema, Some(props))?;
    writer.write(&batch)?;
    writer.close()?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(locate: u16, reference: u64, side: Side, price: u32, shares: u64) -> BookEvent {
        BookEvent::Add {
            locate,
            order_ref: reference,
            side,
            price,
            shares,
        }
    }

    fn reduce(locate: u16, reference: u64, shares: u64) -> BookEvent {
        BookEvent::Reduce {
            locate,
            order_ref: reference,
            shares,
        }
    }

    #[test]
    fn test_add_and_partial_execution() {
        let mut eng = LobEngine::new();
        eng.apply(BookEvent::SetSymbol {
            locate: 1,
            symbol: "TEST".into(),
        });
        eng.apply(add(1, 100, Side::Bid, 1000, 500));
        eng.apply(add(1, 101, Side::Ask, 1001, 300));
        eng.apply(reduce(1, 100, 200));

        let book = eng.book(1).unwrap();
        assert_eq!(book.orders[&100].remaining, 300);
        assert_eq!(book.orders[&101].remaining, 300);
        assert_eq!(eng.stats.events_applied, 3);
    }

    #[test]
    fn test_full_execution_removes_order() {
        let mut eng = LobEngine::new();
        eng.apply(add(1, 100, Side::Bid, 1000, 500));
        eng.apply(add(1, 101, Side::Bid, 1000, 200));
        eng.apply(reduce(1, 100, 500)); // fills ref 100 completely
        eng.apply(reduce(1, 101, 50)); // partial on ref 101

        let book = eng.book(1).unwrap();
        assert!(!book.orders.contains_key(&100));
        assert_eq!(book.orders[&101].remaining, 150);
        assert_eq!(eng.live_orders(), 1);
    }

    #[test]
    fn test_cancel_and_delete() {
        let mut eng = LobEngine::new();
        eng.apply(add(1, 100, Side::Bid, 1000, 500));
        eng.apply(reduce(1, 100, 500)); // full cancel
        assert!(eng.book(1).unwrap().orders.is_empty());

        eng.apply(add(1, 101, Side::Ask, 1001, 300));
        eng.apply(BookEvent::Delete {
            locate: 1,
            order_ref: 101,
        });
        assert_eq!(eng.live_orders(), 0);
        assert_eq!(eng.stats.orders_removed, 1);
    }

    #[test]
    fn test_replace_inherits_side() {
        let mut eng = LobEngine::new();
        eng.apply(add(1, 100, Side::Bid, 1000, 500));
        eng.apply(BookEvent::Replace {
            locate: 1,
            old_ref: 100,
            new_ref: 200,
            price: 999,
            shares: 400,
        });

        let book = eng.book(1).unwrap();
        assert!(!book.orders.contains_key(&100));
        let new = book.orders[&200];
        assert_eq!(new.side, Side::Bid);
        assert_eq!(new.price, 999);
        assert_eq!(new.remaining, 400);
    }

    #[test]
    fn test_unknown_refs_counted() {
        let mut eng = LobEngine::new();
        eng.apply(reduce(1, 999, 100)); // no such book/order
        eng.apply(BookEvent::Delete {
            locate: 2,
            order_ref: 888,
        });
        eng.apply(BookEvent::Replace {
            locate: 3,
            old_ref: 1,
            new_ref: 2,
            price: 100,
            shares: 50,
        });
        assert_eq!(eng.stats.unknown_refs, 3);
        assert_eq!(eng.stats.events_applied, 0);
    }

    #[test]
    fn test_same_price_multiple_orders_aggregate() {
        let mut eng = LobEngine::new();
        eng.apply(add(1, 100, Side::Bid, 1000, 500));
        eng.apply(add(1, 101, Side::Bid, 1000, 300));
        eng.apply(add(1, 102, Side::Ask, 1000, 100));

        let rows = eng.depth_rows();
        assert_eq!(rows.len(), 2);
        let bid = rows.iter().find(|r| r.side == Side::Bid).unwrap();
        assert_eq!(bid.total_shares, 800);
        assert_eq!(bid.order_count, 2);
        let ask = rows.iter().find(|r| r.side == Side::Ask).unwrap();
        assert_eq!(ask.total_shares, 100);
        assert_eq!(ask.order_count, 1);
    }

    #[test]
    fn test_depth_row_ordering_best_first() {
        let mut eng = LobEngine::new();
        eng.apply(add(1, 100, Side::Bid, 1000, 100));
        eng.apply(add(1, 101, Side::Bid, 1005, 100)); // better bid
        eng.apply(add(1, 102, Side::Ask, 1010, 100));
        eng.apply(add(1, 103, Side::Ask, 1015, 100));

        let rows = eng.depth_rows();
        let prices: Vec<u32> = rows.iter().map(|r| r.price).collect();
        // bids best-first (1005 before 1000), then asks best-first (1010 before 1015)
        assert_eq!(prices, vec![1005, 1000, 1010, 1015]);
    }

    #[test]
    fn test_reduce_clamps_overfill() {
        let mut eng = LobEngine::new();
        eng.apply(add(1, 100, Side::Bid, 1000, 100));
        eng.apply(reduce(1, 100, 150)); // more than remaining — clamp
        assert_eq!(eng.live_orders(), 0);
    }

    #[test]
    fn test_write_depth_parquet_smoke() {
        let mut eng = LobEngine::new();
        eng.apply(BookEvent::SetSymbol {
            locate: 1,
            symbol: "TEST".into(),
        });
        eng.apply(add(1, 100, Side::Bid, 1000, 500));
        eng.apply(add(1, 101, Side::Ask, 1001, 300));

        let rows = eng.depth_rows();
        let path = std::env::temp_dir().join("lob_depth_test.parquet");
        let n = write_depth_parquet(&rows, path.to_str().unwrap()).unwrap();
        assert_eq!(n, 2);
        std::fs::remove_file(&path).ok();
    }
}
