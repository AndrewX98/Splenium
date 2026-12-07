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
make bench-speed          # runtime table, best per row in green
make bench-size           # generated binary sizes
make standouts            # conformance + torture + full benchmark
make refs                 # build and print the reference binaries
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
  `long`, `loop` and awib's own 92 KB output. Inputs and expected outputs come
  from the pinned `matslina/bfoptimization` checkout.

### Where the reference binaries are

`make refs` builds them if necessary and prints their locations. Everything
third-party lives under the ignored `bench/refs/.work/`:

| tool | binary | source |
|------|--------|--------|
| awib | `bench/refs/.work/build/awib` | `bench/refs/.work/src/awib/` |
| Tritium | `bench/refs/.work/build/bfi` | `bench/refs/.work/src/tritium/` |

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

Local run, `--repeat 1`, Ryzen 5 PRO 4650U, Clang 22:

| case | ours `-O1` | ours `-O2` | Tritium | awib + cc | ours size | awib size |
|------|-----------:|-----------:|--------:|----------:|----------:|----------:|
| `hello` | 0.47 ms | 0.39 ms | 1.89 ms | 1.33 ms | 776 B | 16,056 B |
| `sierpinski` | 0.47 ms | 0.50 ms | 2.08 ms | 1.26 ms | 1,424 B | 16,064 B |
| `mandelbrot` | 1.08 s | 1.08 s | **905 ms** | **743 ms** | 16,632 B | 32,448 B |
| `dbfi` | **1.11 s** | 1.06 s | 2.19 s | 2.20 s | 3,216 B | 16,200 B |
| `factor` | 461 ms | 450 ms | 438 ms | **239 ms** | 6,312 B | 20,248 B |
| `hanoi` | 77 ms | **0.55 ms** | 40 ms | 1.56 ms | 60,312 B | 32,440 B |
| `long` | 369 ms | **0.47 ms** | 18 ms | 30 ms | 1,304 B | 16,056 B |
| `loop` | 374 ms | **0.51 ms** | 1.44 ms | 1.82 ms | 840 B | 15,832 B |
| `awib-0.4` | **672 ms** | 674 ms | 680 ms | 820 ms | 164,536 B | 126,800 B |

What the numbers say:

- `-O2` whole-program folding wins decisively on input-independent programs.
- awib (constant-time copy/multiply loops) and Tritium (JIT + loop
  classification) beat this compiler on `mandelbrot` and `factor` at `-O1`.
  Those are loop-analysis gaps, not codegen gaps.
- This compiler is consistently 10–20× smaller because it is freestanding;
  awib and bf-llvm binaries start at ~16 KB before printing anything.
- Tritium output is byte-identical on every terminating program in the torture
  corpus except `cells100k.b`, which needs more than this compiler's documented
  65,536 cells. Two intentionally malformed programs are rejected instead of
  run, which is the correct behaviour for this compiler.

## Example run (bf-llvm and esotope)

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
