# Benchmark corpus

Small, deterministic programs used by `tools/bench.py`. They are deliberately
not part of the test suite: `loop.bf` runs 100 million times and is meant for
timing, not for CI.

| file | shape | purpose |
|------|-------|---------|
| `empty.bf` | no commands | minimum binary size and startup |
| `noio.bf` | `>+<` | pointer/add codegen without I/O helpers |
| `out.bf` | `+.` | output-only path |
| `in.bf` | `+,` | input-only path |
| `hello.bf` | classic hello world | constant-output shape, many loops |
| `cat.bf` | `,[.,]` | throughput of the buffered read/write path |
| `fold.bf` | nested runs plus `[>+<-]` | loop folding at O1 |
| `loop.bf` | four nested even-step loops | ~10^8 iterations, non-foldable, branch/loop layout |
| `move.bf` | pointer movement inside a non-foldable loop | `Move` encoding cost |
| `scan.bf` | long stride-1 scans back and forth over a non-zero run | scan-loop lowering (SIMD and stride blocks) |

`cases/` holds input-bearing programs used by the cross-reference harness:

| file | shape | purpose |
|------|-------|---------|
| `cases/wc.bf` | line/word/byte count | input parsing and a small report |
| `cases/cat2.bf` | read-until-zero echo | read path and EOF handling |
| `cases/dbf2c.bf` | BF→C translator | reads a program and emits ~37 KB of C |

Their inputs and expected outputs are sidecars (`Name.in`, `Name.out`). The three
programs come from `pablojorge/brainfuck` (MIT); `cases/dbf2c.in` is
`examples/tictactoe.bf`.

`examples/tictactoe.bf` and `examples/a134393.bf` are also measured
compile-only by the harness. `examples/lostkingdom.bf` is an interactive text
adventure: it compiles, but it is not part of any batch benchmark.

The cross-reference benchmark (`make bench`) uses larger programs — `mandelbrot`,
`dbfi`, `factor`, `hanoi`, `long`, awib's own 92 KB output, the three `cases/`
programs, and a set of Cristofani/Tritium programs (`Collatz`, `Counter`,
`SelfInt`, `Prime8`, `Life`, `Beer`, `Golden`, `numwarp`) — fetched from pinned
repositories or vendored here. See [`refs/README.md`](refs/README.md).

`tools/bench.py` is the internal corpus runner used by `tools/bench_history.py`
to produce the versioned ledger; it is not a separate make target. The history
of "which commit produced which size and speed" lives in Git without storing
binaries. See `bench/results/README.md`.
