#![no_main]
//! Fuzz `LsmTree::open` on a file of arbitrary bytes. This drives the
//! private `replay_line` parser through its public entry point — a corrupt
//! or partially-written manifest must produce an error, never a panic.

use libfuzzer_sys::fuzz_target;

use interchangedb::engines::lsm::LsmTree;

fuzz_target!(|data: &[u8]| {
    // As-is, and with a trailing newline so the last line is parsed rather
    // than cut as a torn tail.
    for terminated in [false, true] {
        let dir = tempfile::tempdir().expect("create temp dir");
        let manifest_path = dir.path().join("MANIFEST");
        let sst_dir = dir.path().join("sst");
        std::fs::create_dir_all(&sst_dir).expect("create sst dir");
        let mut input = data.to_vec();
        if terminated {
            input.push(b'\n');
        }
        std::fs::write(&manifest_path, input).expect("write fuzz bytes");
        let _ = LsmTree::open(dir.path());
    }
});
