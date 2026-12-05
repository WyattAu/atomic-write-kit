# atomic-write-kit

Crash-safe file persistence: write to a sibling temp file in the target's directory, fsync it, then atomically rename it over the target. The serial sweep Part 8 finding: the temp+rename pattern was missing exactly where it matters most — five plain `fs::write` sites across four repos, including two tamper-evidence chains (mcp-sentinel, dissect-evidence) where a crash mid-write truncates the chain file and verification fails forever, and hosting-api, which swallowed persist errors silently. This kit is the one implementation those sites adopt.

Package name: `atomic-write-kit` (crates.io `atomic-write` is an abandoned 2018 squatter crate); the lib target stays `atomic_write`, so call sites read `atomic_write::write_atomic` as designed.

## Rigor contract

- **Atomic replacement**: POSIX `rename(2)` over the target — readers see the complete old content or the complete new content, never a torn file.
- **Honest crash model** (the spec; do not strengthen claims without platform evidence):

  | Event | Result |
  |---|---|
  | Crash before `persist` | old target intact; unpersisted temp removed on graceful drop (a crash can strand a `.name.tmp-*` sibling — harmless, never read) |
  | Crash after temp fsync, before rename | same as above |
  | Crash after rename | new content in place (file data was fsynced before the rename) |
  | Crash immediately after rename, some platforms | directory entry not fsynced: the rename itself may be lost — target reverts to old content, never torn |

  **Not claimed**: directory-entry durability. Callers needing it must fsync the parent directory themselves (platform-dependent; deliberately not exposed).
- **Errors never swallow**: every failure (temp create, write, fsync, rename) returns `Error` with the `io::Error` preserved as `source` — the hosting-api silent-swallow defect is exactly what this crate forbids. `Drop` cleanup is best-effort by construction (a leftover temp never corrupts anything).
- **`persist` without a successful `write_all` is `Error::NoWrite`** — an empty-file rename would silently blank the target.
- **Zero deps**: std::fs only, no unsafe, tier-A lints (pedantic clippy `-D warnings`, `unsafe_code`/`missing_docs`/panic family denied).
- **Verified**: lib unit tests (happy path, temp-vanish, parent-dir-removed mid-flow, error/source wiring) run under miri with `-Zmiri-disable-isolation`; integration tests cover roundtrip, overwrite, multi-write append, NoWrite, missing parent, the signature interrupted-write test, drop cleanup, sibling placement, distinct concurrent temps, and an N-file loop.

## API (v0.1.0)

| Item | Law |
|---|---|
| `AtomicWrite::new(&Path) -> Result<Self>` | creates the sibling temp file (`create_new`: collision = loud error, never a clobber) |
| `AtomicWrite::write_all(&mut self, &[u8]) -> Result<()>` | appends + fsyncs the temp file; durable at the file level on return |
| `AtomicWrite::persist(self) -> Result<()>` | final fsync + atomic rename over the target; `NoWrite` without a prior write |
| `write_atomic(&Path, &[u8]) -> Result<()>` | new + write + persist in one call |
| `Error` | `CreateTemp` / `Write` / `Sync` / `Rename` (each keeps the `io::Error` as `source`) + `NoWrite` |

## Gates

`make ci` = fmt-check, clippy `-D warnings` (all features, all targets), build, nextest. CI runs the pinned estate rust-kit workflow (tier a: coverage >= 90%, miri with `-Zmiri-disable-isolation` because the unit tests touch the filesystem, machete).

Status: v0.1.0 (2026-12-05, serial sweep Part 8). License: Apache-2.0.
