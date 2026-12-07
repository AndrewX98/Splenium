BINARY := BrainFuck
SOURCES := $(shell find src -name '*.rs') Cargo.toml
REPEAT ?= 3

all: $(BINARY)

# `target/release/BrainFuck` is the real artifact; the root entry is a symlink
# so there is only ever one binary and it can never go stale.
$(BINARY): $(SOURCES)
	cargo build --release
	ln -sf target/release/$(BINARY) $@

test:
	cargo test --release --tests

# The fixed semantic suite (documented contract, all optimization levels).
conformance:
	cargo test --release --test conformance

# Cross-check and benchmark against awib and Tritium (network on first run).
standouts: $(BINARY)
	python3 bench/refs/standouts.py --mode all

torture: $(BINARY)
	python3 bench/refs/standouts.py --mode torture

fuzz: $(BINARY)
	python3 tools/fuzz.py --cases 500

bench: $(BINARY)
	python3 tools/bench.py

# Runtime against awib and Tritium, best per row highlighted.
bench-speed: $(BINARY)
	python3 bench/refs/standouts.py --mode bench --table speed --repeat $(REPEAT)

# Generated binary sizes for the same corpus.
bench-size: $(BINARY)
	python3 bench/refs/standouts.py --mode bench --table size --repeat 1

# Build (if needed) and print the pinned awib and Tritium binaries.
refs:
	python3 bench/refs/standouts.py --mode paths

# Build this tree and save a versioned record in bench/results/.
bench-record:
	python3 tools/bench_history.py record --allow-dirty

bench-list:
	python3 tools/bench_history.py list

bench-report:
	python3 tools/bench_history.py report --markdown BENCHMARKS.md

# Public reference compilers (network on first run; LLVM/clang/cmake/ninja).
bench-refs: $(BINARY)
	python3 bench/refs/compare.py

clean:
	rm -f $(BINARY)
	cargo clean

.PHONY: all test conformance standouts torture fuzz bench bench-speed bench-size refs bench-record bench-list bench-report bench-refs clean
