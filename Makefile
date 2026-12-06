BINARY := BrainFuck
SOURCES := $(shell find src -name '*.rs') Cargo.toml

all: $(BINARY)

# `target/release/BrainFuck` is the real artifact; the root entry is a symlink
# so there is only ever one binary and it can never go stale.
$(BINARY): $(SOURCES)
	cargo build --release
	ln -sf target/release/$(BINARY) $@

test:
	cargo test --release

fuzz: $(BINARY)
	python3 tools/fuzz.py --cases 500

clean:
	rm -f $(BINARY)
	cargo clean

.PHONY: all test fuzz clean
