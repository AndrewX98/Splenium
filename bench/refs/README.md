# Reference compiler comparison

`compare.py` builds two public Brainfuck compilers at pinned commits and runs
the same programs through them and through this compiler:

| reference | what it is |
|-----------|------------|
| [`bf-llvm`](https://github.com/mrjameshamilton/bf-llvm) | a real LLVM IR backend with clear-loop and run-merging optimizations |
| [`esotope-bfc`](https://github.com/lifthrasiir/esotope-bfc) → C → `clang -O3` | the classic "most optimizing" Brainfuck compiler, using LLVM as the C backend |

The point is not to crown a winner. It is to show where this compiler's direct
x86-64 backend is competitive and where a mature optimizing backend wins.

## Quick start

```sh
make bench-refs
# or
python3 bench/refs/compare.py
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

## Example run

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
| programs | `pablojorge/brainfuck` | `153924714ae5e569ec39dcf0c0a5b5ae33600cc6` |
| long.b / hanoi.b | `matslina/bfoptimization` | `8322b6828c727f305577649ce0aa48cd3ac7e57f` |

The script patches `bf-llvm`'s `CMakeLists.txt` in its local clone to link the
aggregate `LLVM` library, because some distributions ship one shared
`libLLVM.so` instead of the component archives. The pinned source commit itself
is unchanged.
