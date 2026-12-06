# AGENTS.md

Crash-safe file persistence: sibling temp file, fsync, atomic rename. Absorbs the serial-sweep Part 8 finding: five `fs::write` sites across four repos (hosting-api passkeys.rs/jobs.rs, mcp-sentinel chain store, dissect-evidence chain, offcut-cut results, evergreenctl cache) do non-atomic writes where a crash corrupts the target — two of them tamper-evidence chains that fail verification forever after a truncated write, and hosting-api swallows persist errors silently. Leaf crate (L0): zero deps, std::fs only, tier-A lints, no unsafe.

## The contract

- One concern: make file replacement crash-safe. Do not grow the API (no directory-fsync helpers, no locking, no async) without a survey note; callers needing a directory-entry fsync do it themselves (platform-dependent by design).
- Sanctioned growth (survey note 2026-12-06, CHANGELOG 0.1.1): `set_permissions` + `Error::Permissions` — replacement fidelity for the first external consumer (fidan's package installer), which preserves an existing target's mode across atomic replacement. Still one concern: permissions ship with the replacement, atomically.
- The crash model in README.md is the spec: file-level fsync is guaranteed, directory-entry fsync is NOT claimed. Never strengthen the claims without platform evidence.
- Errors never swallow: every failure returns `Error` with the `io::Error` as `source`. Consumer migrations must propagate persist errors to their callers — the hosting-api error-swallowing is the defect this crate exists to remove, not a pattern to keep.
- `persist` without a successful `write_all` is `Error::NoWrite`: persisting an empty temp would silently blank the target.
- Do not add dependencies (runtime or dev): test temp dirs are hand-rolled from std (pid + nanos + counter). This crate is a leaf every repo can adopt.
- Do not weaken inherited lints; `#[allow]` needs a one-line justification.
- CI pins rust-kit@`2ec741bd` (tier a); miri runs with `-Zmiri-disable-isolation` because the lib unit tests create and rename real files.
