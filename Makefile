# Thin wrapper over cargo: the same verbs everywhere (OMNI-CORE 2).
# CI mirrors these exact commands via rust-kit.

.PHONY: build test lint fmt fmt-check coverage ci clean

build:
	cargo build --workspace --all-features --locked

test:
	cargo nextest run --workspace --all-features --locked

lint:
	cargo clippy --workspace --all-features --all-targets --locked -- -D warnings

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all --check

coverage:
	cargo llvm-cov --workspace --all-features --summary-only

ci: fmt-check lint build test

clean:
	cargo clean
