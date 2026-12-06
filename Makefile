.PHONY: all build fmt lint test smoke process-smoke check clean

TARGET := riscv64gc-unknown-none-elf
HOST_TARGET := $(shell rustc -vV | sed -n 's/^host: //p')

all: build

build:
	cargo build --locked --release --target $(TARGET)

fmt:
	cargo fmt --all -- --check
	rustfmt --edition 2024 --check tests/process/init.rs tests/process/syslog_diff.rs tests/process/sched_diff.rs

lint:
	cargo clippy --locked --release --target $(TARGET) -- -D warnings
	cargo clippy --locked -p focos-kernel --lib --target $(HOST_TARGET) -- -D warnings

test:
	cargo test --locked -p focos-kernel --lib --target $(HOST_TARGET)
	python3 -B -m unittest discover -s scripts -p 'test_*.py'

smoke: build
	python3 -B scripts/smoke.py

process-smoke: build
	python3 -B scripts/process_smoke.py
	python3 -B scripts/syslog_diff_smoke.py
	python3 -B scripts/sched_diff_smoke.py

check: fmt lint test smoke process-smoke

clean:
	cargo clean
