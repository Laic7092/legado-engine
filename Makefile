.PHONY: build serve test test-http test-c lint fmt clean

build:
	cargo build --release --lib

serve:
	cargo build --release --features http --bin legado

test:
	cargo test
	cargo test --features http --test http

test-http:
	cargo test --features http --test http

lint:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo clippy --features http --all-targets -- -D warnings

test-c: build
	$(CC) -O2 -I. tests/c_abi.c target/release/liblegado_engine.a -lpthread -ldl -lm -o target/c_abi
	./target/c_abi

fmt:
	cargo fmt

clean:
	cargo clean
