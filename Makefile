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

# Cross-check and benchmark against all pinned reference engines
# (network on first run; sources/builds go into the gitignored bench/refs/.work).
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

# Compare all available engines on randomly generated programs. `refs` clones
# and builds the pinned reference engines into the gitignored bench/refs/.work.
bench-random: $(BINARY) refs
	python3 tools/bench_random.py --compiler target/release/BrainFuck $(ARGS)

# Clone/build the pinned reference engines into bench/refs/.work and print paths.
refs:
	python3 bench/refs/standouts.py --mode paths

# Public reference compilers (network on first run; LLVM/clang/cmake/ninja).
bench-refs: $(BINARY)
	python3 bench/refs/compare.py

clean:
	rm -f $(BINARY)
	cargo clean

.PHONY: all test conformance chess chess-gen standouts torture fuzz bench bench-speed bench-size bench-compile bench-quick bench-random refs bench-refs clean
