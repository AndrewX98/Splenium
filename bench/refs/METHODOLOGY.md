# Cross-reference benchmark methodology

This document describes how `make bench` (`python3 bench/refs/standouts.py --mode bench --table all`)
produces the reference speed, size, and compile-time numbers. It is a methods document, not a result
record; the numbers live in the run output and the cache under `bench/refs/.work/bench/`.

## 1. Scope and claim wording

The benchmark compares one checkout of this compiler with fixed third-party implementations on a fixed
corpus. A result supports only a relative claim:

> among the pinned implementations and cases tested, on the recorded host, this compiler was fastest on
> case X and smallest by the named size metric.

It never supports "fastest on the internet", "fastest Brainfuck compiler", or a claim about untested
programs, inputs, hosts, or builds. A claim names the metric (median wall time, file size, or code bytes),
the case set, the reference pins, and the host. Timed-out, failed, or output-mismatched rows are not wins.

## 2. Implementations and pins

Versions are commits, not floating releases. Sources are cloned into `bench/refs/.work/src/<name>` and
built binaries are staged under `bench/refs/.work/build/`; neither is committed. `make refs` prints paths.

| engine | role | pin / identity | build and invocation |
|---|---|---|---|
| ours | compiler | current checkout; executable SHA-256 | `cargo build --release`; `target/release/BrainFuck -O1`/`-O2` |
| awib | compiler | `matslina/awib` `f9f43a0092b6c4ba77c6d2d9e21db3b3b37cd706` | `make binary`; `@lang_c` output via `clang -O3 -w` |
| Tritium | interpreter | `rdebath/Brainfuck` `525d346c006ea30dfc847ae3b32ed44d44fa9925` | `make` in `tritium/`; `bfi -b -z` |
| bf-llvm | compiler | `mrjameshamilton/bf-llvm` `a5eac469f3c267c9e18ad42a9c7592f81417a15f` | CMake/clang++ build; `.ll` via `clang -O3 -w` |
| esotope | compiler | `lifthrasiir/esotope-bfc` `94d21e577adf0a546949a707d82eb902a104f527` | cargo release build; C via `clang -O3 -w` |

`ensure_repo` checks out the pin only when `HEAD` differs, preserving mtimes and cache. Our compiler is
keyed by the SHA-256 of the executable used, so a rebuild cannot reuse another binary's numbers.

`bfopt` (`matslina/bfoptimization`) is the corpus/optimizer repository, not a competing compiler: it is the
source of `mandelbrot`, `dbfi`, `factor`, and `awib-0.4`, not an additional table column.

## 3. Corpus and oracles

- **Classic eight:** `hello`, `sierpinski`, `mandelbrot`, `dbfi`, `factor`, `hanoi`, `long`, `loop`.
  `hello` and `loop` are local under `bench/`; the rest come from pinned `pablojorge/brainfuck` and
  `matslina/bfoptimization` checkouts. `awib-0.4` from the same checkout is carried as a large-output case.
- **Local micro/startup:** `hello`, `loop`, and the `startup` row (`bench/empty.bf`); `startup` is the startup-floor measurement.
- **Input-bearing:** `wc`, `cat2`, and `dbf2c`, vendored under `bench/cases/` (MIT, from `pablojorge/brainfuck`), with `.in`/`.out` sidecars; `dbf2c` reads a program and emits ~37 KB of C.
- **Cristofani/Tritium:** `Collatz`, `Counter`, `SelfInt`, `Prime8`, `Life`, `Beer`, `Golden`, `numwarp`, from Tritium's `testing/`.

Stdin is an explicit byte string in `BENCH_CASES`, else a sidecar `.in` file, else empty. A sidecar
`Name.out` is an oracle: our output must hash to it, and each reference's output hash is compared with ours.
A mismatch is marked `!` and excluded from best-cell selection. Without a sidecar, engines are
still compared by output hash; a missing oracle is not a pass.

## 4. Flags and fairness

Both our configurations are measured: `-O1` and `-O2`, from the same source by the same driver. References
use their documented defaults; the harness adds no per-engine PGO, LTO, or target flags beyond each
project's own build. Generated C or LLVM IR from awib, bf-llvm, and esotope is compiled with
`clang -O3 -w` so references are optimized native binaries.

Tritium is an interpreter, not a compiler. It is labelled as such, has no compile row, and its run time
includes decode/dispatch. Its `-b` (8-bit cells) and `-z` (`,` reads 0 at EOF) align semantics with ours;
they are not an optimization advantage. A Tritium win is evidence about interpreter throughput, not
generated-code quality. All engines receive identical input and are judged on identical output bytes.
Timeout caps differ by engine (section 9); that is a reporting boundary, not a scoring adjustment.

## 5. Sampling

The default budget is adaptive, chosen independently for each engine and case from the first timed run:

| first timed run | samples |
|---|---:|
| more than 10 s | 3 |
| 5–10 s | 5 |
| 2–5 s | 10 |
| 2 s or less | 20 |

The first execution is captured and counts as sample 1, so `--repeat 1` costs one run. `--repeat N` uses
exactly N samples (minimum 1) and a distinct cache key. The reported figure is the median of retained
wall-clock samples; raw samples and p10/p90 are retained, with linear-interpolated percentiles. No separate
warmup: sample 1 selects the budget; the empty-program row measures the startup floor.

## 6. Dispersion and ties

Every timed result carries a p10–p90 spread, not just a median. A wide spread means a noisy row; rerun it
pinned or with more samples rather than treating the median as precise. For time comparisons, differences
within 2% are ties, not wins: `|a - b| <= 0.02 * min(|a|, |b|)`; if either value is zero, only exact
equality ties. Tables colour the best cell cyan and the runner-up yellow (or mark them `*` and `+` without
colour); prose must call a sub-2% difference a tie.

## 7. Startup floor

Sub-millisecond cases are dominated by `exec`, dynamic loading, scheduling, and teardown, not generated
code. The harness measures the `startup` row through every engine with the same flags, stdin, and sampling
rules. Readers may subtract an engine's `startup` median to estimate work; the row is calibration and
diagnosis, not a compute result, and the subtraction is not a replacement measurement. The headline summary
excludes the `startup` row; read it as the floor, not a compute win.

## 8. Size fairness

- **File size** (`stat().st_size`): the executable file. It includes headers, runtime support, and
  statically linked code, but not shared libraries loaded at run time. For a dynamically linked reference
  it understates the full runtime footprint; for our freestanding binary it is close to the whole image.
- **Code bytes**: the sum of `p_filesz` for executable `PT_LOAD` program-header segments (execute permission),
  read from the ELF headers. This is file-backed executable material, primarily `.text` and read-only data.
  It excludes `.bss` and, for dynamic references, libc and other shared objects. For our static output it is
  close to the entire load image.

The code metric reduces cross-runtime distortion but is not an instruction count, resident-set measure, or
full account of executed code: shared-library code is deliberately outside it. Claims must name the
metric, and a win on one must not be restated as a win on the other. Rows marked `!` are excluded.

## 9. Timeouts

Each case has an absolute cap (30–300 s). A global `--timeout` can lower it; zero disables it. Once our
time is known, each reference gets `max(5 s, 3 × our measured time)` for that case, bounded by the case
and global caps. Reference compilation has a separate `--compile-timeout` (default 60 s). If our run times
out there is no scaled reference budget, and the row cannot support a claim. A timeout is printed, never
counted as a win, and excluded from best-cell selection; it is not silently dropped.

## 10. Interleaving

Engines are measured round-robin within a case, not one engine's entire budget at a time. A pilot execution
per engine captures output and sets its adaptive budget; later rounds take one timed execution from every
engine that still needs samples, in a fixed order, until all budgets are met. This spreads CPU-frequency,
cache, and thermal drift across engines instead of favouring whichever ran first or last. Compilation
happens before measurement; compile times are reported separately.

## 11. Environment capture

The harness records CPU model, core count, kernel, system/architecture, clang version, CPU-frequency
governor, load average, and Python version. Load average is recorded for diagnosis but excluded from the
stable environment key, because it changes run to run; governor and toolchain are included.

The result-cache identity includes case name, sampling mode (adaptive or `--repeat N`), a schema version, and
the environment key. Reuse additionally requires the stored machine id, our compiler's SHA-256, and content
hashes of the source, references, and `.in`/`.out` sidecars to match, so a number cannot come from another
build, source revision, machine, or sampling mode. `--refresh` re-runs timings but reuses binaries;
`--rebuild` recompiles and re-measures compile time.

## 12. Reproducibility commands

```sh
make bench                                  # official: adaptive, all tables
make bench-quick                            # iteration: one sample
make bench ARGS="--repeat 9 --refresh"      # fixed nine fresh samples
taskset -c 2 nice -n -20 make bench         # pinned core, higher priority
```

The official claim path is `make bench`; `make bench-quick` must not be quoted as a final result.
`--repeat 9` is a sensitivity check, not a different corpus. `--only name1,name2` limits a tuning run;
`--table speed|size|compile` prints one table from the same cached pass. First run needs network;
`make refs` builds and prints reference binaries. `nice -n -20` requires privilege.

## 13. Known limitations

- One host: results are not normalized across machines; a different CPU, kernel, governor, or load invalidates direct comparison.
- Wall-clock only: no instruction or cycle counts, cache counters, or energy.
- Interpreter/compiler mix: Tritium's time is not codegen comparison and has no compile row.
- Sub-millisecond rows are dominated by startup and scheduling; the empty row aids diagnosis but does not remove the noise.
- References link libc and start from a larger runtime; ours is freestanding, so file-size and startup comparisons are not like-for-like. Code bytes exclude shared-library code.
- Our compile time is best-of-up-to-three runs, stopping after a run at or above 2 s; reference compile times are single-shot. They include temporary-file I/O and are outside the adaptive run-time sampling budget.
- The corpus is small and hand-picked, not a random or representative sample.
- EOF/tape-size semantics differ between engines; affected cases are excluded or annotated.
- Timeouts, mismatches, and failed builds are reported but excluded from wins; claims are conditional on completed, matching rows.
- p10–p90 describes within-run dispersion, not statistical significance across hosts or kernels.
