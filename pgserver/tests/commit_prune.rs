//! DB-78, owner decisions 110 and 111: the server opens every B+Tree preset
//! with the commit-time prune on and every LSM preset with it off, while the
//! library's own open leaves it off. Iterates `Preset::all()`, so a new
//! preset is covered without a new line here.

use idb_pgserver::open_server_database;
use interchangedb::preset::{open_scratch, EngineKind, Preset};
use interchangedb::wal::SyncMode;

#[test]
fn server_turns_commit_prune_on_for_btree_presets_only() {
    let mut engines = Vec::new();
    for preset in Preset::all() {
        let server = open_server_database(preset, SyncMode::NoSync, None).unwrap();
        assert_eq!(
            server.commit_prune(),
            preset.engine == EngineKind::BTree,
            "preset {}",
            preset.name
        );
        let library = open_scratch(preset, SyncMode::NoSync).unwrap();
        assert!(
            !library.commit_prune(),
            "preset {}: library default",
            preset.name
        );
        engines.push(preset.engine);
    }
    assert!(
        engines.contains(&EngineKind::BTree) && engines.contains(&EngineKind::Lsm),
        "the registry lists both engines, so both branches are checked"
    );
}
