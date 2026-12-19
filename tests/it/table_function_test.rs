//! DB-45: table functions in FROM, the parts `tests/slt/table_functions.slt`
//! cannot say.
//!
//! - Path 2 (equivalence): the whole `table_functions.slt` under every planner
//!   and both execution models (a table function folds the FROM items to its
//!   left into one relation, which a cost-based planner must not reorder).

#[test]
fn table_functions_slt_runs_under_every_configuration() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt/table_functions.slt");
    for planner in ["rule-based", "selinger", "memo"] {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("table_functions.slt under {planner}/{model}: {e}"));
        }
    }
}
