//! Q-04 regression tests: LSM flush must be crash-atomic at the SSTable
//! level. An SSTable file at its final path is either complete-and-fsync'd
//! or absent — no half-written files for recovery to misinterpret.
//!
//! These tests don't simulate a real kernel crash; they exercise the
//! invariants the atomicity machinery is supposed to preserve:
//! - `*.sst.tmp` orphans are swept at LSM open time.
//! - Successful flushes leave the final path and no tmp residue.
//! - Data is durable across drop-and-reopen cycles.
//! - A malformed `.tmp` orphan doesn't break open (it's swept, not parsed).

use interchangedb::engines::lsm::LsmTree;
use std::fs;
use tempfile::TempDir;

/// Open an LSM tree in a fresh tempdir. Returns the tree plus the
/// tempdir's `sst/` subdirectory path for test inspection.
/// Every path under `dir` with its kind and length, sorted: equal before and
/// after means a refused open changed nothing on disk.
fn snapshot(dir: &std::path::Path) -> Vec<(std::path::PathBuf, String)> {
    fn walk(dir: &std::path::Path, out: &mut Vec<(std::path::PathBuf, String)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let kind = if metadata.is_dir() { "dir" } else { "file" };
            out.push((path.clone(), format!("{kind} {}", metadata.len())));
            if metadata.is_dir() {
                walk(&path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

fn open_fresh() -> (LsmTree, TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let tree = LsmTree::open(dir.path()).unwrap();
    let sst_dir = dir.path().join("sst");
    (tree, dir, sst_dir)
}

#[test]
fn flush_leaves_no_tmp_residue_in_sst_dir() {
    let (tree, _dir, sst_dir) = open_fresh();
    tree.put(b"k1".to_vec(), b"v1".to_vec()).unwrap();
    tree.put(b"k2".to_vec(), b"v2".to_vec()).unwrap();
    tree.flush_memtable().unwrap();

    // Sweep the sst_dir for any .tmp file. Atomic rename means none survive.
    let tmp_files: Vec<_> = fs::read_dir(&sst_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("tmp"))
        .collect();
    assert!(
        tmp_files.is_empty(),
        "found tmp residue after successful flush: {:?}",
        tmp_files.iter().map(|e| e.path()).collect::<Vec<_>>()
    );

    // And at least one final-path .sst file must exist.
    let sst_files: Vec<_> = fs::read_dir(&sst_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("sst"))
        .collect();
    assert_eq!(sst_files.len(), 1, "expected exactly one SSTable file");
}

#[test]
fn data_survives_drop_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_path_buf();

    {
        let tree = LsmTree::open(&data_dir).unwrap();
        tree.put(b"alpha".to_vec(), b"1".to_vec()).unwrap();
        tree.put(b"beta".to_vec(), b"2".to_vec()).unwrap();
        tree.flush_memtable().unwrap();
        // Drop the tree without explicit shutdown — simulates abrupt exit
        // after a successful flush.
    }

    let tree2 = LsmTree::open(&data_dir).unwrap();
    assert_eq!(tree2.get(b"alpha").unwrap(), Some(b"1".to_vec()));
    assert_eq!(tree2.get(b"beta").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn orphan_tmp_file_swept_at_open() {
    // First open: creates the data_dir/sst/ layout.
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_path_buf();
    {
        let _tree = LsmTree::open(&data_dir).unwrap();
    }
    let sst_dir = data_dir.join("sst");

    // Plant an orphan .sst.tmp file as if a crash interrupted a flush
    // mid-write. The content is intentional garbage — recovery must NOT
    // try to parse it.
    let orphan = sst_dir.join("999999.sst.tmp");
    fs::write(&orphan, b"this is not a valid SSTable footer").unwrap();
    assert!(orphan.exists(), "test setup failed: orphan not planted");

    // Reopening must sweep the orphan and succeed.
    let tree = LsmTree::open(&data_dir).unwrap();
    assert!(
        !orphan.exists(),
        "orphan .sst.tmp survived open(): {:?}",
        orphan
    );

    // Tree must still function — the sweep didn't break anything.
    tree.put(b"k".to_vec(), b"v".to_vec()).unwrap();
    assert_eq!(tree.get(b"k").unwrap(), Some(b"v".to_vec()));
}

#[test]
fn malformed_tmp_does_not_corrupt_existing_data() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_path_buf();

    // Write and flush real data first.
    {
        let tree = LsmTree::open(&data_dir).unwrap();
        tree.put(b"keep".to_vec(), b"me".to_vec()).unwrap();
        tree.flush_memtable().unwrap();
    }

    // Plant garbage tmp file alongside the real SSTable.
    let sst_dir = data_dir.join("sst");
    let garbage = sst_dir.join("888888.sst.tmp");
    fs::write(&garbage, vec![0xff; 4096]).unwrap();

    // Reopen — orphan swept, real data intact.
    let tree = LsmTree::open(&data_dir).unwrap();
    assert!(!garbage.exists(), "orphan survived open");
    assert_eq!(tree.get(b"keep").unwrap(), Some(b"me".to_vec()));
}

#[test]
fn repeated_flushes_never_accumulate_tmp_files() {
    let (tree, _dir, sst_dir) = open_fresh();
    for i in 0..10u32 {
        let k = format!("k{:03}", i).into_bytes();
        tree.put(k, vec![i as u8; 64]).unwrap();
        tree.flush_memtable().unwrap();
    }

    let tmp_count = fs::read_dir(&sst_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("tmp"))
        .count();
    assert_eq!(tmp_count, 0, "tmp files leaked across repeated flushes");
}

#[test]
fn manifest_entry_survives_drop_and_reopen() {
    // The Q-04 fix added sync_all to manifest.log_add. Without it, a drop
    // immediately after a flush could lose the manifest entry, orphaning
    // the (atomically-renamed) SSTable. With it, both the SSTable and its
    // manifest entry are durable.
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_path_buf();
    {
        let tree = LsmTree::open(&data_dir).unwrap();
        tree.put(b"durable_key".to_vec(), b"durable_value".to_vec())
            .unwrap();
        tree.flush_memtable().unwrap();
    }
    // No graceful shutdown — the flush's manifest write must be self-sufficient.
    let tree = LsmTree::open(&data_dir).unwrap();
    assert_eq!(
        tree.get(b"durable_key").unwrap(),
        Some(b"durable_value".to_vec())
    );
}

/// One flushed table (id 1) in a fresh directory, optionally with a torn
/// MANIFEST tail appended. Returns the directory and the table path.
fn flushed_tree_dir(torn: bool) -> (TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    {
        let tree = LsmTree::open(dir.path()).unwrap();
        tree.put(b"alpha".to_vec(), b"1".to_vec()).unwrap();
        tree.flush_memtable().unwrap();
    }
    if torn {
        let manifest_path = dir.path().join("MANIFEST");
        let mut bytes = fs::read(&manifest_path).unwrap();
        bytes.extend_from_slice(b"DEL 77");
        fs::write(&manifest_path, bytes).unwrap();
    }
    let table = dir.path().join("sst/000001.sst");
    (dir, table)
}

/// Opens `dir`, which must be refused, and checks the refusal changed nothing:
/// the snapshot and the MANIFEST bytes (a torn tail is NOT cut) are identical.
fn refused_open_changes_nothing(dir: &TempDir, case: &str) -> interchangedb::Error {
    let manifest_path = dir.path().join("MANIFEST");
    let manifest_before = fs::read(&manifest_path).unwrap();
    let before = snapshot(dir.path());
    let result = LsmTree::open(dir.path());
    assert_eq!(snapshot(dir.path()), before, "{case}: disk changed");
    assert_eq!(fs::read(&manifest_path).unwrap(), manifest_before, "{case}");
    match result {
        Err(e) => e,
        Ok(_) => panic!("{case}: open succeeded"),
    }
}

/// Q-69, path 5 (I/O faults). A listed SSTable that exists but cannot be read
/// (mode 000) is an I/O error, never "missing", and the refused open changes
/// nothing on disk, with or without a torn MANIFEST tail. Runs only where
/// permissions bind: a probe file shows it (root is exempt).
#[cfg(unix)]
#[test]
fn q69_unreadable_listed_sstable_is_an_io_error_and_changes_nothing() {
    use interchangedb::Error;
    use std::os::unix::fs::PermissionsExt;
    let probe = tempfile::tempdir().unwrap();
    let probe_file = probe.path().join("inner");
    fs::write(&probe_file, b"x").unwrap();
    fs::set_permissions(&probe_file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&probe_file).is_ok() {
        eprintln!("skipped: permissions are not enforced for this user (root)");
        return;
    }
    for torn in [false, true] {
        let (dir, table) = flushed_tree_dir(torn);
        fs::set_permissions(&table, fs::Permissions::from_mode(0o000)).unwrap();
        let error = refused_open_changes_nothing(&dir, &format!("mode000 torn={torn}"));
        fs::set_permissions(&table, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            matches!(error, Error::Io(_)),
            "expected the I/O error: {error}"
        );
    }
}

/// Q-69, path 5. A listed table must be a regular file. The reviewer's case:
/// `000001.sst` is a symlink to its own `.tmp` sibling, which the temporary
/// file sweep would delete, taking the only copy. Open refuses with "is not a
/// regular file", the snapshot is identical and the `.tmp` file still exists.
/// Also a self-referential symlink (ELOOP for every user), torn tail or not.
#[cfg(unix)]
#[test]
fn q69_symlinked_listed_sstable_is_refused_and_nothing_is_deleted() {
    use interchangedb::Error;
    for torn in [false, true] {
        for how in ["to_tmp_sibling", "to_itself"] {
            let (dir, table) = flushed_tree_dir(torn);
            if how == "to_tmp_sibling" {
                let tmp = dir.path().join("sst/000001.sst.tmp");
                fs::rename(&table, &tmp).unwrap();
                std::os::unix::fs::symlink("000001.sst.tmp", &table).unwrap();
            } else {
                fs::remove_file(&table).unwrap();
                std::os::unix::fs::symlink("000001.sst", &table).unwrap();
            }
            let case = format!("{how} torn={torn}");
            let error = refused_open_changes_nothing(&dir, &case);
            match error {
                Error::StorageCorrupted(m) => {
                    assert!(m.contains("is not a regular file"), "{case}: {m}")
                }
                e => panic!("{case}: wrong error {e}"),
            }
            if how == "to_tmp_sibling" {
                assert!(dir.path().join("sst/000001.sst.tmp").exists(), "{case}");
            }
        }
    }
}

/// Q-69, path 5. A listed table that exists and is a regular file but is
/// damaged (truncated, or with a footer of garbage) is refused with its own
/// corruption error BEFORE anything changes: with a torn MANIFEST tail the
/// snapshot is identical and the tail is not cut. This is the case that used
/// to fail after the cut, when the readers were opened after the first change.
#[test]
fn q69_damaged_listed_sstable_is_refused_before_the_tail_is_cut() {
    use interchangedb::Error;
    for how in ["truncated", "garbage_footer"] {
        let (dir, table) = flushed_tree_dir(true);
        let bytes = fs::read(&table).unwrap();
        if how == "truncated" {
            fs::write(&table, &bytes[..8]).unwrap();
        } else {
            let mut damaged = bytes;
            let length = damaged.len();
            damaged[length - 8..].fill(0xAB);
            fs::write(&table, damaged).unwrap();
        }
        let error = refused_open_changes_nothing(&dir, how);
        assert!(
            matches!(error, Error::StorageCorrupted(_)),
            "{how}: {error}"
        );
    }
}

/// Q-69, verification path 5 (crash recovery). Models the end state of a
/// crash that kept the manifest entry (fsynced) but lost the SSTable file
/// (its directory entry was never made durable). How: flush one SSTable,
/// drop the tree, delete the file the manifest lists, reopen. Wanted per
/// the "crash on corruption" goal: open fails and names the file. Today
/// recovery skips the missing file and the keys vanish without an error.
#[test]
fn q69_reopen_refuses_when_a_listed_sstable_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    {
        let tree = LsmTree::open(dir.path()).unwrap();
        tree.put(b"alpha".to_vec(), b"1".to_vec()).unwrap();
        tree.flush_memtable().unwrap();
    }
    let sst_dir = dir.path().join("sst");
    let sst_files: Vec<_> = fs::read_dir(&sst_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("sst"))
        .collect();
    assert_eq!(sst_files.len(), 1, "the manifest lists exactly one SSTable");
    fs::remove_file(&sst_files[0]).unwrap();

    let name = sst_files[0]
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let before = snapshot(dir.path());
    let opened = LsmTree::open(dir.path());
    assert_eq!(
        snapshot(dir.path()),
        before,
        "refused open changed the disk"
    );
    match opened {
        Err(e) => assert!(e.to_string().contains(&name), "error must name {name}: {e}"),
        Ok(tree) => panic!(
            "open succeeded with a listed SSTable missing; get(alpha) = {:?}",
            tree.get(b"alpha").unwrap()
        ),
    }
}

/// Q-69 round 7, path 5 (crash recovery) and path 3 (golden: the disk
/// bytes). A reopen that must be refused changes NOTHING: the torn MANIFEST
/// tail is not cut, no `sst` directory is created. Two refusals, each with a
/// torn tail in MANIFEST: the `sst` directory is gone, and a listed SSTable is
/// gone. How: flush, drop, append a torn fragment, break the tree, snapshot,
/// open, compare the snapshot and the MANIFEST bytes.
#[test]
fn q69_refused_open_with_a_torn_tail_changes_nothing() {
    for break_tree in ["sst_dir_moved_aside", "listed_table_deleted"] {
        let dir = tempfile::tempdir().unwrap();
        {
            let tree = LsmTree::open(dir.path()).unwrap();
            tree.put(b"alpha".to_vec(), b"1".to_vec()).unwrap();
            tree.flush_memtable().unwrap();
        }
        let manifest_path = dir.path().join("MANIFEST");
        let mut bytes = fs::read(&manifest_path).unwrap();
        bytes.extend_from_slice(b"DEL 77");
        fs::write(&manifest_path, &bytes).unwrap();
        let sst_dir = dir.path().join("sst");
        if break_tree == "sst_dir_moved_aside" {
            fs::rename(&sst_dir, dir.path().join("sst.aside")).unwrap();
        } else {
            fs::remove_file(sst_dir.join("000001.sst")).unwrap();
        }
        let before = snapshot(dir.path());
        let result = LsmTree::open(dir.path());
        assert_eq!(snapshot(dir.path()), before, "{break_tree}: disk changed");
        assert_eq!(fs::read(&manifest_path).unwrap(), bytes, "{break_tree}");
        assert!(
            sst_dir.exists() == (break_tree == "listed_table_deleted"),
            "{break_tree}: sst created"
        );
        match (break_tree, result) {
            ("listed_table_deleted", Err(interchangedb::Error::StorageCorrupted(m))) => {
                assert!(m.contains("missing"), "{m}")
            }
            ("sst_dir_moved_aside", Err(_)) => {}
            (_, Err(e)) => panic!("{break_tree}: wrong error {e}"),
            (_, Ok(_)) => panic!("{break_tree}: open succeeded"),
        }
    }
}

/// Q-69 step B, path 5 (crash recovery / I/O faults). A failed directory
/// fsync after the SSTable rename is FATAL: returning the error would strand
/// the frozen memtable, and a retried flush with no new write would succeed
/// past data that never reached disk.
///
/// Method: the parent re-executes this test binary to run exactly one child
/// function (`--exact --ignored --test-threads=1`, so no other test shares the
/// child). The child flushes `alpha`, arms the tree's own failpoint and
/// flushes `beta`; a correct build aborts. The parent expects SIGABRT, checks
/// the manifest has no ADD for the new file, and reopens: `alpha` reads.
/// The child returns at once unless its environment variable is set.
#[cfg(unix)]
const CHILD_DIR_VAR: &str = "Q69_CHILD_DIR";

#[cfg(unix)]
#[test]
#[ignore = "child process of q69_failed_directory_sync_aborts_and_keeps_manifest_clean"]
fn q69_child_failed_directory_sync() {
    let Some(dir) = std::env::var_os(CHILD_DIR_VAR) else {
        return;
    };
    let tree = LsmTree::open(std::path::Path::new(&dir)).unwrap();
    tree.put(b"alpha".to_vec(), b"1".to_vec()).unwrap();
    tree.flush_memtable().unwrap();
    tree.arm_dir_sync_failure();
    tree.put(b"beta".to_vec(), b"2".to_vec()).unwrap();
    let _ = tree.flush_memtable();
    std::process::exit(77);
}

#[cfg(unix)]
#[test]
fn q69_failed_directory_sync_aborts_and_keeps_manifest_clean() {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "lsm_atomic_flush_test::q69_child_failed_directory_sync",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env(CHILD_DIR_VAR, dir.path())
        .status()
        .unwrap();
    assert_eq!(
        status.signal(),
        Some(6),
        "child must die of SIGABRT: {status:?}"
    );

    let manifest = fs::read_to_string(dir.path().join("MANIFEST")).unwrap();
    assert_eq!(
        manifest.matches("ADD").count(),
        1,
        "no ADD for the failed flush"
    );
    let reopened = LsmTree::open(dir.path()).unwrap();
    assert_eq!(reopened.get(b"alpha").unwrap(), Some(b"1".to_vec()));
}

/// Q-69, path 5. The REAL directory sync must run AFTER the rename and BEFORE
/// the manifest is written. How: each directory sync records the manifest
/// length at that moment and whether the final SSTable path existed. Four flushes (the fourth also compacts): every sync must see the
/// length the manifest had before the record it protects, and the compaction
/// output's sync must come before the SWAP line.
#[test]
fn q69_directory_sync_runs_after_rename_and_before_each_manifest_write() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_path = dir.path().join("MANIFEST");
    let manifest_len = || fs::metadata(&manifest_path).unwrap().len();
    let tree = LsmTree::open(dir.path()).unwrap();
    let mut lens_after_flush = vec![manifest_len()];
    for key in ["a", "b", "c"] {
        tree.put(key.as_bytes().to_vec(), key.as_bytes().to_vec())
            .unwrap();
        tree.flush_memtable().unwrap();
        lens_after_flush.push(manifest_len());
    }
    tree.put(b"d".to_vec(), b"d".to_vec()).unwrap();
    tree.flush_memtable().unwrap();

    let observed = tree.dir_sync_observations();
    assert_eq!(observed.len(), 5, "four flushes plus one compaction output");
    assert!(
        observed.iter().all(|(_, exists)| *exists),
        "sync runs after the rename"
    );
    let syncs: Vec<u64> = observed.iter().map(|(length, _)| *length).collect();
    assert_eq!(
        syncs[..4],
        lens_after_flush[..],
        "flush syncs precede their ADD"
    );
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    let before_swap = &manifest[..syncs[4] as usize];
    assert_eq!(
        before_swap.matches("ADD").count(),
        4,
        "4th flush ADD, no output ADD yet"
    );
    assert!(!before_swap.contains("SWAP"));
    assert!(
        manifest[syncs[4] as usize..].starts_with("SWAP"),
        "output sync precedes SWAP"
    );
}

/// Fill an LSM tree whose memtable flushes on every put, so the fourth put
/// triggers an L0 to L1 compaction. Returns the tree's directory and a copy of
/// the three L0 files taken before the compaction (the inputs).
fn compacted_dir() -> (TempDir, Vec<(std::path::PathBuf, Vec<u8>)>) {
    let dir = tempfile::tempdir().unwrap();
    let tree = LsmTree::open_with_memtable_size(dir.path(), 1).unwrap();
    for key in ["a", "b", "c"] {
        tree.put(key.as_bytes().to_vec(), key.as_bytes().to_vec())
            .unwrap();
    }
    let inputs: Vec<_> = fs::read_dir(dir.path().join("sst"))
        .unwrap()
        .flatten()
        .map(|e| (e.path(), fs::read(e.path()).unwrap()))
        .collect();
    assert_eq!(inputs.len(), 3, "three L0 inputs before the compaction");
    tree.put(b"d".to_vec(), b"d".to_vec()).unwrap();
    assert_eq!(tree.level_state().levels[0].len(), 0, "compaction ran");
    (dir, inputs)
}

/// Q-69 step C, path 5. Crash after the swap record is durable but before the
/// inputs are unlinked: the manifest names only the outputs, the inputs sit on
/// disk as unlisted orphans. Reopen must see every key.
#[test]
fn q69_crash_after_swap_record_before_unlinks_keeps_every_key() {
    let (dir, inputs) = compacted_dir();
    for (path, bytes) in &inputs {
        fs::write(path, bytes).unwrap();
    }
    let tree = LsmTree::open(dir.path()).unwrap();
    for key in ["a", "b", "c", "d"] {
        assert_eq!(
            tree.get(key.as_bytes()).unwrap(),
            Some(key.as_bytes().to_vec())
        );
    }
    for (path, _) in &inputs {
        assert!(path.exists(), "open deletes no unlisted SSTable: {path:?}");
    }
}

/// Q-69 step C. A complete line (it has its newline) that lacks `END` is not
/// a torn tail but a corrupt record: open must refuse it.
#[test]
fn q69_swap_line_without_end_is_refused_at_open() {
    let dir = tempfile::tempdir().unwrap();
    drop(LsmTree::open(dir.path()).unwrap());
    fs::write(dir.path().join("MANIFEST"), "SWAP DEL 1;DEL 2\n").unwrap();
    let err = LsmTree::open(dir.path()).err().expect("must be refused");
    assert!(err.to_string().contains("torn manifest SWAP"), "{err}");
}

/// Q-69, path 5. A last line without its newline is a torn tail even when it
/// ends in `END`: open cuts it, so the swap is NOT applied (the inputs stay
/// listed and every key reads), and a later flush appends cleanly. How: flush
/// three keys, append a well-formed SWAP that deletes all three without a
/// newline, reopen, flush a fourth key, reopen again.
#[test]
fn q69_torn_tail_with_end_but_no_newline_is_cut_not_applied() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    {
        let tree = LsmTree::open(dir.path()).unwrap();
        for key in ["a", "b", "c"] {
            tree.put(key.as_bytes().to_vec(), key.as_bytes().to_vec())
                .unwrap();
            tree.flush_memtable().unwrap();
        }
    }
    let manifest_path = dir.path().join("MANIFEST");
    let complete_len = fs::metadata(&manifest_path).unwrap().len();
    fs::OpenOptions::new()
        .append(true)
        .open(&manifest_path)
        .unwrap()
        .write_all(b"SWAP DEL 1;DEL 2;DEL 3;END")
        .unwrap();

    let tree = LsmTree::open(dir.path()).unwrap();
    assert_eq!(
        fs::metadata(&manifest_path).unwrap().len(),
        complete_len,
        "tail cut"
    );
    assert_eq!(tree.level_state().levels[0].len(), 3, "swap not applied");
    for key in ["a", "b", "c"] {
        assert_eq!(
            tree.get(key.as_bytes()).unwrap(),
            Some(key.as_bytes().to_vec())
        );
    }
    tree.put(b"d".to_vec(), b"d".to_vec()).unwrap();
    tree.flush_memtable().unwrap();
    drop(tree);

    let tree = LsmTree::open(dir.path()).unwrap();
    for key in ["a", "b", "c", "d"] {
        assert_eq!(
            tree.get(key.as_bytes()).unwrap(),
            Some(key.as_bytes().to_vec())
        );
    }
}

/// Q-69, path 5. A failed manifest append is FATAL: a half-written line may be
/// on disk, and a later append would make the manifest unreopenable.
///
/// Method: same child-process pattern as the directory-sync test. The child
/// flushes `alpha`, arms the manifest's append failpoint (it writes half the
/// ADD line, then fails) and flushes `beta`; a correct build aborts. The
/// parent expects SIGABRT, reopens (the torn half line is cut) and reads
/// `alpha`, then flushes again to prove the manifest is appendable.
#[cfg(unix)]
#[test]
#[ignore = "child process of q69_failed_manifest_append_aborts_and_reopens"]
fn q69_child_failed_manifest_append() {
    let Some(dir) = std::env::var_os(CHILD_DIR_VAR) else {
        return;
    };
    let tree = LsmTree::open(std::path::Path::new(&dir)).unwrap();
    tree.put(b"alpha".to_vec(), b"1".to_vec()).unwrap();
    tree.flush_memtable().unwrap();
    tree.arm_manifest_append_failure(0);
    tree.put(b"beta".to_vec(), b"2".to_vec()).unwrap();
    let _ = tree.flush_memtable();
    std::process::exit(77);
}

#[cfg(unix)]
#[test]
fn q69_failed_manifest_append_aborts_and_reopens() {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "lsm_atomic_flush_test::q69_child_failed_manifest_append",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env(CHILD_DIR_VAR, dir.path())
        .status()
        .unwrap();
    assert_eq!(
        status.signal(),
        Some(6),
        "child must die of SIGABRT: {status:?}"
    );

    let tree = LsmTree::open(dir.path()).unwrap();
    assert_eq!(tree.get(b"alpha").unwrap(), Some(b"1".to_vec()));
    tree.put(b"gamma".to_vec(), b"3".to_vec()).unwrap();
    tree.flush_memtable().unwrap();
    drop(tree);
    let tree = LsmTree::open(dir.path()).unwrap();
    assert_eq!(tree.get(b"gamma").unwrap(), Some(b"3".to_vec()));
}

/// Q-69, path 5. A compaction must not unlink its inputs before the SWAP
/// line is durable. The crash test above lets the compaction finish, so it
/// cannot see that order. This one stops the process AT the SWAP append.
///
/// Method: the child makes three L0 tables (a memtable of 1 byte flushes on
/// every put), arms the manifest append failure to skip one append (the ADD
/// of the fourth table) and puts `d`: the fourth flush triggers the L0 to L1
/// compaction, whose SWAP append fails and aborts the process. The parent
/// expects SIGABRT and `fatal:`, then, BEFORE any reopen, reads the MANIFEST
/// bytes and checks that every table it lists is still on disk. Then it
/// reopens and reads every key.
#[cfg(unix)]
#[test]
#[ignore = "child process of q69_compaction_keeps_its_inputs_until_the_swap_line_is_durable"]
fn q69_child_failed_swap_append() {
    let Some(dir) = std::env::var_os(CHILD_DIR_VAR) else {
        return;
    };
    let tree = LsmTree::open_with_memtable_size(std::path::Path::new(&dir), 1).unwrap();
    for key in ["a", "b", "c"] {
        tree.put(key.as_bytes().to_vec(), key.as_bytes().to_vec())
            .unwrap();
    }
    tree.arm_manifest_append_failure(1);
    let _ = tree.put(b"d".to_vec(), b"d".to_vec());
    std::process::exit(77);
}

#[cfg(unix)]
#[test]
fn q69_compaction_keeps_its_inputs_until_the_swap_line_is_durable() {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "lsm_atomic_flush_test::q69_child_failed_swap_append",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env(CHILD_DIR_VAR, dir.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.signal(),
        Some(6),
        "child must die of SIGABRT: {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("fatal:"), "no fatal message: {stderr}");

    // Before any reopen: every table a complete MANIFEST line lists (the
    // four ADD lines; the half SWAP line has no newline) is on disk.
    let manifest = fs::read(dir.path().join("MANIFEST")).unwrap();
    let manifest = String::from_utf8_lossy(&manifest);
    let complete = &manifest[..manifest.rfind('\n').unwrap() + 1];
    let listed: Vec<u64> = complete
        .lines()
        .filter_map(|line| line.strip_prefix("ADD "))
        .map(|rest| rest.split(' ').nth(1).unwrap().parse().unwrap())
        .collect();
    assert_eq!(listed.len(), 4, "four tables listed: {manifest}");
    assert!(
        !complete.contains("SWAP"),
        "the SWAP line must not be whole"
    );
    for id in &listed {
        let path = dir.path().join("sst").join(format!("{id:06}.sst"));
        assert!(path.exists(), "listed input unlinked before SWAP: {path:?}");
    }

    let tree = LsmTree::open(dir.path()).unwrap();
    for key in ["a", "b", "c", "d"] {
        assert_eq!(
            tree.get(key.as_bytes()).unwrap(),
            Some(key.as_bytes().to_vec())
        );
    }
}

/// Q-69, path 5. A flush is complete once its table is listed and published
/// and its memtable retired, even when the compaction after it fails with a
/// returned error. Otherwise the frozen memtable stays in the read path and
/// a later `get` returns its OLD value.
///
/// Method: three L0 tables, then the SWAP line bound is lowered so the
/// compaction is refused. `k=v1` flushes (listed, then the compaction fails
/// and the put returns that error, as expected). Then the bound is lifted and
/// `k=v2` flushes and compacts. `get` and `scan` must see `v2`: a stranded
/// `v1` memtable would be read before the L0 table that holds `v2`.
#[test]
fn q69_failed_compaction_after_a_flush_leaves_no_stranded_memtable() {
    let dir = tempfile::tempdir().unwrap();
    let tree = LsmTree::open_with_memtable_size(dir.path(), 1).unwrap();
    for key in ["a", "b", "c"] {
        tree.put(key.as_bytes().to_vec(), b"x".to_vec()).unwrap();
    }
    tree.set_manifest_line_bytes_max(40);
    assert!(tree.put(b"k".to_vec(), b"v1".to_vec()).is_err());
    assert_eq!(tree.level_state().levels[0].len(), 4, "v1 is listed");
    tree.set_manifest_line_bytes_max(usize::MAX);
    tree.put(b"k".to_vec(), b"v2".to_vec()).unwrap();
    assert_eq!(tree.get(b"k").unwrap(), Some(b"v2".to_vec()));
    let scanned = tree.scan(b"k".to_vec()..=b"k".to_vec()).unwrap();
    assert_eq!(scanned, vec![(b"k".to_vec(), b"v2".to_vec())]);
    assert_eq!(tree.level_state().levels[0].len(), 0, "the retry compacted");
}

/// Q-69, path 5. Every fallible step of a compaction runs before its SWAP
/// line: opening an output reader that fails returns an error, changes
/// nothing durable, and leaves the in-memory state on the inputs. Otherwise
/// the level state still names input readers that were closed, and `get`
/// misses keys that are on disk.
///
/// Method: three flushed L0 tables, then the first output reader open is made
/// to fail. The put that triggers the fourth flush returns the injected error.
/// Without reopening: every key must be readable by `get` and by `scan`, and
/// the MANIFEST holds no SWAP line. A later put compacts for real; every key
/// is still readable, also after a reopen (which sweeps the orphan output).
#[test]
fn q69_failed_output_reader_open_leaves_state_on_the_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let tree = LsmTree::open_with_memtable_size(dir.path(), 1).unwrap();
    let keys = ["a", "b", "c", "d", "e"];
    let read_all = |tree: &LsmTree, upto: usize| {
        for key in &keys[..upto] {
            assert_eq!(
                tree.get(key.as_bytes()).unwrap(),
                Some(key.as_bytes().to_vec()),
                "get {key}"
            );
        }
        let scanned = tree.scan(b"a".to_vec()..=b"z".to_vec()).unwrap();
        let expected: Vec<_> = keys[..upto]
            .iter()
            .map(|k| (k.as_bytes().to_vec(), k.as_bytes().to_vec()))
            .collect();
        assert_eq!(scanned, expected, "scan");
    };
    for key in &keys[..3] {
        tree.put(key.as_bytes().to_vec(), key.as_bytes().to_vec())
            .unwrap();
    }
    tree.arm_output_reader_open_failure(2);
    let error = tree.put(b"d".to_vec(), b"d".to_vec()).unwrap_err();
    assert!(
        error.to_string().contains("injected output reader open"),
        "{error}"
    );
    assert_eq!(tree.level_state().levels[0].len(), 4, "inputs still listed");
    read_all(&tree, 4);
    let manifest = fs::read_to_string(dir.path().join("MANIFEST")).unwrap();
    assert!(
        !manifest.contains("SWAP"),
        "no SWAP before the failure: {manifest}"
    );

    tree.put(b"e".to_vec(), b"e".to_vec()).unwrap();
    assert_eq!(tree.level_state().levels[0].len(), 0, "the retry compacted");
    read_all(&tree, 5);
    drop(tree);
    let tree = LsmTree::open_with_memtable_size(dir.path(), 1).unwrap();
    read_all(&tree, 5);
}

/// Q-69, path 5. A flush opens its table's reader before the ADD line, and a
/// failure puts the frozen entries back, so nothing is lost, stranded or
/// stale. Otherwise the ADD line is durable while the level state lacks the
/// table, or the frozen copy of an overwritten key masks the newer value.
///
/// Method: every put flushes (limit 1 byte). `a` flushes. The reader open
/// fails for the flush of `b`: the put returns the injected error, no ADD line
/// exists for it, and `a`, `b` are readable by `get` and `scan` with no
/// reopen. `b` is overwritten (that put flushes for real: a stale frozen `b`
/// would mask `b2`), then a second failure on `c` and a reopen: the orphan's
/// id is reused by the next flush, which must still work.
#[test]
fn q69_failed_flush_reader_open_keeps_every_key_and_no_add_line() {
    let dir = tempfile::tempdir().unwrap();
    let adds = || {
        fs::read_to_string(dir.path().join("MANIFEST"))
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("ADD "))
            .count()
    };
    let pair = |k: &str, v: &str| (k.as_bytes().to_vec(), v.as_bytes().to_vec());
    let tree = LsmTree::open_with_memtable_size(dir.path(), 1).unwrap();
    tree.put(b"a".to_vec(), b"a".to_vec()).unwrap();
    assert_eq!(adds(), 1);

    tree.arm_output_reader_open_failure(1);
    let error = tree.put(b"b".to_vec(), b"b".to_vec()).unwrap_err();
    assert!(
        error.to_string().contains("injected output reader open"),
        "{error}"
    );
    assert_eq!(adds(), 1, "no ADD line for the failed table");
    assert_eq!(tree.level_state().levels[0].len(), 1);
    assert_eq!(tree.get(b"b").unwrap(), Some(b"b".to_vec()));
    let all = tree.scan(b"a".to_vec()..=b"z".to_vec()).unwrap();
    assert_eq!(all, vec![pair("a", "a"), pair("b", "b")]);

    tree.put(b"b".to_vec(), b"b2".to_vec()).unwrap();
    assert_eq!(adds(), 2);
    assert_eq!(tree.get(b"b").unwrap(), Some(b"b2".to_vec()));
    let all = tree.scan(b"a".to_vec()..=b"z".to_vec()).unwrap();
    assert_eq!(all, vec![pair("a", "a"), pair("b", "b2")]);

    tree.arm_output_reader_open_failure(1);
    assert!(tree.put(b"c".to_vec(), b"c".to_vec()).is_err());
    drop(tree);
    let tree = LsmTree::open_with_memtable_size(dir.path(), 1).unwrap();
    assert_eq!(tree.get(b"b").unwrap(), Some(b"b2".to_vec()));
    tree.put(b"d".to_vec(), b"d".to_vec()).unwrap();
    let all = tree.scan(b"a".to_vec()..=b"z".to_vec()).unwrap();
    assert_eq!(all, vec![pair("a", "a"), pair("b", "b2"), pair("d", "d")]);
    drop(tree);
    let tree = LsmTree::open_with_memtable_size(dir.path(), 1).unwrap();
    let all = tree.scan(b"a".to_vec()..=b"z".to_vec()).unwrap();
    assert_eq!(all, vec![pair("a", "a"), pair("b", "b2"), pair("d", "d")]);
}

/// Q-69, path 5. After a failed flush restores its entries, a later delete and
/// a later overwrite still win, and an untouched key keeps its old value.
///
/// Method: x, y, z sit in the memtable (large limit, no put flushes). The
/// forced flush fails at the reader open. Then x is deleted and y overwritten,
/// and a forced flush succeeds. `get` and `scan` must show x gone, y new, z
/// old, also after a reopen.
#[test]
fn q69_failed_flush_then_delete_and_overwrite_win() {
    let dir = tempfile::tempdir().unwrap();
    let pair = |k: &str, v: &str| (k.as_bytes().to_vec(), v.as_bytes().to_vec());
    let check = |tree: &LsmTree| {
        assert_eq!(tree.get(b"x").unwrap(), None);
        assert_eq!(tree.get(b"y").unwrap(), Some(b"new".to_vec()));
        assert_eq!(tree.get(b"z").unwrap(), Some(b"old".to_vec()));
        let all = tree.scan(b"a".to_vec()..=b"zz".to_vec()).unwrap();
        assert_eq!(all, vec![pair("y", "new"), pair("z", "old")]);
    };
    let tree = LsmTree::open_with_memtable_size(dir.path(), 1 << 40).unwrap();
    for key in ["x", "y", "z"] {
        tree.put(key.as_bytes().to_vec(), b"old".to_vec()).unwrap();
    }
    tree.arm_output_reader_open_failure(1);
    assert!(tree.flush_memtable().is_err());
    tree.delete(b"x".to_vec()).unwrap();
    tree.put(b"y".to_vec(), b"new".to_vec()).unwrap();
    tree.flush_memtable().unwrap();
    check(&tree);
    drop(tree);
    check(&LsmTree::open_with_memtable_size(dir.path(), 1 << 40).unwrap());
}

/// How many open file descriptors of this process point at `path`. `None`
/// where the system has no `/proc/self/fd` (only Linux has it): the caller
/// then skips its descriptor assertions and keeps the rest of the test.
fn open_descriptors_of(path: &std::path::Path) -> Option<usize> {
    let descriptors = fs::read_dir("/proc/self/fd").ok()?;
    Some(
        descriptors
            .filter_map(|entry| fs::read_link(entry.unwrap().path()).ok())
            .filter(|target| target == path)
            .count(),
    )
}

/// Q-69, path 5. A failure on a LATER compaction output leaves nothing behind:
/// the outputs already opened are dropped, the inputs stay, every key reads.
///
/// Method: four flushes of 3000 one-KiB values (12 MiB in all, in key
/// order); the compaction splits its merge at 4 MiB into more than one
/// output. The flush's own reader open is open number 1, so number 3 is the
/// second output. After the error: the orphan outputs have no open descriptor
/// (the first, already opened, was dropped), while the listed inputs do (so
/// the check can see a reader), and every key is readable.
#[test]
fn q69_failed_second_output_open_drops_the_first_and_keeps_every_key() {
    let dir = tempfile::tempdir().unwrap();
    let tree = LsmTree::open_with_memtable_size(dir.path(), 1 << 40).unwrap();
    let key = |i: usize| format!("k{i:05}").into_bytes();
    let value = |i: usize| vec![(i % 251) as u8; 1024];
    let flush_batch = |batch: usize| {
        for i in batch * 3000..(batch + 1) * 3000 {
            tree.put(key(i), value(i)).unwrap();
        }
    };
    for batch in 0..3 {
        flush_batch(batch);
        tree.flush_memtable().unwrap();
    }
    flush_batch(3);
    tree.arm_output_reader_open_failure(3);
    let error = tree.flush_memtable().unwrap_err();
    assert!(
        error.to_string().contains("injected output reader open"),
        "{error}"
    );
    let listed: Vec<_> = tree.level_state().levels[0].iter().map(|m| m.id).collect();
    assert_eq!(listed.len(), 4, "inputs stay listed");
    let mut orphans = 0;
    for entry in fs::read_dir(dir.path().join("sst")).unwrap() {
        let path = entry.unwrap().path().canonicalize().unwrap();
        let id: u64 = path.file_stem().unwrap().to_str().unwrap().parse().unwrap();
        let open = open_descriptors_of(&path);
        if listed.contains(&id) {
            assert!(open.is_none_or(|n| n > 0), "listed input {id} has a reader");
        } else {
            orphans += 1;
            assert!(
                open.is_none_or(|n| n == 0),
                "orphan output {id} leaked a reader"
            );
        }
    }
    assert!(orphans >= 2, "at least two outputs were written: {orphans}");
    for i in (0..12000).step_by(97) {
        assert_eq!(tree.get(&key(i)).unwrap(), Some(value(i)), "get {i}");
    }
    assert_eq!(
        tree.scan(b"k".to_vec()..=b"l".to_vec()).unwrap().len(),
        12000
    );
}

/// Q-69, path 5. A torn tail may hold bytes that are not UTF-8: it must be
/// cut, not reported as corruption. How: three flushed keys, then a fragment
/// `SWAP DEL 1;` plus 0xff with no newline. Open must succeed, report the
/// fragment's length as cut, and read every key.
#[test]
fn q69_non_utf8_torn_tail_is_cut() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    {
        let tree = LsmTree::open(dir.path()).unwrap();
        for key in ["a", "b", "c"] {
            tree.put(key.as_bytes().to_vec(), key.as_bytes().to_vec())
                .unwrap();
            tree.flush_memtable().unwrap();
        }
    }
    let fragment: &[u8] = b"SWAP DEL 1;\xff";
    fs::OpenOptions::new()
        .append(true)
        .open(dir.path().join("MANIFEST"))
        .unwrap()
        .write_all(fragment)
        .unwrap();
    let tree = LsmTree::open(dir.path()).unwrap();
    assert_eq!(tree.torn_tail_bytes_cut(), fragment.len() as u64);
    for key in ["a", "b", "c"] {
        assert_eq!(
            tree.get(key.as_bytes()).unwrap(),
            Some(key.as_bytes().to_vec())
        );
    }
}

/// Q-69, path 5. A directory that holds SSTables but no MANIFEST must not be
/// opened as an empty tree (that would orphan the tables): open returns an
/// error and deletes nothing.
#[test]
fn q69_open_refuses_a_missing_manifest_with_sstables_present() {
    let dir = tempfile::tempdir().unwrap();
    {
        let tree = LsmTree::open(dir.path()).unwrap();
        tree.put(b"a".to_vec(), b"1".to_vec()).unwrap();
        tree.flush_memtable().unwrap();
    }
    fs::remove_file(dir.path().join("MANIFEST")).unwrap();
    let err = LsmTree::open(dir.path()).err().expect("must be refused");
    assert!(
        err.to_string()
            .contains("MANIFEST is missing but SSTable files exist"),
        "{err}"
    );
    assert!(
        dir.path().join("sst/000001.sst").exists(),
        "nothing deleted"
    );
}

/// Q-69, path 5 (I/O faults). A failed sync inside the manifest open is FATAL.
/// The file sync runs on EVERY open (torn tail, intact manifest, new file); the
/// directory sync runs after it. A returned error would let the caller go on
/// from a state a power cut can undo.
///
/// Method: same child-process pattern as above. The child prepares a manifest
/// (`Q69_OPEN_MANIFEST` = `torn`, `intact` or `new`), then opens it with one
/// sync failpoint armed (`Q69_OPEN_FAILPOINT` = `file` or `directory`); a
/// correct build aborts. The parent expects SIGABRT and "fatal:" on stderr,
/// then opens normally and checks the manifest bytes.
#[cfg(unix)]
#[test]
#[ignore = "child process of q69_failed_manifest_open_sync_aborts_then_reopens"]
fn q69_child_failed_manifest_open_sync() {
    use interchangedb::engines::lsm::manifest::OpenSyncFailpoint;
    let Some(dir) = std::env::var_os(CHILD_DIR_VAR) else {
        return;
    };
    let failpoint = match std::env::var("Q69_OPEN_FAILPOINT").unwrap().as_str() {
        "file" => OpenSyncFailpoint::File,
        _ => OpenSyncFailpoint::Directory,
    };
    let dir = std::path::Path::new(&dir);
    let sst_dir = dir.join("sst");
    fs::create_dir_all(&sst_dir).unwrap();
    match std::env::var("Q69_OPEN_MANIFEST").unwrap().as_str() {
        "torn" => fs::write(dir.join("MANIFEST"), b"DEL 1\nDEL 2").unwrap(),
        "intact" => fs::write(dir.join("MANIFEST"), b"DEL 1\nDEL 2\n").unwrap(),
        _ => {}
    }
    let _ = LsmTree::open_with_failpoint(dir, 4 << 20, Some(failpoint));
    std::process::exit(77);
}

#[cfg(unix)]
#[test]
fn q69_failed_manifest_open_sync_aborts_then_reopens() {
    use std::os::unix::process::ExitStatusExt;
    let cases: [(&str, &str, &[u8]); 5] = [
        ("file", "torn", b"DEL 1\n"),
        ("file", "intact", b"DEL 1\nDEL 2\n"),
        ("file", "new", b""),
        ("directory", "torn", b"DEL 1\n"),
        ("directory", "new", b""),
    ];
    for (failpoint, manifest, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "lsm_atomic_flush_test::q69_child_failed_manifest_open_sync",
                "--exact",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD_DIR_VAR, dir.path())
            .env("Q69_OPEN_FAILPOINT", failpoint)
            .env("Q69_OPEN_MANIFEST", manifest)
            .output()
            .unwrap();
        let case = format!("{failpoint} sync, {manifest} manifest");
        assert_eq!(
            output.status.signal(),
            Some(6),
            "{case}: child must die of SIGABRT: {:?}",
            output.status
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("fatal:"), "{case}: {stderr}");

        // BEFORE any reopen (a normal open would repair a torn tail and hide
        // the order): the cut runs before the file sync, so with a torn
        // manifest the tail is already gone when the sync aborts the child.
        assert_eq!(
            fs::read(dir.path().join("MANIFEST")).unwrap(),
            expected,
            "{case}: bytes at the abort"
        );
        drop(LsmTree::open(dir.path()).unwrap());
        assert_eq!(
            fs::read(dir.path().join("MANIFEST")).unwrap(),
            expected,
            "{case}"
        );
    }
}

/// Q-70, verification path 5 (crash recovery / reopen). Manifest replay used
/// to rebuild L1 in append order, but `LsmTree::get` binary-searches L1 by key
/// order. How: an explicit flush after every put (a memtable limit of 1 would
/// also cascade L1 into L2); every fourth L0 file compacts into one L1 file.
/// Each batch is one L1 file, compacted in the given order, so the log order
/// of the L1 files differs from their key order. Every key must read before
/// and after a reopen, and a full scan must return them all in order.
fn assert_batches_read_after_reopen(batches: &[&[&str]]) {
    let dir = tempfile::tempdir().unwrap();
    let keys: Vec<&str> = batches.concat();
    {
        let tree = LsmTree::open(dir.path()).unwrap();
        for key in &keys {
            tree.put(key.as_bytes().to_vec(), key.as_bytes().to_vec())
                .unwrap();
            tree.flush_memtable().unwrap();
        }
        let state = tree.level_state();
        assert_eq!(state.levels[0].len(), 0, "every batch was compacted");
        assert_eq!(
            state.levels[1].len(),
            batches.len(),
            "one L1 file per batch"
        );
        for key in &keys {
            assert_eq!(
                tree.get(key.as_bytes()).unwrap(),
                Some(key.as_bytes().to_vec())
            );
        }
    }
    let tree = LsmTree::open(dir.path()).unwrap();
    let missing: Vec<_> = keys
        .iter()
        .filter(|k| tree.get(k.as_bytes()).unwrap().is_none())
        .collect();
    assert!(missing.is_empty(), "keys absent after reopen: {missing:?}");
    let mut sorted: Vec<Vec<u8>> = keys.iter().map(|k| k.as_bytes().to_vec()).collect();
    sorted.sort();
    let scanned: Vec<Vec<u8>> = tree.scan(..).unwrap().into_iter().map(|(k, _)| k).collect();
    assert_eq!(scanned, sorted, "scan after reopen");
}

#[test]
fn q70_every_key_reads_after_reopen_with_two_l1_ranges() {
    assert_batches_read_after_reopen(&[&["m", "n", "o", "p"], &["a", "b", "c", "d"]]);
}

#[test]
fn q70_every_key_reads_after_reopen_with_two_l1_ranges_in_key_order() {
    assert_batches_read_after_reopen(&[&["a", "b", "c", "d"], &["m", "n", "o", "p"]]);
}

#[test]
fn q70_every_key_reads_after_reopen_with_three_l1_ranges() {
    assert_batches_read_after_reopen(&[
        &["m", "n", "o", "p"],
        &["w", "x", "y", "z"],
        &["a", "b", "c", "d"],
    ]);
}

/// Q-70, path 5. A hand-written MANIFEST that `LsmTree::open` must refuse
/// with `StorageCorrupted` while leaving the directory identical (the refusal
/// is in `plan`, before any change). Returns the error text.
fn refused_manifest_text(manifest: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("sst")).unwrap();
    fs::write(dir.path().join("MANIFEST"), manifest).unwrap();
    let before = snapshot(dir.path());
    let err = LsmTree::open(dir.path())
        .err()
        .expect("the manifest must be refused");
    assert!(
        matches!(err, interchangedb::Error::StorageCorrupted(_)),
        "{err:?}"
    );
    assert_eq!(snapshot(dir.path()), before, "disk changed");
    assert_eq!(
        fs::read_to_string(dir.path().join("MANIFEST")).unwrap(),
        manifest
    );
    err.to_string()
}

/// Q-70, path 5. Two overlapping L1 files (`m`..`p` and `n`..`q`) are
/// damage: the error names the level and both files.
#[test]
fn q70_open_refuses_a_manifest_with_overlapping_l1_files() {
    let text = refused_manifest_text("ADD 1 1 6d 70 100 4\nADD 1 2 6e 71 100 4\n");
    assert!(
        text.contains("L1") && text.contains("000001.sst") && text.contains("000002.sst"),
        "{text}"
    );
}

/// Q-70, path 5. The overlap is found after the sort, so it is refused when
/// the log order is the reverse of the key order too.
#[test]
fn q70_open_refuses_overlapping_l2_files_logged_out_of_order() {
    let text = refused_manifest_text("ADD 2 1 6e 71 100 4\nADD 2 2 6d 70 100 4\n");
    assert!(text.contains("L2"), "{text}");
}

/// Q-70, path 5. An entry whose first key is above its last key is damage in
/// any level (here L0, which the L1+ check never touches). `70` = `p`, `6d` = `m`.
#[test]
fn q70_open_refuses_a_manifest_entry_with_an_inverted_range() {
    let text = refused_manifest_text("ADD 0 1 70 6d 100 4\n");
    assert!(
        text.contains("line 1") && text.contains("first key above last key"),
        "{text}"
    );
}

/// Q-70, path 5. The inverted range is refused where the ADD is parsed, even
/// when a later DEL removes the entry before any level check could see it.
#[test]
fn q70_open_refuses_an_inverted_range_that_a_later_del_removes() {
    let text = refused_manifest_text("ADD 1 1 70 6d 100 4\nDEL 1\n");
    assert!(
        text.contains("line 1") && text.contains("first key above last key"),
        "{text}"
    );
}

/// Q-70 through `Database` with a WAL, path 5. Each key is written and
/// checkpointed (a checkpoint flushes the engine), so every fourth key
/// compacts into one L1 file; the `m`..`p` file is logged before the `a`..`d`
/// file. After closing and reopening the database every key must read.
#[test]
fn q70_database_with_wal_reads_every_key_after_reopen_with_two_l1_files() {
    use interchangedb::database::Database;
    use interchangedb::engines::lsm::LsmEngine;
    let dir = tempfile::tempdir().unwrap();
    let lsm_dir = dir.path().join("lsm");
    let keys = ["m", "n", "o", "p", "a", "b", "c", "d"];
    {
        let db = Database::open(dir.path(), LsmEngine::new(&lsm_dir).unwrap()).unwrap();
        for key in keys {
            db.put(key.as_bytes(), key.as_bytes()).unwrap();
            db.checkpoint().unwrap();
        }
    }
    let manifest = fs::read_to_string(lsm_dir.join("MANIFEST")).unwrap();
    assert_eq!(
        manifest.matches("ADD 1 ").count(),
        2,
        "two L1 files were logged"
    );

    let db = Database::open(dir.path(), LsmEngine::new(&lsm_dir).unwrap()).unwrap();
    for key in keys {
        assert_eq!(
            db.get(key.as_bytes()).unwrap(),
            Some(key.as_bytes().to_vec()),
            "key {key}"
        );
    }
}

/// Q-70, path 5, automatic flushes and compactions only. A 512-byte memtable
/// with 480-byte values flushes on every put; compactions cascade the files
/// down, so the `m`..`p` files move deeper before the `a`..`d` files follow.
/// NOTE: the cascade depth is not known in advance; the test asserts that
/// SOME level below L1 holds two or more files, whose ranges the compaction
/// layout check has then kept disjoint and in key order. Every key must read
/// before and after a reopen, and a scan must return all eight keys in order.
#[test]
fn q70_small_memtable_cascade_reads_every_key_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let keys = ["m", "n", "o", "p", "a", "b", "c", "d"];
    let value = vec![7u8; 480];
    let check = |tree: &LsmTree| {
        for key in &keys {
            assert_eq!(
                tree.get(key.as_bytes()).unwrap(),
                Some(value.clone()),
                "key {key}"
            );
        }
        let scanned: Vec<Vec<u8>> = tree.scan(..).unwrap().into_iter().map(|(k, _)| k).collect();
        let mut sorted: Vec<Vec<u8>> = keys.iter().map(|k| k.as_bytes().to_vec()).collect();
        sorted.sort();
        assert_eq!(scanned, sorted, "scan");
    };
    {
        let tree = LsmTree::open_with_memtable_size(dir.path(), 512).unwrap();
        for key in &keys {
            tree.put(key.as_bytes().to_vec(), value.clone()).unwrap();
        }
        let state = tree.level_state();
        let sizes: Vec<usize> = state.levels.iter().map(Vec::len).collect();
        assert!(
            state.levels.iter().skip(2).any(|files| files.len() >= 2),
            "no level below L1 holds two files; files per level: {sizes:?}"
        );
        check(&tree);
    }
    check(&LsmTree::open_with_memtable_size(dir.path(), 512).unwrap());
}

/// Q-70, path 5. A compaction whose output would overlap an L1 file is
/// refused BEFORE its SWAP line: the call returns an error, nothing durable
/// changes, and the tree keeps serving every key.
///
/// How, with no hook: build an L1 file `R` (`x`..`y1`) and an L0 file `Q`
/// that really holds `d` and `xa`, edit the manifest so `Q` logs the narrower
/// range `d`..`d`, and flush `b`. Flushing `c` is then the fourth L0 file:
/// compaction skips `R` by the logged ranges, merges `Q`, and its output
/// (`a`..`xa`) overlaps `R`. Expected: the flush returns the layout error,
/// the MANIFEST gained only the ADD of `c`'s L0 file, in memory L1 is still
/// `R`, every key reads, and after a reopen every key still reads.
#[test]
fn q70_overlapping_compaction_output_is_refused_before_the_swap() {
    let dir = tempfile::tempdir().unwrap();
    let put_flush = |tree: &LsmTree, keys: &[&str]| {
        for key in keys {
            tree.put(key.as_bytes().to_vec(), key.as_bytes().to_vec())
                .unwrap();
        }
        tree.flush_memtable().unwrap();
    };
    let all_keys = ["x", "x1", "y", "y1", "a", "d", "xa", "b", "c"];
    {
        let tree = LsmTree::open(dir.path()).unwrap();
        for key in ["x", "x1", "y", "y1"] {
            put_flush(&tree, &[key]);
        }
        assert_eq!(tree.level_state().levels[1].len(), 1, "R is in L1");
        put_flush(&tree, &["a"]);
        put_flush(&tree, &["d", "xa"]);
    }
    let manifest_path = dir.path().join("MANIFEST");
    let text = fs::read_to_string(&manifest_path).unwrap();
    // `xa` is hex 7861, `d` is 64: Q's logged last key becomes `d`.
    assert_eq!(text.matches(" 64 7861 ").count(), 1, "Q's ADD line");
    fs::write(&manifest_path, text.replace(" 64 7861 ", " 64 64 ")).unwrap();
    let tree = LsmTree::open(dir.path()).unwrap();
    put_flush(&tree, &["b"]);
    let before = fs::read_to_string(&manifest_path).unwrap();

    tree.put(b"c".to_vec(), b"c".to_vec()).unwrap();
    let err = tree.flush_memtable().expect_err("overlap must be refused");
    assert!(
        matches!(err, interchangedb::Error::StorageCorrupted(_)) && err.to_string().contains("L1"),
        "{err:?}"
    );

    let after = fs::read_to_string(&manifest_path).unwrap();
    assert!(after.starts_with(&before));
    let added: Vec<&str> = after[before.len()..].lines().collect();
    assert_eq!(added.len(), 1, "only the new L0 file's ADD: {added:?}");
    assert!(added[0].starts_with("ADD 0 "), "{added:?}");
    assert_eq!(tree.level_state().levels[1].len(), 1, "L1 is still R");
    for key in all_keys {
        assert_eq!(
            tree.get(key.as_bytes()).unwrap(),
            Some(key.as_bytes().to_vec()),
            "{key} before reopen"
        );
    }
    drop(tree);

    let tree = LsmTree::open(dir.path()).unwrap();
    for key in all_keys {
        assert_eq!(
            tree.get(key.as_bytes()).unwrap(),
            Some(key.as_bytes().to_vec()),
            "{key} after reopen"
        );
    }
    assert_eq!(tree.level_state().levels[1].len(), 1);
}

/// Q-70, path 5 (I/O faults). The writer side must refuse what open refuses:
/// a compaction output whose own range is inverted (first key above last key)
/// must be rejected BEFORE its SWAP line, or the next open refuses the SWAP
/// and the tree cannot be opened.
///
/// How: L1 holds `w`..`z`; three L0 files hold `d`, `e` and `m`,`n`. The data
/// file of the third changes its last key byte from `n` to `a` (SSTable data
/// blocks carry no checksum, so the edit is cheap; the manifest still says
/// `m`..`n`), so a merge emits `m` then `a`. Flushing `f` is the fourth L0
/// file: the output is `d`,`e`,`f`,`m`,`a` with first key `d` above last key
/// `a`, in no overlap with `w`..`z`, so only the per-file rule can catch it.
/// Expected: the flush returns `StorageCorrupted`, the MANIFEST gained only
/// the ADD of `f`, every input file still exists, every key that read before
/// still reads, and a reopen works.
#[test]
fn q70_compaction_output_with_an_inverted_range_is_refused_before_the_swap() {
    let dir = tempfile::tempdir().unwrap();
    let put_flush = |tree: &LsmTree, keys: &[&str]| {
        for key in keys {
            tree.put(key.as_bytes().to_vec(), key.as_bytes().to_vec())
                .unwrap();
        }
        tree.flush_memtable().unwrap();
    };
    {
        let tree = LsmTree::open(dir.path()).unwrap();
        for key in ["w", "x", "y", "z"] {
            put_flush(&tree, &[key]);
        }
        assert_eq!(tree.level_state().levels[1].len(), 1, "w..z is in L1");
        put_flush(&tree, &["d"]);
        put_flush(&tree, &["e"]);
        put_flush(&tree, &["m", "n"]);
    }
    let third = dir.path().join("sst/000008.sst");
    let mut bytes = fs::read(&third).unwrap();
    // Entry `n`: key_len 1, key, value_len 1, value, then (after it) the block's
    // entry count; match key_len + key + value_len to find the one occurrence.
    let pattern = [1u8, 0, b'n', 1, 0, b'n'];
    let at: Vec<usize> = (0..bytes.len() - pattern.len())
        .filter(|&i| bytes[i..i + pattern.len()] == pattern)
        .collect();
    assert_eq!(at.len(), 1, "the `n` entry occurs once");
    bytes[at[0] + 2] = b'a';
    fs::write(&third, bytes).unwrap();

    let tree = LsmTree::open(dir.path()).unwrap();
    let readable = |tree: &LsmTree| -> Vec<&str> {
        ["w", "x", "y", "z", "d", "e", "m"]
            .into_iter()
            .filter(|k| tree.get(k.as_bytes()).unwrap().is_some())
            .collect()
    };
    let readable_before = readable(&tree);
    // NOTE: the damaged file reads `m` as absent (its block is no longer
    // sorted); the claim is only that no key readable before is lost.
    assert!(readable_before.len() >= 6, "{readable_before:?}");
    let manifest_path = dir.path().join("MANIFEST");
    let before = fs::read_to_string(&manifest_path).unwrap();
    let files_before = snapshot(&dir.path().join("sst"));

    tree.put(b"f".to_vec(), b"f".to_vec()).unwrap();
    let err = tree
        .flush_memtable()
        .expect_err("inverted output must be refused");
    assert!(
        matches!(err, interchangedb::Error::StorageCorrupted(_))
            && err.to_string().contains("first key above last key"),
        "{err:?}"
    );

    let after = fs::read_to_string(&manifest_path).unwrap();
    assert!(after.starts_with(&before));
    let added: Vec<&str> = after[before.len()..].lines().collect();
    assert_eq!(added.len(), 1, "only f's ADD, no SWAP: {added:?}");
    assert!(added[0].starts_with("ADD 0 "), "{added:?}");
    // Inputs still exist (the output is an extra unlisted file, f's table too).
    for (path, _) in &files_before {
        assert!(path.exists(), "{} was unlinked", path.display());
    }
    assert_eq!(readable(&tree), readable_before);
    drop(tree);

    let tree = LsmTree::open(dir.path()).unwrap();
    assert_eq!(readable(&tree), readable_before, "after reopen");
    assert_eq!(tree.get(b"f").unwrap(), Some(b"f".to_vec()));
}
