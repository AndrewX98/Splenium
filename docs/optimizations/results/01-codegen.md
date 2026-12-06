# Lane 01 — x86-64 codegen: size and speed

Base commit: `f7204c2` (the lane-01 branch point on top of `6e53c6d`)
Candidate commit: working tree on `lane/01-codegen` (recorded in the branch commit)
Compiler: `target/release/BrainFuck`  Flags: `-O1`
Machine: `3da7a6cd912ec08f` — AMD Ryzen 5 PRO 4650U, rustc 1.99.0-nightly

## Before / after

From `python3 tools/bench_history.py compare` of the two records in
`bench/results/`:

| case | size A→B (B) | Δsize | ops A→B | run A→B (ms) | B/A | check |
|------|-------------:|------:|--------:|-------------:|----:|-------|
| empty | 864→728 | -15.7% | 0→0 | 0.46→0.42 | 0.92x | ok |
| noio | 888→736 | -17.1% | 3→3 | 0.39→0.55 | 1.39x | ok |
| out | 896→824 | -8.0% | 2→2 | 0.41→0.42 | 1.01x | ok |
| in | 912→832 | -8.8% | 2→2 | 0.45→0.42 | 0.94x | ok |
| hello | 1512→1288 | -14.8% | 46→46 | 0.40→0.32 | 0.81x | ok |
| cat | 984→968 | -1.6% | 4→4 | 0.55→0.51 | 0.92x | ok |
| fold | 1040→832 | -20.0% | 17→17 | 4.69→4.61 | 0.98x | ok |
| loop | 1056→840 | -20.5% | 21→21 | 384.90→364.86 | 0.95x | ok |
| move | 920→760 | -17.4% | 6→6 | 42.75→28.59 | 0.67x | ok |
| tictactoe | 26848→17088 | -36.4% | 2769→2769 | — | — | — |
| a134393 | 23488→14864 | -36.7% | 1955→1955 | — | — | — |

Total generated size over 11 common cases: **59,408 → 39,760 B (-33.1%)**.

- `hello` is 14.8% smaller (target: at least 5%).
- `tictactoe` is 36.4% smaller and `a134393` is 36.7% smaller (target: at
  least 25%).
- `loop.bf` (10^8 non-foldable iterations) is 5.2% faster: 384.90 → 364.86 ms.
  `move.bf` is 33% faster (42.75 → 28.59 ms).
- The sub-millisecond cases are dominated by process startup; their run-time
  ratios (including the noisy `noio` 1.39x) are not meaningful.

Host compiler size: `target/release/BrainFuck` = **639,264 B** (was 632,072 B).
No new dependencies or warnings.

## Correctness

- `cargo fmt --check`: pass
- `cargo clippy --all-targets -- -D warnings`: pass
- `cargo test --tests`: 81 lib + 31 CLI + 2 differential, pass
- `cargo test --release --tests`: pass
- `python3 tools/fuzz.py --cases 200 --seed 21 --compiler target/release/BrainFuck`:
  pass, 174 programs matched (26 non-terminating skipped)
- `python3 tools/fuzz.py --cases 100 --seed 22 --tape-cells 32 --compiler target/release/BrainFuck`:
  pass, 89 programs matched (16 non-terminating skipped)
- Traced (`-g`) output is byte-for-byte identical to the base compiler for
  `hello.bf`, `fold.bf`, `loop.bf` and a nested-loop probe: both stdout and the
  full stderr trace compare equal.

## Notes

- A1: the module is walked once for `uses_out`/`uses_in`; the prelude, epilogue
  and `.bss` storage only include the I/O path the program calls. Tracing forces
  the output path on, because the tracer flushes before each snapshot.
- A2: with the default 65,536-cell tape, pointer moves use `addw $d, %bx` and
  multiply-add targets use `movl %ebx, %edx` + `addw $off, %dx`. Smaller tapes
  keep the `leal` + `andl` path.
- A3: untraced builds load `tape` into `%r9` once and address cells as
  `(%rbx,%r9)` / `(%rdx,%r9)`. Traced builds keep `tape(%rbx)` because `%r9` is
  tracer scratch.
- A4: untraced loops are rotated so the test sits at the bottom (`jmp` to the
  test, then `jne` back to the top). Traced loops keep the old test-first order
  the tracer expects.
- A5: removed-mode zeros use `xorl`, buffer/label bases use RIP-relative `leaq`,
  and the EINTR comparison is 32-bit while the return-value sign check stays
  64-bit.

## Exact commands

```sh
python3 tools/bench_history.py record --label lane-01-before

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --tests
cargo test --release --tests
cargo build --release
python3 tools/fuzz.py --cases 200 --seed 21 --compiler target/release/BrainFuck
python3 tools/fuzz.py --cases 100 --seed 22 --tape-cells 32 \
  --compiler target/release/BrainFuck

python3 tools/bench_history.py record --label lane-01-after --allow-dirty
python3 tools/bench_history.py compare \
  bench/results/20261206T235222492745Z-f7204c2681ac-lane-01-before.json \
  bench/results/20261206T235535913881Z-f7204c2681ac-lane-01-after.json
```
