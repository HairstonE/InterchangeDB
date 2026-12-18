//! `Catalog<E>` — public-facing API for table and index metadata.
//!
//! Owns an `Arc<E: StorageEngine>` and persists schemas via the system
//! tables defined in `system_tables`. Provides:
//!
//! - `Catalog::open(engine)` — bootstrap on fresh data dirs, load on existing.
//! - `create_table` / `drop_table` / `get_table` / `list_tables`.
//! - `create_index` (registers metadata only — Phase 12 wires maintenance).
//!
//! # Concurrency
//!
//! All DDL serializes through `ddl_mutex`. Reads (`get_table`, `list_tables`)
//! go through the in-memory `tables` cache via `RwLock` for read concurrency.
//! `next_user_table_id` and `next_index_id` are `AtomicU32` for fast
//! pre-allocation without holding the mutex while encoding system rows.
//!
//! # Durability (Q-56)
//!
//! Every catalog statement collects its rows (`RowRecorder`) and writes them
//! as one unit. A catalog opened with `open_logged` hands them to a
//! `CatalogLog`, which logs them as one transaction (one log sync) before the
//! engine writes, so a statement survives a close without a checkpoint and a
//! crash leaves all of it or none. `open` and `open_persistent` write the raw
//! engine: nothing survives a close without a checkpoint (scratch databases
//! and tests).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};

use crate::catalog::ids::{FIRST_SYSTEM_TABLE_ID, FIRST_USER_TABLE_ID, SYS_INDEXES_ID};
use crate::catalog::system_tables::{
    delete_view_rows, initialize_system_tables, is_initialized, load_system_tables,
    read_all_index_rows, read_all_views, read_id_marks, sys_indexes_schema, write_id_marks,
    write_view_rows,
};
use crate::catalog::{IndexDef, IndexId, Schema, TableId, ViewDef};
use crate::common::{ConstraintRule, Error, Result};
use crate::layout::{DataLayout, LayoutCtx, RowLayout};
use crate::sql::plan_cache::PlanCache;
use crate::storage::StorageEngine;
use crate::types::{ColumnType, Value};

pub use crate::storage::IndexEngineOpener;

/// One secondary index, resolved and ready to hand to
/// `Table::with_indexes`: definition + engine handle + the
/// `(indexed_cols ++ pk_cols)` type list used for secondary-key encoding.
#[derive(Clone)]
pub struct IndexHandle {
    pub id: IndexId,
    pub def: IndexDef,
    pub engine: Arc<dyn StorageEngine>,
    /// Concatenation of indexed column types + PK column types. Used by
    /// `encode_key_components` when building each entry's secondary key.
    pub key_types: Vec<ColumnType>,
}

/// One catalog row change: `Some(value)` is a put, `None` a delete.
pub type CatalogRow = (Vec<u8>, Option<Vec<u8>>);

/// Where a logged catalog makes a statement's rows durable (Q-56). The rows of
/// one statement arrive together; on return they are durable in the log as one
/// unit and applied to the catalog's engine.
///
/// NOTE: the scratch presets (`preset::open_scratch`, never reopened) and the
/// `tpch` and `tpcc` binaries (a fresh directory per run) keep the unlogged
/// catalog: no log record and no sync per DDL statement there.
pub trait CatalogLog: Send + Sync {
    fn commit_rows(&self, rows: Vec<CatalogRow>) -> Result<()>;
}

/// Collects the rows of one statement instead of applying them. The system
/// table writers only put and delete; any other call is a programming error.
struct RowRecorder(Mutex<Vec<CatalogRow>>);

impl StorageEngine for RowRecorder {
    fn name(&self) -> &'static str {
        "row-recorder"
    }
    fn get(&self, _key: &[u8]) -> Result<Option<Vec<u8>>> {
        unreachable!("catalog row writers do not read")
    }
    fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        self.0.lock().push((key.to_vec(), Some(value.to_vec())));
        Ok(())
    }
    fn delete(&self, key: &[u8]) -> Result<()> {
        self.0.lock().push((key.to_vec(), None));
        Ok(())
    }
    fn scan_range(
        &self,
        _start: std::ops::Bound<Vec<u8>>,
        _end: std::ops::Bound<Vec<u8>>,
    ) -> Box<dyn crate::storage::ScanIterator + '_> {
        unreachable!("catalog row writers do not scan")
    }
    fn status(&self) -> crate::storage::StorageStatus {
        unreachable!("catalog row writers do not ask for status")
    }
    fn flush(&self) -> Result<()> {
        unreachable!("catalog row writers do not flush")
    }
}

/// Write the rows that `record` produces as one unit: through `log` when there
/// is one, straight to `engine` otherwise.
fn write_rows<E: StorageEngine>(
    engine: &E,
    log: Option<&Arc<dyn CatalogLog>>,
    record: impl FnOnce(&RowRecorder) -> Result<()>,
) -> Result<()> {
    let recorder = RowRecorder(Mutex::new(Vec::new()));
    record(&recorder)?;
    let rows = recorder.0.into_inner();
    assert!(!rows.is_empty(), "a catalog statement writes a row");
    match log {
        Some(log) => log.commit_rows(rows),
        None => {
            for (key, value) in &rows {
                match value {
                    Some(value) => engine.put(key, value)?,
                    None => engine.delete(key)?,
                }
            }
            Ok(())
        }
    }
}

/// Public-facing catalog handle.
pub struct Catalog<E: StorageEngine> {
    engine: Arc<E>,
    /// Logged write path (Q-56); `None` writes the raw engine. Reads always
    /// use `engine`.
    log: Option<Arc<dyn CatalogLog>>,
    /// All DDL acquires this first, then performs engine writes and cache
    /// updates. Reads never touch it.
    ddl_mutex: Mutex<()>,
    /// In-memory schema cache. Read concurrency via RwLock; writes only
    /// inside `ddl_mutex`.
    tables: RwLock<HashMap<String, Arc<Schema>>>,
    /// Next user table id. Pre-incremented past existing ids on `open`.
    next_user_table_id: AtomicU32,
    /// Next index id. Pre-incremented past existing ids on `open`.
    next_index_id: AtomicU32,
    /// Per-index storage engine handles, keyed by IndexId. Each index can
    /// use a different backend (BTreeEngine, LsmEngine, future impls)
    /// independently of the table's PK engine.
    ///
    /// `Arc<dyn StorageEngine>`: Arc lets ops share the handle; dyn erases
    /// the backend type so two indexes on one table can be different
    /// engines; `StorageEngine: Send + Sync` already, so the trait object
    /// is too.
    ///
    /// `RwLock` because index creation (DDL) writes; lookups during scans
    /// and inserts read.
    index_engines: RwLock<HashMap<IndexId, Arc<dyn StorageEngine>>>,
    /// Root directory for per-index storage. `Some(dir)` enables
    /// auto-allocation: `create_index` builds the chosen backend under
    /// `<dir>/idx_<id>` and registers it. `None` means tests must
    /// register engines manually via `register_index_engine`.
    index_data_dir: Option<PathBuf>,
    /// Present iff `index_data_dir` is (they travel together via
    /// `open_persistent`); `open()` runs with neither.
    index_opener: Option<IndexEngineOpener>,
    /// In-memory state of each `(table id, column index)` counter (SERIAL,
    /// IDENTITY, hidden row key), loaded from its persisted mark on first use.
    counters: Mutex<HashMap<(u32, usize), CounterState>>,
    /// Views by name (DB-22). Views and tables share one namespace.
    views: RwLock<HashMap<String, StoredView>>,
    /// Bumped at the end of every change a cached plan may depend on: tables,
    /// views, indexes and statistics (DB-70). Read by `schema_version`.
    schema_version: AtomicU64,
    /// Plans of statements by text, valid while `schema_version` is the one
    /// they were made at. Shared by every session of the database.
    plan_cache: PlanCache,
}

/// Bumps the schema version when dropped, so a change bumps it on every exit
/// including an error halfway, and after the change is visible (a guard is
/// declared after the DDL lock, so it drops first, still under the lock).
/// An extra bump is harmless: it only drops cached plans.
struct SchemaVersionBump<'a>(&'a AtomicU64);

impl Drop for SchemaVersionBump<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A view as the catalog keeps it: its id (from the table id space), how many
/// `__sys_views` rows hold it, and its definition.
struct StoredView {
    id: TableId,
    parts: usize,
    def: Arc<ViewDef>,
}

/// Postgres: a view a DROP would break blocks the DROP (no CASCADE here).
pub fn refuse_dependents(dependents: &[String], kind: &str, name: &str) -> Result<()> {
    match dependents.first() {
        None => Ok(()),
        Some(view) => Err(Error::SqlParse(format!(
            "cannot drop {kind} {name} because other objects depend on it \
             (view {view} depends on {kind} {name})"
        ))),
    }
}

/// The Postgres rule for `CREATE OR REPLACE VIEW`: the old columns stay, with
/// their names and types and in their order; new ones may follow.
fn check_view_replacement(old: &ViewDef, new: &ViewDef) -> Result<()> {
    if new.columns.len() < old.columns.len() {
        return Err(Error::SqlParse("cannot drop columns from view".into()));
    }
    for (was, now) in old.columns.iter().zip(&new.columns) {
        if was.name != now.name {
            return Err(Error::SqlParse(format!(
                "cannot change name of view column \"{}\" to \"{}\"",
                was.name, now.name
            )));
        }
        if was.ty != now.ty {
            return Err(Error::SqlParse(format!(
                "cannot change data type of view column \"{}\" from {:?} to {:?}",
                was.name, was.ty, now.ty
            )));
        }
    }
    Ok(())
}

/// A counter hands out `last_issued + 1, +2, ...`. `mark` is the persisted
/// high-water mark: no value above it was ever handed out. It runs ahead of
/// `last_issued` in chunks of `COUNTER_CHUNK`, so a reopen restarts at `mark`
/// (skipping values) and never repeats one.
struct CounterState {
    last_issued: i64,
    mark: i64,
}

const COUNTER_CHUNK: i64 = 64;

impl<E: StorageEngine> Catalog<E> {
    /// Open the catalog backed by `engine`. Initializes system tables on a
    /// fresh data dir; loads them otherwise. Performs drift detection.
    ///
    /// Index engines are NOT auto-allocated by this constructor — useful
    /// for tests that want full control via `register_index_engine`. For
    /// production use, `open_persistent` re-instantiates index engines
    /// from `__sys_indexes` on reopen.
    ///
    /// Unlogged: DDL is lost at a close without a checkpoint. A database
    /// with a log opens its catalog with `open_logged`.
    pub fn open(engine: Arc<E>) -> Result<Self> {
        Self::open_inner(engine, None, None, None)
    }

    /// Same as `open`, but with auto-allocation of per-index storage
    /// engines rooted at `index_data_dir`. On reopen, every index in
    /// `__sys_indexes` is rebuilt against `<index_data_dir>/idx_<id>`
    /// using its persisted `backend` choice.
    ///
    /// Unlogged, as `open`; a database with a log uses `open_logged`.
    pub fn open_persistent(
        engine: Arc<E>,
        index_data_dir: PathBuf,
        index_opener: IndexEngineOpener,
    ) -> Result<Self> {
        Self::open_inner(engine, None, Some(index_data_dir), Some(index_opener))
    }

    /// The catalog of a file-backed database with a log (Q-56): as
    /// `open_persistent`, but every statement's rows go through `log` as one
    /// transaction, so DDL survives a close without a checkpoint.
    pub fn open_logged(
        engine: Arc<E>,
        log: Arc<dyn CatalogLog>,
        index_data_dir: PathBuf,
        index_opener: IndexEngineOpener,
    ) -> Result<Self> {
        Self::open_inner(engine, Some(log), Some(index_data_dir), Some(index_opener))
    }

    fn open_inner(
        engine: Arc<E>,
        log: Option<Arc<dyn CatalogLog>>,
        index_data_dir: Option<PathBuf>,
        index_opener: Option<IndexEngineOpener>,
    ) -> Result<Self> {
        assert_eq!(
            index_data_dir.is_some(),
            index_opener.is_some(),
            "index_data_dir and index_opener travel together"
        );
        if !is_initialized(&*engine)? {
            write_rows(&*engine, log.as_ref(), |rows| {
                initialize_system_tables(rows)
            })?;
        }
        let tables = load_system_tables(&*engine)?;
        let views: HashMap<String, StoredView> = read_all_views(&*engine)?
            .into_iter()
            .map(|(id, parts, def)| {
                let stored = StoredView {
                    id,
                    parts,
                    def: Arc::new(def),
                };
                (stored.def.name.clone(), stored)
            })
            .collect();

        let max_user_id = tables
            .values()
            .filter(|s| !s.table_id.is_system())
            .map(|s| s.table_id.0)
            .chain(views.values().map(|v| v.id.0))
            .max()
            .unwrap_or(FIRST_USER_TABLE_ID - 1);

        let max_index_id = read_max_index_id(&*engine)?;

        // The marks keep an id from being handed out twice: the highest-id
        // table or index may have been dropped, so max+1 alone would reuse it
        // (and a new table would then read the old one's leftover rows).
        let (mark_table, mark_index) = read_id_marks(&*engine)?.unwrap_or((0, 0));
        let next_table = mark_table.max(max_user_id + 1);
        let next_index = mark_index.max(max_index_id + 1);
        if (next_table, next_index) != (mark_table, mark_index) {
            write_rows(&*engine, log.as_ref(), |rows| {
                write_id_marks(rows, next_table, next_index)
            })?;
        }

        // P12.3: repopulate per-index engines if we have a data dir.
        // Without a dir, tests will register manually.
        let mut index_engines: HashMap<IndexId, Arc<dyn StorageEngine>> = HashMap::new();
        if let (Some(dir), Some(opener)) = (&index_data_dir, &index_opener) {
            std::fs::create_dir_all(dir)?;
            for (id, def) in read_all_index_rows(&*engine)? {
                let idx_engine = opener(def.backend, id, dir)?;
                index_engines.insert(id, idx_engine);
            }
        }

        Ok(Self {
            engine,
            log,
            ddl_mutex: Mutex::new(()),
            tables: RwLock::new(tables),
            next_user_table_id: AtomicU32::new(next_table),
            next_index_id: AtomicU32::new(next_index),
            index_engines: RwLock::new(index_engines),
            index_data_dir,
            index_opener,
            counters: Mutex::new(HashMap::new()),
            views: RwLock::new(views),
            schema_version: AtomicU64::new(0),
            plan_cache: PlanCache::default(),
        })
    }

    /// The schema version: changes whenever a table, view, index or the
    /// statistics change (DB-70). A plan made at one value is stale at any
    /// other. NOTE: DDL is not transactional here (it takes effect at once
    /// and ROLLBACK does not undo it), so the version needs no bump at
    /// rollback.
    pub fn schema_version(&self) -> u64 {
        self.schema_version.load(Ordering::SeqCst)
    }

    fn bump_schema_version_on_exit(&self) -> SchemaVersionBump<'_> {
        SchemaVersionBump(&self.schema_version)
    }

    /// The plan cache shared by all sessions of this database.
    pub fn plan_cache(&self) -> &PlanCache {
        &self.plan_cache
    }

    /// Hand out the next id of the table id space (tables and views). The
    /// caller writes the id marks (`record_id_marks`) in the same statement
    /// as the rows that use the id. Called under `ddl_mutex`.
    fn allocate_table_id(&self) -> Result<TableId> {
        let id = self.next_user_table_id.fetch_add(1, Ordering::SeqCst);
        if id >= FIRST_SYSTEM_TABLE_ID {
            return Err(Error::StorageCorrupted(format!(
                "user table id space exhausted at {}",
                id
            )));
        }
        Ok(TableId(id))
    }

    /// Record the current id marks into a statement's rows, so they become
    /// durable together with the rows that use the ids. Called under
    /// `ddl_mutex`, which keeps both counters still.
    fn record_id_marks(&self, rows: &RowRecorder) -> Result<()> {
        write_id_marks(
            rows,
            self.next_user_table_id.load(Ordering::SeqCst),
            self.next_index_id.load(Ordering::SeqCst),
        )
    }

    /// Write one statement's rows (see `write_rows`).
    fn write_rows(&self, record: impl FnOnce(&RowRecorder) -> Result<()>) -> Result<()> {
        write_rows(&*self.engine, self.log.as_ref(), record)
    }

    /// Whether statements go through a log (`open_logged`). Unlogged callers
    /// flush the engine where they need durability.
    pub fn is_logged(&self) -> bool {
        self.log.is_some()
    }

    /// The view called `name`, if there is one.
    pub fn get_view(&self, name: &str) -> Option<Arc<ViewDef>> {
        self.views.read().get(name).map(|v| v.def.clone())
    }

    /// The views that name `relation` (a table or a view) directly.
    pub fn view_dependents(&self, relation: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .views
            .read()
            .values()
            .filter(|v| v.def.depends_on.iter().any(|d| d == relation))
            .map(|v| v.def.name.clone())
            .collect();
        names.sort();
        names
    }

    /// `CREATE [OR REPLACE] VIEW`. A table of the same name, or a view without
    /// OR REPLACE, is an error. A replacement must keep the old columns (names
    /// and types, in order) and may add columns at the end, as in Postgres.
    pub fn create_view(&self, def: ViewDef, or_replace: bool) -> Result<()> {
        if def.name.starts_with("__sys_") || def.name.len() > 128 {
            return Err(Error::SqlParse(format!(
                "view name '{}' is reserved or longer than 128 bytes",
                def.name
            )));
        }
        let _guard = self.ddl_mutex.lock();
        let _bump = self.bump_schema_version_on_exit();
        if self.tables.read().contains_key(&def.name) {
            return Err(Error::TableAlreadyExists { name: def.name });
        }
        let old = self
            .views
            .read()
            .get(&def.name)
            .map(|v| (v.id, v.parts, v.def.clone()));
        let (id, old_parts) = match old {
            None => (self.allocate_table_id()?, 0),
            Some(_) if !or_replace => return Err(Error::TableAlreadyExists { name: def.name }),
            Some((id, parts, old_def)) => {
                check_view_replacement(&old_def, &def)?;
                (id, parts)
            }
        };
        let mut parts = 0;
        self.write_rows(|rows| {
            self.record_id_marks(rows)?;
            parts = write_view_rows(rows, id, &def, old_parts)?;
            Ok(())
        })?;
        let name = def.name.clone();
        self.views.write().insert(
            name,
            StoredView {
                id,
                parts,
                def: Arc::new(def),
            },
        );
        Ok(())
    }

    /// `DROP VIEW a, b`: all the views together, as Postgres. Refused while a
    /// view that is not dropped names one of them.
    pub fn drop_views(&self, names: &[String]) -> Result<()> {
        let _guard = self.ddl_mutex.lock();
        let _bump = self.bump_schema_version_on_exit();
        let mut doomed = Vec::with_capacity(names.len());
        for name in names {
            let mut outside = self.view_dependents(name);
            outside.retain(|view| !names.contains(view));
            refuse_dependents(&outside, "view", name)?;
            let views = self.views.read();
            let stored = views
                .get(name)
                .ok_or_else(|| Error::SqlParse(format!("view \"{name}\" does not exist")))?;
            doomed.push((name, stored.id, stored.parts));
        }
        // One statement, one unit: every view of the list goes or none.
        self.write_rows(|rows| {
            for (_, id, parts) in &doomed {
                delete_view_rows(rows, *id, *parts)?;
            }
            Ok(())
        })?;
        for (name, _, _) in doomed {
            let removed = self.views.write().remove(name);
            assert!(removed.is_some(), "the view was present under the DDL lock");
        }
        Ok(())
    }

    /// Create a new user table. Returns its assigned `TableId`.
    ///
    /// Validates:
    /// - name is not in the reserved `__sys_*` namespace
    /// - name is not already used
    /// - PK is non-empty (Phase 9 requires PK on every table)
    /// - PK columns are non-nullable
    /// - allocated id stays within the user-id range
    pub fn create_table(&self, name: String, mut schema: Schema) -> Result<TableId> {
        if name.starts_with("__sys_") {
            return Err(Error::ConstraintViolation {
                column: format!("<table-name {}>", name),
                rule: ConstraintRule::Arity {
                    // Repurposed for "reserved name" — better than introducing a
                    // dedicated rule for one rare case. The error message is
                    // overridden by the column descriptor.
                    expected: 0,
                    actual: 0,
                },
            });
        }
        if schema.primary_key.is_empty() {
            return Err(Error::ConstraintViolation {
                column: format!("<table {}>", name),
                rule: ConstraintRule::PkNotNull,
            });
        }
        for &pk_idx in &schema.primary_key {
            if schema.columns[pk_idx].nullable {
                return Err(Error::ConstraintViolation {
                    column: schema.columns[pk_idx].name.clone(),
                    rule: ConstraintRule::PkNotNull,
                });
            }
        }

        let _guard = self.ddl_mutex.lock();
        let _bump = self.bump_schema_version_on_exit();
        if self.tables.read().contains_key(&name) || self.views.read().contains_key(&name) {
            return Err(Error::TableAlreadyExists { name });
        }

        let table_id = self.allocate_table_id()?;
        schema.name = name.clone();
        schema.table_id = table_id;

        // The id marks, __sys_tables and __sys_columns, as one unit.
        self.write_rows(|rows| {
            self.record_id_marks(rows)?;
            crate::catalog::system_tables::write_user_table_rows(rows, &schema)
        })?;

        self.tables.write().insert(name, Arc::new(schema));
        Ok(table_id)
    }

    /// The next value of the counter of `(table_id, column)`, starting at 1.
    ///
    /// NOTE: like a Postgres sequence, a counter is not transactional: a value
    /// handed to an INSERT that later rolls back is gone, and values are never
    /// handed out twice. Before a value above the persisted mark is returned,
    /// the mark is moved `COUNTER_CHUNK` further and flushed, so after a crash
    /// or reopen the counter restarts at the old mark (values are skipped).
    pub fn next_counter_value(&self, table_id: TableId, column: usize) -> Result<i64> {
        let mut counters = self.counters.lock();
        let key = (table_id.0, column);
        if let std::collections::hash_map::Entry::Vacant(slot) = counters.entry(key) {
            let mark =
                crate::catalog::system_tables::read_counter_mark(&*self.engine, table_id, column)?
                    .unwrap_or(0);
            slot.insert(CounterState {
                last_issued: mark,
                mark,
            });
        }
        let state = counters
            .get_mut(&key)
            .expect("present after the entry above");
        let value = state
            .last_issued
            .checked_add(1)
            .ok_or_else(|| Error::Internal("counter overflow".into()))?;
        if value > state.mark {
            let new_mark = value.saturating_add(COUNTER_CHUNK - 1);
            self.write_rows(|rows| {
                crate::catalog::system_tables::write_counter_mark(rows, table_id, column, new_mark)
            })?;
            if self.log.is_none() {
                self.engine.flush()?;
            }
            state.mark = new_mark;
        }
        state.last_issued = value;
        assert!(
            state.last_issued <= state.mark,
            "a counter stays under its mark"
        );
        Ok(value)
    }

    /// Look up a table by name. Errors with `TableNotFound` if absent.
    pub fn get_table(&self, name: &str) -> Result<Arc<Schema>> {
        self.tables
            .read()
            .get(name)
            .cloned()
            .ok_or_else(|| Error::TableNotFound {
                name: name.to_string(),
            })
    }

    /// Drop a table by name. Removes catalog metadata (`__sys_tables` +
    /// `__sys_columns` rows), the table's `__sys_indexes` rows and index
    /// engine handles, and the cache entry. Does **not** remove the table's
    /// data rows or index entries (MVCC data, which this catalog cannot see):
    /// it returns the schema and index handles so the caller can delete them
    /// as cleanup. Ids are never reused (see the id marks), so rows left
    /// behind are unreachable garbage, never another table's rows.
    pub fn drop_table(&self, name: &str) -> Result<(Arc<Schema>, Vec<IndexHandle>)> {
        let _guard = self.ddl_mutex.lock();
        let _bump = self.bump_schema_version_on_exit();
        let schema = self
            .tables
            .read()
            .get(name)
            .cloned()
            .ok_or_else(|| Error::TableNotFound {
                name: name.to_string(),
            })?;
        if schema.table_id.is_system() {
            return Err(Error::ConstraintViolation {
                column: format!("<table {}>", name),
                rule: ConstraintRule::PkNotNull, // repurposed; system tables are immutable
            });
        }
        refuse_dependents(&self.view_dependents(name), "table", name)?;

        let handles = self.indexes_for_table(schema.table_id, &schema)?;
        // The index definitions, table, column, and counter rows as one unit.
        self.write_rows(|rows| {
            for handle in &handles {
                crate::catalog::system_tables::delete_index_row(rows, handle.id)?;
            }
            crate::catalog::system_tables::delete_user_table_rows(rows, &schema)?;
            crate::catalog::system_tables::delete_counter_marks(
                rows,
                schema.table_id,
                schema.columns.len(),
            )
        })?;
        for handle in &handles {
            self.index_engines.write().remove(&handle.id);
        }
        self.counters
            .lock()
            .retain(|(table_id, _), _| *table_id != schema.table_id.0);
        self.tables.write().remove(name);
        Ok((schema, handles))
    }

    /// Register an index in the catalog. Returns its assigned `IndexId`.
    ///
    /// If the catalog was opened with `open_persistent(dir)`, this also
    /// allocates the per-index storage engine at `<dir>/idx_<id>` using
    /// the backend named in `def.backend`, and registers the resulting
    /// `Arc<dyn StorageEngine>` for future lookups.
    ///
    /// If the catalog was opened with `open()` (no dir), the metadata is
    /// written to `__sys_indexes` but no engine is allocated — tests are
    /// expected to call `register_index_engine` themselves.
    pub fn create_index(&self, def: IndexDef) -> Result<IndexId> {
        self.create_index_filled(def, |_| Ok(()))
    }

    /// `create_index`, with `fill` (the backfill of `CREATE INDEX`) run while
    /// the index is visible to this process's readers and writers and before
    /// its definition is made durable. So a crash during the fill leaves no
    /// definition over an incomplete index (Q-56 review finding 3). If `fill`
    /// fails, the definition is removed again and only the id marks are kept,
    /// so the used id is never handed out again.
    ///
    /// NOTE: the definition row is written raw to the engine first, because
    /// writers find indexes by reading those rows. A checkpoint during the
    /// fill can flush it, as on `main` before Q-56; Q-57 replaces this.
    pub fn create_index_filled(
        &self,
        def: IndexDef,
        fill: impl FnOnce(IndexId) -> Result<()>,
    ) -> Result<IndexId> {
        let _guard = self.ddl_mutex.lock();
        let _bump = self.bump_schema_version_on_exit();

        // Index names are unique across the catalog (matches Postgres).
        let existing = read_index_names(&*self.engine)?;
        if existing.contains(&def.name) {
            return Err(Error::IndexAlreadyExists { name: def.name });
        }

        let id = self.next_index_id.fetch_add(1, Ordering::SeqCst);
        let index_id = IndexId(id);
        if let (Some(dir), Some(opener)) = (&self.index_data_dir, &self.index_opener) {
            let idx_engine = opener(def.backend, index_id, dir)?;
            self.index_engines.write().insert(index_id, idx_engine);
        }
        crate::catalog::system_tables::write_index_row(&*self.engine, index_id, &def)?;

        if let Err(error) = fill(index_id) {
            crate::catalog::system_tables::delete_index_row(&*self.engine, index_id)?;
            self.index_engines.write().remove(&index_id);
            self.write_rows(|rows| self.record_id_marks(rows))?;
            return Err(error);
        }
        self.write_rows(|rows| {
            self.record_id_marks(rows)?;
            crate::catalog::system_tables::write_index_row(rows, index_id, &def)
        })?;
        Ok(index_id)
    }

    /// All currently-known table names (system + user).
    pub fn list_tables(&self) -> Vec<String> {
        self.tables.read().keys().cloned().collect()
    }

    /// Engine handle (for `Table` to share when constructed by the catalog).
    pub fn engine(&self) -> &Arc<E> {
        &self.engine
    }

    /// Register a freshly-allocated index's storage engine. P12.3 will call
    /// this from `create_index` after the engine factory builds the chosen
    /// backend.
    pub fn register_index_engine(&self, id: IndexId, engine: Arc<dyn StorageEngine>) {
        let _bump = self.bump_schema_version_on_exit();
        self.index_engines.write().insert(id, engine);
    }

    /// Storage engine handle for `id`, or `None` if the index isn't loaded.
    /// Callers use the trait methods (`put`/`get`/`scan`); the concrete
    /// backend is opaque — that's the whole point of per-index choice.
    pub fn index_engine(&self, id: IndexId) -> Option<Arc<dyn StorageEngine>> {
        self.index_engines.read().get(&id).cloned()
    }

    // ---- P14.1: stats access ---------------------------------------------

    /// Persist a table-level statistics row for `table_id`. Called by
    /// `ANALYZE TABLE` (P14.2).
    pub fn put_table_stats(
        &self,
        table_id: TableId,
        stats: &crate::catalog::system_tables::TableStats,
    ) -> Result<()> {
        let _bump = self.bump_schema_version_on_exit();
        self.write_rows(|rows| {
            crate::catalog::system_tables::write_table_stats(rows, table_id, stats)
        })
    }

    /// Persist a column-level statistics row for `(table_id, column_id)`.
    pub fn put_column_stats(
        &self,
        table_id: TableId,
        column_id: u32,
        stats: &crate::catalog::system_tables::ColumnStats,
    ) -> Result<()> {
        let _bump = self.bump_schema_version_on_exit();
        self.write_rows(|rows| {
            crate::catalog::system_tables::write_column_stats(rows, table_id, column_id, stats)
        })
    }

    /// Persist what `ANALYZE` computed for one table, as one unit: the
    /// table row and one row per column (`columns[i]` is column `i`).
    pub fn put_stats(
        &self,
        table_id: TableId,
        table: &crate::catalog::system_tables::TableStats,
        columns: &[crate::catalog::system_tables::ColumnStats],
    ) -> Result<()> {
        let _bump = self.bump_schema_version_on_exit();
        self.write_rows(|rows| {
            crate::catalog::system_tables::write_table_stats(rows, table_id, table)?;
            for (column_id, stats) in columns.iter().enumerate() {
                crate::catalog::system_tables::write_column_stats(
                    rows,
                    table_id,
                    column_id as u32,
                    stats,
                )?;
            }
            Ok(())
        })
    }

    /// Look up the table-level statistics row for `table_id`. `None` if
    /// `ANALYZE` has never run for it. The planner (P14.7) treats
    /// missing stats as "unknown" and falls back to magic-number defaults.
    pub fn get_table_stats(
        &self,
        table_id: TableId,
    ) -> Result<Option<crate::catalog::system_tables::TableStats>> {
        crate::catalog::system_tables::read_table_stats(&*self.engine, table_id)
    }

    /// Look up the column-level statistics row for `(table_id, column_id)`.
    pub fn get_column_stats(
        &self,
        table_id: TableId,
        column_id: u32,
    ) -> Result<Option<crate::catalog::system_tables::ColumnStats>> {
        crate::catalog::system_tables::read_column_stats(&*self.engine, table_id, column_id)
    }

    /// Build the list of `IndexHandle`s for `table_id`, ready to hand to
    /// `Table::with_indexes`. Walks `__sys_indexes`, filters by table,
    /// resolves each index's engine handle, and precomputes the
    /// `(indexed_cols ++ pk_cols)` type list each handle needs for
    /// secondary-key encoding.
    pub fn indexes_for_table(
        &self,
        table_id: TableId,
        table_schema: &Schema,
    ) -> Result<Vec<IndexHandle>> {
        let rows = read_all_index_rows(&*self.engine)?;
        let mut out = Vec::new();
        let pk_types: Vec<crate::types::ColumnType> = table_schema
            .primary_key
            .iter()
            .map(|&i| table_schema.columns[i].ty)
            .collect();
        for (id, def) in rows {
            if def.table_id != table_id {
                continue;
            }
            let engine = self.index_engines.read().get(&id).cloned().ok_or_else(|| {
                Error::StorageCorrupted(format!(
                    "index {:?} present in __sys_indexes but no engine registered",
                    id
                ))
            })?;
            let mut key_types: Vec<crate::types::ColumnType> = def
                .columns
                .iter()
                .map(|&i| table_schema.columns[i].ty)
                .collect();
            key_types.extend(pk_types.iter().copied());
            out.push(IndexHandle {
                id,
                def,
                engine,
                key_types,
            });
        }
        Ok(out)
    }
}

// ---- internal helpers -----------------------------------------------------

fn read_max_index_id<E: StorageEngine>(engine: &E) -> Result<u32> {
    let sys_indexes = sys_indexes_schema();
    let column_types = sys_indexes.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_INDEXES_ID,
    };
    let mut max_id: u32 = 0;
    for row_result in RowLayout.scan_table(engine, ctx) {
        let (_, values) = row_result?;
        if let Value::Int64(id) = values[0] {
            if id >= 0 && (id as u32) > max_id {
                max_id = id as u32;
            }
        }
    }
    Ok(max_id)
}

fn read_index_names<E: StorageEngine>(engine: &E) -> Result<Vec<String>> {
    let sys_indexes = sys_indexes_schema();
    let column_types = sys_indexes.column_types();
    let ctx = LayoutCtx {
        column_types: &column_types,
        table_id: SYS_INDEXES_ID,
    };
    let mut names = Vec::new();
    for row_result in RowLayout.scan_table(engine, ctx) {
        let (_, values) = row_result?;
        // Row shape: [index_id, table_id, name, columns_blob, unique].
        if let Value::Varchar(n) = &values[2] {
            names.push(n.clone());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::buffer::BufferPoolManager;
    use crate::catalog::{ColumnDef, Schema};
    use crate::engines::btree::BTreeEngine;
    use crate::storage::FileDiskManager;
    use crate::types::ColumnType;
    use tempfile::TempDir;

    fn fresh_catalog() -> (Catalog<BTreeEngine>, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let dm = FileDiskManager::create(&path).unwrap();
        let bpm = BufferPoolManager::new(256, dm);
        let engine = Arc::new(BTreeEngine::new(bpm).unwrap());
        let catalog = Catalog::open(engine).unwrap();
        (catalog, dir)
    }

    fn users_schema() -> Schema {
        Schema {
            name: "".into(),      // create_table will set this
            table_id: TableId(0), // create_table will set this
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    ty: ColumnType::Int32,
                    nullable: false,
                    default: None,
                },
                ColumnDef {
                    name: "name".into(),
                    ty: ColumnType::Varchar(64),
                    nullable: true,
                    default: None,
                },
            ],
            primary_key: vec![0],
        }
    }

    #[test]
    fn open_initializes_fresh_engine() {
        let (catalog, _dir) = fresh_catalog();
        let names = catalog.list_tables();
        // Six system tables: tables, columns, indexes, table_stats,
        // column_stats (P14.1), views (DB-22).
        assert_eq!(names.len(), 6);
        assert!(names.contains(&"__sys_tables".to_string()));
        assert!(names.contains(&"__sys_columns".to_string()));
        assert!(names.contains(&"__sys_indexes".to_string()));
        assert!(names.contains(&"__sys_table_stats".to_string()));
        assert!(names.contains(&"__sys_column_stats".to_string()));
        assert!(names.contains(&"__sys_views".to_string()));
    }

    #[test]
    fn create_table_assigns_id_and_caches_schema() {
        let (catalog, _dir) = fresh_catalog();
        let id = catalog
            .create_table("users".into(), users_schema())
            .unwrap();
        assert_eq!(id, TableId(FIRST_USER_TABLE_ID));

        let schema = catalog.get_table("users").unwrap();
        assert_eq!(schema.name, "users");
        assert_eq!(schema.table_id, id);
    }

    #[test]
    fn create_table_rejects_reserved_name() {
        let (catalog, _dir) = fresh_catalog();
        let err = catalog
            .create_table("__sys_evil".into(), users_schema())
            .unwrap_err();
        assert!(matches!(err, Error::ConstraintViolation { .. }));
    }

    #[test]
    fn create_table_rejects_empty_pk() {
        let (catalog, _dir) = fresh_catalog();
        let mut s = users_schema();
        s.primary_key.clear();
        let err = catalog.create_table("nopk".into(), s).unwrap_err();
        assert!(matches!(err, Error::ConstraintViolation { .. }));
    }

    #[test]
    fn create_table_rejects_nullable_pk_column() {
        let (catalog, _dir) = fresh_catalog();
        let mut s = users_schema();
        s.columns[0].nullable = true; // PK column made nullable
        let err = catalog.create_table("badpk".into(), s).unwrap_err();
        assert!(matches!(err, Error::ConstraintViolation { .. }));
    }

    #[test]
    fn create_table_duplicate_name_errors() {
        let (catalog, _dir) = fresh_catalog();
        catalog
            .create_table("users".into(), users_schema())
            .unwrap();
        let err = catalog
            .create_table("users".into(), users_schema())
            .unwrap_err();
        assert!(matches!(err, Error::TableAlreadyExists { .. }));
    }

    #[test]
    fn get_table_unknown_errors() {
        let (catalog, _dir) = fresh_catalog();
        let err = catalog.get_table("ghost").unwrap_err();
        assert!(matches!(err, Error::TableNotFound { .. }));
    }

    #[test]
    fn drop_table_removes_from_cache() {
        let (catalog, _dir) = fresh_catalog();
        catalog
            .create_table("users".into(), users_schema())
            .unwrap();
        catalog.drop_table("users").unwrap();
        let err = catalog.get_table("users").unwrap_err();
        assert!(matches!(err, Error::TableNotFound { .. }));
    }

    #[test]
    fn drop_table_unknown_errors() {
        let (catalog, _dir) = fresh_catalog();
        let err = catalog.drop_table("ghost").err().unwrap();
        assert!(matches!(err, Error::TableNotFound { .. }));
    }

    #[test]
    fn drop_table_rejects_system_tables() {
        let (catalog, _dir) = fresh_catalog();
        let err = catalog.drop_table("__sys_tables").err().unwrap();
        assert!(matches!(err, Error::ConstraintViolation { .. }));
    }

    #[test]
    fn create_index_assigns_id_and_persists() {
        let (catalog, _dir) = fresh_catalog();
        let table_id = catalog
            .create_table("users".into(), users_schema())
            .unwrap();
        let id = catalog
            .create_index(IndexDef {
                name: "users_by_name".into(),
                table_id,
                columns: vec![1],
                unique: false,
                backend: crate::catalog::IndexBackend::BTree,
            })
            .unwrap();
        assert_eq!(id, IndexId(1));
    }

    #[test]
    fn create_index_duplicate_name_errors() {
        let (catalog, _dir) = fresh_catalog();
        let table_id = catalog
            .create_table("users".into(), users_schema())
            .unwrap();
        catalog
            .create_index(IndexDef {
                name: "ix".into(),
                table_id,
                columns: vec![0],
                unique: false,
                backend: crate::catalog::IndexBackend::BTree,
            })
            .unwrap();
        let err = catalog
            .create_index(IndexDef {
                name: "ix".into(),
                table_id,
                columns: vec![1],
                unique: false,
                backend: crate::catalog::IndexBackend::BTree,
            })
            .unwrap_err();
        assert!(matches!(err, Error::IndexAlreadyExists { .. }));
    }

    /// Reopening the catalog on the same engine recovers all user tables
    /// and the next-id counters advance past existing ids.
    #[test]
    fn reopen_recovers_user_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let id1;
        {
            let dm = FileDiskManager::create(&path).unwrap();
            let bpm = BufferPoolManager::new(256, dm);
            let engine = Arc::new(BTreeEngine::new(bpm).unwrap());
            let catalog = Catalog::open(engine).unwrap();
            id1 = catalog
                .create_table("users".into(), users_schema())
                .unwrap();
            catalog
                .create_table("orders".into(), users_schema())
                .unwrap();
            // BTreeEngine doesn't auto-flush on drop; explicit flush
            // ensures all dirty pages reach disk before reopen.
            catalog.engine().flush().unwrap();
        }
        // Reopen — fresh engine instance, same path.
        let dm = FileDiskManager::open(&path).unwrap();
        let bpm = BufferPoolManager::new(256, dm);
        let engine = Arc::new(BTreeEngine::new(bpm).unwrap());
        let catalog = Catalog::open(engine).unwrap();

        let users = catalog.get_table("users").unwrap();
        assert_eq!(users.table_id, id1);
        assert_eq!(users.name, "users");
        let orders = catalog.get_table("orders").unwrap();
        assert_eq!(orders.table_id, TableId(id1.0 + 1));

        // Counter must start past existing ids: next create gets id1+2.
        let id3 = catalog
            .create_table("third".into(), users_schema())
            .unwrap();
        assert_eq!(id3, TableId(id1.0 + 2));
    }
}
