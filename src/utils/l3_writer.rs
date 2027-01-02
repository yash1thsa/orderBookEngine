use crate::schema::itchformat::*;
use arrow::array::builder::{
    BinaryBuilder, Int32Builder, Int64Builder, StringBuilder, UInt32Builder, UInt64Builder,
};
use arrow::array::{ArrayRef, DictionaryArray, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::ipc::writer::{FileWriter, IpcWriteOptions};
use arrow::ipc::CompressionType;
use arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::WriterProperties;
use std::fs;
use std::fs::File;
use std::sync::Arc;

/// Fields shared by every message in a stream.
struct Common {
    msg_index: i32,
    timestamp: i64,
    stock_locate: i32,
    tracking_number: u64,
}

fn decode_symbol(raw: &[u8; 8]) -> String {
    std::str::from_utf8(raw)
        .unwrap_or("")
        .trim_end_matches([' ', '\0'])
        .to_string()
}

fn decode_mpid(raw: &[u8; 4]) -> String {
    std::str::from_utf8(raw)
        .unwrap_or("")
        .trim_end_matches([' ', '\0'])
        .to_string()
}

// book.arrow message_type dictionary (fixed — IPC file format allows one
// dictionary per field across all batches, so keys index this static table)
const BOOK_TYPE_NAMES: [&str; 10] = [
    "SystemEvent",
    "StockDirectory",
    "AddOrder",
    "AddOrderMPID",
    "OrderExecuted",
    "OrderExecutedWithPrice",
    "OrderCancel",
    "OrderDelete",
    "OrderReplace",
    "OrderPriorityUpdateY",
];
const T_SYSTEM_EVENT: i32 = 0;
const T_STOCK_DIRECTORY: i32 = 1;
const T_ADD_ORDER: i32 = 2;
const T_ADD_ORDER_MPID: i32 = 3;
const T_ORDER_EXECUTED: i32 = 4;
const T_ORDER_EXECUTED_WITH_PRICE: i32 = 5;
const T_ORDER_CANCEL: i32 = 6;
const T_ORDER_DELETE: i32 = 7;
const T_ORDER_REPLACE: i32 = 8;
const T_ORDER_PRIORITY_UPDATE_Y: i32 = 9;

const INFO_TYPE_NAMES: [&str; 5] = [
    "Trade",
    "CrossTrade",
    "StockTradingAction",
    "NetOrderImbalanceIndicator",
    "MarketParticipantPosition",
];
const T_TRADE: i32 = 0;
const T_CROSS_TRADE: i32 = 1;
const T_STOCK_TRADING_ACTION: i32 = 2;
const T_NOII: i32 = 3;
const T_MPP: i32 = 4;

/// Output sink: Arrow IPC file or Parquet file. Both consume the same
/// record batches built by the streams.
enum BatchSink {
    Ipc(FileWriter<File>),
    Parquet(ArrowWriter<File>),
}

impl BatchSink {
    fn write_batch(&mut self, batch: &RecordBatch) {
        match self {
            BatchSink::Ipc(w) => w.write(batch).expect("Failed to write record batch"),
            BatchSink::Parquet(w) => w.write(batch).expect("Failed to write record batch"),
        }
    }

    fn finish(self) {
        match self {
            BatchSink::Ipc(mut w) => {
                w.finish().expect("Failed to finish Arrow IPC file");
            }
            BatchSink::Parquet(w) => {
                w.close().expect("Failed to finish Parquet file");
            }
        }
    }
}

fn create_sink(path: &str, schema: &SchemaRef, parquet: bool) -> BatchSink {
    let file = File::create(path).unwrap_or_else(|e| panic!("Failed to create {path}: {e}"));
    if parquet {
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::default()))
            .set_max_row_group_size(1_000_000)
            .build();
        BatchSink::Parquet(
            ArrowWriter::try_new(file, schema.clone(), Some(props))
                .expect("Failed to create Parquet writer"),
        )
    } else {
        let options = IpcWriteOptions::default()
            .try_with_compression(Some(CompressionType::LZ4_FRAME))
            .expect("LZ4 IPC compression unavailable");
        BatchSink::Ipc(
            FileWriter::try_new_with_options(file, schema, options)
                .expect("Failed to create Arrow IPC writer"),
        )
    }
}

fn common(msg_index: i32, timestamp: u64, stock_locate: u16, tracking_number: u64) -> Common {
    Common {
        msg_index,
        timestamp: timestamp as i64,
        stock_locate: stock_locate as i32,
        tracking_number,
    }
}

/* =========================
BOOK STREAM (order lifecycle + context)
========================= */

#[derive(Default)]
struct BookPayload<'a> {
    symbol: Option<String>,
    order_reference_number: Option<u64>,
    original_order_reference_number: Option<u64>,
    new_order_reference_number: Option<u64>,
    buy_sell_indicator: Option<i32>,
    price: Option<u32>,
    shares: Option<u32>,
    executed_shares: Option<u32>,
    cancelled_shares: Option<u32>,
    execution_price: Option<u32>,
    match_number: Option<u64>,
    event_code: Option<i32>,
    market_category: Option<i32>,
    financial_status: Option<i32>,
    round_lot_size: Option<u32>,
    round_lots_only: Option<i32>,
    mpid: Option<String>,
    printable: Option<i32>,
    payload: Option<&'a [u8]>,
}

struct BookStream {
    writer: Option<BatchSink>,
    schema: SchemaRef,
    batch_size: usize,
    n_rows: usize,
    total_rows: usize,

    type_keys: Int32Builder,
    dict_values: ArrayRef,
    timestamp: Int64Builder,
    stock_locate: Int32Builder,
    tracking_number: UInt64Builder,
    symbol: StringBuilder,

    // core payload — required for L3 book reconstruction, liquidity, OFI
    order_reference_number: UInt64Builder,
    original_order_reference_number: UInt64Builder,
    new_order_reference_number: UInt64Builder,
    buy_sell_indicator: Int32Builder,
    price: UInt32Builder,
    shares: UInt32Builder,
    executed_shares: UInt32Builder,
    cancelled_shares: UInt32Builder,
    execution_price: UInt32Builder,
    match_number: UInt64Builder,
    mpid: StringBuilder,

    // non-essential columns — only built when full_schema is enabled
    event_code: Option<Int32Builder>,
    market_category: Option<Int32Builder>,
    financial_status: Option<Int32Builder>,
    round_lot_size: Option<UInt32Builder>,
    round_lots_only: Option<Int32Builder>,
    printable: Option<Int32Builder>,
    payload: Option<BinaryBuilder>,
}

impl BookStream {
    fn new(path: String, batch_size: usize, full: bool, parquet: bool) -> Self {
        let dict_type = DataType::Dictionary(
            Box::new(DataType::Int32),
            Box::new(DataType::Utf8),
        );
        let mut fields = vec![
            Field::new("message_type", dict_type, false),
            Field::new("timestamp", DataType::Int64, false),
            Field::new("stock_locate", DataType::Int32, false),
            Field::new("tracking_number", DataType::UInt64, false),
            Field::new("symbol", DataType::Utf8, true),
            Field::new("order_reference_number", DataType::UInt64, true),
            Field::new("original_order_reference_number", DataType::UInt64, true),
            Field::new("new_order_reference_number", DataType::UInt64, true),
            Field::new("buy_sell_indicator", DataType::Int32, true),
            Field::new("price", DataType::UInt32, true),
            Field::new("shares", DataType::UInt32, true),
            Field::new("executed_shares", DataType::UInt32, true),
            Field::new("cancelled_shares", DataType::UInt32, true),
            Field::new("execution_price", DataType::UInt32, true),
            Field::new("match_number", DataType::UInt64, true),
            Field::new("mpid", DataType::Utf8, true),
        ];
        if full {
            fields.extend([
                Field::new("event_code", DataType::Int32, true),
                Field::new("market_category", DataType::Int32, true),
                Field::new("financial_status", DataType::Int32, true),
                Field::new("round_lot_size", DataType::UInt32, true),
                Field::new("round_lots_only", DataType::Int32, true),
                Field::new("printable", DataType::Int32, true),
                Field::new("payload", DataType::Binary, true),
            ]);
        }
        let schema = Arc::new(Schema::new(fields));
        let writer = create_sink(&path, &schema, parquet);
        let cap = batch_size;
        Self {
            writer: Some(writer),
            schema,
            batch_size,
            n_rows: 0,
            total_rows: 0,
            type_keys: Int32Builder::with_capacity(cap),
            dict_values: Arc::new(StringArray::from(BOOK_TYPE_NAMES.to_vec())),
            timestamp: Int64Builder::with_capacity(cap),
            stock_locate: Int32Builder::with_capacity(cap),
            tracking_number: UInt64Builder::with_capacity(cap),
            symbol: StringBuilder::with_capacity(cap, cap * 9),
            order_reference_number: UInt64Builder::with_capacity(cap),
            original_order_reference_number: UInt64Builder::with_capacity(cap),
            new_order_reference_number: UInt64Builder::with_capacity(cap),
            buy_sell_indicator: Int32Builder::with_capacity(cap),
            price: UInt32Builder::with_capacity(cap),
            shares: UInt32Builder::with_capacity(cap),
            executed_shares: UInt32Builder::with_capacity(cap),
            cancelled_shares: UInt32Builder::with_capacity(cap),
            execution_price: UInt32Builder::with_capacity(cap),
            match_number: UInt64Builder::with_capacity(cap),
            mpid: StringBuilder::with_capacity(cap, cap * 5),
            event_code: full.then(|| Int32Builder::with_capacity(cap)),
            market_category: full.then(|| Int32Builder::with_capacity(cap)),
            financial_status: full.then(|| Int32Builder::with_capacity(cap)),
            round_lot_size: full.then(|| UInt32Builder::with_capacity(cap)),
            round_lots_only: full.then(|| Int32Builder::with_capacity(cap)),
            printable: full.then(|| Int32Builder::with_capacity(cap)),
            payload: full.then(|| BinaryBuilder::with_capacity(cap, cap * 8)),
        }
    }

    fn push(&mut self, c: &Common, p: &BookPayload) {
        self.type_keys.append_value(c.msg_index);
        self.timestamp.append_value(c.timestamp);
        self.stock_locate.append_value(c.stock_locate);
        self.tracking_number.append_value(c.tracking_number);

        match &p.symbol {
            Some(s) => self.symbol.append_value(s),
            None => self.symbol.append_null(),
        }
        match p.order_reference_number {
            Some(v) => self.order_reference_number.append_value(v),
            None => self.order_reference_number.append_null(),
        }
        match p.original_order_reference_number {
            Some(v) => self.original_order_reference_number.append_value(v),
            None => self.original_order_reference_number.append_null(),
        }
        match p.new_order_reference_number {
            Some(v) => self.new_order_reference_number.append_value(v),
            None => self.new_order_reference_number.append_null(),
        }
        match p.buy_sell_indicator {
            Some(v) => self.buy_sell_indicator.append_value(v),
            None => self.buy_sell_indicator.append_null(),
        }
        match p.price {
            Some(v) => self.price.append_value(v),
            None => self.price.append_null(),
        }
        match p.shares {
            Some(v) => self.shares.append_value(v),
            None => self.shares.append_null(),
        }
        match p.executed_shares {
            Some(v) => self.executed_shares.append_value(v),
            None => self.executed_shares.append_null(),
        }
        match p.cancelled_shares {
            Some(v) => self.cancelled_shares.append_value(v),
            None => self.cancelled_shares.append_null(),
        }
        match p.execution_price {
            Some(v) => self.execution_price.append_value(v),
            None => self.execution_price.append_null(),
        }
        match p.match_number {
            Some(v) => self.match_number.append_value(v),
            None => self.match_number.append_null(),
        }
        match &p.mpid {
            Some(s) => self.mpid.append_value(s),
            None => self.mpid.append_null(),
        }
        if let Some(b) = &mut self.event_code {
            match p.event_code {
                Some(v) => b.append_value(v),
                None => b.append_null(),
            }
        }
        if let Some(b) = &mut self.market_category {
            match p.market_category {
                Some(v) => b.append_value(v),
                None => b.append_null(),
            }
        }
        if let Some(b) = &mut self.financial_status {
            match p.financial_status {
                Some(v) => b.append_value(v),
                None => b.append_null(),
            }
        }
        if let Some(b) = &mut self.round_lot_size {
            match p.round_lot_size {
                Some(v) => b.append_value(v),
                None => b.append_null(),
            }
        }
        if let Some(b) = &mut self.round_lots_only {
            match p.round_lots_only {
                Some(v) => b.append_value(v),
                None => b.append_null(),
            }
        }
        if let Some(b) = &mut self.printable {
            match p.printable {
                Some(v) => b.append_value(v),
                None => b.append_null(),
            }
        }
        if let Some(b) = &mut self.payload {
            match p.payload {
                Some(v) => b.append_value(v),
                None => b.append_null(),
            }
        }
        self.n_rows += 1;
        self.total_rows += 1;
    }

    fn flush(&mut self) {
        if self.n_rows == 0 {
            return;
        }
        let message_type: ArrayRef = Arc::new(
            DictionaryArray::try_new(self.type_keys.finish(), self.dict_values.clone())
                .expect("Failed to build message_type dictionary"),
        );
        let mut cols: Vec<ArrayRef> = vec![
            message_type,
            Arc::new(self.timestamp.finish()),
            Arc::new(self.stock_locate.finish()),
            Arc::new(self.tracking_number.finish()),
            Arc::new(self.symbol.finish()),
            Arc::new(self.order_reference_number.finish()),
            Arc::new(self.original_order_reference_number.finish()),
            Arc::new(self.new_order_reference_number.finish()),
            Arc::new(self.buy_sell_indicator.finish()),
            Arc::new(self.price.finish()),
            Arc::new(self.shares.finish()),
            Arc::new(self.executed_shares.finish()),
            Arc::new(self.cancelled_shares.finish()),
            Arc::new(self.execution_price.finish()),
            Arc::new(self.match_number.finish()),
            Arc::new(self.mpid.finish()),
        ];
        macro_rules! finish_opt {
            ($field:ident, $ty:ty) => {
                if let Some(mut b) = self.$field.take() {
                    cols.push(Arc::new(b.finish()));
                    self.$field = Some(<$ty>::with_capacity(self.batch_size));
                }
            };
        }
        finish_opt!(event_code, Int32Builder);
        finish_opt!(market_category, Int32Builder);
        finish_opt!(financial_status, Int32Builder);
        finish_opt!(round_lot_size, UInt32Builder);
        finish_opt!(round_lots_only, Int32Builder);
        finish_opt!(printable, Int32Builder);
        if let Some(mut b) = self.payload.take() {
            cols.push(Arc::new(b.finish()));
            self.payload = Some(BinaryBuilder::with_capacity(self.batch_size, self.batch_size * 8));
        }
        let batch =
            RecordBatch::try_new(self.schema.clone(), cols).expect("Failed to create record batch");
        self.writer
            .as_mut()
            .expect("writer already finished")
            .write_batch(&batch);
        self.n_rows = 0;
    }

    fn finish(&mut self) {
        self.flush();
        if let Some(w) = self.writer.take() {
            w.finish();
        }
    }
}

/* =========================
INFO STREAM (tape + regulatory)
========================= */

#[derive(Default)]
struct InfoPayload {
    symbol: Option<String>,
    order_reference_number: Option<u64>,
    buy_sell_indicator: Option<i32>,
    shares: Option<u64>,
    trade_price: Option<u32>,
    cross_price: Option<u32>,
    match_number: Option<u64>,
    cross_type: Option<i32>,
    paired_shares: Option<u64>,
    imbalance_shares: Option<u64>,
    imbalance_direction: Option<i32>,
    far_price: Option<u32>,
    near_price: Option<u32>,
    current_reference_price: Option<u32>,
    price_variation_indicator: Option<i32>,
    primary_market_maker: Option<i32>,
    market_maker_mode: Option<i32>,
    market_participant_state: Option<i32>,
    trading_state: Option<i32>,
    reason: Option<i32>,
}

struct InfoStream {
    writer: Option<BatchSink>,
    schema: SchemaRef,
    n_rows: usize,
    total_rows: usize,

    type_keys: Int32Builder,
    dict_values: ArrayRef,
    timestamp: Int64Builder,
    stock_locate: Int32Builder,
    tracking_number: UInt64Builder,
    symbol: StringBuilder,

    order_reference_number: UInt64Builder,
    buy_sell_indicator: Int32Builder,
    shares: UInt64Builder,
    trade_price: UInt32Builder,
    cross_price: UInt32Builder,
    match_number: UInt64Builder,
    cross_type: Int32Builder,
    paired_shares: UInt64Builder,
    imbalance_shares: UInt64Builder,
    imbalance_direction: Int32Builder,
    far_price: UInt32Builder,
    near_price: UInt32Builder,
    current_reference_price: UInt32Builder,
    price_variation_indicator: Int32Builder,
    primary_market_maker: Int32Builder,
    market_maker_mode: Int32Builder,
    market_participant_state: Int32Builder,
    trading_state: Int32Builder,
    reason: Int32Builder,
}

impl InfoStream {
    fn new(path: String, batch_size: usize, parquet: bool) -> Self {
        let dict_type = DataType::Dictionary(
            Box::new(DataType::Int32),
            Box::new(DataType::Utf8),
        );
        let fields = vec![
            Field::new("message_type", dict_type, false),
            Field::new("timestamp", DataType::Int64, false),
            Field::new("stock_locate", DataType::Int32, false),
            Field::new("tracking_number", DataType::UInt64, false),
            Field::new("symbol", DataType::Utf8, true),
            Field::new("order_reference_number", DataType::UInt64, true),
            Field::new("buy_sell_indicator", DataType::Int32, true),
            Field::new("shares", DataType::UInt64, true),
            Field::new("trade_price", DataType::UInt32, true),
            Field::new("cross_price", DataType::UInt32, true),
            Field::new("match_number", DataType::UInt64, true),
            Field::new("cross_type", DataType::Int32, true),
            Field::new("paired_shares", DataType::UInt64, true),
            Field::new("imbalance_shares", DataType::UInt64, true),
            Field::new("imbalance_direction", DataType::Int32, true),
            Field::new("far_price", DataType::UInt32, true),
            Field::new("near_price", DataType::UInt32, true),
            Field::new("current_reference_price", DataType::UInt32, true),
            Field::new("price_variation_indicator", DataType::Int32, true),
            Field::new("primary_market_maker", DataType::Int32, true),
            Field::new("market_maker_mode", DataType::Int32, true),
            Field::new("market_participant_state", DataType::Int32, true),
            Field::new("trading_state", DataType::Int32, true),
            Field::new("reason", DataType::Int32, true),
        ];
        let schema = Arc::new(Schema::new(fields));
        let writer = create_sink(&path, &schema, parquet);
        let cap = batch_size;
        Self {
            writer: Some(writer),
            schema,
            n_rows: 0,
            total_rows: 0,
            type_keys: Int32Builder::with_capacity(cap),
            dict_values: Arc::new(StringArray::from(INFO_TYPE_NAMES.to_vec())),
            timestamp: Int64Builder::with_capacity(cap),
            stock_locate: Int32Builder::with_capacity(cap),
            tracking_number: UInt64Builder::with_capacity(cap),
            symbol: StringBuilder::with_capacity(cap, cap * 9),
            order_reference_number: UInt64Builder::with_capacity(cap),
            buy_sell_indicator: Int32Builder::with_capacity(cap),
            shares: UInt64Builder::with_capacity(cap),
            trade_price: UInt32Builder::with_capacity(cap),
            cross_price: UInt32Builder::with_capacity(cap),
            match_number: UInt64Builder::with_capacity(cap),
            cross_type: Int32Builder::with_capacity(cap),
            paired_shares: UInt64Builder::with_capacity(cap),
            imbalance_shares: UInt64Builder::with_capacity(cap),
            imbalance_direction: Int32Builder::with_capacity(cap),
            far_price: UInt32Builder::with_capacity(cap),
            near_price: UInt32Builder::with_capacity(cap),
            current_reference_price: UInt32Builder::with_capacity(cap),
            price_variation_indicator: Int32Builder::with_capacity(cap),
            primary_market_maker: Int32Builder::with_capacity(cap),
            market_maker_mode: Int32Builder::with_capacity(cap),
            market_participant_state: Int32Builder::with_capacity(cap),
            trading_state: Int32Builder::with_capacity(cap),
            reason: Int32Builder::with_capacity(cap),
        }
    }

    fn push(&mut self, c: &Common, p: &InfoPayload) {
        self.type_keys.append_value(c.msg_index);
        self.timestamp.append_value(c.timestamp);
        self.stock_locate.append_value(c.stock_locate);
        self.tracking_number.append_value(c.tracking_number);

        match &p.symbol {
            Some(s) => self.symbol.append_value(s),
            None => self.symbol.append_null(),
        }
        match p.order_reference_number {
            Some(v) => self.order_reference_number.append_value(v),
            None => self.order_reference_number.append_null(),
        }
        match p.buy_sell_indicator {
            Some(v) => self.buy_sell_indicator.append_value(v),
            None => self.buy_sell_indicator.append_null(),
        }
        match p.shares {
            Some(v) => self.shares.append_value(v),
            None => self.shares.append_null(),
        }
        match p.trade_price {
            Some(v) => self.trade_price.append_value(v),
            None => self.trade_price.append_null(),
        }
        match p.cross_price {
            Some(v) => self.cross_price.append_value(v),
            None => self.cross_price.append_null(),
        }
        match p.match_number {
            Some(v) => self.match_number.append_value(v),
            None => self.match_number.append_null(),
        }
        match p.cross_type {
            Some(v) => self.cross_type.append_value(v),
            None => self.cross_type.append_null(),
        }
        match p.paired_shares {
            Some(v) => self.paired_shares.append_value(v),
            None => self.paired_shares.append_null(),
        }
        match p.imbalance_shares {
            Some(v) => self.imbalance_shares.append_value(v),
            None => self.imbalance_shares.append_null(),
        }
        match p.imbalance_direction {
            Some(v) => self.imbalance_direction.append_value(v),
            None => self.imbalance_direction.append_null(),
        }
        match p.far_price {
            Some(v) => self.far_price.append_value(v),
            None => self.far_price.append_null(),
        }
        match p.near_price {
            Some(v) => self.near_price.append_value(v),
            None => self.near_price.append_null(),
        }
        match p.current_reference_price {
            Some(v) => self.current_reference_price.append_value(v),
            None => self.current_reference_price.append_null(),
        }
        match p.price_variation_indicator {
            Some(v) => self.price_variation_indicator.append_value(v),
            None => self.price_variation_indicator.append_null(),
        }
        match p.primary_market_maker {
            Some(v) => self.primary_market_maker.append_value(v),
            None => self.primary_market_maker.append_null(),
        }
        match p.market_maker_mode {
            Some(v) => self.market_maker_mode.append_value(v),
            None => self.market_maker_mode.append_null(),
        }
        match p.market_participant_state {
            Some(v) => self.market_participant_state.append_value(v),
            None => self.market_participant_state.append_null(),
        }
        match p.trading_state {
            Some(v) => self.trading_state.append_value(v),
            None => self.trading_state.append_null(),
        }
        match p.reason {
            Some(v) => self.reason.append_value(v),
            None => self.reason.append_null(),
        }
        self.n_rows += 1;
        self.total_rows += 1;
    }

    fn flush(&mut self) {
        if self.n_rows == 0 {
            return;
        }
        let message_type: ArrayRef = Arc::new(
            DictionaryArray::try_new(self.type_keys.finish(), self.dict_values.clone())
                .expect("Failed to build message_type dictionary"),
        );
        let batch = RecordBatch::try_new(
            self.schema.clone(),
            vec![
                message_type,
                Arc::new(self.timestamp.finish()),
                Arc::new(self.stock_locate.finish()),
                Arc::new(self.tracking_number.finish()),
                Arc::new(self.symbol.finish()),
                Arc::new(self.order_reference_number.finish()),
                Arc::new(self.buy_sell_indicator.finish()),
                Arc::new(self.shares.finish()),
                Arc::new(self.trade_price.finish()),
                Arc::new(self.cross_price.finish()),
                Arc::new(self.match_number.finish()),
                Arc::new(self.cross_type.finish()),
                Arc::new(self.paired_shares.finish()),
                Arc::new(self.imbalance_shares.finish()),
                Arc::new(self.imbalance_direction.finish()),
                Arc::new(self.far_price.finish()),
                Arc::new(self.near_price.finish()),
                Arc::new(self.current_reference_price.finish()),
                Arc::new(self.price_variation_indicator.finish()),
                Arc::new(self.primary_market_maker.finish()),
                Arc::new(self.market_maker_mode.finish()),
                Arc::new(self.market_participant_state.finish()),
                Arc::new(self.trading_state.finish()),
                Arc::new(self.reason.finish()),
            ],
        )
        .expect("Failed to create record batch");
        self.writer
            .as_mut()
            .expect("writer already finished")
            .write_batch(&batch);
        self.n_rows = 0;
    }

    fn finish(&mut self) {
        self.flush();
        if let Some(w) = self.writer.take() {
            w.finish();
        }
    }
}

/* =========================
L3Writer — routes each message to book.arrow or info.arrow
========================= */

/// Output container format for the parsed streams.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutputFormat {
    /// Arrow IPC files (`book.arrow`/`info.arrow`), LZ4-compressed.
    Arrow,
    /// Parquet files (`book.parquet`/`info.parquet`), ZSTD-compressed.
    Parquet,
}

/// Writes parsed ITCH messages to two columnar files:
/// `book.*` (order lifecycle + session context) and `info.*`
/// (trade prints + regulatory messages), each in original feed order.
pub struct L3Writer {
    batch_size: usize,
    book: BookStream,
    info: Option<InfoStream>,
}

impl L3Writer {
    /// Creates a new writer with specified output directory and batch size.
    ///
    /// # Arguments
    ///
    /// * `output_dir` - Directory where `book.arrow` (and `info.arrow`, if
    ///   `include_info` is set) is written
    /// * `batch_size` - Number of messages per stream to buffer before flushing
    /// * `include_info` - when false, trade/regulatory messages are skipped
    ///   entirely and no `info.arrow` file is created
    /// * `full_schema` - when true, book.arrow also includes non-essential
    ///   columns (event_code, StockDirectory metadata, printable, payload)
    /// * `format` - [`OutputFormat::Arrow`] writes `book.arrow`/`info.arrow`
    ///   (LZ4 IPC); [`OutputFormat::Parquet`] writes `book.parquet`/`info.parquet`
    ///   (ZSTD, 1M-row groups)
    pub fn new(
        output_dir: String,
        batch_size: usize,
        include_info: bool,
        full_schema: bool,
        format: OutputFormat,
    ) -> Self {
        fs::create_dir_all(&output_dir).ok();
        let parquet = format == OutputFormat::Parquet;
        let ext = if parquet { "parquet" } else { "arrow" };
        Self {
            batch_size,
            book: BookStream::new(
                format!("{output_dir}/book.{ext}"),
                batch_size,
                full_schema,
                parquet,
            ),
            info: include_info.then(|| {
                InfoStream::new(format!("{output_dir}/info.{ext}"), batch_size, parquet)
            }),
        }
    }

    pub fn add_message(&mut self, msg: ItchMessage) {
        match msg {
            ItchMessage::SystemEvent(m) => {
                let c = common(T_SYSTEM_EVENT, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    event_code: Some(m.event_code as i32),
                    ..Default::default()
                });
            }
            ItchMessage::StockDirectory(m) => {
                let c = common(T_STOCK_DIRECTORY, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    symbol: Some(decode_symbol(&m.symbol)),
                    market_category: Some(m.market_category as i32),
                    financial_status: Some(m.financial_status as i32),
                    round_lot_size: Some(m.round_lot_size),
                    round_lots_only: Some(m.round_lots_only as i32),
                    ..Default::default()
                });
            }
            ItchMessage::AddOrder(m) => {
                let c = common(T_ADD_ORDER, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    symbol: Some(decode_symbol(&m.stock)),
                    order_reference_number: Some(m.order_reference_number),
                    buy_sell_indicator: Some(m.buy_sell_indicator as i32),
                    price: Some(m.price),
                    shares: Some(m.shares),
                    ..Default::default()
                });
            }
            ItchMessage::AddOrderMPID(m) => {
                let c = common(T_ADD_ORDER_MPID, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    symbol: Some(decode_symbol(&m.stock)),
                    order_reference_number: Some(m.order_reference_number),
                    buy_sell_indicator: Some(m.buy_sell_indicator as i32),
                    price: Some(m.price),
                    shares: Some(m.shares),
                    mpid: Some(decode_mpid(&m.attribution)),
                    ..Default::default()
                });
            }
            ItchMessage::OrderExecuted(m) => {
                let c = common(T_ORDER_EXECUTED, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    order_reference_number: Some(m.order_reference_number),
                    executed_shares: Some(m.executed_shares),
                    match_number: Some(m.match_number),
                    ..Default::default()
                });
            }
            ItchMessage::OrderExecutedWithPrice(m) => {
                let c = common(T_ORDER_EXECUTED_WITH_PRICE, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    order_reference_number: Some(m.order_reference_number),
                    executed_shares: Some(m.executed_shares),
                    execution_price: Some(m.execution_price),
                    match_number: Some(m.match_number),
                    printable: Some(m.printable as i32),
                    ..Default::default()
                });
            }
            ItchMessage::OrderCancel(m) => {
                let c = common(T_ORDER_CANCEL, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    order_reference_number: Some(m.order_reference_number),
                    cancelled_shares: Some(m.cancelled_shares),
                    ..Default::default()
                });
            }
            ItchMessage::OrderDelete(m) => {
                let c = common(T_ORDER_DELETE, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    order_reference_number: Some(m.order_reference_number),
                    ..Default::default()
                });
            }
            ItchMessage::OrderReplace(m) => {
                let c = common(T_ORDER_REPLACE, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    original_order_reference_number: Some(m.original_order_reference_number),
                    new_order_reference_number: Some(m.new_order_reference_number),
                    price: Some(m.price),
                    shares: Some(m.shares),
                    ..Default::default()
                });
            }
            ItchMessage::OrderPriorityUpdateY(m) => {
                let c = common(T_ORDER_PRIORITY_UPDATE_Y, m.timestamp, m.stock_locate, m.tracking_number as u64);
                self.book.push(&c, &BookPayload {
                    payload: Some(&m.payload),
                    ..Default::default()
                });
            }
            ItchMessage::Trade(m) => {
                if let Some(info) = &mut self.info {
                let c = common(T_TRADE, m.timestamp, m.stock_locate, m.tracking_number as u64);
                info.push(&c, &InfoPayload {
                    symbol: Some(decode_symbol(&m.stock)),
                    order_reference_number: Some(m.order_reference_number),
                    buy_sell_indicator: Some(m.buy_sell_indicator as i32),
                    shares: Some(m.shares as u64),
                    trade_price: Some(m.price),
                    match_number: Some(m.match_number),
                    ..Default::default()
                });
                }
            }
            ItchMessage::CrossTrade(m) => {
                if let Some(info) = &mut self.info {
                let c = common(T_CROSS_TRADE, m.timestamp, m.stock_locate, m.tracking_number as u64);
                info.push(&c, &InfoPayload {
                    symbol: Some(decode_symbol(&m.stock)),
                    shares: Some(m.shares),
                    cross_price: Some(m.cross_price),
                    match_number: Some(m.match_number),
                    cross_type: Some(m.cross_type as i32),
                    ..Default::default()
                });
                }
            }
            ItchMessage::StockTradingAction(m) => {
                if let Some(info) = &mut self.info {
                let c = common(T_STOCK_TRADING_ACTION, m.timestamp, m.stock_locate, m.tracking_number as u64);
                info.push(&c, &InfoPayload {
                    symbol: Some(decode_symbol(&m.stock)),
                    trading_state: Some(m.trading_state as i32),
                    reason: Some(m.reason as i32),
                    ..Default::default()
                });
                }
            }
            ItchMessage::NetOrderImbalanceIndicator(m) => {
                if let Some(info) = &mut self.info {
                let c = common(T_NOII, m.timestamp, m.stock_locate, m.tracking_number as u64);
                info.push(&c, &InfoPayload {
                    symbol: Some(decode_symbol(&m.stock)),
                    paired_shares: Some(m.paired_shares),
                    imbalance_shares: Some(m.imbalance_shares),
                    imbalance_direction: Some(m.imbalance_direction as i32),
                    far_price: Some(m.far_price),
                    near_price: Some(m.near_price),
                    current_reference_price: Some(m.current_reference_price),
                    cross_type: Some(m.cross_type as i32),
                    price_variation_indicator: Some(m.price_variation_indicator as i32),
                    ..Default::default()
                });
                }
            }
            ItchMessage::MarketParticipantPosition(m) => {
                if let Some(info) = &mut self.info {
                let c = common(T_MPP, m.timestamp, m.stock_locate, m.tracking_number as u64);
                info.push(&c, &InfoPayload {
                    symbol: Some(decode_symbol(&m.stock)),
                    primary_market_maker: Some(m.primary_market_maker as i32),
                    market_maker_mode: Some(m.market_maker_mode as i32),
                    market_participant_state: Some(m.market_participant_state as i32),
                    ..Default::default()
                });
                }
            }
            ItchMessage::Unknown(_) => {}
        }

        if self.book.n_rows >= self.batch_size {
            self.book.flush();
        }
        if let Some(info) = &mut self.info {
            if info.n_rows >= self.batch_size {
                info.flush();
            }
        }
    }

    /// Number of rows written to book.arrow so far.
    pub fn book_rows(&self) -> usize {
        self.book.total_rows
    }

    /// Number of rows written to info.arrow so far (0 when disabled).
    pub fn info_rows(&self) -> usize {
        self.info.as_ref().map_or(0, |i| i.total_rows)
    }

    /// Flush remaining buffered messages and finalize both Arrow files.
    pub fn flush_remaining(&mut self) {
        self.book.finish();
        if let Some(info) = &mut self.info {
            info.finish();
        }
    }
}
