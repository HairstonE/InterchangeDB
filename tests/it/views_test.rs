//! DB-22: views, the parts `tests/slt/views.slt` cannot say.
//!
//! - Path 2 (equivalence): the whole `views.slt` under every planner and both
//!   execution models.
//! - Path 5 (durability), narrow: a view's definition (longer than one
//!   `__sys_views` row) and its dependencies survive close and reopen of a
//!   file-backed database; a DROP VIEW stays dropped.
//! - The upgrade: a catalog made before `__sys_views` existed opens, and takes
//!   views afterwards.

use std::path::Path;
use std::sync::Arc;

use interchangedb::buffer::BufferPoolManager;
use interchangedb::catalog::system_tables::{delete_user_table_rows, sys_views_schema};
use interchangedb::catalog::Catalog;
use interchangedb::engines::btree::BTreeEngine;
use interchangedb::session::{QueryResult, Session};
use interchangedb::storage::FileDiskManager;
use interchangedb::types::Value;
use interchangedb::Database;

#[test]
fn views_slt_runs_under_every_configuration() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/views.slt");
    for planner in ["rule-based", "selinger", "memo"] {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("views.slt under {planner}/{model}: {e}"));
        }
    }
}

struct Open {
    database: Arc<Database<BTreeEngine>>,
    catalog: Arc<Catalog<BTreeEngine>>,
    session: Session<BTreeEngine>,
}

fn open(dir: &Path) -> Open {
    let dm = FileDiskManager::open_or_create(dir.join("data.db")).unwrap();
    let engine = BTreeEngine::new(BufferPoolManager::new(256, dm)).unwrap();
    let database = Arc::new(Database::open(dir, engine).unwrap());
    let catalog = Arc::new(
        Catalog::open_persistent(
            database.engine_arc().clone(),
            dir.join("indexes"),
            interchangedb::default_index_opener(),
        )
        .unwrap(),
    );
    let session = Session::new(database.clone(), catalog.clone());
    Open {
        database,
        catalog,
        session,
    }
}

fn rows(session: &mut Session<BTreeEngine>, sql: &str) -> Vec<Vec<Value>> {
    match session.execute(sql).unwrap() {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

/// A query text of about 7 KB: two `__sys_views` rows (3072 bytes each) and
/// a part of a third. Column `c{i}` is `id + i`, for 400 columns.
fn long_view_sql() -> String {
    let items: Vec<String> = (0..400).map(|i| format!("id + {i} AS c{i}")).collect();
    format!("SELECT id, {} FROM t", items.join(", "))
}

/// HOW: make a table, a long view over it and a view over that view; close
/// with a checkpoint (catalog rows reach disk at a checkpoint, see
/// drop_table_reopen_test); reopen; read through both views; DROP TABLE must
/// still be refused (the dependency list was stored); drop the views, reopen
/// again, and they must stay dropped while their names are free.
#[test]
fn view_definition_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let body = long_view_sql();
    assert!(body.len() > 2 * 3072, "the definition must span three rows");
    {
        let mut db = open(dir.path());
        let s = &mut db.session;
        s.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
        s.execute("INSERT INTO t VALUES (1), (2)").unwrap();
        s.execute(&format!("CREATE VIEW long_v AS {body};"))
            .unwrap();
        s.execute("CREATE VIEW top_v (k) AS SELECT c399 FROM long_v WHERE id = 2")
            .unwrap();
        db.database.checkpoint().unwrap();
    }
    {
        let mut db = open(dir.path());
        let view = db.catalog.get_view("long_v").expect("long_v after reopen");
        assert_eq!(view.sql, body, "the stored text is the query as sent");
        assert_eq!(view.depends_on, vec!["t".to_string()]);
        assert_eq!(view.columns.len(), 401);
        assert_eq!(
            rows(&mut db.session, "SELECT k FROM top_v"),
            vec![vec![Value::Int32(401)]]
        );
        let refused = db.session.execute("DROP TABLE t").unwrap_err();
        assert!(
            refused.to_string().contains("other objects depend on it"),
            "{refused}"
        );
        db.session.execute("DROP VIEW top_v, long_v").unwrap();
        db.database.checkpoint().unwrap();
    }
    let mut db = open(dir.path());
    assert!(db.catalog.get_view("long_v").is_none());
    assert!(db.session.execute("SELECT * FROM top_v").is_err());
    db.session.execute("DROP TABLE t").unwrap();
    db.session
        .execute("CREATE TABLE long_v (id INT PRIMARY KEY)")
        .unwrap();
}

/// HOW: build a catalog, then delete the `__sys_tables` / `__sys_columns`
/// rows of `__sys_views`, which is what a catalog made before DB-22 lacks.
/// It must open (the guarded upgrade writes them, instead of the drift
/// check failing), keep its tables, take a view, and open again.
#[test]
fn catalog_made_before_views_opens_and_takes_views() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut db = open(dir.path());
        db.session
            .execute("CREATE TABLE t (id INT PRIMARY KEY)")
            .unwrap();
        db.session.execute("INSERT INTO t VALUES (7)").unwrap();
        delete_user_table_rows(&**db.catalog.engine(), &sys_views_schema()).unwrap();
        db.database.checkpoint().unwrap();
    }
    {
        let mut db = open(dir.path());
        db.session
            .execute("CREATE VIEW v AS SELECT id FROM t")
            .unwrap();
        assert_eq!(
            rows(&mut db.session, "SELECT id FROM v"),
            vec![vec![Value::Int32(7)]]
        );
        db.database.checkpoint().unwrap();
    }
    let mut db = open(dir.path());
    assert_eq!(
        rows(&mut db.session, "SELECT id FROM v"),
        vec![vec![Value::Int32(7)]]
    );
}
