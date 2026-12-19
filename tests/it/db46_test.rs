//! DB-46: UPDATE respects NOT NULL; a subquery in a join ON runs or is
//! refused, never a panic.
//!
//! - Path 3 (golden) and path 2 (equivalence): `update_not_null.slt` and
//!   `join_on_subquery.slt` under every planner and both execution models.
//!   Every expected value in them is Postgres 18's.

const PLANNERS: [&str; 3] = ["rule-based", "selinger", "memo"];

#[test]
fn db46_slt_files_run_under_every_configuration() {
    for file in ["update_not_null.slt", "join_on_subquery.slt"] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/slt")
            .join(file);
        for planner in PLANNERS {
            for model in interchangedb::doombench::EXEC_MODEL_NAMES {
                crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                    .unwrap_or_else(|e| panic!("{file} under {planner}/{model}: {e}"));
            }
        }
    }
}
