# Lane 02 — IR fusion and peephole

**Owned files:** `src/ir/lower.rs`, `src/ir/opt.rs` (including their test
modules), `docs/optimizations/results/02-ir.md`.

**Do not edit:** `src/backend/*`, `src/ir/parse.rs`, `src/ir/mod.rs`,
`src/cli.rs`, `src/lib.rs`, `Cargo.toml`, `Makefile`, `README.md`, `tests/*`,
`tools/*`, `bench/*`.

**Goal:** reduce the number of IR operations and generated instructions for
straight-line pointer/write soup (`>+<+`, full-lap moves, redundant stores)
without changing a single output byte. This is a modest but safe win; the large
size win is Lane 01.

Baseline: 2,769 ops for `tictactoe.bf`, 1,955 for `a134393.bf`.

## B1. Normalise a pending run as a set of cell writes

`flush` in `src/ir/lower.rs` only fuses *adjacent* `Add`/`Move` pairs. Runs like
`>+>+<+<` or `>><<` keep every intermediate move. Inside one pending run there
is no I/O and no loop, so the only observable results are:

- the final value of each touched cell;
- the final pointer offset;
- (under `-g`) the trace points, which are already approximate at `-O1`.

Rewrite `flush` to:

1. Walk the pending chain, keeping a running pointer `cur` in `i64`.
2. For each `Raw::Add(delta, src)`, add `delta` to the entry for
   `cur.rem_euclid(tape)` (wrap the offset). Keep the source offset of the
   first add that touched that cell.
3. For each `Raw::Move(delta, _)`, update `cur`.
4. Emit the aggregated writes in first-touch order:
   - a `Move` to the cell when not already there (delta mod tape; skip `0`),
   - an `Add(total mod 256)` when the total is nonzero (skip zero).
5. Finally move from the last emitted offset to `cur.rem_euclid(tape)` when
   they differ.

Sketch:

```rust
let tape = i64::from(cfg.semantics.tape_cells);
let mut cur = 0i64;
let mut cells: Vec<(i64, i64, u32)> = Vec::new(); // offset, total, src

for op in pend.drain(..) {
    match op {
        Raw::Add(delta, src) => {
            let off = cur.rem_euclid(tape);
            match cells.iter_mut().find(|(other, ..)| *other == off) {
                Some((_, total, _)) => *total += delta,
                None => cells.push((off, delta, src)),
            }
        }
        Raw::Move(delta, _) => cur += delta,
        _ => unreachable!(),
    }
}
```

Then emit. `here` starts at `0`, the pointer at the start of the run; if the
final pointer equals `here` after the last write, no final move is needed.

Why it is safe:

- Adds on different cells commute; any order is correct.
- Adds on the same cell are summed modulo 256, which is exactly sequential
  wrapping.
- Wrapping the offset before lookup is the same rule `analyse_loop` already uses
  for wrapped laps; two paths that alias onto one cell must contribute to one
  total.
- The final move preserves the pointer position the rest of the program expects.
- `flush` never sees `Out`, `In` or `Loop`, so no side effect is reordered.

Examples (default tape):

| source | current ops | expected ops |
|--------|-------------|--------------|
| `>><<` | `Move(2), Move(-2)` | none |
| `>+>+<+<` | 3 adds + 4 moves | `Move(1), Add(2), Move(1), Add(1), Move(-2)` |
| `+` `>`×16 `+` on a 16-cell tape | `Add(1), Add(1)` | `Add(2)` |
| `>+<+` | `Move(1), Add(1), Move(-1), Add(1)` | unchanged (two different cells) |

Keep source offsets on the first contributing command so `-g` still points at
something meaningful. Do not apply the normalisation at `-O0`; `naive` must
stay one op per command.

## B2. Peephole completions

In `peephole` (`src/ir/opt.rs`):

- Drop `Kind::Add(0)` defensively.
- Merge adjacent `Kind::Add(a)` + `Kind::Add(b)` into `Add(a + b mod 256)`;
  drop the result when it is `0`.
- Drop a `Kind::Clear` immediately after a `Kind::MulAdd`: the multiply-add
  already stores zero into the current cell. Do **not** drop a `Set` or `Add`
  after a `MulAdd`; those are live (the cell is zero at that point).
- If a `MulAdd` ends up with an empty target list, emit `Kind::Clear`.
- Do not add dead-store elimination across `Loop`/`In`/`Out`. Reads matter:
  a `MulAdd` reads the current cell, and `In` consumes input even if the cell is
  overwritten.
- Keep the existing `Set`/`Clear`/`Add` tail logic and multiply-add target
  summing; they already handle duplicate wrapped targets.

This pass runs after lowering, so these merges can still appear after
`analyse_loop` and the B1 normalisation.

## Tests

Add unit tests in the existing modules (use `ops(...)` and `kinds(...)`):

- `cancel_a_whole_lap`: on a 16-cell tape, `+` followed by 16 `>` and `+`
  lowers to `[Add(2)]`.
- `aggregate_revisited_cells`: `>+>+<+<` produces the five-op sequence above.
- `remove_pure_movement`: `>><<` produces no ops.
- `do_not_cross_io`: `>+.<` keeps the `Out` between the writes (no merge).
- `do_not_cross_a_loop`: `>+[->+<]<+` does not merge the outer adds.
- `clear_after_mul_add_is_dead`:
  `ops("[->+<][-]")` has one `MulAdd` and no `Clear`.
- `empty_mul_add_is_a_clear`.
- `adjacent_adds_merge`: a synthetic `Add(1), Add(2)` becomes `Add(3)`, and
  `Add(255), Add(1)` becomes `Add(0)` (dropped).

Also keep the existing `wrapped_laps_match_the_interpreter_on_a_small_tape`
differential test passing; it is the oracle for wrapped offsets.

## Validation and report

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --tests
cargo test --release --tests
cargo build --release
python3 tools/fuzz.py --cases 200 --seed 31 --compiler target/release/BrainFuck
python3 tools/fuzz.py --cases 100 --seed 32 --tape-cells 32 \
  --compiler target/release/BrainFuck
```

Measure before and after with the ledger:

```sh
python3 tools/bench_history.py record --label lane-02-before
# edit and build
python3 tools/bench_history.py record --label lane-02-after --allow-dirty
python3 tools/bench_history.py compare \
  bench/results/<lane-02-before>.json bench/results/<lane-02-after>.json
```

Report the `ops` column, generated sizes and `loop.bf`/`fold.bf` times. A
2–8% operation reduction on the large examples is a good outcome; do not chase
more by weakening the correctness rules.

Write `docs/optimizations/results/02-ir.md`.

## Acceptance criteria

- No output difference in the suite, differential tests or fuzz runs, including
  small tapes.
- `-O0` IR is unchanged (one op per command).
- `tictactoe`/`a134393` ops decrease, or a clear explanation of why not.
- No dependency change; no edits outside the owned files.
