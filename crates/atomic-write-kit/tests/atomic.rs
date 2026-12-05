//! Integration tests for the atomic-write contract: roundtrip,
//! overwrite, multi-write append, failure paths (`NoWrite`, missing
//! parent, parent-dir removal mid-flow), drop cleanup, sibling temp
//! placement, unique temp names, an N-file loop, and error Display.

#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use atomic_write::{write_atomic, AtomicWrite, Error, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Dep-free temp dir helper (pid + nanos + counter).
fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "atomic-write-it-{tag}-{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn temp_litter(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(".tmp-"))
        })
        .collect();
    found.sort_unstable();
    found
}

#[test]
fn write_atomic_roundtrip() {
    let dir = temp_dir("roundtrip");
    let target = dir.join("config.json");
    write_atomic(&target, b"{\"v\":1}").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"{\"v\":1}");
    assert!(
        temp_litter(&dir).is_empty(),
        "no temp litter: {:?}",
        temp_litter(&dir)
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn write_atomic_overwrites_existing_target() {
    let dir = temp_dir("overwrite");
    let target = dir.join("state.txt");
    fs::write(&target, "generation-1").unwrap();
    write_atomic(&target, b"generation-2").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"generation-2");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn multi_write_all_appends_and_persists() {
    let dir = temp_dir("append");
    let target = dir.join("log.txt");
    let mut w = AtomicWrite::new(&target).unwrap();
    w.write_all(b"line-1\n").unwrap();
    w.write_all(b"line-2\n").unwrap();
    w.persist().unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"line-1\nline-2\n");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn persist_without_write_is_no_write_error() {
    let dir = temp_dir("nowrite");
    let target = dir.join("precious.txt");
    fs::write(&target, b"do-not-blank").unwrap();
    let w = AtomicWrite::new(&target).unwrap();
    match w.persist() {
        Err(Error::NoWrite { target: t }) => assert_eq!(t, target),
        other => panic!("expected NoWrite, got {other:?}"),
    }
    assert_eq!(
        fs::read(&target).unwrap(),
        b"do-not-blank",
        "target must survive a persist-without-write"
    );
    assert_eq!(temp_litter(&dir), Vec::<PathBuf>::new());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn new_missing_parent_dir_surfaces_error() {
    let dir = temp_dir("missing-parent");
    let target = dir.join("gone").join("f.txt");
    match write_atomic(&target, b"x") {
        Err(Error::CreateTemp { path, source }) => {
            assert!(path.starts_with(dir.join("gone")));
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            assert!(
                std::error::Error::source(&Error::CreateTemp { path, source }).is_some(),
                "io source preserved"
            );
        }
        other => panic!("expected CreateTemp, got {other:?}"),
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn parent_dir_removed_mid_flow_returns_err_and_leaves_no_partial_target() {
    // THE signature test: a write interrupted mid-flow (parent dir and
    // its temp file removed underneath the in-progress AtomicWrite)
    // returns Err and never produces a corrupted target. The empty dir
    // is recreated so the target path can be checked for resurrection.
    let dir = temp_dir("interrupt");
    let target = dir.join("chain.json");
    write_atomic(&target, b"OLD").unwrap();
    let mut w = AtomicWrite::new(&target).unwrap();
    w.write_all(b"NEW").unwrap();
    fs::remove_dir_all(&dir).unwrap();
    match w.persist() {
        Err(err @ (Error::Sync { .. } | Error::Rename { .. })) => {
            assert!(std::error::Error::source(&err).is_some());
        }
        other => panic!("expected Sync/Rename error, got {other:?}"),
    }
    fs::create_dir_all(&dir).unwrap();
    // No resurrection with partial content: the old target went away
    // with the directory and nothing recreated it.
    assert!(!target.exists());
    assert_eq!(temp_litter(&dir), Vec::<PathBuf>::new());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn temp_vanish_fails_persist_and_leaves_target_unmodified() {
    // The tamper-chain crash shape: temp gone mid-flow, target must be
    // byte-identical to its pre-write content.
    let dir = temp_dir("vanish");
    let target = dir.join("chain.json");
    write_atomic(&target, b"genesis-entry").unwrap();
    let mut w = AtomicWrite::new(&target).unwrap();
    w.write_all(b"appended-entry").unwrap();
    fs::remove_file(w.temp_path()).unwrap();
    match w.persist() {
        Err(Error::Sync { .. }) => {}
        other => panic!("expected Sync error, got {other:?}"),
    }
    assert_eq!(fs::read(&target).unwrap(), b"genesis-entry");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn drop_without_persist_removes_temp_and_keeps_target() {
    let dir = temp_dir("drop");
    let target = dir.join("f.txt");
    fs::write(&target, b"keep").unwrap();
    {
        let mut w = AtomicWrite::new(&target).unwrap();
        w.write_all(b"abandoned").unwrap();
        assert!(w.temp_path().exists());
    } // dropped unpersisted
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    assert_eq!(temp_litter(&dir), Vec::<PathBuf>::new(), "leftover temps");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn temp_file_is_sibling_in_same_directory() {
    let dir = temp_dir("sibling");
    let target = dir.join("nested-deep").join("f.txt");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let w = AtomicWrite::new(&target).unwrap();
    assert_eq!(w.temp_path().parent(), target.parent());
    assert!(w.temp_path().exists());
    drop(w);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn concurrent_writers_get_distinct_temps() {
    let dir = temp_dir("distinct");
    let target = dir.join("shared.txt");
    let a = AtomicWrite::new(&target).unwrap();
    let b = AtomicWrite::new(&target).unwrap();
    assert_ne!(a.temp_path(), b.temp_path());
    drop(a);
    drop(b);
    assert_eq!(temp_litter(&dir), Vec::<PathBuf>::new());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rename_onto_existing_directory_is_rename_error() {
    // Triggering Error::Rename for real: POSIX rename of a file onto an
    // existing directory fails with EISDIR, so the temp file gets all
    // the way through open+fsync and fails exactly at the rename step.
    let dir = temp_dir("rename");
    let target = dir.join("f.txt");
    fs::create_dir(&target).unwrap(); // target occupied by a directory
    let mut w = AtomicWrite::new(&target).unwrap();
    w.write_all(b"NEW").unwrap();
    match w.persist() {
        Err(Error::Rename { from, to, source }) => {
            assert_eq!(to, target);
            // File-onto-directory rename: EISDIR.
            assert_eq!(source.kind(), std::io::ErrorKind::IsADirectory);
            // Drop cleaned up the stranded temp file.
            assert!(!from.exists(), "temp cleaned after failed rename");
            assert!(fs::metadata(&target).unwrap().is_dir(), "dir intact");
        }
        other => panic!("expected Rename error, got {other:?}"),
    }
    assert_eq!(temp_litter(&dir), Vec::<PathBuf>::new());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn loop_many_files_roundtrip() {
    let dir = temp_dir("loop");
    let n: usize = 48;
    for i in 0..n {
        let target = dir.join(format!("file-{i:03}.json"));
        let content = format!("{{\"i\":{i},\"payload\":\"{}\"}}", "x".repeat(i % 97));
        write_atomic(&target, content.as_bytes())
            .unwrap_or_else(|e| panic!("write {i} failed: {e}"));
    }
    for i in 0..n {
        let target = dir.join(format!("file-{i:03}.json"));
        let expected = format!("{{\"i\":{i},\"payload\":\"{}\"}}", "x".repeat(i % 97));
        assert_eq!(fs::read(&target).unwrap(), expected.as_bytes(), "file {i}");
    }
    assert_eq!(temp_litter(&dir), Vec::<PathBuf>::new());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn result_alias_is_public_surface() {
    // Pin the alias type so downstream `-> atomic_write::Result<()>`
    // signatures keep compiling (hosting-api/evergreenctl rely on it).
    fn wrapped(path: &Path) -> Result<()> {
        write_atomic(path, b"alias")
    }
    let dir = temp_dir("alias");
    let target = dir.join("f.txt");
    wrapped(&target).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"alias");
    fs::remove_dir_all(&dir).unwrap();
}
