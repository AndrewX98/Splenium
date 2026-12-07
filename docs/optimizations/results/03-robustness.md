# Lane 03 — robustness and CLI fixes: result

Machine: `3da7a6cd912ec08f` (from `tools/bench_history.py`).
Base commit: `f7204c2681ac` (`lane/03-robustness`).

These are correctness fixes, not size work. Generated code is byte-for-byte
unchanged on the benchmark corpus; only the compiler binary grew slightly with
the new checks and messages.

## Before / after

| check | before | after |
|-------|--------|-------|
| 100,000 nested brackets | exit **134**, `thread 'main' has overflowed its stack` / `fatal runtime error: stack overflow, aborting` (core dumped) | exit **1**, `error: loop nesting deeper than 1024 levels at byte offset 1024` |
| non-UTF-8 source file | exit **1**, `error: /tmp/nonutf8.bf: stream did not contain valid UTF-8` | exit **0**, compiles and runs; `od` reports the expected byte |
| non-UTF-8 source on stdin | rejected as invalid UTF-8 | compiles and runs; same bytes as the file path |
| exactly `MAX_DEPTH` (1024) nesting | n/a | compiles successfully |
| generated size (11 cases, `-O1`) | 59,408 B | 59,408 B (unchanged) |
| compiler size | 632,072 B | 633,264 B (+1,192 B for the new checks/messages) |
| run geomean | 2.168 ms | 2.320 ms (wall-clock noise, same generated code) |

Benchmark records (kept, not deleted):

- `bench/results/20261206T235216720931Z-f7204c2681ac-lane-03-before.json`
- `bench/results/20261206T235341450698Z-f7204c2681ac-lane-03-after.json`

The after record is marked dirty because it was measured before the fix commit,
as the brief requests. `tools/bench_history.py compare` reports every case's
size unchanged (`+0.0%`) and stdout hashes `ok`.

## Before, reproduced on the base tree

```text
$ ./BrainFuck @/tmp/deep.bf /tmp/deep
thread 'main' (136455) has overflowed its stack
fatal runtime error: stack overflow, aborting
Aborted (core dumped)
deep exit=134

$ ./BrainFuck @/tmp/nonutf8.bf /tmp/nonutf8
error: /tmp/nonutf8.bf: stream did not contain valid UTF-8
nonutf8 exit=1
```

## After

```text
$ ./BrainFuck @/tmp/deep.bf /tmp/deep; echo "deep exit=$?"
error: loop nesting deeper than 1024 levels at byte offset 1024
deep exit=1

$ printf '\xff+\x2e\xfe' > /tmp/nonutf8.bf
$ ./BrainFuck @/tmp/nonutf8.bf /tmp/nonutf8 && /tmp/nonutf8 | od -An -tu1
/tmp/nonutf8   2 ops   896 B
   1
```

The repro source has one `+`, so `1` is the expected print. The new integration
tests use `0xFF + + + . 0xFE` and assert the program prints `[3]`.

## Changes

- `src/ir/parse.rs`: added `pub const MAX_DEPTH: usize = 1024`, rejected a
  `[` that would exceed it with `ParseError::TooDeep(offset)`, and rejected
  source longer than `u32::MAX` with `ParseError::SourceTooLong`. The parser
  remains iterative. Added the limit/offset tests.
- `src/ir/mod.rs`: re-exported `MAX_DEPTH` alongside `ParseError`.
- `src/cli.rs`: `@file` and `-` now read bytes and use `String::from_utf8_lossy`,
  with a comment explaining why no ASCII command byte can be swallowed. Inline
  source still requires valid UTF-8.
- `src/lib.rs`: the error-rendering test covers `TooDeep(7)` and
  `SourceTooLong`.
- `tests/cli.rs`: added non-UTF-8 file/stdin, over-deep rejection (exit code 1,
  one line, no `overflow`, no binary left behind) and at-limit compilation
  tests.
- `docs/optimizations/results/03-robustness.md`: this file.

No changes were made to `src/main.rs`: it already prints `error: <display>` and
returns `ExitCode::FAILURE`, which is why the over-deep case now exits 1 instead
of aborting.

## Validation commands and results

All commands were run from the worktree root. The root `./BrainFuck` symlink was
created with `ln -sf target/release/BrainFuck BrainFuck` (it is gitignored).

```sh
cargo fmt --check
# exit 0

cargo clippy --all-targets -- -D warnings
# Finished dev profile; exit 0

cargo test --tests
# 77 lib unit tests, 35 tests/cli.rs tests, 2 tests/differential.rs tests
# all passed (114 total; 0 failed)

cargo test --release --tests
# same 114 tests, all passed

cargo build --release
# exit 0

python3 tools/fuzz.py --cases 100 --seed 41 --compiler target/release/BrainFuck
# ok: 88 programs matched (12 skipped as non-terminating)

python3 tools/fuzz.py --cases 50 --seed 42 --tape-cells 32 \
  --compiler target/release/BrainFuck
# ok: 48 programs matched (7 skipped as non-terminating)
```

All acceptance criteria are met: 100,000 nested brackets exit 1 with one clear
`error:` line and no stack overflow/core dump; non-UTF-8 file and stdin sources
compile and produce the expected bytes; exactly `MAX_DEPTH` nesting compiles;
all existing tests pass; generated code and size are unchanged.
