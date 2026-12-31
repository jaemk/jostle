.PHONY: ci fmt lint test build install

# Everything a change has to pass.
ci: fmt lint test

fmt:
	cargo fmt --all

lint:
	cargo clippy --all-targets -- -D warnings

test:
	cargo test

build:
	cargo build --release

install:
	cargo install --path . --locked
