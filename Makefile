BINARY := BrainFuck
SOURCES := $(shell find src -name '*.rs') Cargo.toml
ARGS ?=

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

# Interactive chess example (generated from tools/gen_chess.py).
examples/chess.bf: tools/gen_chess.py
	python3 tools/gen_chess.py -o $@

chess: $(BINARY) examples/chess.bf
	./$(BINARY) @examples/chess.bf chess

chess-gen:
	python3 tools/gen_chess.py -o examples/chess.bf

# Cross-check and benchmark against awib and Tritium (network on first run).
standouts: $(BINARY)
	python3 bench/refs/standouts.py --mode all

torture: $(BINARY)
	python3 bench/refs/standouts.py --mode torture

fuzz: $(BINARY)
	python3 tools/fuzz.py --cases 500

# Speed, size and compile-time tables against awib, Tritium, bf-llvm and
# esotope. One run collects all three; results are cached for the same compiler
# binary and machine, so a rerun is instant. Sampling is adaptive (the official
# run): 20 samples under 2 s, 10 under 5 s, 5 under 10 s, otherwise 3. Pass
# ARGS="--repeat N" for a fixed count, or use bench-quick for one sample.
bench: $(BINARY)
	python3 bench/refs/standouts.py --mode bench --table all $(ARGS)

# Each target prints one table, but the measurement pass is shared and cached,
# so switching between them does not recompile or re-run anything.
bench-speed: $(BINARY)
	python3 bench/refs/standouts.py --mode bench --table speed $(ARGS)

bench-size: $(BINARY)
	python3 bench/refs/standouts.py --mode bench --table size $(ARGS)

bench-compile: $(BINARY)
	python3 bench/refs/standouts.py --mode bench --table compile $(ARGS)

# Fast iteration: one sample per measurement, same cache key as --repeat 1.
bench-quick: $(BINARY)
	python3 bench/refs/standouts.py --mode bench --table all --repeat 1 $(ARGS)

# The old standalone local-corpus target. The corpus is now internal to the
# versioned ledger; point people at the cross-reference benchmark instead.
bench-corpus:
	@echo "bench-corpus was removed; use 'make bench' for the cross-reference table." >&2
	@exit 2

# Build (if needed) and print the pinned reference binaries.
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

.PHONY: all test conformance chess chess-gen standouts torture fuzz bench bench-speed bench-size bench-compile bench-quick bench-corpus refs bench-record bench-list bench-report bench-refs clean
