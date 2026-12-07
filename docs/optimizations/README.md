# Performance and size work lanes

> For the exhaustive inventory of implemented and reference optimizations, the
> verified comparison, and the prioritized roadmap, see
> [`../OPTIMIZATIONS.md`](../OPTIMIZATIONS.md).

This directory splits the remaining compiler work into independent lanes that
can run in parallel worktrees and merge with almost no conflicts. Every lane
ends with a **before/after report** in `docs/optimizations/results/`.

Baseline commit: `6e53c6d` (plus this plan, `tools/bench.py`, `tools/bench_history.py` and `bench/` committed).

## How to use these files

1. Commit this plan and the shared harness on `master` **before** creating the
   worktrees, so every lane starts with the same corpus and script:

   ```sh
   git add docs tools/bench.py tools/bench_history.py bench
   git commit -m "Add optimization plan and benchmark harness"
   ```

2. Create one worktree per lane and give the agent exactly one brief:

   ```sh
   git worktree add ../bf-01-codegen -b lane/01-codegen
   git worktree add ../bf-02-ir      -b lane/02-ir
   git worktree add ../bf-03-safe    -b lane/03-robustness
   git worktree add ../bf-04-bench   -b lane/04-bench
   git worktree add ../bf-05-profile -b lane/05-profile   # optional
   ```

3. Each agent works only in its **Owned files**, runs the validation commands,
   and writes its own result file. Nothing else.

4. Merge order: `01`, `02`, `03`, `05`, then `04` last (it records the final
   measured numbers and touches `README.md`/`Makefile`).

## Lane summary

| lane | brief | owned files | expected effect |
|------|-------|-------------|-----------------|
| 01 | [codegen size and speed](01-codegen-size-speed.md) | `src/backend/x86_64.rs` | 10–40% smaller programs, 5–15% faster loops |
| 02 | [IR fusion and peephole](02-ir-fusion-peephole.md) | `src/ir/lower.rs`, `src/ir/opt.rs` | 2–8% fewer ops, 1–4% smaller |
| 03 | [robustness and CLI fixes](03-robustness-cli.md) | `src/ir/parse.rs`, `src/ir/mod.rs` (re-export), `src/lib.rs`, `src/cli.rs`, `tests/cli.rs` | no more stack-overflow abort; binary/non-UTF-8 sources accepted |
| 04 | [measurement and docs](04-measurement-docs.md) | `tools/bench.py`, `bench/**`, `BENCHMARKS.md`, `Makefile`, `README.md` | reproducible before/after table |
| 05 | [compiler build profile](05-compiler-profile.md) (optional) | `Cargo.toml` | 20–40% smaller host compiler |

## Functional correctness rules

These apply to every lane:

- Generated programs must behave exactly like `src/interp.rs`. The hard rule is:
  **no output change for any input**, including `--tape-cells=16`, `-O0`, `-O1`
  and tracing.
- Keep the public library API (`brainfuck::{compile, Request, Config,
  Semantics}`) stable unless the brief explicitly says otherwise.
- Do not add dependencies. The crate is dependency-free on purpose.
- Do not commit generated binaries, `.s` files, or `__pycache__`.
- `cargo test` without `--tests` fails in this environment because `rustdoc`
  is missing. Always use `cargo test --tests`.
- Default semantics must stay: 8-bit wrapping cells, 65,536-cell circular tape,
  stdin at EOF is 0, `-O1` is the default.

### Validation gate (each lane)

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --tests
cargo test --release --tests
cargo build --release
python3 tools/fuzz.py --cases 100 --seed 11 --compiler target/release/BrainFuck
python3 tools/fuzz.py --cases 50 --seed 12 --tape-cells 32 \
  --compiler target/release/BrainFuck
```

For lanes that touch code generation, also run the full differential suite; it
is part of `cargo test --tests`. For lane 03, add the exact repro commands in
the brief.

## Versioning and measurement protocol

Git records *what* was built; the benchmark ledger records *how it performed*.
The two are joined by the commit SHA. Do not put timings in commit messages and
do not commit built binaries.

`tools/bench_history.py` builds a version and stores one small JSON record in
`bench/results/` (commit these; they are diffable and survive CI). It can also
rebuild an older commit in a throwaway worktree, so a version is always measured
against the same corpus and the same machine metadata.

At the start of a lane, before editing:

```sh
python3 tools/bench_history.py record --label lane-XX-before
```

After the change, with the tree still uncommitted:

```sh
python3 tools/bench_history.py record --label lane-XX-after --allow-dirty
python3 tools/bench_history.py list
python3 tools/bench_history.py compare \
  bench/results/<lane-XX-before>.json \
  bench/results/<lane-XX-after>.json
```

`record` uses the default 5 compile repetitions and 3 run repetitions. Do not
report a single run. `--quick` is for smoke-testing the harness only. The
comparison warns when the two records came from different machines or
optimization levels, because wall-clock numbers are only comparable within one
`machine_id`.

For the compact table in the lane result file, the older interface is still
available:

```sh
python3 tools/bench.py --baseline /tmp/bf-before --candidate ./BrainFuck \
  --markdown docs/optimizations/results/lane-XX.md
```

If you want a baseline compiler outside the ledger, save it before editing:

```sh
cargo build --release && cp target/release/BrainFuck /tmp/bf-before
```

### Current baseline (`6e53c6d`, `-O1`, this machine)

| case | ops | size (B) | compile (ms) | run (ms) | notes |
|------|----:|---------:|-------------:|---------:|-------|
| empty | 0 | 864 | 11.0 | 0.54 | 0.5 ms process startup dominates |
| noio | 3 | 888 | 11.6 | 0.60 | no I/O helpers needed |
| out | 2 | 896 | 9.5 | 0.59 | output path only |
| in | 2 | 912 | 9.2 | 0.59 | input path only |
| hello | 46 | 1512 | 8.6 | 0.59 | 855 B of `.text` |
| cat | 4 | 984 | 9.9 | 0.99 | 8 MiB, ~8.1 GB/s from page cache |
| fold | 17 | 1040 | 11.6 | 7.2 | folding-heavy |
| loop | 21 | 1056 | 11.7 | 379.8 | 10^8 non-foldable iterations |
| move | 6 | 920 | 9.8 | 54.3 | pointer movement, even-step loop |
| tictactoe | 2769 | 26,848 | 19.8 | — | compile-only |
| a134393 | 1955 | 23,488 | 21.9 | — | compile-only |

Host compiler: `target/release/BrainFuck` = **632,072 B**.

Some context for the "is it fast / small" question, measured on this tree:

- **Size floor.** A hand-written `_start` that only exits, linked with the same
  `as`/`ld -s --nmagic` flags, is 648 B. Adding the 64 KiB tape `.bss` section
  costs 72 B of headers, so ~720 B is the realistic floor for a no-I/O program
  under the current format. The empty program is 864 B, i.e. ~144 B of unused
  I/O helpers and register setup.
- **Runtime.** `loop.bf` is the honest codegen number: 10^8 iterations of
  `[>+<--]` in ~380 ms (~3.8 ns/iteration) at `-O1`; the same program at `-O0`
  is ~1.42 s because runs are not fused. `fold.bf` shows the value of loop
  folding: ~4.6 ms at `-O1` versus ~711 ms at `-O0` (it stops being the same
  algorithm). Startup is ~0.3–0.6 ms.
- **I/O.** 8 MiB through `,[.,]` takes ~1 ms with the 64 KiB buffer; throughput
  is dominated by the test pipe, not the generated code.

## Safety findings (current tree)

These are the concrete issues the plan addresses or documents:

1. **Deep nesting aborts with a stack overflow.** Parsing is iterative, but
   lowering, emission and `Drop` recurse over the loop tree. 70,000 nested
   brackets compile; 100,000 abort with `thread 'main' has overflowed its stack`
   (exit 134). Lane 03 adds a nesting limit with a clean diagnostic.
2. **Source offsets are silently truncated at 4 GiB.** `parse` does
   `pos as u32`. Not reachable with normal files, but a multi-gigabyte source
   would produce wrong `-g` locations instead of an error. Lane 03 rejects it.
3. **Non-UTF-8 source files are rejected.** Brainfuck is a byte language; bytes
   outside the command set are comments. `read_to_string` currently refuses
   them. Lane 03 reads bytes and maps invalid sequences to non-command bytes.
4. **Generated programs have one RWX `PT_LOAD` segment.** This is the
   deliberate trade-off of `ld --nmagic` (about 10× smaller binaries). It is not
   a correctness bug, but it is a hardening regression compared with separate
   `R`/`RW` segments. Keep it documented; do not "fix" it silently.
5. Already fixed and covered: wrapped-lap loop folding, EINTR retries, atomic
   output via `create_new` + `rename`, validated configs, interpreter budget
   charged only for executed commands.

## Result file format

Every lane writes `docs/optimizations/results/<lane>.md`:

```md
# Lane NN — <name>

Base commit: <sha>
Candidate commit: <sha or "working tree">
Compiler: <path>  Flags: -O1

## Before / after

<table from tools/bench.py --baseline ...>

## Correctness

- cargo fmt --check: pass
- cargo clippy --all-targets -- -D warnings: pass
- cargo test --tests: 75 lib + 31 CLI + 2 differential, pass
- cargo test --release --tests: pass
- fuzz (default tape, 32-cell tape): pass

## Notes

- what changed, what did not, any remaining trade-off
- exact commands used for the numbers
```

Do not edit another lane's result file. If a lane is not run, its result file is
simply absent.
