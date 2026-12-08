# Brainfuck optimization catalog and roadmap

A complete inventory of every optimization currently in this compiler, every
optimization used by the pinned reference compilers, and a prioritized plan to
make this compiler decisively faster than all of them.

- Repository: `/home/andrew/Files/Code/BrainFuck`
- Compiler state: `d4bf0ef` (whole-nest table summaries, shared I/O helpers, aligned tight loops, size-gated scans, deferred pointer folding, constant-trip folding, deep `-O2` fold, ELF trim, aliased tape)
- References: `bench/refs/.work/src/{bf-llvm,esotope,bfopt}`, pinned in
  [`bench/refs/README.md`](../bench/refs/README.md)
- Measured on: AMD Ryzen 5 PRO 4650U, Linux, Clang/LLVM 22

> **Numbers are host-specific.** Wall-clock comparisons are only valid within
> one machine. Reproduce with `python3 bench/refs/compare.py`.

---

## 1. Executive summary

### What this compiler already does well

- Parses iteratively with a nesting cap and accepts non-UTF-8 source.
- Fuses straight-line runs per cell, including wrapped offsets and full-lap
  revisits.
- Folds `[-]`, `[+]`, `[->+<]`, `[->++>+++<<]` and nested `[[-]]` into
  `Clear`/`MulAdd` using a modular inverse.
- Runs a local peephole: dead-tail elimination, `Set`/`Add`/`Clear` rewriting,
  `MulAdd` target merging.
- Emits compact x86-64: `%r9` tape base, 3-byte cell addressing, 16-bit pointer
  updates on the full tape, rotated loops, `imm8` encodings.
- Uses a freestanding direct-syscall runtime with 64 KiB read/write buffers,
  EINTR and partial-write handling.
- Links with `ld -s --nmagic` for very small binaries and ships a unique `-g`
  instruction tracer.
- Uses a size-focused release profile for the host compiler.

Result: generated binaries are **185 B–88.6 KB** and are the smallest on every
benchmark; the compiler beats every reference on speed except `mandelbrot` at
`-O1` (851 ms vs awib's 735 ms), and `-O2` folds `mandelbrot` to 0.5 ms.

### Gaps the roadmap was written against

> **Status (`d4bf0ef`):** the `loop`/`long` classes below are closed by the
> `-O2` fold, `factor` now wins at 211 ms, `awib-0.4` is 30% smaller than
> awib, and every binary is the smallest in its row. The one remaining speed
> loss is `mandelbrot` at `-O1` (851 ms vs awib's 735 ms), which is front-end
> and IPC bound rather than instruction-count bound.

The reference comparison that drove this roadmap surfaced two *different*
losses, and they needed different fixes:

| program | mechanism of the reference win | evidence |
|---|---|---|
| `loop.bf` | **whole-program dead-code elimination** | `bf-llvm`'s `.ll` is `define i32 @main() { ret i32 0 }`; the computation is unobservable, so LLVM deletes it |
| `long.b` | **SSA scalarization + loop strength reduction** | `bf-llvm`'s `.ll` still has four nested loop nests (`Loop`, `Loop8`, `Loop21`, `Loop27`, …); it is *not* fully constant-folded |

This corrects an earlier assumption: `long` is not a whole-program-folding win.
LLVM's SROA turns the `alloca [30000 x i8]` cells into SSA scalars, then loop
optimizations and strength reduction make the nested arithmetic cheap. `loop`
*is* a folding/DCE win, but only because the result is silently discarded.

That distinction determines the roadmap:

1. **`OutConst` + bounded partial evaluation** closes the `loop` class and
   constant prefixes.
2. **Static-offset scalarization + hot-cell register allocation** closes the
   `long` class and speeds `mandelbrot` further.
3. **Bottom-up/GCD/affine loop folding and scan loops** shrink both, without
   needing whole-program simulation.

### Expected outcome of the roadmap

| class | now | after phases 1–3 | mechanism |
|---|---:|---:|---|
| `loop.bf` (no output) | 367 ms | ~0.2 ms | dead-computation elimination |
| `long.b` | 379 ms | ~5–40 ms | scalarization + register cells + bottom-up folding |
| `fold.bf` | 4.5 ms | ~0.2 ms | partial evaluation |
| `mandelbrot` | 1.03 s | ~0.6–0.8 s | register cells, offset IR, scans |
| `cat` 1 MiB | 3.4 ms | 3.0–3.4 ms | already I/O-bound |
| binaries | 936 B–17 KB | mostly smaller | `OutConst`, tape compaction |

Those are engineering targets, not guarantees; each phase below has an
acceptance test.

---

## 2. This compiler: complete optimization inventory

Pipeline: `source → parse → lower → passes → x86-64 asm → as → ld`
(`src/lib.rs:9-17`, `src/pipeline.rs:36-60`). `-O0`, `-O1` and `-O2` exist
(`src/config.rs:57-77`). `-O1` and `-O2` run lowering fusion, a `Peephole`
pass, `ConstTrip` (constant-trip loop folding) and another `Peephole`; the
whole-program `Fold` pass runs last. `-O2` gives it a much larger budget
(`src/ir/opt.rs:50-55`).

Recent dominance work:

| change | where | effect |
|---|---|---|
| `ConstTrip` constant-trip loop folding | `src/ir/opt.rs` | folds loops with a statically known entry value and trip count; hanoi `-O1` 77 ms → 0.5 ms, loop 371 ms → 0.5 ms |
| flat-instruction fold simulator | `src/ir/fold.rs` | ~35% faster `-O2` proofs; mandelbrot proof completes |
| deep `-O2` fold | `src/ir/fold.rs` | mandelbrot `-O2` folds to a 6.5 KB constant binary, 1.03 s → 0.4 ms |
| ELF size trim | `src/backend/x86_64.rs`, `src/toolchain.rs` | removes the x86 used-note and section headers: −248 B everywhere, −534 B on tiny binaries |
| 4-way aliased tape + displaced `MulAdd` | `src/backend/x86_64.rs` | factor/mandelbrot ~5% faster, 3–7% smaller; gated by `MulAdd` target count so small programs keep the old path |
| size-gated scan inlining | `src/backend/x86_64.rs` | above 64 `Scan` sites or 4,096 IR ops, scans use the compact scalar loop instead of the inlined SSE/block paths; `awib-0.4` 154,041 → 143,780 B, `dbfi` keeps the fast path |
| deferred pointer folding | `src/backend/x86_64.rs` | on untraced full-tape aliased builds with ≤4,096 IR ops, intra-region `Move`s become disp8 cell displacements and flush once per loop or scan; `factor` 5,749 → 4,959 B and ~4% faster, `mandelbrot` 14,906 → 12,977 B |
| whole-nest table summaries | `src/ir/opt.rs`, `src/backend/x86_64.rs` | a loop nest whose only external read is one control cell is simulated for all 256 values and replaced by 256-entry delta tables plus a zero-control fast path; gated to ≤4,096 IR ops; `factor` 410 → 211 ms, `dbfi` −4% |
| shared I/O helpers + tight-loop alignment | `src/backend/x86_64.rs` | bulk-output programs call one 21-byte `out_cur` instead of inlining it at every `Out`, call `in_cur` above four input sites, and align tight loop headers (`body ≤ 3`) to recover the front-end loss from the moved loops; `awib-0.4` 143,780 → 88,584 B |

### 2.1 Front-end / parsing

| # | Optimization | Where | Mechanism | Effect |
|---|---|---|---|---|
| F1 | Comment and non-command skipping | `src/ir/parse.rs:109` | single linear byte scan; any non-`+-<>.,[]` byte is ignored | free comments, non-UTF-8 tolerated |
| F2 | Iterative bracket matching | `src/ir/parse.rs:78-121` | explicit `Vec<Vec<Raw>>` stack, no recursion | O(n), no stack overflow during parse |
| F3 | Source-offset tagging | `src/ir/parse.rs:83-108`, `src/ir/mod.rs:28-44` | every `Raw`/`Op` carries a `u32` byte offset | `-g` source mapping survives optimization |
| F4 | Nesting cap | `src/ir/parse.rs:15,95-97` | `MAX_DEPTH = 1024`, clean `TooDeep` error | 100k-deep input now exits 1, not SIGSEGV |
| F5 | Source-length guard | `src/ir/parse.rs:74-76` | reject > `u32::MAX` bytes | 32-bit tracer offsets cannot wrap |
| F6 | Non-UTF-8 file/stdin loading | `src/cli.rs:207-232` | `fs::read` + lossy mapping; command bytes preserved | non-UTF-8 `.bf` now compiles |

### 2.2 IR lowering (`src/ir/lower.rs`)

| # | Optimization | Where | Mechanism | Effect |
|---|---|---|---|---|
| L1 | Run fusion and per-cell aggregation | `lower.rs:80-130` | within a straight-line run, sum writes per wrapped cell, drop zero totals, emit one `Move` + one `Add` per touched cell | `+++++`→`Add(5)`, `>>><`→`Move(2)`, `>><<`→∅, full-lap revisits coalesce |
| L2 | Loop → `MulAdd` / `Clear` | `lower.rs:146-218` | model `while cell≠0 { cell+=k; target[j]+=d[j] }`; require pointer return mod tape and odd control step; compute `factor = -k⁻¹ mod 256` | copy/multiply/clear loops become straight-line |
| L3 | Nested single-body unwrap | `lower.rs:150-154` | `[[-]]`, `[[+]]`, `[[->+<]]` fold to the inner loop's effect | removes a redundant runtime loop |
| L4 | Modular-inverse factor | `lower.rs:195-199` | `factor = (-step)⁻¹ (mod 256)` | correct trip count for any odd `step`, e.g. `[+++>+<]` |
| L5 | Whole-lap pointer acceptance | `lower.rs:181-183` | pointer may travel N laps if it returns to offset 0 | folds loops with `>`×65536 style bodies |
| L6 | `O0` one-to-one lowering | `lower.rs:30-42` | every `Raw` becomes one `Op` | readable asm; differential baseline |
| L7 | Side-effect run boundaries | `lower.rs:45-69` | `Out`/`In`/`Loop` flush the pending run | fusion never reorders observable I/O |

### 2.3 Peephole (`src/ir/opt.rs`)

| # | Optimization | Where | Mechanism | Effect |
|---|---|---|---|---|
| P1 | Dead-tail elimination | `opt.rs:165-172` | pop trailing `Set`/`Add`/`Clear` before an unconditional overwrite of the current cell | `++[-]`→`Clear`; `[-]++`→`Set(2)` |
| P2 | `Set` rewrite | `opt.rs:77-80,94-101` | `Add` after `Set` folds into the constant | fewer stores |
| P3 | `Clear` collapse | `opt.rs:81-88,102-106` | drop `Clear` after `MulAdd`; `Clear`+`Add`→`Set` | fewer ops |
| P4 | `Add` after `MulAdd`→`Set` | `opt.rs:107-111` | multiply-add already zeroed the cell | removes arithmetic |
| P5 | Adjacent `Add` merge | `opt.rs:112-122` | sum mod 256, drop zero | fewer ops |
| P6 | `MulAdd` target merge | `opt.rs:127-155` | sort, sum duplicate wrapped offsets, drop zero factors, empty→`Clear` | `[(1,1),(2,3),(1,2)]`→`[(1,3),(2,3)]` |
| P7 | Recursion into loop bodies | `opt.rs:156` | every `Loop` body is peepholed | local wins everywhere |
| P8 | Conservative liveness | `opt.rs:128-130` | never DSE across `Loop`/`In`/`Out`; `MulAdd` reads its control cell | safe around wrap and I/O |

> **Lane 02 note:** per-cell pending-run aggregation and extra peephole rules
> produced **0%** corpus change (`docs/optimizations/results/02-ir.md:40-59`).
> The old flush already handled adjacent runs; revisits do not occur in the
> corpus. The code is correct but is the first candidate for simplification.

### 2.4 x86-64 codegen (`src/backend/x86_64.rs`)

Register roles: `%rbx` = cell offset, `%r9` = tape base (untraced), `%r13/%r10`
= output cursor/end, `%r14/%r15` = input cursor/end, `%r12` = tracer source
offset (`x86_64.rs:6-19`).

| # | Optimization | Where | Mechanism | Effect |
|---|---|---|---|---|
| C1 | I/O-usage scan | `x86_64.rs:63-79,110-127` | one recursive walk sets `uses_out`/`uses_in`; only needed prelude, helpers and `.bss` are emitted | empty 864→728 B; `in` 912→832 B |
| C2 | `%r9` tape base | `x86_64.rs:92-96,235-241` | `leaq tape(%rip),%r9`; cells become `(%rbx,%r9)` | 3-byte vs 6-byte cell operands |
| C3 | 16-bit pointer update | `x86_64.rs:269-280` | full tape: `addw $d,%bx` instead of `lea`+`and` | ~4 B vs 10 B per move |
| C4 | Loop rotation | `x86_64.rs:353-380` | `jmp test; top: body; test: cmp; jne top` | one branch/iteration; `loop` −5.2%, `move` −33% |
| C5 | Compact `Add`/`Set`/`Clear` | `x86_64.rs:256-268` | signed `imm8`; `movb $imm` | shortest encodings |
| C6 | `MulAdd` specialization | `x86_64.rs:281-306` | `movzbl` control once; per target `addb %cl` when factor 1, else `imull`; one `movb $0` | straight-line copy/multiply loops |
| C7 | Buffered output | `x86_64.rs:307-317` | byte → buffer cursor; flush only when full | one `write` per 64 KiB |
| C8 | Buffered input + pre-read flush | `x86_64.rs:318-352` | refill 64 KiB; flush pending output before blocking | interactive prompts visible |
| C9 | EINTR/partial-write correctness | `x86_64.rs:149-201` | retry `EINTR`, advance on short write, loop | no dropped bytes |
| C10 | Micro-encodings | `x86_64.rs:182-197` | `xorl` for zero, RIP-relative `lea`, `cmpl $-4` | 2 vs 5 B, 7 vs 10 B |
| C11 | Freestanding `_start` | `x86_64.rs:141-147` | `mov $60,%eax; xor %edi,%edi; syscall` | no libc/CRT startup |

### 2.5 Runtime, toolchain and build

| # | Optimization | Where | Mechanism | Effect |
|---|---|---|---|---|
| R1 | Power-of-two circular tape | `src/config.rs:34-55` | mask instead of bounds branch; full tape makes `addw` wrap implicitly | branchless pointer math |
| R2 | 64 KiB I/O buffers | `src/config.rs:23-31`, `x86_64.rs:403-421` | one syscall per bufferful | `cat` 1 MiB in ~3.4 ms |
| R3 | EOF = 0 | `src/config.rs:29`, `x86_64.rs:340-350` | configurable value stored on exhaustion | simple semantics; not libc-compatible |
| R4 | `-g` instruction tracer | `src/backend/trace.rs:94-332` | per-op `mov $src,%r12d; call trace`; prints tape window + source caret; self-caps | unique among all references; zero cost when off |
| R5 | Atomic output/temps | `src/toolchain.rs:62-97,128-145,224-243` | unique sibling temp, `create_new`, `rename` | failed builds leave old binary intact |
| R6 | `ld -s --nmagic` | `x86_64.rs:42-50` | strip + no segment page alignment | ~10× smaller; one RWX segment |
| R7 | Size-focused release profile | `Cargo.toml:20-24` | fat LTO, `codegen-units=1`, `strip`, `panic=abort` | host 632 KB→432 KB |

### 2.6 Measured merged effect (baseline `6e53c6d` → merged)

| metric | baseline | merged | change |
|---|---:|---:|---:|
| generated size, 11 cases | 59,408 B | 39,760 B | −33.1% |
| `hello` | 1,512 B | 1,288 B | −14.8% |
| `tictactoe` | 26,848 B | 17,088 B | −36.4% |
| `a134393` | 23,488 B | 14,864 B | −36.7% |
| `loop.bf` | 383.66 ms | 365.75 ms | −4.7% |
| `move.bf` | 43.27 ms | 28.01 ms | −35% |
| host compiler | 632,072 B | 432,200 B | −31.6% |

Lane attribution: nearly all size/speed gain is lane 01 (codegen) and lane 05
(host profile). Lane 02 changed generated output by 0%; lane 03 changed no
generated code (robustness only).

---

## 3. Reference implementations: what they do

Paths below are relative to `bench/refs/.work/src/`, which is gitignored. The
pins are in `bench/refs/compare.py` and `bench/refs/README.md`.

### 3.1 `bf-llvm` — C++ → LLVM IR

| # | Technique | Where | Mechanism |
|---|---|---|---|
| B1 | Clear-loop recognition | `bf-llvm/src/Parser.h:45-49` | loop whose body is one `Add` → `Zero` AST node |
| B2 | Adjacent `Add` merge | `bf-llvm/src/Optimizer.h:31-33` | sum run lengths |
| B3 | Adjacent `Move` merge | `Optimizer.h:34-36` | sum run lengths |
| B4 | Consecutive `Zero` collapse | `Optimizer.h:29-30` | one zero is enough |
| B5 | Zero suppression | `Optimizer.h:48-59` | drop `Add(0)`/`Move(0)` |
| B6 | Recursive body shrinking | `Optimizer.h:42-45` | merge inside every loop |
| B7 | Delegation to LLVM `-O3` | `src/Compiler.cpp:104` | full per-module default pipeline |
| B8 | Tape canonicalization | `Compiler.cpp:11-15` | `alloca [30000 x i8]`, aligned, `memset` |
| B9 | Explicit pointer phis | `Compiler.cpp:34-64` | exposes `DP` flow to LLVM |
| B10 | Sign/zero-extension discipline | `Compiler.cpp:66-88` | `sext`→`putchar`, `getchar`→`trunc` |

No front-end copy/mul/scan/DSE pass. All loop and memory optimization is LLVM's.
This is why `long` improves (SROA scalarizes the alloca) and why `loop` vanishes
(DCE removes an unobservable computation).

Runtime: libc `getchar`/`putchar`, fixed 30,000-cell tape, emits textual IR only.

### 3.2 `esotope-bfc` — Rust port of the classic optimizer → C

Pass order (`esotope/src/compiler.rs:33-48`):

```text
flatten → finite_sim → simple_loop → initial_memory → propagate
→ more_loop → simple_loop → propagate → more_loop → affine_loop
→ copy_prop → range_prop → remove_dead → stdlib
```

| # | Technique | Where | Mechanism |
|---|---|---|---|
| E1 | Straight-line flattening | `opt/flatten.rs:20-70` | accumulate pointer offset; per-cell absolute deltas; flush at impure nodes |
| E2 | Per-cell write coalescing | `flatten.rs:24-64` | sum deltas per cell; track absolute expressions |
| E3 | Redundant-delta removal | `flatten.rs:28-32` | zero delta contributes nothing |
| E4 | **Compile-time finite simulation** | `opt/finite_sim.rs:37-100` | interpreted prefix up to `max_steps` (default 100,000); snapshot `OutputConst` + memory + pointer; residual program |
| E5 | Snapshot reconstruction | `finite_sim.rs:296-318` | emit output bytes, non-zero cells, final move |
| E6 | Clear loop → `SetMemory 0` | `opt/simple_loop.rs:143-154` | body deltas sum to exit value |
| E7 | **Scan loop → `SeekMemory`** | `simple_loop.rs:50-61` | `[>]`/`[<]` become `while (p[t]!=v) p+=stride` |
| E8 | **GCD trip count / modular closure** | `simple_loop.rs:156-194` | `gcdex(delta, 2^bits)`; `count = (mem-value)/gcd`; emits `If` guard + `Repeat` |
| E9 | Non-coprime guard | `simple_loop.rs:172-181`, `affine_loop.rs:210-218` | if `gcd>1`, wrap in `If(diff % gcd != 0) infinite` |
| E10 | Infinite-loop detection | `simple_loop.rs:126-153`, `cleanup.rs:70-77` | emit `while(1);` and truncate dead code |
| E11 | **Affine loop summaries** | `opt/affine_loop.rs:29-106` | symbolic body execution; deltas may reference loop-invariant cells |
| E12 | Repeat flattening | `affine_loop.rs:292-330`, `cleanup.rs:32-67` | fold `Repeat(n){Set}` into arithmetic |
| E13 | Invariant-value detection | `affine_loop.rs:50-106` | reject summaries referencing modified cells |
| E14 | If-hoisting / loop rotation | `opt/more_loop.rs:75-225` | `f() If[c; g()] h()` → `If[c/f; g'/f()] f() h()` |
| E15 | Constant/copy propagation | `opt/propagate.rs:83-200` | forward substitutions + known values, cell-size masking |
| E16 | Initial-zero insertion | `opt/initial_memory.rs:6-62` | materialize reads-before-writes as zero |
| E17 | Copy propagation / value numbering | `opt/copy_prop.rs:176-280` | canonicalize expressions, branch-aware merge |
| E18 | Seek-lane alias oracle | `opt/alias_oracle.rs:3-35` | stride ≥ 2 touches one residue class only |
| E19 | Effect summaries | `opt/effect_summary.rs:6-106` | stride, reads/writes, seek modulus, purity, may-not-return |
| E20 | Constant + modular range propagation | `opt/range_prop.rs:468-575` | `Const(v)` / `Mod(m,r)` lattice; dead-branch elimination |
| E21 | Branch-aware environment merge | `range_prop.rs:235-288` | intersect true/false facts |
| E22 | Loop fact seeding/restoration | `range_prop.rs:355-467` | invalidate written lanes only |
| E23 | Dead-store elimination | `opt/remove_dead.rs:216-292` | backwards liveness over cells, branch-aware |
| E24 | Nop/identity cleanup | `opt/cleanup.rs:9-22` | drop zero moves, self-sets, empty `If`/`Repeat` |
| E25 | **Output string merging** | `opt/stdlib.rs:18-58` | consecutive constant output → one `OutputConst`/`PUTS` |
| E26 | Condition simplification | `src/cond.rs` | `Always`/`Never`, comparisons, ranges, boolean combos |
| E27 | Cell-size masking | `src/expr.rs`, `propagate.rs:22-40` | 8/16/32-bit wrapping |
| E28 | Tape compaction | `opt/mem_layout.rs:7-80` | size array to used span |
| E29 | Lower tape to C variables | `mem_layout.rs`, `codegen/c.rs:33-44,230-241` | `static uintN_t cK = 0;` when pointer is static |
| E30 | Shortest-form codegen | `codegen/c.rs:154-198` | choose `p[i]+=n` / `++p[i]` etc. by length |
| E31 | Unused I/O macro suppression | `codegen/c.rs:56-64` | emit macros only when used |

Runtime: C output, stdio `fgetc`/`fputc`/`fwrite` with `fflush` before reads,
used-cell-sized tape, optional C variables per cell, `--lower-to-vars`.

### 3.3 `bfoptimization` — Python IR → C

Pass order (`bfopt/optimizr.py:39-41`):

```text
clearloop → copyloop → multiloop → offsetops → contract → scanloop
```

| # | Technique | Where | Mechanism |
|---|---|---|---|
| O1 | Naive IR | `bfopt/opt/ir.py:24-36` | one op per command |
| O2 | Contraction | `opt/contract.py:4-31` | merge adjacent same-class ops with the same offset |
| O3 | Cancellation | `opt/cancel.py:4-31` | cancel adjacent inverses; zero pairs vanish |
| O4 | Clear loop | `opt/clearloop.py:4-22` | `[-]`/`[+]` only, magnitude 1 |
| O5 | Copy loop | `opt/copyloop.py`, `multiloop.py:60-80` | control delta −1, all coefficients +1 → `Copy(off)` |
| O6 | Multiply loop | `opt/multiloop.py:4-83` | arbitrary coefficients → `Mul(off, factor)` |
| O7 | Operation offsets | `opt/offsetops.py:4-69` | attach current pointer offset to each arithmetic/I/O op; one trailing move |
| O8 | **Scan loop** | `opt/scanloop.py:4-22`, `ir.py:53-54` | `[<]`/`[>]` → `memrchr`/`memchr` |
| O9 | Constant folding | — | none; delegates to C compiler, benchmark uses `gcc -O0` |

The canonical written list is the author's blog post "Optimizing Brainfuck"
(2015): IR, contraction, clear loops, copy loops, multiplication loops, scan
loops, operation offsets. The repository embodies exactly that list.

Runtime: fixed `unsigned char mem[65536]`, libc `getchar`/`putchar`, `gcc -O0`.

### 3.4 Other prior art worth mining

- **`bfc` (Wilfred)** — offsets in IR, write reordering for locality, loop
  simplification, cell-bounds analysis, speculative execution with a step cap,
  partial loop evaluation, next-mutation DCE.
  <https://bfc.wilfred.me.uk/docs/optimisations>
- **`awib`** — contraction, cancellation, `[-]`→SET, dead-loop removal,
  copy/multiply loops. <https://github.com/matslina/awib>
- **`BFC-10000`** — LLVM `memset` for repeated sets, mul loops.
  <https://github.com/JakuJ/BFC-10000>
- Superoptimization: Massalin 1987, LENS 2016, Souper 2017 (see §10).

---

## 4. Cross-project matrix

| Technique | bf-llvm | esotope | bfopt | Ours |
|---|---|---|---|---|
| Run-length merge | ✅ | ✅ | ✅ | ✅ |
| Cancel adjacent inverses | LLVM | ✅ | ✅ | ✅ |
| Clear loop | ✅ | ✅ | ✅ (mag 1) | ✅ |
| Copy loop | LLVM may | ✅ | ✅ | ✅ (`MulAdd`) |
| Multiply loop | LLVM may | ✅ | ✅ | ✅ (const factors) |
| Nested `[[-]]` unwrap | ❌ | ✅ | ❌ | ✅ |
| GCD / non-termination guard | ❌ | ✅ | ❌ | ❌ |
| Even-step loop closure | ❌ | ✅ | ❌ | ❌ |
| Scan loop `[>]`/`[<]` | ❌ | ✅ | ✅ | ❌ |
| Offset/linear ops | ❌ | ✅ | ✅ | ✅ |
| Compile-time finite simulation | ❌ | ✅ | ❌ | ❌ |
| Whole-program DCE (no output) | ✅ LLVM | partial | ❌ | ❌ |
| Affine loop with invariant factor | ❌ | ✅ | ❌ | ❌ |
| Constant propagation | LLVM | ✅ | C compiler | local only |
| Modular/congruence propagation | ❌ | ✅ | ❌ | ❌ |
| Copy propagation / VN | LLVM | ✅ | ❌ | ❌ |
| Branch-aware facts | LLVM | ✅ | ❌ | ❌ |
| Global dead-store elimination | LLVM | ✅ | ❌ | current cell only |
| Dead code after `while(1)` | LLVM | ✅ | ❌ | ❌ |
| Loop rotation / if-hoisting | LLVM | ✅ | ❌ | codegen rotation only |
| Initial-zero materialization | implicit | ✅ | ❌ | `.bss` zero |
| Used-cell tape sizing | ❌ | ✅ | ❌ | ❌ |
| Tape → C variables | ❌ | ✅ | ❌ | ❌ |
| Output string merging | LLVM | ✅ | ❌ | ❌ |
| Seek-lane alias oracle | ❌ | ✅ | ❌ | ❌ |
| Pointer congruence | ❌ | draft | ❌ | ❌ |
| SSA scalarization / register cells | ✅ LLVM | ❌ | ❌ | ❌ |
| Instruction tracing | ❌ | ❌ | ❌ | ✅ `-g` |
| Raw-syscall buffered I/O | ❌ | ❌ | ❌ | ✅ |
| Tiny static binaries | ❌ | ❌ | ❌ | ✅ |

---

## 5. Verified performance reality

From `bench/refs/compare.py` (`--repeat 3`, one host) and the cached IR:

| case | ours | bf-llvm | esotope + Clang | output |
|---|---:|---:|---:|---|
| `mandelbrot` | **1.03 s** / 17,032 B | 1.24 s / 32,400 B | crash | reference failed |
| `sierpinski` | **0.36 ms** / 1,440 B | 0.92 ms / 16,016 B | 1.15 ms / 16,088 B | ok |
| `long` | 379 ms / 1,320 B | **32 ms** / 16,016 B | 747 ms / 16,096 B | ok |
| `cat` (1 MiB, NUL-terminated) | **3.4 ms** / 936 B | 13.4 ms / 16,016 B | 455 ms / 16,208 B | ok |
| `loop` (10⁸ iters, no output) | 367 ms / 840 B | **1.1 ms** / 15,776 B | **1.15 ms** / 15,800 B | n/a |

### 5.1 Why `loop` is not a codegen comparison

`bf-llvm`'s generated module is:

```llvm
define noundef i32 @main() local_unnamed_addr #0 {
  ret i32 0
}
```

The program writes nothing, so LLVM proves the computation unobservable and
deletes it. 1.1 ms is process startup. Beating this requires the same
dead-computation elimination, not faster loops.

### 5.2 Why `long` is a scalarization comparison

`long.ll` still contains `Loop`, `Loop8`, `Loop21`, `Loop27` and their exits —
four nested loops with loads, stores, phis and branches. The speedup comes from
LLVM turning the `alloca` into SSA values and optimizing the scalar arithmetic,
not from folding the program away. A BF-specific scalarizer can reproduce this
without LLVM.

### 5.3 Comparison validity

- This compiler uses `,` = 0 at EOF; libc `getchar()` returns −1. Programs whose
  termination depends on EOF (`rot13`, `hanoi`, `primes`) are excluded.
- `cat` input is 1 MiB of nonzero bytes plus NUL, so all implementations stop
  at the same byte.
- `bf-llvm` uses a 30,000-cell tape; this compiler defaults to 65,536. All
  selected programs fit in both.
- Reference binaries link libc; ours is freestanding. Size numbers are practical,
  not like-for-like.

---

## 6. Techniques we lack, ranked by payoff

| # | Technique | Present in | Expected win | Effort |
|---|---|---|---|---|
| G1 | `OutConst` + bounded IR partial evaluation | esotope `finite_sim.rs` | `loop`→startup, `fold`/`hello`→0, constant prefixes | M |
| G2 | Dead-computation elimination for no-output programs | bf-llvm via LLVM DCE | `loop` 367→~0.2 ms | S–M |
| G3 | Bottom-up loop folding | — (our `lower.rs:175` blocks it) | exposes nested `long`/`loop` structure; large | S |
| G4 | GCD/even-step loop closure | esotope `simple_loop.rs:156-194` | folds even-step loops; prerequisite for `loop` without simulation | M |
| G5 | Static-offset scalarization + hot-cell registers | bf-llvm via SROA | `long` 3–10×, mandelbrot 1.3–2× | H |
| G6 | Scan-loop lowering (`[>]`, `[<]`, `[>>]`) | esotope `SeekMemory`, bfopt `memchr` | dbfi ~3×, mandelbrot scans | S–M |
| G7 | Affine loops with invariant factors | esotope `affine_loop.rs` | more mul loops fold; `MulAdd` generalization | M |
| G8 | Global dead-store elimination + liveness | esotope `remove_dead.rs` | removes cross-cell dead writes | M |
| G9 | Constant/modular range propagation | esotope `range_prop.rs` | dead branches, exact trip counts | H |
| G10 | Copy propagation / value numbering | esotope `copy_prop.rs` | fewer loads/stores | H |
| G11 | Offset-annotated IR + direct displacements | esotope `flatten.rs`, bfopt `offsetops.py` | removes per-cell pointer traffic | M |
| G12 | Dead code after infinite loops | esotope `cleanup.rs:70-77` | smaller, faster divergent paths | S |
| G13 | Loop rotation / if-hoisting in IR | esotope `more_loop.rs` | fewer branch tests | M |
| G14 | Tape compaction / used-cell analysis | esotope `mem_layout.rs` | smaller `.bss`, better locality | M |
| G15 | Output string merging | esotope `stdlib.rs` | fewer `Out` ops, smaller code | S |
| G16 | Seek-lane alias / pointer congruence | esotope `alias_oracle.rs` | enables reordering across scans | M |
| G17 | I/O idiom specialization (`,[.,]`) | none (our idea) | `cat` faster, less loop overhead | S |
| G18 | Ring-buffer double mapping | none (our idea) | branchless wrap, 1-instruction addressing | M |
| G19 | Superoptimizer for short blocks | Massalin/LENS/Souper | 2–10% | H |
| G20 | PGO/BOLT on generated code | none | <5%, impractical per program | H |

Effort: S = hours, M = a day or two, H = multi-day.

---

## 7. Roadmap: how to win by a large margin

The order is chosen so each phase is independently shippable, testable and
measurable. Do not skip phase 0.

### Phase 0 — lock the baseline (do first)

- Add every roadmap benchmark to `bench/` with deterministic output hashes:
  `loop`, `long`, `fold`, `mandelbrot`, `sierpinski`, `cat`, `dbfi`, plus a
  no-output compute case and a scan-heavy case.
- Record the current ledger with `make bench-record`.
- CI gates: `cargo fmt --check`, clippy `-D warnings`, `cargo test --tests`
  (debug and release), differential fuzz smoke, `bench` size/ops comparison
  with a no-regression threshold.
- Acceptance: a single command reproduces the table in §5.

### Phase 1 — cheap, large, low-risk (target: `loop` gone, `fold` gone)

1. **Add `Kind::OutConst(Vec<u8>)`** (`src/ir/mod.rs`), update `count`,
   `io_usage`, peephole and `emit_ops`. Backend emits one `.rodata` blob and a
   `write_all` loop; when the program is only `OutConst`, skip tape and input
   helpers.
2. **No-output dead-computation elimination.** If a program has no `In` and no
   `Out`, and the fold pass *completes* (not budget-exhausted), emit an empty
   program. This is the `loop` fix. Never infer termination from a budget trip.
3. **Bottom-up loop folding.** In `fold_loop`, recursively fold the body first,
   then analyze the resulting straight-line IR. This removes the
   `lower.rs:175` nested-loop rejection and exposes `long`'s inner loops.
4. **Peephole additions:** `Add(1)`→`incb`, `Add(255)`→`decb`, `testb` instead
   of `cmpb $0`, merge adjacent `Out` into `OutConst`.
5. **Scan loop lowering** for stride ±1 first (`[>]`, `[<]`), then stride N:
   `Kind::Scan { dir, stride, target }`; stride 1 uses a bounded `repne scasb`
   or SSE2 `pcmpeqb`/`pmovmskb` helper with wrap handling; stride N unrolls
   4–8 checks.

Acceptance: `loop` ≈ startup; `fold` ≈ startup; `sierpinski`/`dbfi` improve;
all differential tests and output hashes pass; `-O0` unchanged.

### Phase 2 — partial evaluation (target: `long` and constant prefixes)

6. **IR-level finite simulator** modeled on `esotope/src/opt/finite_sim.rs`:
   operate on `Kind` so `MulAdd`/`Clear` cost O(1); state is
   `(ptr, cells, output, steps)`; stop at `In`, unknown condition, step budget,
   wall-clock deadline, or output cap.
7. **Emit snapshot + residual**: `OutConst(output)`, `Set` non-zero cells,
   final `Move`, then the residual ops. If the whole program completes, emit
   only the result.
8. **Gate it**: `-O1` uses a small budget (e.g. 5–50 M ops) for fast compiles;
   add `-O2` with a large budget (e.g. 2 B ops) plus a wall-clock deadline.
   A budget trip must leave the program unchanged.
9. **GCD/even-step closure** so loops like `[>+<--]` fold without simulation:
   with `g = gcd(k, 256)`, emit
   `if ((v - target) % g != 0) infinite; repeat ((v - target)/g) body; cell=target`.
10. **Affine summaries** accepting loop-invariant cell factors, following
    `esotope/affine_loop.rs`.

Acceptance: `long` and `fold` collapse or drop to blob writes at `-O2` within a
documented compile-time budget; a program exceeding the budget is byte-identical
to before; non-terminating programs still diverge.

### Phase 3 — win even without folding (target: `long` without `-O2`)

11. **Static-offset IR.** Preserve the offset `flush` already computes; emit
    `AddAt/SetAt/ClearAt/OutAt/InAt/MulAddAt/Move` instead of interleaved
    `Move`+`Add`. Codegen uses `off(%rbx,%r9)` directly and one block-final
    pointer update.
12. **Static-offset scalarization.** For regions with no scans, every access has
    a constant absolute offset. Map cells to fixed frame slots (`off(%rsp)`)
    first; then allocate hot cells to registers using liveness.
13. **Hot-cell registers per loop.** Keep loop control and `MulAdd` targets in
    registers across the body; spill before `In`/`Out`/syscalls. Use `testb`
    for loop tests and `imul` into scratch for `MulAdd`.
14. **Ring-buffer double mapping** (optional): `memfd_create` + map the same
    64 KiB four times so any static offset is in bounds and wrap is free.

Acceptance: `long` improves 3× or more with `-O1` and no folding; `mandelbrot`
improves without changing output; register pressure does not regress small
programs.

### Phase 4 — global optimization quality (target: close the remaining gap)

15. Effect summaries + seek-lane alias oracle + pointer congruence.
16. Constant/modular range propagation and branch elimination.
17. Copy propagation / value numbering.
18. Global dead-store elimination with liveness.
19. Dead code after infinite loops; IR loop rotation/if-hoisting.
20. Tape compaction and used-cell sizing.

Acceptance: each pass is local, fuzz-verified against `-O0`, and only lands if
the ledger shows a win or a clear size reduction.

### Phase 5 — runtime and long tail

21. Specialize `,[.,]`/`+[,.]` into a buffered `memchr`-based copy that stops at
    NUL/EOF.
22. Tune `io_buffer_bytes` (256 KiB/1 MiB) with measurements; keep 64 KiB if no
    win.
23. Consider `rep stosb` for long clear/set runs.
24. Split W^X segments only if the size cost is acceptable; this is security,
    not speed.
25. Superoptimizer for 3–8 op straight-line blocks, exact verification first.

### Phase 6 — measure and publish

- Add each phase as a ledger record and regenerate `BENCHMARKS.md`.
- Extend `bench/refs/compare.py` with `fold`, `dbfi`, and a scan-heavy case.
- Keep `--strict` in CI once reference crashes are understood.
- Document every semantic trade-off (EOF, tape size, non-termination guards).

---

## 8. Correctness and verification protocol

The repository already has the right pieces; every new pass must use them.

| Tool | Path | Use |
|---|---|---|
| reference interpreter | `src/interp.rs` | independent semantics oracle |
| differential tests | `tests/differential.rs` | random programs vs interpreter |
| fuzz harness | `tools/fuzz.py` | longer randomized comparison |
| corpus runner | `tools/bench.py` | deterministic size/ops/time |
| ledger | `tools/bench_history.py`, `bench/results/` | per-version records |
| reference comparison | `bench/refs/compare.py` | external output hashes and timings |

### Required checks for every optimization

1. **Equivalence:** compile the same program at `-O0`, `-O1` and the new level;
   run with random inputs; compare stdout bytes and exit status. Use timeouts
   and skip non-terminating programs.
2. **Semantics matrix:** `--tape-cells` = 16/32/65536; EOF = 0; `-g` on/off;
   non-UTF-8 source.
3. **Fold fallback:** a program that trips the budget must produce the original
   program, not a partial snapshot.
4. **Non-termination:** `+[]`, a scan with no zero, and even-step loops with a
   non-divisible control value must still diverge. Test by timeout or by
   checking the emitted guard.
5. **Wrap/alias:** `MulAdd` targets that wrap, full-lap bodies, and duplicate
   offsets after wrap.
6. **I/O edge cases:** EINTR, short writes, EOF mid-buffer, NUL in `cat`.
7. **Size non-regression:** the ledger must not grow any corpus case without a
   documented reason.
8. **Trace mapping:** folding must be disabled or source-mapped when `-g` is on.

### Known risks

- Modular arithmetic (`u8` cells, `u16` offsets, power-of-two tape) is the most
  common source of silent miscompiles.
- Even-step loops can be non-terminating; the GCD guard is mandatory.
- Register allocation must respect syscall clobbers (`rax`, `rcx`, `rdx`, `rdi`,
  `rsi`, `r11`) and I/O.
- A too-coarse congruence modulus must fall back to `Top`, never assume
  disjointness.
- Self-execution/partial-evaluation shortcuts are non-hermetic; keep them
  behind an experimental flag, sandboxed, with CPU/time/output limits.

---

## 9. Implementation sketches

### 9.1 `OutConst`

```rust
// src/ir/mod.rs
enum Kind {
    // ...
    OutConst(Vec<u8>),
}
```

Backend: emit the bytes in `.rodata`, then:

```asm
# write_all(1, blob, len) with EINTR/short-write loop
```

If the program is only `OutConst`, emit `_start` with no tape, no input helper
and no buffer storage.

### 9.2 Bounded IR fold

```text
state = { ptr: u16, cells: Vec<u8> (or sparse map), out: Vec<u8>, steps: u64 }
for op in ir:
    Add/Move/Set/Clear/MulAdd: apply in O(1)
    Out: push byte
    In:  stop(Blocked)
    Loop: evaluate condition; if statically false skip; else execute body
guards: steps, wall-clock, output bytes, tape size
result: Completed(out, cells, ptr) | Blocked(prefix) | Exhausted
```

On `Completed` with no `In` and no `Out`: empty program. On `Completed` with
output: `OutConst`. On `Blocked`: snapshot + residual. On `Exhausted`: unchanged.

### 9.3 GCD loop closure

For control step `k` (mod 256), target `t`, initial `v`:

```text
g = gcd(k, 256)
if (v - t) % g != 0: infinite loop        # preserve divergence
n = (v - t) / g
repeat n times: body without control update
cell = t
```

When `g == 1`, `n` is the modular-inverse trip count we already compute.

### 9.4 Scan node

```rust
Kind::Scan { dir: i8, stride: i16, target: u8 }
// while tape[ptr] != target { ptr = (ptr + stride) & mask }
```

- stride 1, target 0: `repne scasb` on a bounded window, or SSE2
  `pcmpeqb`/`pmovmskb`; wrap and continue if not found.
- stride N: unroll 4–8 `cmpb off(%rbx,%r9)` + `addw`.
- prove termination only when the tape is known zero-filled and stride covers
  all cells; otherwise keep the infinite-scan semantics.

### 9.5 Static-offset IR

```rust
Kind::AddAt { off: i16, delta: u8 }
Kind::SetAt { off: i16, value: u8 }
Kind::ClearAt { off: i16 }
Kind::OutAt { off: i16 }
Kind::InAt { off: i16 }
Kind::MulAddAt { ctrl: i16, targets: Vec<(i16, u8)> }
Kind::Move(i16) // block-final, signed
```

Codegen: `addb $d, off(%rbx,%r9)`; one `addw` per block instead of per cell.
Use the ring-buffer mapping or a wrap check when `off` can cross the boundary.

---

## 10. Sources and pins

### Pinned references

| name | repository | commit |
|---|---|---|
| bf-llvm | `mrjameshamilton/bf-llvm` | `a5eac469f3c267c9e18ad42a9c7592f81417a15f` |
| esotope-bfc | `lifthrasiir/esotope-bfc` | `94d21e577adf0a546949a707d82eb902a104f527` |
| programs | `pablojorge/brainfuck` | `153924714ae5e569ec39dcf0c0a5b5ae33600cc6` |
| long.b / hanoi.b | `matslina/bfoptimization` | `8322b6828c727f305577649ce0aa48cd3ac7e57f` |

### Papers and posts

- Mats Linander, "Optimizing Brainfuck" (2015):
  <http://calmerthanyouare.org/2015/01/07/optimizing-brainfuck.html>
- Wilfred, "Even More BF Optimisations" (2015):
  <https://www.wilfred.me.uk/blog/2015/10/18/even-more-bf-optimisations/>
- Wilfred, "An Industrial-Grade BF Compiler" (2016):
  <https://www.wilfred.me.uk/blog/2016/02/07/an-industrial-grade-bf-compiler/>
- bfc optimizations: <https://bfc.wilfred.me.uk/docs/optimisations>
- Massalin, "Superoptimizer: A Look at the Smallest Program" (1987):
  <https://doi.org/10.1145/36206.36194>
- LENS, "Scaling up Superoptimization" (2016):
  <https://doi.org/10.1145/2872362.2872387>
- Souper, "A Synthesizing Superoptimizer" (2017):
  <https://arxiv.org/pdf/1711.04422>
- Polly (2012): <https://doi.org/10.1142/s0129626412500107>
- BOLT: <https://github.com/facebookincubator/BOLT>
- Esolang Brainfuck: <https://esolangs.org/wiki/Brainfuck>

### Local references

- Our lane briefs and results: `docs/optimizations/`
- Benchmark methodology: `bench/README.md`
- Ledger: `bench/results/`
- Reference harness: `bench/refs/README.md`, `bench/refs/compare.py`
- Generated history: `BENCHMARKS.md`
