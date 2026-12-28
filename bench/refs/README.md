# Reference compiler comparison

`compare.py` builds two public Brainfuck compilers at pinned commits and runs
the same programs through them and through this compiler:

| reference | what it is |
|-----------|------------|
| [`bf-llvm`](https://github.com/mrjameshamilton/bf-llvm) | a real LLVM IR backend with clear-loop and run-merging optimizations |
| [`esotope-bfc`](https://github.com/lifthrasiir/esotope-bfc) → C → `clang -O3` | the classic "most optimizing" Brainfuck compiler, using LLVM as the C backend |
| [`awib`](https://github.com/matslina/awib) | an optimizing compiler written *in* Brainfuck; this harness uses its `lang_c` backend |
| [`Tritium`](https://github.com/rdebath/Brainfuck) | the JIT interpreter often cited as the fastest way to run Brainfuck |

The point is not to crown a winner. It is to show where this compiler's direct
x86-64 backend is competitive and where a mature optimizing backend wins.

## Quick start

```sh
make bench-refs
# or
python3 bench/refs/compare.py

# awib + Tritium (network on first run)
make bench                # all three tables
make bench-speed          # speed only
make bench-size           # size only
make bench-compile        # compile time only
make standouts            # conformance + torture + all benchmark tables
make refs                 # build and print all reference binaries
```

First run needs network access to clone the pinned repositories and builds
`bf-llvm` once under `bench/refs/.work/`. Later runs reuse the builds.

Prerequisites: `cargo`, `clang`, `llvm-config` (LLVM development package),
`cmake`, `ninja`, `git`, Python 3. If `bf-llvm` does not build against your LLVM
packaging, pass an existing binary with `--bf-llvm PATH`, or skip it with
`--no-bf-llvm`.

Useful flags:

```sh
python3 bench/refs/compare.py --quick                 # one repetition
python3 bench/refs/compare.py --only mandelbrot,long
python3 bench/refs/compare.py --repeat 5 --timeout 300
python3 bench/refs/compare.py --json /tmp/refs.json --markdown /tmp/refs.md
python3 bench/refs/compare.py --strict                # fail on reference errors too
```

`--strict` matters only for references: by default a crashing reference is
recorded as `exit -11` and the script still exits 0 as long as our compiler
works and outputs match. `--strict` makes reference failures fail the run.

## Cases

| case | source | input | measures |
|------|--------|-------|----------|
| `mandelbrot` | pablojorge/brainfuck | none | compute-heavy real program |
| `sierpinski` | pablojorge/brainfuck | none | small compute |
| `long` | matslina/bfoptimization | none | input-independent; LLVM can fold the whole program |
| `cat` | pablojorge/brainfuck | 1 MiB nonzero + NUL | buffered I/O vs libc `getchar`/`putchar` |
| `loop` | this repository (`bench/loop.bf`) | none | 10^8 non-foldable iterations; no stdout, so correctness is unobservable |

Programs and reference compilers are fetched at pinned commits; no third-party
code is committed. `bench/refs/.work/` is ignored.

## Conformance and torture

`standouts.py` is a second harness for the two references that are most useful
for checking *correctness* rather than just speed:

```sh
make standouts                # conformance + torture + benchmark
python3 bench/refs/standouts.py --mode conformance
python3 bench/refs/standouts.py --mode torture --timeout 10
python3 bench/refs/standouts.py --mode bench --repeat 3
```

- `conformance` replays the fixed cases from `tests/conformance.rs` through this
  compiler at `-O0`/`-O1`, through Tritium (`-b -z`: 8-bit cells, `,` = 0 at
  EOF) and through awib → C → `cc -O2`. All four must agree byte for byte.
- `torture` runs Daniel Cristofani's programs from Tritium's `testing/`
  directory. Tritium produces the reference output; malformed programs
  (unbalanced brackets) are expected to be rejected by this compiler.
- `bench` runs `hello`, `sierpinski`, `mandelbrot`, `dbfi`, `factor`, `hanoi`,
  `long`, `loop` and awib's own 92 KB output against awib, Tritium, bf-llvm and
  esotope → C. Inputs and expected outputs come from the pinned
  `matslina/bfoptimization` checkout. Pass `--no-bf-llvm` or `--no-esotope`
  to skip a reference.

### Where the reference binaries are

`make refs` builds them if necessary and prints their locations. Everything
third-party lives under the ignored `bench/refs/.work/`:

| tool | binary | source |
|------|--------|--------|
| awib | `bench/refs/.work/build/awib` | `bench/refs/.work/src/awib/` |
| Tritium | `bench/refs/.work/build/bfi` | `bench/refs/.work/src/tritium/` |
| bf-llvm | `bench/refs/.work/build/bf-llvm/bf` | `bench/refs/.work/src/bf-llvm/` |
| esotope | `bench/refs/.work/src/esotope/target/release/esotope-bfc` | `bench/refs/.work/src/esotope/` |

Use them directly:

```sh
# Tritium: 8-bit cells, `,` = 0 at EOF
./bench/refs/.work/build/bfi -b -z program.bf < input > output

# awib: target C, then compile it
(printf '@lang_c\n'; cat program.bf) | ./bench/refs/.work/build/awib > program.c
cc -O2 program.c -o program
```

Neither is committed; `make refs` is the supported way to obtain them.

### Example results

Local run, `--repeat 1`, Ryzen 5 PRO 4650U, Clang 22 / LLVM 22. Wall times
move with the host; use the targets for a fresh comparison.

The tables below are the last recorded 9-case run. The harness now also measures
`Collatz`, `Counter`, `SelfInt`, `Prime8`, `Life`, `Beer`, `Golden` and
`numwarp`, so the next full run adds those rows and re-measures under the new
adaptive sampling mode.

One measurement pass fills all tables; `bench-speed`, `bench-size` and
`bench-compile` choose the main table, and the speed/size targets also print
their dispersion or code-size companion and a summary. Results are cached per
compiler binary, source and machine, so switching targets does not recompile or
re-run anything. `--rebuild` ignores both the compiled artifacts and the result
cache; `--reference-timeout` (default 5 s) caps a reference run, and
`--compile-timeout` (default 60 s) caps a reference build.

The speed table reports the median; a separate dispersion table shows the
p10–p90 spread, and values within 2% are marked as ties. A `startup` row
measures the empty program per engine, so sub-millisecond rows can be read as
code time rather than ELF load. The size section reports both file size and
executable `PT_LOAD` bytes (code+rodata, excluding libc for dynamically linked
references). Each section ends with a geomean summary against the best
reference.

**Speed:**

| case | ours `-O1` | ours `-O2` | Tritium | awib + cc | bf-llvm | esotope + cc |
|------|-----------:|-----------:|--------:|----------:|--------:|-------------:|
| `hello` | 0.55 ms | **0.37 ms** | 2.29 ms | 1.12 ms | 1.15 ms | 1.33 ms |
| `sierpinski` | **0.37 ms** | 0.38 ms | 2.51 ms | 1.25 ms | 1.37 ms | 1.12 ms |
| `mandelbrot` | 851 ms | **0.52 ms** | 901 ms | 735 ms | 1.23 s | exit -11 |
| `dbfi` | **1.07 s** | 1.08 s | 2.08 s | 2.11 s | 2.26 s | exit -11 |
| `factor` | 211 ms | **211 ms** | 417 ms | 240 ms | 340 ms | exit -11 |
| `hanoi` | 0.55 ms | **0.45 ms** | 35.5 ms | 1.87 ms | 1.44 ms ! | error |
| `long` | 363 ms | **0.58 ms** | 18.1 ms | 30.7 ms | 32.0 ms | 739 ms |
| `loop` | **0.46 ms** | 0.57 ms | 2.17 ms | 1.96 ms | 1.32 ms | 1.76 ms |
| `awib-0.4` | **653 ms** | 655 ms | 678 ms | 813 ms | exit -11 | error |

**Size:**

| case | ours `-O1` | ours `-O2` | awib + cc | bf-llvm | esotope + cc |
|------|-----------:|-----------:|----------:|--------:|-------------:|
| `hello` | **242 B** | **242 B** | 16,056 B | 16,016 B | 16,040 B |
| `sierpinski` | **804 B** | **804 B** | 16,064 B | 16,016 B | 16,088 B |
| `mandelbrot` | 15,251 B | **6,469 B** | 32,448 B | 32,400 B | 15,872 B ! |
| `dbfi` | **3,627 B** | **3,627 B** | 16,200 B | 16,120 B | 16,152 B ! |
| `factor` | **7,430 B** | **7,430 B** | 20,248 B | 20,168 B | 16,240 B ! |
| `hanoi` | **19,319 B** | **19,319 B** | 32,440 B | 61,072 B ! | — |
| `long` | 769 B | **230 B** | 16,056 B | 16,016 B | 16,096 B |
| `loop` | **185 B** | **185 B** | 15,832 B | 15,776 B | 15,800 B |
| `awib-0.4` | **88,584 B** | **88,584 B** | 126,800 B | 147,192 B ! | — |

`!` marks a reference whose output differs from ours, or whose binary is not a
valid comparison. `bf-llvm` is nondeterministic on `hanoi` (it writes past its
30,000-cell tape), and esotope → Clang segfaults on `mandelbrot`, `dbfi`,
`factor` and `awib-0.4`.

**Compile time:**

| case | ours `-O1` | ours `-O2` | awib + cc | bf-llvm | esotope + cc |
|------|-----------:|-----------:|----------:|--------:|-------------:|
| `hello` | **9.88 ms** | 10.46 ms | 107 ms | 134 ms | 94 ms |
| `sierpinski` | 12.32 ms | **9.99 ms** | 118 ms | 134 ms | 129 ms |
| `mandelbrot` | **53.3 ms** | 9.06 s | 1.33 s | 1.57 s | 219 ms |
| `dbfi` | 14.10 ms | **13.31 ms** | 150 ms | 175 ms | 107 ms |
| `factor` | 17.52 ms | **17.13 ms** | 405 ms | 352 ms | 129 ms |
| `hanoi` | 79.4 ms | **72.9 ms** | 4.39 s | 8.70 s | 277 ms |
| `long` | **57.8 ms** | 4.75 s | 103 ms | 111 ms | 169 ms |
| `loop` | **10.79 ms** | 11.57 ms | 102 ms | 122 ms | 123 ms |
| `awib-0.4` | **56.7 ms** | 65.6 ms | 33.5 s | 25.8 s | — |

`Tritium` is an interpreter, so it has no compile row. `ours -O2` pays for the
whole-program fold budget (`mandelbrot` ~9.1 s, `long` ~4.8 s) to produce its
smallest constant binaries; `-O1` is the fast default. Run
`python3 bench/refs/standouts.py --mode bench --table all --rebuild` once to
measure every entry again; afterwards the numbers are cached with the artifacts.

### Sampling and progress

The official run is adaptive: the first timed execution decides the sample
budget for that measurement.

| first run | samples |
|---|---:|
| over 10 s | 3 |
| 5–10 s | 5 |
| 2–5 s | 10 |
| under 2 s | 20 |

Progress goes to stderr as a bar with the overall percentage, elapsed time and
an ETA, for example:

```text
[========            ]  42% standouts: mandelbrot: ours -O1: running  (elapsed 12s, ETA 17s)
```

```sh
make bench                              # official adaptive sampling
make bench ARGS="--repeat 9 --refresh"  # fixed 9 fresh samples
make bench-quick                        # one sample per measurement
```

- `--repeat N` uses a fixed sample count and changes the result-cache key.
- Omitting `--repeat` uses the adaptive budget, which has its own cache key.
- `ARGS="--refresh"` re-runs the programs but reuses compiled binaries.
  `ARGS="--rebuild"` recompiles everything as well (needed to re-measure compile time).
- `ARGS="--only loop,move"` limits a run to named cases while tuning.
- The first line of output is the host/toolchain environment, also written to
  `.work/bench/environment.json`: CPU, cores, kernel, clang, governor and load.
- Our compile time is the best of up to three runs; a compile already at or
  above 2 s is kept single-shot so a deep `-O2` fold does not dominate the run.
- The cache key includes the compiler SHA-256, source content, machine,
  sampling mode and environment key, so a number can never come from another
  build or a changed toolchain.

For lower variance, pin the benchmark to one core and raise its priority:

```sh
taskset -c 2 nice -n -20 make bench
```

On a laptop, use the performance governor and AC power:

```sh
sudo cpupower frequency-set -g performance
```

Sub-millisecond cases (`hello`, `sierpinski`) are dominated by process startup
and scheduling. For those, measure the generated binary directly with
[`hyperfine`](https://github.com/sharkdp/hyperfine), which does its own warmup
and outlier handling:

```sh
hyperfine --warmup 5 --min-runs 30 ./hello
```

Compile times are wall-clock and include writing temporary files. `--rebuild`
measures them; running the compile twice and taking the second number avoids a
cold page cache.

What the numbers say:

- `-O2` whole-program folding wins decisively on input-independent programs.
- awib's loop analysis is now the only remaining `-O1` speed loss:
  `mandelbrot` is 851 ms vs awib's 735 ms. `factor`, `dbfi` and `awib-0.4`
  all beat every reference. The remaining gap is front-end/IPC bound, not
  instruction count: we execute fewer instructions than awib but at lower IPC.
- esotope produces a smaller `mandelbrot` binary than our `-O1`, but it crashes
  there; its C backend is not a usable baseline for that program. Our `-O2`
  binary is smaller still.
- This compiler is now the smallest on every benchmark, usually by 2–60×. It is
  freestanding, while most compiled alternatives start at ~16 KB before printing
  anything.
- Tritium output is byte-identical on every terminating program in the torture
  corpus except `cells100k.b`, which needs more than this compiler's documented
  65,536 cells. Two intentionally malformed programs are rejected instead of
  run, which is the correct behaviour for this compiler.

## Example run (`compare.py` only)

The table below is a historical sample from before the current optimization
campaign; use `compare.py` for fresh numbers. The three tables above are the
current `standouts.py` benchmark.

One local run (`--repeat 3`, Ryzen 5 PRO 4650U, Linux, Clang 22 / LLVM 22).
Numbers move with the host; use the script for a fresh comparison.

| case | ours | bf-llvm | esotope + Clang | output |
|------|-----:|---------:|----------------:|--------|
| `mandelbrot` | 1.03 s / 17,032 B | 1.24 s / 32,400 B | exit -11 / — | reference failed |
| `sierpinski` | 359.5 µs / 1,440 B | 922.9 µs / 16,016 B | 1.15 ms / 16,088 B | ok |
| `long` | 378.95 ms / 1,320 B | **32.36 ms** / 16,016 B | 746.71 ms / 16,096 B | ok |
| `cat` (1 MiB) | **3.41 ms** / 936 B | 13.35 ms / 16,016 B | 455.02 ms / 16,208 B | ok |
| `loop` (10^8) | 366.85 ms / 840 B | **1.11 ms** / 15,776 B | **1.15 ms** / 15,800 B | n/a |

## How to read it

- **LLVM wins on input-independent programs.** `long` and `loop` are
  deterministic and have no input. LLVM evaluates them at compile time; the
  bf-llvm binary has no loop left. This is whole-program folding, not a general
  loop-codegen advantage.
- **This compiler wins on realistic compute, size, startup and I/O.**
  `mandelbrot` is ~17% faster here and half the size; `sierpinski` and `cat` are
  faster; every generated binary is much smaller because it is freestanding.
- **The classic optimizer is not a clean winner.** The current `esotope-bfc`
  port produces C that crashes on `mandelbrot` and is slower than this compiler
  on `long`.
- **Esotope's `cat` is slow because it emits libc `getchar`/`putchar` per byte.**
  This compiler uses 64 KiB buffered `read`/`write` syscalls.

## Semantics caveats

- This compiler uses `,` = **0** at EOF. bf-llvm and esotope use libc
  `getchar()`, which returns **-1** at EOF. Programs whose termination depends on
  EOF (`rot13`, `hanoi`, `primes`, ...) are not comparable and are excluded.
- `bf-llvm` uses a **30,000-cell** tape; this compiler defaults to **65,536**.
  All selected programs fit in both.
- Reference binaries link libc and start from a larger runtime. Size comparisons
  are still useful, but they compare a freestanding executable with a dynamic
  one.
- The corpus is small and the timings are wall-clock medians. Treat the table as
  a sanity check, not a formal benchmark suite.

## Pinned references

| name | repository | commit |
|------|------------|--------|
| bf-llvm | `mrjameshamilton/bf-llvm` | `a5eac469f3c267c9e18ad42a9c7592f81417a15f` |
| esotope-bfc | `lifthrasiir/esotope-bfc` | `94d21e577adf0a546949a707d82eb902a104f527` |
| awib | `matslina/awib` | `f9f43a0092b6c4ba77c6d2d9e21db3b3b37cd706` |
| Tritium | `rdebath/Brainfuck` | `525d346c006ea30dfc847ae3b32ed44d44fa9925` |
| programs | `pablojorge/brainfuck` | `153924714ae5e569ec39dcf0c0a5b5ae33600cc6` |
| long.b / hanoi.b / dbfi.b / factor.b | `matslina/bfoptimization` | `8322b6828c727f305577649ce0aa48cd3ac7e57f` |

The script patches `bf-llvm`'s `CMakeLists.txt` in its local clone to link the
aggregate `LLVM` library, because some distributions ship one shared
`libLLVM.so` instead of the component archives. The pinned source commit itself
is unchanged.
