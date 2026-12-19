//! DB-30: UPDATE ... FROM and DELETE ... USING (`tests/slt/update_from.slt`,
//! `tests/slt/delete_using.slt`).
//!
//! - Path 2 (equivalence): each file under every planner and both execution
//!   models. The joined source is a SELECT that a reordering planner may
//!   permute and each execution model builds itself; every expected value in
//!   the files is Postgres 18's, so each configuration is checked against it.

fn run_everywhere(file: &str) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/slt")
        .join(file);
    for planner in ["rule-based", "selinger", "memo"] {
        for model in interchangedb::doombench::EXEC_MODEL_NAMES {
            crate::slt::run_slt_file(&path, move || crate::slt::slt_db_with(planner, model))
                .unwrap_or_else(|e| panic!("{file} under {planner}/{model}: {e}"));
        }
    }
}

#[test]
fn update_from_slt_runs_under_every_configuration() {
    run_everywhere("update_from.slt");
}

#[test]
fn delete_using_slt_runs_under_every_configuration() {
    run_everywhere("delete_using.slt");
}
