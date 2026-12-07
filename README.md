# BrainFuck

A Brainfuck compiler that emits x86-64 assembly and links it into a native,
freestanding ELF executable. No interpreter, no libc, no dependencies beyond
`as` and `ld`.

```console
$ ./BrainFuck '++++++++[>++++[>++>+++>+++>+<<<<-]>+>+>->>+[<]<-]>>.>---.+++++++..+++.>>.<-.<.+++.------.--------.>>+.>++.' hello
hello   46 ops   1504 B
$ ./hello
Hello World!
```

## Build

```console
$ make            # cargo build --release, then links ./BrainFuck -> target/release/BrainFuck
$ make test       # cargo test --release
```

`target/release/BrainFuck` is the real artifact; `./BrainFuck` is a symlink to it,
so the two can never drift apart. Use whichever is convenient — `./BrainFuck` just
matches the usage below. Building directly with `cargo build --release` is equally
fine; `make` only adds the convenience link.

## Usage

```
BrainFuck <code> <out> [-O0|-O1|-O2] [-g] [-S]

  <code>    Brainfuck source. Quote it for the shell, pass @file.bf to read a
            file, or - to read stdin.
  <out>     Path of the executable to produce.

  -O0               Disable optimization: one instruction per command
  -O1               Enable optimization (default)
  -O2               Optimize harder: a larger whole-program folding budget
  -g, --debug       Build in a tracer: the generated program prints its tape,
                    pointer and current source command to stderr.
                    Implies -O0 unless an explicit -O flag is given.
  --trace-window=N  Show N tape cells per snapshot (default 8; a power of two
                    from 4 to 64, so 4/8/16/32/64)
  --trace-limit=N   Stop tracing after N trace points (default 10000, implies -g)
  --tape-cells=N    Tape size in cells (a power of two up to 65536; default 65536)
  -S, --keep-asm    Also write the generated assembly to <out>.s
  -h, --help        Show help
```

```console
$ ./BrainFuck ',[.,]' cat
$ printf 'hello' | ./cat
hello

$ ./BrainFuck @program.bf program -S   # keep program.s next to the binary
```

## Program semantics

| property      | behaviour                                                        |
|---------------|------------------------------------------------------------------|
| cells         | 8-bit, wrapping (`-` on 0 gives 255)                              |
| tape          | 65,536 cells, circular (moving left from cell 0 lands on 65,535);<br>`--tape-cells=N` selects a smaller power of two |
| `,` at EOF    | stores 0                                                          |
| stdin/stdout  | buffered, 64 KiB at a time, flushed with `write(2)`; output is flushed before the program blocks on input, so interactive programs behave |
| exit status   | 0                                                                 |

The tape wraps instead of running off either end, so a program can corrupt its
own data but never segfault. Note that EOF yielding `0` (rather than `-1`) means
the classic `,+[-.,+]` cat idiom does not terminate; use `,[.,]`.

## Debugging a generated program

`-g` builds a tracer into the executable itself. There is no interpreter and no
second debug build to keep in sync: the compiled binary calls a small
instrumentation routine after every operation and prints its own tape, pointer
and source position to stderr.

```console
$ ./BrainFuck '++[>+++<-]>.' demo -g
demo   11 ops   1744 B
$ ./demo >out.bin 2>trace.txt
$ od -An -tu1 out.bin
   6
$ head -6 trace.txt
00000 |   [1]   0    0    0    0    0    0    0
code  |             ++[>+++<-]>.
                    ^
00000 |   [2]   0    0    0    0    0    0    0
code  |            ++[>+++<-]>.
                    ^
```

Each executed command produces exactly one snapshot, three lines:

| line | shows |
|------|-------|
| `00000 |` | the pointer's absolute cell index, and the eight cells of its page |
| `[1]` | the current cell, boxed (`[255]` fills its slot) |
| `code  |` | a 30-character window of the source |
| `^` | under the command being executed |

The tape row is anchored to an eight-cell **page** of the tape rather than to the
pointer, so the box slides as the pointer moves; when the pointer leaves the page
the row flips to the next one. Cells sit in five-column slots, right-aligned in
three, so `255` still lines up with `0` and the brackets never touch a digit.

* The tape is 65,536 cells; a row shows a window of eight of them. Widen it
  with `--trace-window=16` (88 columns), `32` (168) or `64` (328). The value
  must be a power of two, because the window is found by masking the pointer,
  and a page flip happens whenever the pointer leaves it.
* There is no snapshot before the program starts, so a straight-line program of
  `N` commands prints `N` snapshots — one after each command, `.` included. A
  loop adds one snapshot per test of its condition on top of its body, so a loop
  that runs `m` times prints `m + 1` test snapshots. `-g` builds **unoptimized**
  (like a debug build) so this count matches the source.
* The code pointer comes from the IR, so it survives optimization: a fused run
  like `++++` points at its first `+`, and a folded loop points at its `[`.
* Trace output goes to **stderr**, so the program's stdout stays byte-exact:
  `./prog >out 2>trace` separates them cleanly.
* To trace the *optimized* program instead, pass the level explicitly: `-g -O1`
  gives one snapshot per fused operation (`++++` is one `Add(4)`, `>>` one
  `Move(2)`).
* A tight loop would otherwise emit gigabytes, so tracing stops after
  `--trace-limit=N` snapshots (default 10000) and prints a notice once.
* `-g` costs nothing when unused: without the flag no tracer code is emitted at
  all, and the binary is byte-for-byte what it was before.

## Performance and size

`make bench-corpus` builds the release compiler if needed, then compiles and
runs the corpus in `bench/`, reporting compile time, generated size, run time
and an output hash per case.

`make bench` is the cross-reference benchmark: one run prints speed, generated
size and compile time for this compiler and awib, Tritium, bf-llvm and
esotope. Results are cached for the same compiler binary and machine, so a
second run is instant; `make bench REPEAT=1` takes a quick sample. The full history and per-case numbers live in
[BENCHMARKS.md](BENCHMARKS.md); this is the summary for the merged tree (lanes
01–03 plus the size-focused build profile):

| measurement | baseline `6e53c6d` | merged `54b703d` |
|-------------|--------------------:|-----------------:|
| generated size, 11 cases | 59,408 B | 39,760 B (-33.1%) |
| `hello` | 1,512 B | 1,288 B |
| `tictactoe` | 26,848 B | 17,088 B (-36.4%) |
| `a134393` | 23,488 B | 14,864 B (-36.7%) |
| `loop.bf` wall time | 383.66 ms | 365.75 ms |
| host compiler | 632,072 B | 432,200 B (-31.6%) |

`loop.bf` runs 10^8 non-foldable iterations. That makes it useful for timing and
far too slow and noisy for CI, so it is run by hand rather than by the test
suite.

For a full inventory of every optimization in this compiler, the techniques used
by the reference tools, and a prioritized plan for closing the remaining gaps,
see [docs/OPTIMIZATIONS.md](docs/OPTIMIZATIONS.md).

Measurements are versioned with the code. `make bench-record` builds the current
tree and writes one small JSON record under `bench/results/`; `make bench-list`
shows every recorded version; `make bench-report` regenerates `BENCHMARKS.md`
from those records. Git names the version, the JSON stores the measurement, and
compiler binaries are rebuilt from the commit and never committed. Wall-clock
times are only comparable within one `machine_id`, because the record hashes the
host, Rust toolchain and binutils versions.

## Layout

```text
src/
  main.rs          thin binary: cli::parse -> pipeline::compile -> summary line
  lib.rs           crate root, the shared Error type, re-exports
  config.rs        Semantics (tape, buffers, EOF) and OptLevel, one source of truth
  cli.rs           argument parsing, usage text, loading source from -/@file/inline
  pipeline.rs      Request -> IR -> back end -> toolchain -> executable
  toolchain.rs     writes the emitted form, runs as/ld, cleans up temp files

  ir/
    mod.rs         the Op enum, ir::build, ir::count
    parse.rs       source text -> bracket-matched raw tree
    lower.rs       raw tree -> IR: run fusion and loop folding
    opt.rs         Pass trait, PassManager, the peephole pass

  backend/
    mod.rs         Backend trait, Emitted, Toolchain description
    trace.rs       the -g tracer runtime, emitted into the program
    x86_64.rs      the x86-64 emitter and its as/ld invocation

  interp.rs        reference interpreter, used as a test oracle

tests/
  common/mod.rs    shared helpers: scratch dirs, compile-and-run wrapper, timeouts
  cli.rs           end-to-end: compile a program, run it, compare exact bytes
  conformance.rs   fixed semantic suite: -O0/-O1/-O2 must agree byte for byte
  differential.rs  compile random programs, compare against the reference interpreter

tools/
  fuzz.py          longer differential runs against a Python reference interpreter
```

## Extending

The stages are separated so each of these is a local change:

| goal | where |
|------|-------|
| a new optimization | implement `ir::Pass`, add it to `ir::passes` |
| a new optimization level | add an `OptLevel` variant and the passes it selects |
| a new target (C, aarch64, raw ELF) | implement `backend::Backend`, select it in `pipeline::compile` |
| different tape or buffer sizes | `--tape-cells`, or build a non-default `config::Semantics`; nothing else hard-codes a size |
| a different debug view | edit the runtime in `backend/trace.rs`; the compiler only emits `call trace` |
| a new test oracle | `interp::run` is public and shares no code with the front end |

## How it works

```
source ──▶ parse ──▶ raw tree ──▶ lower ──▶ IR ──▶ passes ──▶ IR ──▶ asm ──▶ as ──▶ ld ──▶ ELF
```

With `-O0`, `lower` emits one operation per command and no passes run, which
makes the generated assembly readable side by side with the source. `-O1`
(the default) runs everything described below.

The optimizer lives in `src/ir/lower.rs` (fusion and loop folding) and
`src/ir/opt.rs` (IR-to-IR passes), and folds the source into a small IR:

| optimisation           | before                | after                                    |
|------------------------|-----------------------|------------------------------------------|
| run fusion             | `+++++`               | `Add(5)`                                 |
| pointer run fusion     | `>>><`                | `Move(2)`                                |
| clearing loops         | `[-]`, `[+]`, `[---]` | `Clear`                                  |
| multiply-add loops     | `[->++>+++<<]`        | `MulAdd([(1, 2), (2, 3)])`               |
| dead cell writes       | `++[-]++++`           | `Set(4)`                                 |

The multiply-add fold is general: any loop whose body only touches the tape and
returns the pointer to where it started is collapsed into a straight-line
sequence, provided the control cell's net step is odd (otherwise the loop may
not terminate at all). The step size is turned into a multiplication factor, so
`[+++>+<]` becomes "add 85 × the cell to its neighbour, then clear the cell".

Everything else is emitted as a real loop with a single comparison at the top.

`src/backend/x86_64.rs` then emits position-dependent (non-PIE) AT&T assembly
using these registers:

| register | meaning                                |
|----------|----------------------------------------|
| `rbx`    | offset of the current cell in the tape  |
| `r13`    | next free byte of the output buffer     |
| `r10`    | end of the output buffer                |
| `r14`    | next unread byte of the input buffer    |
| `r15`    | end of buffered input                   |

Only `syscall` is used to touch the outside world, so the resulting executable is
a small static binary with no dynamic loader: 880 B for `+++.`, 1.5 KiB for hello
world. `,` and `.` are buffered, which keeps I/O-heavy programs in the hundreds of
MB/s range instead of one syscall per byte. Buffered output is flushed before the
program blocks on stdin, so a program that prints a prompt or a game board shows
it immediately instead of looking dead until it exits.

The linker runs with `-s --nmagic`. Stripping drops the symbol and string tables,
and `--nmagic` stops the linker from page-aligning segments, which would otherwise
pad the file with ~8 KiB of zeroes (headers, code and notes each want a 4 KiB
aligned file offset). Neither flag changes a single instruction, so the smaller
binary runs exactly as fast. Two consequences worth knowing:

* text and data end up in one `RWX` segment instead of separate `R-X` / `RW` ones;
* the binary has no symbol table, so `objdump -d` shows addresses rather than
  names. Keep the assembly with `-S` if you want the readable listing.

For `+++.` the generated assembly is:

```asm
_start:
	xorl	%ebx, %ebx		# tape offset of the current cell
	movq	$out_buf, %r13		# next free output byte
	leaq	out_buf_end(%rip), %r10
	movq	$in_buf, %r14		# next unread input byte
	movq	$in_buf, %r15		# nothing buffered yet
	addb	$3, tape(%rbx)
	movb	tape(%rbx), %al
	movb	%al, (%r13)
	incq	%r13
	cmpq	%r10, %r13
	jne	.Lprogram_0
	call	flush_out
.Lprogram_0:
	call	flush_out
	movl	$60, %eax		# exit(0)
	xorl	%edi, %edi
	syscall
```

## Tests

How the suite is put together, from cheapest to most convincing:

1. **Unit tests** live next to the stage they cover (`src/ir/*`, `src/backend/*`,
   `src/cli.rs`, `src/config.rs`, `src/interp.rs`) in `#[cfg(test)]` modules.
   `cargo test` compiles the crate a second time with `--test` (plus `cfg(test)`),
   so they exercise private functions directly and need no toolchain.
2. **End-to-end tests** in `tests/cli.rs` are separate crates. Cargo builds the
   real binary first and hands each test its path via
   `env!("CARGO_BIN_EXE_BrainFuck")`, so the tests drive the same executable you
   run: compile source → run the ELF → compare raw stdout bytes. They also check
   that `-O0` and `-O1` produce identical output, and pin the shape of the `-g`
   trace: the pointer track, the current-cell values and the arrow column.
3. **Differential tests** in `tests/differential.rs` use the reference
   interpreter in `src/interp.rs`, generate deterministic pseudo-random programs
   with a fixed seed, and require byte-identical behaviour. This catches
   optimizer bugs that hand-written expectations would miss. The oracle is part
   of the library but shares no code with the parser, lowering or back end, so
   the two sides are genuinely independent implementations of the same
   documented semantics.
4. **Conformance tests** in `tests/conformance.rs` are the fixed semantic
   suite. Each case has an output derived by hand from the contract in
   [Program semantics](#program-semantics), is also replayed through the
   reference interpreter, and is compiled at `-O0`, `-O1` and `-O2`; all three
   binaries must produce the same bytes. It covers wrapping arithmetic, nested
   loops, EOF = 0, comments, tape wraparound (including a 16-cell tape) and
   bulk output. Run just this suite with `make conformance`.
5. **External cross-checks** with `make standouts` build
   [awib](https://github.com/matslina/awib) and
   [Tritium](https://github.com/rdebath/Brainfuck) at pinned commits, replay the
   conformance cases through both, and run the local corpus against them.
   `make torture` goes further: it runs Daniel Cristofani's test programs from
   Tritium's `testing/` directory and requires byte-identical output. Third-party
   sources live in the ignored `bench/refs/.work/`; see
   [bench/refs/README.md](bench/refs/README.md).
6. **Longer fuzzing** with `python3 tools/fuzz.py --cases 500 --seed 7` uses a
   second, independent interpreter and larger corpora.

`make test` runs 1–4; the compiled programs get a watchdog in `tests/common`
because a non-terminating Brainfuck program is legitimate, not a failure. CI
runs formatting, clippy, the test suite and a fuzz smoke test (including a
small-tape run that exercises wrapped loop bodies) on every push.

### What that does and does not prove

It gives good confidence that the front end and code generator agree with the
documented semantics on terminating programs, including the folded-loop
arithmetic, tape wraparound, byte wrapping, and buffered I/O across buffer
boundaries. It is *not* a proof:

* the reference interpreters in the tests encode the same semantics as the
  compiler (8-bit cells, circular 65,536-cell tape, EOF = 0), so a mistaken
  *choice* would pass on both sides — only a divergence would be caught;
* non-terminating programs, huge tapes and pathological nesting are either
  skipped or untested;
* only x86-64 Linux is exercised, and the generated code is not run under a
  checker beyond the kernel (no sanitizers, no emulator cross-check);
* the driver's failure paths are covered by a handful of cases, not exhaustively.

## Limitations

* x86-64 Linux only (system calls, `as`/`ld`).
* `as` and `ld` must be on `PATH`; install binutils.
