//! DB-53: the query forms the DOOMbench renderer views need, one slt file per
//! form, each under every planner and both execution models (path 2,
//! equivalence). Every expected value in the files is Postgres 18's, so each
//! configuration is checked against it, not only against the others.

fn run_under_every_configuration(file: &str) {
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
fn nested_with_slt_runs_under_every_configuration() {
    run_under_every_configuration("nested_with.slt");
}

#[test]
fn window_row_number_slt_runs_under_every_configuration() {
    run_under_every_configuration("window_row_number.slt");
}

#[test]
fn union_all_slt_runs_under_every_configuration() {
    run_under_every_configuration("union_all.slt");
}

#[test]
fn pk_lookup_multi_slt_runs_under_every_configuration() {
    run_under_every_configuration("pk_lookup_multi.slt");
}

#[test]
fn distinct_on_slt_runs_under_every_configuration() {
    run_under_every_configuration("distinct_on.slt");
}
