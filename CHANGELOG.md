# Changelog

All notable changes to atomic-write-kit. Format: Keep a Changelog; versioning: semver.

## [0.1.0] - 2026-12-05

### Added

- `AtomicWrite::new`: creates the sibling temp file (same directory as the target, unique dot-prefixed name, `create_new` so collisions are loud errors).
- `AtomicWrite::write_all`: appends bytes and fsyncs the temp file — file-level durability guaranteed on return.
- `AtomicWrite::persist`: final fsync + POSIX-atomic rename over the target; errors on `NoWrite` (no prior successful write) instead of blanking the target.
- `write_atomic`: the new + write + persist convenience.
- `Error`: `CreateTemp` / `Write` / `Sync` / `Rename` (each preserving the `io::Error` as `source`) + `NoWrite`. Nothing is swallowed.
- Crash model documented honestly: file-level fsync guaranteed, directory-entry fsync NOT claimed (platform-dependent).
- Evidence ladder: lib unit tests run under miri (`-Zmiri-disable-isolation`), integration tests covering roundtrip, overwrite, append, NoWrite, missing parent, the interrupted-write signature test (Err + target unmodified / no partial target), drop cleanup, sibling placement, distinct concurrent temps, N-file loop.
- Absorbs the serial-sweep Part 8 finding: five `fs::write` crash-corruption sites across hosting-api (passkeys.rs, jobs.rs — both also swallowing persist errors), mcp-sentinel (chain store), dissect-evidence (chain), offcut-cut (results), and evergreenctl (cache). Consumer migrations are a follow-up task per repo.
