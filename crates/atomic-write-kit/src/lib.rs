//! Crash-safe file persistence: write to a sibling temp file, fsync it,
//! then atomically rename it over the target.
//!
//! The 2026-12 serial sweep (Part 8) found five plain [`std::fs::write`]
//! sites across four repos where a crash mid-write corrupts the target —
//! including two tamper-evidence chains (a truncated chain file fails
//! verification forever) and one store that swallowed persist errors
//! silently. This kit is the one implementation those sites adopt.
//!
//! # Crash model (stated honestly)
//!
//! Guaranteed: readers of the target path see either the complete old
//! content or the complete new content (POSIX rename is atomic); a crash
//! after the rename leaves the new content; a crash before the rename
//! leaves the old content plus at most a leftover temp file (removed on
//! graceful drop, harmless if a crash strands it — it is never read).
//!
//! Guaranteed at the file level: the temp file's contents are fsynced
//! ([`std::fs::File::sync_all`]) before the rename, so the bytes renamed
//! into place are not sitting in page cache alone.
//!
//! NOT guaranteed: the directory entry itself is not fsynced after the
//! rename. On some platforms a crash immediately after the rename can
//! lose the rename itself (the target reverts to the old content — never
//! a torn file). Callers needing that guarantee must fsync the parent
//! directory themselves; that syscall is platform-dependent and is
//! deliberately not exposed here.
//!
//! # Permission preservation
//!
//! By default the replacement carries the temp file's fresh creation
//! permissions. Callers replacing an existing file that must keep its
//! mode call [`AtomicWrite::set_permissions`] with the permissions
//! captured from the old target before persisting (survey note
//! 2026-12-06: fidan's package installer needs this to preserve
//! consumer file modes across metadata updates).
//!
//! # Error policy
//!
//! Nothing is swallowed. Every failure — temp creation, write, fsync,
//! rename — returns [`Error`] with the [`std::io::Error`] preserved as
//! [`std::error::Error::source`]. Dropping an unpersisted [`AtomicWrite`]
//! removes the temp file best-effort: a failed cleanup is silent by
//! construction because a leftover temp file never corrupts the target.
//!
//! # Example
//!
//! ```
//! use atomic_write::write_atomic;
//!
//! let dir = std::env::temp_dir().join("atomic-write-kit-doctest");
//! std::fs::create_dir_all(&dir).unwrap();
//! let path = dir.join("config.json");
//! write_atomic(&path, b"{\"ok\":true}").unwrap();
//! assert_eq!(std::fs::read(&path).unwrap(), b"{\"ok\":true}");
//! std::fs::remove_dir_all(&dir).unwrap();
//! ```

#![forbid(unsafe_code)]

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Result alias for this crate: everything is [`Error`] on failure.
pub type Result<T> = std::result::Result<T, Error>;

/// Every failure mode of an atomic write, with the underlying
/// [`std::io::Error`] preserved as the source (nothing is swallowed).
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The sibling temp file could not be created (missing parent
    /// directory, permissions, disk full).
    CreateTemp {
        /// Temp path that could not be created.
        path: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// Writing bytes to the temp file failed.
    Write {
        /// Temp path that could not be written.
        path: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// Fsyncing the temp file failed ([`File::sync_all`]), including
    /// re-opening it just before the rename.
    Sync {
        /// Temp path that could not be fsynced.
        path: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// The temp file could not be renamed over the target (parent
    /// directory removed mid-flow, target directory vanished).
    Rename {
        /// Temp path that was not renamed.
        from: PathBuf,
        /// Target path that was not replaced.
        to: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// [`AtomicWrite::persist`] was called without a prior successful
    /// [`AtomicWrite::write_all`]; persisting would have replaced the
    /// target with an empty file.
    NoWrite {
        /// Target path that would have been blanked.
        target: PathBuf,
    },
    /// Setting permissions on the temp file failed
    /// ([`AtomicWrite::set_permissions`]).
    Permissions {
        /// Temp path whose permissions could not be set.
        path: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateTemp { path, source } => {
                write!(f, "atomic write: create temp {}: {source}", path.display())
            }
            Self::Write { path, source } => {
                write!(f, "atomic write: write temp {}: {source}", path.display())
            }
            Self::Sync { path, source } => {
                write!(f, "atomic write: fsync temp {}: {source}", path.display())
            }
            Self::Rename { from, to, source } => write!(
                f,
                "atomic write: rename {} -> {}: {source}",
                from.display(),
                to.display()
            ),
            Self::NoWrite { target } => write!(
                f,
                "atomic write: persist without any write would blank {}",
                target.display()
            ),
            Self::Permissions { path, source } => write!(
                f,
                "atomic write: set permissions on temp {}: {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CreateTemp { source, .. }
            | Self::Write { source, .. }
            | Self::Sync { source, .. }
            | Self::Rename { source, .. }
            | Self::Permissions { source, .. } => Some(source),
            Self::NoWrite { .. } => None,
        }
    }
}

/// An in-progress atomic write to a target path.
///
/// Created by [`AtomicWrite::new`], which immediately creates the sibling
/// temp file (same directory as the target — rename within one directory
/// is atomic on POSIX). Feed content with [`AtomicWrite::write_all`]
/// (one or more calls; each is fsynced before returning), then publish
/// with [`AtomicWrite::persist`]. Dropping without persisting removes
/// the temp file and leaves the target untouched.
#[derive(Debug)]
pub struct AtomicWrite {
    target: PathBuf,
    temp_path: PathBuf,
    wrote: bool,
    persisted: bool,
}

impl AtomicWrite {
    /// Create the sibling temp file for `target`.
    ///
    /// Creation uses `create_new`, so a temp-name collision is a loud
    /// error, never a clobber of another writer's temp file.
    ///
    /// # Errors
    /// [`Error::CreateTemp`] when the temp file cannot be created
    /// (missing parent directory, permissions, disk full).
    pub fn new(target: &Path) -> Result<Self> {
        let temp_path = temp_path_for(target);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|source| Error::CreateTemp {
                path: temp_path.clone(),
                source,
            })?;
        Ok(Self {
            target: target.to_path_buf(),
            temp_path,
            wrote: false,
            persisted: false,
        })
    }

    /// Append `bytes` to the temp file and fsync it.
    ///
    /// Durable at the file level on return: the bytes survive a process
    /// crash even before [`AtomicWrite::persist`] (the temp file's own
    /// directory entry is not fsynced — see the crate docs for the full
    /// crash model).
    ///
    /// # Errors
    /// [`Error::Write`] when the write fails; [`Error::Sync`] when the
    /// fsync fails. Either leaves the temp file in place for [`Drop`] to
    /// remove; the target is untouched.
    pub fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&self.temp_path)
            .map_err(|source| Error::Write {
                path: self.temp_path.clone(),
                source,
            })?;
        file.write_all(bytes).map_err(|source| Error::Write {
            path: self.temp_path.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| Error::Sync {
            path: self.temp_path.clone(),
            source,
        })?;
        self.wrote = true;
        Ok(())
    }

    /// Fsync the temp file one final time, then rename it over the
    /// target (POSIX atomic replacement).
    ///
    /// Readers see either the complete old content or the complete new
    /// content — never a torn file. Consumes `self`: after a successful
    /// persist the temp file no longer exists (it IS the target); after
    /// a failure the ensuing [`Drop`] removes whatever temp file is
    /// left, again leaving the target untouched.
    ///
    /// # Errors
    /// [`Error::NoWrite`] when no [`AtomicWrite::write_all`] succeeded
    /// first (persisting would replace the target with an empty file);
    /// [`Error::Sync`] when the final fsync fails; [`Error::Rename`]
    /// when the rename fails.
    pub fn persist(mut self) -> Result<()> {
        if !self.wrote {
            return Err(Error::NoWrite {
                target: self.target.clone(),
            });
        }
        let file = OpenOptions::new()
            .append(true)
            .open(&self.temp_path)
            .map_err(|source| Error::Sync {
                path: self.temp_path.clone(),
                source,
            })?;
        file.sync_all().map_err(|source| Error::Sync {
            path: self.temp_path.clone(),
            source,
        })?;
        fs::rename(&self.temp_path, &self.target).map_err(|source| Error::Rename {
            from: self.temp_path.clone(),
            to: self.target.clone(),
            source,
        })?;
        self.persisted = true;
        Ok(())
    }

    /// Set the permissions the target will carry after a successful
    /// [`AtomicWrite::persist`].
    ///
    /// Applied to the temp file before the rename, so on POSIX the
    /// permission change is atomic with the content swap. Callers
    /// preserving an existing target's mode should read
    /// [`std::fs::symlink_metadata`] first and pass its permissions.
    /// Windows has no chmod: this maps to attribute/ACL mechanics the
    /// same way [`std::fs::set_permissions`] does.
    ///
    /// # Errors
    /// [`Error::Permissions`] when the temp file's permissions cannot
    /// be set.
    pub fn set_permissions(&mut self, permissions: std::fs::Permissions) -> Result<()> {
        fs::set_permissions(&self.temp_path, permissions).map_err(|source| {
            Error::Permissions {
                path: self.temp_path.clone(),
                source,
            }
        })?;
        Ok(())
    }

    /// The target path this write will replace on persist.
    #[must_use]
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// The sibling temp file currently holding the pending content.
    #[must_use]
    pub fn temp_path(&self) -> &Path {
        &self.temp_path
    }
}

impl Drop for AtomicWrite {
    fn drop(&mut self) {
        if !self.persisted {
            // Best-effort: a leftover temp file never corrupts the
            // target, so a failed cleanup needs no error path.
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

/// [`AtomicWrite::new`] + one [`AtomicWrite::write_all`] +
/// [`AtomicWrite::persist`].
///
/// # Errors
/// Whichever [`Error`] the three steps produce first; the target is
/// either untouched or completely replaced.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut writer = AtomicWrite::new(path)?;
    writer.write_all(bytes)?;
    writer.persist()
}

/// Process-unique temp suffix: pid + a wall-clock nonce mixed with a
/// monotonic counter, so concurrent writers in one directory never
/// collide (and `create_new` turns a collision into a loud error anyway).
fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    format!("{:x}-{:x}", std::process::id(), nanos ^ n.rotate_left(32))
}

/// Sibling temp path for `target`: same directory, dot-prefixed so glob
/// patterns over real files (e.g. `*.json`) never see it.
fn temp_path_for(target: &Path) -> PathBuf {
    let dir = target.parent().unwrap_or_else(|| Path::new(""));
    let name = target
        .file_name()
        .map_or_else(|| "target".to_owned(), |n| n.to_string_lossy().into_owned());
    dir.join(format!(".{name}.tmp-{}", unique_suffix()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// Dep-free temp dir helper (pid + nanos + counter).
    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "atomic-write-{tag}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn happy_path_flow_roundtrips() {
        let dir = temp_dir("happy");
        let target = dir.join("data.bin");
        let mut w = AtomicWrite::new(&target).unwrap();
        assert_eq!(w.target(), target.as_path());
        assert!(w.temp_path().starts_with(&dir), "temp must be a sibling");
        w.write_all(b"he").unwrap();
        w.write_all(b"llo").unwrap();
        let temp = w.temp_path().to_path_buf();
        w.persist().unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"hello");
        assert!(!temp.exists(), "temp became the target");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn temp_vanish_fails_persist_and_target_stays_unmodified() {
        let dir = temp_dir("vanish");
        let target = dir.join("chain.json");
        fs::write(&target, b"OLD").unwrap();
        let mut w = AtomicWrite::new(&target).unwrap();
        w.write_all(b"NEW").unwrap();
        // The temp file disappears mid-flow (the crash-adjacent case the
        // tamper-chain consumers care about).
        fs::remove_file(w.temp_path()).unwrap();
        match w.persist() {
            Err(Error::Sync { .. }) => {}
            other => panic!("expected Sync error, got {other:?}"),
        }
        assert_eq!(fs::read(&target).unwrap(), b"OLD", "target unmodified");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parent_dir_removed_mid_flow_returns_err() {
        let dir = temp_dir("parent-gone");
        let target = dir.join("cache.json");
        fs::write(&target, b"OLD").unwrap();
        let mut w = AtomicWrite::new(&target).unwrap();
        w.write_all(b"NEW").unwrap();
        // Simulate the failure the sweep worried about: the parent
        // directory (and the temp file inside it) disappears mid-flow.
        fs::remove_dir_all(&dir).unwrap();
        match w.persist() {
            Err(err @ (Error::Sync { .. } | Error::Rename { .. })) => {
                assert!(
                    std::error::Error::source(&err).is_some(),
                    "io source preserved"
                );
            }
            other => panic!("expected Sync/Rename error, got {other:?}"),
        }
        // Nothing was resurrected or partially written.
        assert!(!target.exists());
    }

    #[test]
    fn unique_suffix_differs() {
        let a = unique_suffix();
        let b = unique_suffix();
        assert_ne!(a, b);
        assert_ne!(a, "");
    }

    #[test]
    fn error_display_and_source_wiring() {
        let mk_err = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "nope");
        let cases: Vec<(Error, &str, Option<std::io::ErrorKind>)> = vec![
            (
                Error::CreateTemp {
                    path: PathBuf::from("/a/.f.tmp-1"),
                    source: mk_err(),
                },
                "/a/.f.tmp-1",
                Some(std::io::ErrorKind::PermissionDenied),
            ),
            (
                Error::Write {
                    path: PathBuf::from("/b/.f.tmp-2"),
                    source: mk_err(),
                },
                "/b/.f.tmp-2",
                Some(std::io::ErrorKind::PermissionDenied),
            ),
            (
                Error::Sync {
                    path: PathBuf::from("/c/.f.tmp-3"),
                    source: mk_err(),
                },
                "/c/.f.tmp-3",
                Some(std::io::ErrorKind::PermissionDenied),
            ),
            (
                Error::Rename {
                    from: PathBuf::from("/d/.f.tmp-4"),
                    to: PathBuf::from("/d/f"),
                    source: mk_err(),
                },
                "/d/f",
                Some(std::io::ErrorKind::PermissionDenied),
            ),
            (
                Error::NoWrite {
                    target: PathBuf::from("/e/f"),
                },
                "/e/f",
                None,
            ),
            (
                Error::Permissions {
                    path: PathBuf::from("/d/.f.tmp-5"),
                    source: mk_err(),
                },
                "/d/.f.tmp-5",
                Some(std::io::ErrorKind::PermissionDenied),
            ),
        ];
        for (err, needle, kind) in cases {
            let text = err.to_string();
            assert!(text.contains(needle), "{text} missing {needle}");
            assert!(text.contains("atomic write"), "{text}");
            let src = std::error::Error::source(&err);
            assert_eq!(
                src.map(|s| s.downcast_ref::<std::io::Error>().map(std::io::Error::kind)),
                kind.map(Some),
                "source wiring for {text}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn set_permissions_land_on_the_target_after_persist() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let target = dir.join("script.sh");
        let mut writer = AtomicWrite::new(&target).unwrap();
        writer
            .set_permissions(std::fs::Permissions::from_mode(0o755))
            .unwrap();
        writer.write_all(b"#!/bin/sh\n").unwrap();
        writer.persist().unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(fs::read(&target).unwrap(), b"#!/bin/sh\n");
    }

    #[test]
    #[cfg(unix)]
    fn preserved_mode_survives_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode-preserve");
        let target = dir.join("conf.toml");
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        let existing = fs::symlink_metadata(&target).unwrap().permissions();
        let mut writer = AtomicWrite::new(&target).unwrap();
        writer.set_permissions(existing).unwrap();
        writer.write_all(b"new").unwrap();
        writer.persist().unwrap();
        assert_eq!(
            fs::symlink_metadata(&target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }
}
