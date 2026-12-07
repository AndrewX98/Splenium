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

`examples/tictactoe.bf` and `examples/a134393.bf` are also measured
compile-only by the harness. `examples/lostkingdom.bf` is an interactive text
adventure: it compiles, but it is not part of any batch benchmark.

The cross-reference benchmark (`make bench-speed` / `make bench-size`) uses
larger programs — `mandelbrot`, `dbfi`, `factor`, `hanoi`, `long` and awib's own
92 KB output — fetched from pinned repositories instead of vendored here. See
[`refs/README.md`](refs/README.md).

`tools/bench.py` prints one table. `tools/bench_history.py` builds a version,
runs the harness and stores the result as a JSON record in `bench/results/`, so
the history of "which commit produced which size and speed" lives in Git
without storing binaries. See `bench/results/README.md`.
