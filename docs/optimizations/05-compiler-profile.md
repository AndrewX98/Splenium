# Lane 05 — compiler build profile (optional)

**Owned files:** `Cargo.toml`, `docs/optimizations/results/05-profile.md`.

**Do not edit:** anything under `src/`, `tests/`, `tools/`, `bench/`,
`Makefile`, `README.md`. This lane changes only how the *host compiler* itself
is built, never the programs it emits.

**Goal:** make `target/release/BrainFuck` smaller and a little faster to run,
without changing a single instruction of generated code.

Baseline: `target/release/BrainFuck` is **632,072 B** on `6e53c6d` with the
default release profile.

## Change

Add a release profile:

```toml
[profile.release]
lto = "thin"          # try "fat" too; measure both
codegen-units = 1
strip = "symbols"
# panic = "abort"     # see the warning below
```

Notes:

- `lto = "fat"` usually produces the smallest binary at the cost of a slower
  cold build. `"thin"` is a good default. Measure both and keep the one with
  the better size/build-time trade-off.
- `codegen-units = 1` gives the optimizer whole-crate visibility. With no
  dependencies, the build-time cost is small.
- `strip = "symbols"` removes the symbol table from the host compiler. Release
  users do not need it; keep `debug = false` (the default).
- **`panic = "abort"` is optional.** It removes unwind tables and shrinks the
  binary further, but `cargo test --release --tests` may reject it depending on
  the toolchain. Try it; if the release test run fails or warns, remove the line
  and record why. Do not force it by disabling tests.
- Do not set `opt-level`; `3` is already the release default.

## Measurement

Compiler size:

```sh
cargo build --release
stat -c '%s' target/release/BrainFuck
sha256sum target/release/BrainFuck
```

Build time, cold and warm (run each a couple of times and report the median):

```sh
cargo clean
time cargo build --release
touch src/main.rs
time cargo build --release
```

Generated code must be identical. Use the ledger:

```sh
python3 tools/bench_history.py record --label lane-05-before
# edit Cargo.toml, rebuild
python3 tools/bench_history.py record --label lane-05-after --allow-dirty
python3 tools/bench_history.py compare \
  bench/results/<lane-05-before>.json bench/results/<lane-05-after>.json
```

Every generated size in the comparison must be `+0.0%`; run-time differences
should be noise. If generated sizes move, the profile change is not the cause —
investigate before reporting.

## Validation

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --tests
cargo test --release --tests
cargo build --release
python3 tools/fuzz.py --cases 50 --seed 51 --compiler target/release/BrainFuck
```

Also verify the release binary still works from a clean environment:

```sh
target/release/BrainFuck '+.' /tmp/bf-profile && /tmp/bf-profile | od -An -tu1
```

## Acceptance criteria

- Host compiler at least 20% smaller, or a documented reason why not.
- Cold-build time increase reported honestly.
- Generated-program sizes unchanged (`+0.0%` on every case).
- All debug and release tests pass.
- No source changes.

Write `docs/optimizations/results/05-profile.md`.
