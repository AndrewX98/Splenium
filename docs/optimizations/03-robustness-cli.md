# Lane 03 — robustness and CLI fixes

**Owned files:** `src/ir/parse.rs`, `src/ir/mod.rs` (only the `MAX_DEPTH`
re-export), `src/lib.rs`, `src/cli.rs`, `tests/cli.rs`,
`docs/optimizations/results/03-robustness.md`.

**Do not edit:** `src/ir/lower.rs`, `src/ir/opt.rs`, `src/backend/*`,
`src/config.rs`, `src/toolchain.rs`, `Cargo.toml`, `Makefile`, `README.md`,
`tools/*`, `bench/*`.

These are fixes, not size work. They do not need a before/after benchmark, but
record the compiler size and run the full suite.

## Current failures to reproduce first

Run these on the base tree and save the output in the result file:

```sh
python3 - <<'PY'
open('/tmp/deep.bf', 'w').write('[' * 100000 + '-' + ']' * 100000)
PY
./BrainFuck @/tmp/deep.bf /tmp/deep
echo "exit=$?"        # currently 134: "has overflowed its stack"

printf '\xff+\x2e\xfe' > /tmp/nonutf8.bf
./BrainFuck @/tmp/nonutf8.bf /tmp/nonutf8
echo "exit=$?"        # currently 1: "stream did not contain valid UTF-8"
```

The first is a real availability bug: the compiler aborts and may dump core on
input that a parser should reject or accept. The second rejects valid Brainfuck
semantics: every non-command byte is a comment, including bytes that are not
UTF-8.

## C1. Bound loop nesting with a clean error

Parsing is iterative, but lowering, `Kind::Loop` emission and `Drop` recurse
over the tree. The fix is to stop building absurdly deep trees:

- Add `pub const MAX_DEPTH: usize = 1024;` in `src/ir/parse.rs` and re-export it
  from `src/ir/mod.rs` as `pub use parse::{MAX_DEPTH, ParseError};` so tests
  and callers can refer to it.
- Add `ParseError::TooDeep(usize)` for the byte offset of the `[` that would
  exceed the limit.
- In `parse`, before pushing a new group for `b'['`, check `stack.len() >
  MAX_DEPTH` (the root group makes `stack.len()` one more than the loop depth)
  and return `TooDeep(pos)`.
- Display it as something actionable, for example:
  `loop nesting deeper than 1024 levels at byte offset N`.
- Keep the parser iterative. Do not replace it with recursion.
- Do not add a limit on total program length; only on nesting.

1024 is far above real Brainfuck (the shipped examples peak at a handful) and
far below the measured abort threshold (~100,000 with the default 16 MiB stack),
so it leaves a large margin on every platform.

Tests in `parse.rs`:

- `rejects_too_deep_nesting`: `parse(&("[".repeat(MAX_DEPTH + 1) + "-" + &"]".repeat(MAX_DEPTH + 1)))`
  is `TooDeep(MAX_DEPTH)`.
- `accepts_nesting_at_the_limit`: the same at exactly `MAX_DEPTH` parses.
- Keep the existing unmatched-bracket tests.

## C2. Do not silently truncate source offsets

`parse` stores `pos as u32`; a source larger than 4 GiB wraps the `-g`
locations. Add `ParseError::SourceTooLong` and check once at the top of `parse`:

```rust
if src.len() > u32::MAX as usize {
    return Err(ParseError::SourceTooLong);
}
```

Display: `source is longer than 4 GiB; the tracer only records 32-bit offsets`.
A test would need a 4 GiB allocation, so do not add one; document the check.

## C3. Accept non-UTF-8 source bytes

Brainfuck is a byte language. Change `load_source` in `src/cli.rs`:

- `@path`: use `fs::read(path)`, then `String::from_utf8_lossy(&bytes).into_owned()`.
- stdin (`-`): `read_to_end` into a `Vec<u8>`, then the same lossy conversion.
- Inline source already comes from `OsStr`; leave the existing "must be valid
  UTF-8" error for that case (the OS argument is Unicode on this platform).

This is safe because valid commands are ASCII (0x00–0x7F). An invalid UTF-8
sequence can only consume continuation bytes (0x80–0xBF), which are comments,
so no command byte is ever swallowed. Add a comment saying exactly that.

Tests in `tests/cli.rs` (use `Scratch` and the existing `COMPILER` helper):

- `accepts_non_utf8_source_file`: write
  `[0xFF, b'+', b'+', b'+', b'.', 0xFE]` to `src.bf`, compile with
  `@<path>`, run it, expect `[3]`.
- `accepts_non_utf8_source_on_stdin`: the same bytes piped to `-`.
- `rejects_excessive_nesting_without_panicking`: build a source with
  `MAX_DEPTH + 1` nested brackets, run the compiler with it as an inline
  argument (about 2 KB, well below `ARG_MAX`), assert the status is failure, the
  stderr contains `nesting`, and the stderr does **not** contain `overflow`.
- `compiles_nesting_at_the_limit`: exactly `MAX_DEPTH` nested brackets compiles
  successfully (do not run the resulting program; the test is about the
  compiler not aborting).

Deep source is easiest to build with `format!`/`"[" .repeat(...)`; the test
binary already links `std`.

## C4. Check the diagnostic path

No change should be needed in `src/main.rs`: it already prints
`error: <display>` and returns `ExitCode::FAILURE`. Confirm in the new tests
that the process exits with code 1 (not 134/SIGABRT) and writes one clean line.

Also add the two new `ParseError` cases to
`errors_render_as_actionable_messages` in `src/lib.rs`:

- `TooDeep(7)` contains `nesting` and `7`.
- `SourceTooLong` contains `4 GiB`.

## Validation

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --tests
cargo test --release --tests
cargo build --release
python3 tools/fuzz.py --cases 100 --seed 41 --compiler target/release/BrainFuck
python3 tools/fuzz.py --cases 50 --seed 42 --tape-cells 32 \
  --compiler target/release/BrainFuck

# The two original repros:
./BrainFuck @/tmp/deep.bf /tmp/deep; echo "deep exit=$?"
printf '\xff+\x2e\xfe' > /tmp/nonutf8.bf
./BrainFuck @/tmp/nonutf8.bf /tmp/nonutf8 && /tmp/nonutf8 | od -An -tu1
```

Record a benchmark for the record (the numbers should be unchanged):

```sh
python3 tools/bench_history.py record --label lane-03-before
# edit
python3 tools/bench_history.py record --label lane-03-after --allow-dirty
```

Write `docs/optimizations/results/03-robustness.md` with the before/after exit
codes, the exact stderr, and the test counts.

## Acceptance criteria

- 100,000 nested brackets: exit 1, one clear `error:` line, no stack overflow,
  no core dump.
- Non-UTF-8 source file and stdin: compile and produce the expected bytes.
- Exactly `MAX_DEPTH` nesting: compiles.
- All existing tests pass; no generated-code or size change.
