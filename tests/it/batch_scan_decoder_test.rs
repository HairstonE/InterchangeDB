//! DB-87: the batch scan (`BatchScan`) decodes stored rows straight into
//! column arrays; it must give what the row `SeqScan` gives.
//!
//! Three tests, each run on every storage engine of the matrix (`for_each_engine!`):
//!
//! 1. `scan_matches_row_scan` (path 4, property): a table of random column
//!    types and random rows (0 to 2600, with the batch borders at 1024 often
//!    hit), some rows then updated and deleted (LSM keeps tombstones, B-tree
//!    overwrites), next to two other tables whose keys touch this one's range.
//!    The batches must match, batch by batch, what `RowToBatch` over `SeqScan`
//!    cuts from the same table: same row count, same column forms, same rows
//!    to the bit. The kept scans (`KeptScans::scan_batches`) must read the
//!    table once and give the same batches again, and read again when the
//!    table does not fit their limit.
//! 2. `scan_sees_what_the_snapshot_sees` (path 4, MVCC): the same plan under
//!    `TxnEngine`. A reader that began before a writer changed the table must
//!    see the old rows, the writer its own, and a reader after the commit the
//!    new ones, whether the writer committed, aborted, or is still open; the
//!    batch scan and the row scan must agree in each view.
//! 3. `corrupt_bytes_fail_alike` (path 7, decode surface): one stored row is
//!    random bytes, or a valid row with bytes flipped, cut, or added. The row
//!    scan and the batch scan must both fail with the same error, or both
//!    give the same rows.
//!
//! Equality is on bincode bytes, which tell apart the `Value` variants and
//! every float bit that `Value`'s `==` merges.

use std::sync::Arc;

use proptest::prelude::*;
use tempfile::TempDir;

use interchangedb::catalog::{ColumnDef, Schema, TableId};
use interchangedb::execution::batch::{
    Batch, BatchOperator, BatchToRow, Column, RowToBatch, BATCH_ROW_COUNT_MAX,
};
use interchangedb::execution::batch_scan::BatchScan;
use interchangedb::execution::{seq_scan_table_reads, Executor, KeptScans, SeqScan, Tuple};
use interchangedb::layout::RowLayout;
use interchangedb::storage::StorageEngine;
use interchangedb::table::Table;
use interchangedb::txn::engine::TxnEngine;
use interchangedb::txn::{TransactionManager, TxnId, TxnMode};
use interchangedb::types::{keyenc, tuple, ColumnType, Decimal, Float8, Value};
use interchangedb::wal::{LogRecord, Lsn, Wal};

const TABLE: TableId = TableId(5);

// ---- generators -----------------------------------------------------------

fn column_type() -> BoxedStrategy<ColumnType> {
    prop_oneof![
        Just(ColumnType::Int32),
        Just(ColumnType::Int64),
        Just(ColumnType::Float8),
        Just(ColumnType::Boolean),
        Just(ColumnType::Varchar(2000)),
        Just(ColumnType::Bytes(2000)),
        Just(ColumnType::Char(8)),
        Just(ColumnType::Date),
        Just(ColumnType::Timestamp),
        Just(ColumnType::Decimal {
            precision: 18,
            scale: 4
        }),
        Just(ColumnType::Numeric),
    ]
    .boxed()
}

/// A value of column type `ty`, or NULL one time in five.
fn cell(ty: ColumnType) -> BoxedStrategy<Value> {
    let value: BoxedStrategy<Value> = match ty {
        ColumnType::Int32 => any::<i32>().prop_map(Value::Int32).boxed(),
        ColumnType::Int64 => any::<i64>().prop_map(Value::Int64).boxed(),
        ColumnType::Float8 => prop_oneof![
            any::<u64>().prop_map(f64::from_bits),
            Just(-0.0),
            Just(0.0),
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
        ]
        .prop_map(|x| Value::Float8(Float8(x)))
        .boxed(),
        ColumnType::Boolean => any::<bool>().prop_map(Value::Boolean).boxed(),
        ColumnType::Varchar(_) => prop_oneof![
            8 => ".{0,12}",
            2 => Just(String::new()),
            1 => "[a-z]{300,500}",
        ]
        .prop_map(Value::Varchar)
        .boxed(),
        ColumnType::Bytes(_) => prop_oneof![
            8 => proptest::collection::vec(any::<u8>(), 0..12),
            1 => proptest::collection::vec(any::<u8>(), 300..500),
        ]
        .prop_map(Value::Bytes)
        .boxed(),
        ColumnType::Char(_) => "[a-z0-9]{0,8}".prop_map(Value::Char).boxed(),
        ColumnType::Date => any::<i32>().prop_map(Value::Date).boxed(),
        ColumnType::Timestamp => any::<i64>().prop_map(Value::Timestamp).boxed(),
        ColumnType::Decimal { scale, .. } => (-1_000_000_000_000_000i64..1_000_000_000_000_000)
            .prop_map(move |m| Value::Decimal(Decimal::from_i64_with_scale(m, scale)))
            .boxed(),
        ColumnType::Numeric => (any::<i64>(), 0..=Decimal::MAX_SCALE)
            .prop_map(|(m, scale)| Value::Decimal(Decimal::from_i64_with_scale(m, scale)))
            .boxed(),
    };
    prop_oneof![1 => Just(Value::Null), 4 => value].boxed()
}

/// A table: column 0 is the Int32 primary key; `types` are the other columns.
fn schema(types: &[ColumnType]) -> Schema {
    let mut columns = vec![ColumnDef {
        name: "id".into(),
        ty: ColumnType::Int32,
        nullable: false,
        default: None,
    }];
    columns.extend(types.iter().enumerate().map(|(i, ty)| ColumnDef {
        name: format!("c{i}"),
        ty: *ty,
        nullable: true,
        default: None,
    }));
    Schema {
        name: "t".into(),
        table_id: TABLE,
        columns,
        primary_key: vec![0],
    }
}

/// The data of one case: the other columns of each row, rows to update (by
/// position, taken modulo the row count) and to delete.
#[derive(Debug, Clone)]
struct Plan {
    types: Vec<ColumnType>,
    rows: Vec<Vec<Value>>,
    updates: Vec<(usize, Vec<Value>)>,
    deletes: Vec<usize>,
}

fn plan() -> impl Strategy<Value = Plan> {
    let max = BATCH_ROW_COUNT_MAX;
    let count = prop_oneof![
        Just(0),
        Just(1),
        Just(max - 1),
        Just(max),
        Just(max + 1),
        Just(2 * max),
        Just(2 * max + 1),
        0..=(2 * max + 500),
    ];
    (proptest::collection::vec(column_type(), 1..5), count).prop_flat_map(|(types, count)| {
        let row = {
            let types = types.clone();
            move || types.iter().map(|ty| cell(*ty)).collect::<Vec<_>>()
        };
        let changes = count.min(150);
        (
            Just(types.clone()),
            proptest::collection::vec(row(), count),
            proptest::collection::vec((any::<usize>(), row()), 0..=changes),
            proptest::collection::vec(any::<usize>(), 0..=changes),
        )
            .prop_map(|(types, rows, updates, deletes)| Plan {
                types,
                rows,
                updates,
                deletes,
            })
    })
}

fn full_row(position: usize, rest: &[Value]) -> Vec<Value> {
    let mut row = vec![Value::Int32(position as i32 * 3)];
    row.extend_from_slice(rest);
    row
}

fn insert_rows<E: StorageEngine>(table: &Table<E, RowLayout>, plan: &Plan) {
    for (position, rest) in plan.rows.iter().enumerate() {
        table.insert(&full_row(position, rest)).unwrap();
    }
}

/// The updates, then the deletes: an update of a deleted row would fail.
fn change_rows<E: StorageEngine>(table: &Table<E, RowLayout>, plan: &Plan) {
    let count = plan.rows.len();
    if count == 0 {
        return;
    }
    for (position, rest) in &plan.updates {
        let row = full_row(position % count, rest);
        table.update_by_pk(&row[..1], &row).unwrap();
    }
    for position in &plan.deletes {
        let id = Value::Int32((position % count) as i32 * 3);
        table.delete_by_pk(&[id]).unwrap();
    }
}

// ---- the comparison -------------------------------------------------------

fn exact(rows: &[Tuple]) -> Vec<u8> {
    bincode::serialize(rows).unwrap()
}

/// The form of a column: its Arrow type, or "list".
fn form(column: &Column) -> String {
    match column {
        Column::Arrow(array) => format!("{:?}", array.data_type()),
        Column::Values(_) => "list".into(),
        Column::Picked(_) => "picked".into(),
    }
}

fn drain_batches(mut source: impl BatchOperator) -> interchangedb::Result<Vec<Batch>> {
    let mut batches = Vec::new();
    while let Some(batch) = source.next_batch()? {
        batches.push(batch);
    }
    assert!(source.next_batch()?.is_none(), "an ended scan stays ended");
    Ok(batches)
}

/// What the row scan gives, cut into batches by the bridge.
fn row_scan_batches<E: StorageEngine + 'static>(
    table: &Table<E, RowLayout>,
) -> interchangedb::Result<Vec<Batch>> {
    let scan = SeqScan::new(table)?;
    drain_batches(RowToBatch::new(Box::new(scan)))
}

fn assert_same_batches(label: &str, got: &[Batch], want: &[Batch]) {
    assert_eq!(got.len(), want.len(), "{label}: batch count");
    for (index, (got, want)) in got.iter().zip(want).enumerate() {
        assert_eq!(got.row_count(), want.row_count(), "{label}: batch {index}");
        assert!(got.row_count() > 0, "{label}: no empty batch");
        let forms = |batch: &Batch| batch.columns().iter().map(form).collect::<Vec<_>>();
        assert_eq!(forms(got), forms(want), "{label}: forms of batch {index}");
        assert_eq!(
            exact(&got.clone().into_rows()),
            exact(&want.clone().into_rows()),
            "{label}: rows of batch {index}"
        );
    }
}

/// The batch scan, and the kept batch scan on its first read, give the
/// batches the row scan's rows make.
fn assert_scans_agree<E: StorageEngine + 'static>(label: &str, table: &Table<E, RowLayout>) {
    let want = row_scan_batches(table).unwrap();
    let got = drain_batches(BatchScan::new(table).unwrap()).unwrap();
    assert_same_batches(label, &got, &want);
    // Through the bridge back to rows, as a plan above the scan reads them.
    let rows: Vec<Tuple> = {
        let mut back = BatchToRow::new(Box::new(BatchScan::new(table).unwrap()));
        let mut rows = Vec::new();
        while let Some(row) = back.next().unwrap() {
            rows.push(row);
        }
        rows
    };
    assert_eq!(exact(&rows), exact(&table.scan().unwrap()), "{label}: rows");
}

fn assert_kept_scans<E: StorageEngine + 'static>(table: &Table<E, RowLayout>) {
    let want = row_scan_batches(table).unwrap();
    let row_count: usize = want.iter().map(Batch::row_count).sum();
    let kept = KeptScans::new(row_count);
    let reads = seq_scan_table_reads();
    for _ in 0..3 {
        let got = drain_batches(kept.scan_batches("t", table).unwrap()).unwrap();
        assert_same_batches("kept", &got, &want);
    }
    let reads_kept = seq_scan_table_reads() - reads;
    assert_eq!(reads_kept, 1, "a table within the limit is read once");
    if row_count > 0 {
        let too_small = KeptScans::new(row_count - 1);
        let reads = seq_scan_table_reads();
        for _ in 0..2 {
            let got = drain_batches(too_small.scan_batches("t", table).unwrap()).unwrap();
            assert_same_batches("unkept", &got, &want);
        }
        assert_eq!(
            seq_scan_table_reads() - reads,
            2,
            "a table past the limit is read each time"
        );
    }
}

// ---- 1. the property over the engines -------------------------------------

/// Two tables whose keys sit next to this one's range, with another shape.
fn neighbours<E: StorageEngine>(engine: &Arc<E>) {
    for id in [TABLE.0 - 1, TABLE.0 + 1] {
        let schema = Schema {
            name: format!("n{id}"),
            table_id: TableId(id),
            columns: vec![ColumnDef {
                name: "id".into(),
                ty: ColumnType::Int32,
                nullable: false,
                default: None,
            }],
            primary_key: vec![0],
        };
        let table = Table::new(engine.clone(), Arc::new(schema), RowLayout);
        for key in [0, 1, i32::MAX] {
            table.insert(&[Value::Int32(key)]).unwrap();
        }
    }
}

fn scan_matches<E: StorageEngine + 'static>(name: &str, engine: Arc<E>, plan: &Plan) {
    neighbours(&engine);
    let table = Table::new(engine, Arc::new(schema(&plan.types)), RowLayout);
    insert_rows(&table, plan);
    assert_scans_agree(&format!("{name}, inserted"), &table);
    change_rows(&table, plan);
    assert_scans_agree(&format!("{name}, changed"), &table);
    assert_kept_scans(&table);
}

macro_rules! scan_matches_row_scan {
    ($name:ident, $engine:ty, $ctor:path) => {
        mod $name {
            use super::*;
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(24))]
                #[test]
                fn scan_matches_row_scan(plan in plan()) {
                    let (engine, _dir) = $ctor().into_parts();
                    scan_matches(stringify!($name), Arc::new(engine), &plan);
                }
            }
        }
    };
}

mod scan_matches_rows {
    use super::*;
    testkit::for_each_engine!(scan_matches_row_scan);
}

// ---- 2. snapshots ---------------------------------------------------------

struct Env<E: StorageEngine> {
    engine: Arc<E>,
    txn_mgr: Arc<TransactionManager>,
    wal: Arc<Wal>,
    _dir: TempDir,
}

impl<E: StorageEngine> Env<E> {
    fn new(engine: Arc<E>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            engine,
            txn_mgr: Arc::new(TransactionManager::new()),
            wal: Arc::new(Wal::open(&dir.path().join("wal")).unwrap()),
            _dir: dir,
        }
    }

    fn begin(&self, mode: TxnMode) -> TxnId {
        let txn_id = self.txn_mgr.begin(mode, Lsn::INVALID).unwrap();
        if mode == TxnMode::ReadWrite {
            let begin_lsn = self.wal.append(&mut LogRecord::begin(txn_id.0)).unwrap();
            self.txn_mgr.update_last_lsn(txn_id, begin_lsn).unwrap();
        }
        txn_id
    }

    fn table(&self, txn_id: TxnId, types: &[ColumnType]) -> Table<TxnEngine<E>, RowLayout> {
        let handle = TxnEngine::new(
            self.engine.clone(),
            self.txn_mgr.clone(),
            self.wal.clone(),
            txn_id,
        );
        Table::new(Arc::new(handle), Arc::new(schema(types)), RowLayout)
    }

    fn commit(&self, txn_id: TxnId) {
        let prev_lsn = self.txn_mgr.last_lsn(txn_id).unwrap();
        let commit_ts = self.txn_mgr.assign_commit_ts(txn_id).unwrap();
        let mut record = LogRecord::commit(txn_id.0, prev_lsn, commit_ts.0);
        let commit_lsn = self.wal.append(&mut record).unwrap();
        self.wal.sync_to(commit_lsn).unwrap();
        self.txn_mgr.lock_manager().release_all(txn_id);
        self.txn_mgr.commit(txn_id).unwrap();
    }

    fn abort(&self, txn_id: TxnId) {
        let prev_lsn = self.txn_mgr.last_lsn(txn_id).unwrap();
        let abort_lsn = self
            .wal
            .append(&mut LogRecord::abort(txn_id.0, prev_lsn))
            .unwrap();
        self.wal.sync_to(abort_lsn).unwrap();
        self.txn_mgr.lock_manager().release_all(txn_id);
        self.txn_mgr.abort(txn_id).unwrap();
    }
}

fn snapshot_case<E: StorageEngine + 'static>(engine: Arc<E>, plan: &Plan, writer_end: u8) {
    let env = Env::new(engine);
    let seed = env.begin(TxnMode::ReadWrite);
    insert_rows(&env.table(seed, &plan.types), plan);
    env.commit(seed);

    let reader = env.begin(TxnMode::ReadOnly);
    let before = env.table(reader, &plan.types).scan().unwrap();
    assert_eq!(before.len(), plan.rows.len());

    let writer = env.begin(TxnMode::ReadWrite);
    let writer_table = env.table(writer, &plan.types);
    change_rows(&writer_table, plan);

    // The reader still sees the seed, the writer its own changes.
    let reader_table = env.table(reader, &plan.types);
    assert_scans_agree("reader during", &reader_table);
    assert_eq!(exact(&reader_table.scan().unwrap()), exact(&before));
    assert_scans_agree("writer during", &writer_table);

    let after = writer_table.scan().unwrap();
    match writer_end {
        0 => env.commit(writer),
        1 => env.abort(writer),
        _ => {}
    }
    let (late_reader, expected) = (
        env.begin(TxnMode::ReadOnly),
        if writer_end == 0 {
            after
        } else {
            before.clone()
        },
    );
    let late_table = env.table(late_reader, &plan.types);
    assert_scans_agree("reader after", &late_table);
    assert_eq!(exact(&late_table.scan().unwrap()), exact(&expected));
    assert_scans_agree("reader still", &reader_table);
    assert_eq!(exact(&reader_table.scan().unwrap()), exact(&before));
}

macro_rules! scan_sees_what_the_snapshot_sees {
    ($name:ident, $engine:ty, $ctor:path) => {
        mod $name {
            use super::*;
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(10))]
                #[test]
                fn scan_sees_what_the_snapshot_sees(plan in plan(), writer_end in 0..3u8) {
                    let (engine, _dir) = $ctor().into_parts();
                    snapshot_case(Arc::new(engine), &plan, writer_end);
                }
            }
        }
    };
}

mod snapshots {
    use super::*;
    testkit::for_each_engine!(scan_sees_what_the_snapshot_sees);
}

// ---- 3. corrupt bytes -----------------------------------------------------

/// The stored bytes of one row to plant: random bytes, or a valid encoding
/// with a byte set, bytes cut off, or bytes added.
#[derive(Debug, Clone)]
enum Damage {
    Random(Vec<u8>),
    Set(usize, u8),
    Cut(usize),
    Add(Vec<u8>),
}

fn damage() -> impl Strategy<Value = Damage> {
    prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..40).prop_map(Damage::Random),
        (
            any::<usize>(),
            prop_oneof![Just(0xFF), Just(0x80), any::<u8>()]
        )
            .prop_map(|(at, byte)| Damage::Set(at, byte)),
        any::<usize>().prop_map(Damage::Cut),
        proptest::collection::vec(any::<u8>(), 1..4).prop_map(Damage::Add),
    ]
}

fn damaged_bytes(valid: &[u8], damage: &Damage) -> Vec<u8> {
    let mut bytes = valid.to_vec();
    match damage {
        Damage::Random(random) => bytes = random.clone(),
        Damage::Set(at, byte) if !bytes.is_empty() => {
            let at = at % bytes.len();
            bytes[at] = *byte;
        }
        Damage::Cut(at) if !bytes.is_empty() => bytes.truncate(at % bytes.len()),
        Damage::Add(more) => bytes.extend_from_slice(more),
        _ => {}
    }
    bytes
}

fn corrupt_case<E: StorageEngine + 'static>(
    engine: Arc<E>,
    types: &[ColumnType],
    good: &[Vec<Value>],
    planted: (&Vec<Value>, &Damage, i32),
) -> bool {
    let schema = schema(types);
    let column_types = schema.column_types();
    let table = Table::new(engine.clone(), Arc::new(schema), RowLayout);
    for (position, rest) in good.iter().enumerate() {
        table.insert(&full_row(position, rest)).unwrap();
    }
    // The planted row's key is in the table's range, at a key of its own.
    let (rest, damage, id) = planted;
    let mut row = vec![Value::Int32(id)];
    row.extend_from_slice(rest);
    let valid = tuple::encode(&column_types, &row).unwrap();
    let pk = keyenc::encode_key_components(&[&row[0]], &[ColumnType::Int32]).unwrap();
    let key = [TABLE.0.to_be_bytes().as_slice(), &pk].concat();
    engine.put(&key, &damaged_bytes(&valid, damage)).unwrap();

    let row_scan = table.scan().map(|rows| exact(&rows));
    let batch_scan = BatchScan::new(&table).and_then(|scan| {
        let mut back = BatchToRow::new(Box::new(scan));
        let mut rows = Vec::new();
        while let Some(row) = back.next()? {
            rows.push(row);
        }
        Ok(exact(&rows))
    });
    match (&row_scan, &batch_scan) {
        (Ok(want), Ok(got)) => assert_eq!(got, want),
        (Err(want), Err(got)) => assert_eq!(got.to_string(), want.to_string()),
        _ => panic!("row scan {row_scan:?} but batch scan {batch_scan:?}"),
    }
    row_scan.is_err()
}

/// Column types, the good rows, the planted row's values, the damage and the
/// planted row's key.
type CorruptCase = (Vec<ColumnType>, Vec<Vec<Value>>, Vec<Value>, Damage, i32);

fn corrupt_plan() -> impl Strategy<Value = CorruptCase> {
    proptest::collection::vec(column_type(), 1..5).prop_flat_map(|types| {
        let row = {
            let types = types.clone();
            move || types.iter().map(|ty| cell(*ty)).collect::<Vec<_>>()
        };
        (
            Just(types.clone()),
            proptest::collection::vec(row(), 0..4),
            row(),
            damage(),
            any::<i32>(),
        )
    })
}

macro_rules! corrupt_bytes_fail_alike {
    ($name:ident, $engine:ty, $ctor:path) => {
        mod $name {
            use super::*;
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(256))]
                #[test]
                fn corrupt_bytes_fail_alike((types, good, rest, damage, id) in corrupt_plan()) {
                    let (engine, _dir) = $ctor().into_parts();
                    corrupt_case(Arc::new(engine), &types, &good, (&rest, &damage, id));
                }
            }

            // The property above could pass if no damage ever failed a decode;
            // these four must fail, in both scans, with the row decoder's error.
            #[test]
            fn known_damage_is_an_error() {
                let types = [ColumnType::Boolean, ColumnType::Varchar(20)];
                let rest = vec![Value::Boolean(true), Value::Varchar("abc".into())];
                for damage in [
                    Damage::Cut(3),
                    Damage::Add(vec![7]),
                    Damage::Set(5, 2),
                    Damage::Set(8, 0xFF),
                ] {
                    let (engine, _dir) = $ctor().into_parts();
                    assert!(
                        corrupt_case(Arc::new(engine), &types, &[], (&rest, &damage, 1)),
                        "{damage:?}"
                    );
                }
            }
        }
    };
}

mod corrupt_bytes {
    use super::*;
    testkit::for_each_engine!(corrupt_bytes_fail_alike);
}
