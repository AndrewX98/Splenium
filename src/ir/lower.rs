//! Raw tree to IR: run fusion and loop folding.
//!
//! At [`OptLevel::O1`] this is where the Brainfuck-specific optimizations live:
//!
//! * straight-line runs are aggregated into one write per touched cell plus the
//!   movement needed to reach those cells and the run's final position,
//! * loops are analysed statically (`[->+++<]`, `[-]`, `[+]`, ...) and turned
//!   into straight-line multiply-adds,
//! * everything else becomes a real loop.
//!
//! At [`OptLevel::O0`] the tree is translated one command at a time, with no
//! fusion and no loop analysis, which is handy when reading the assembly.
//!
//! Each produced operation inherits a source offset: the first command of a
//! fused run, or the `[` of a folded loop.

use super::parse::Raw;
use super::{Kind, Op};
use crate::config::{Config, OptLevel};

/// Lower a raw tree into IR according to `cfg.opt_level`.
pub(crate) fn lower(raw: Vec<Raw>, cfg: &Config) -> Vec<Op> {
    match cfg.opt_level {
        OptLevel::O0 => naive(raw, cfg),
        OptLevel::O1 | OptLevel::O2 => fold_group(raw, cfg),
    }
}

/// One IR op per command: no fusion, no loop folding.
fn naive(raw: Vec<Raw>, cfg: &Config) -> Vec<Op> {
    let tape = i64::from(cfg.semantics.tape_cells);

    raw.into_iter()
        .map(|op| match op {
            Raw::Add(delta, src) => Op::new(Kind::Add(delta.rem_euclid(256) as u8), src),
            Raw::Move(delta, src) => Op::new(Kind::Move(delta.rem_euclid(tape) as u16), src),
            Raw::Out(src) => Op::new(Kind::Out, src),
            Raw::In(src) => Op::new(Kind::In, src),
            Raw::Loop(body, src) => Op::new(Kind::Loop(naive(body, cfg)), src),
        })
        .collect()
}

/// Fold one nesting level of the raw tree into IR.
fn fold_group(raw: Vec<Raw>, cfg: &Config) -> Vec<Op> {
    let mut out: Vec<Op> = Vec::with_capacity(raw.len());
    let mut pend: Vec<Raw> = Vec::new();

    for op in raw {
        match op {
            Raw::Add(_, _) | Raw::Move(_, _) => pend.push(op),
            Raw::Out(src) => {
                flush(&mut out, &mut pend, cfg);
                out.push(Op::new(Kind::Out, src));
            }
            Raw::In(src) => {
                flush(&mut out, &mut pend, cfg);
                out.push(Op::new(Kind::In, src));
            }
            Raw::Loop(body, src) => {
                flush(&mut out, &mut pend, cfg);
                out.push(fold_loop(body, src, cfg));
            }
        }
    }
    flush(&mut out, &mut pend, cfg);

    out
}

/// Emit a pending run as a set of cell writes.
///
/// A run contains no I/O and no loops, so its only observable results are the
/// final value of each touched cell, the final pointer offset and (for `-g`) the
/// trace points. That lets us aggregate every write per cell, drop cells whose
/// writes cancel, and drop movements that are not needed to reach a write or the
/// final position.
///
/// The pointer starts the run at offset zero; `cur` is its running position.
fn flush(out: &mut Vec<Op>, pend: &mut Vec<Raw>, cfg: &Config) {
    let tape = i64::from(cfg.semantics.tape_cells);
    // (wrapped cell offset, total delta, source of the first write to it), in
    // first-touch order.
    let mut cells: Vec<(i64, i64, u32)> = Vec::with_capacity(pend.len());
    let mut cur = 0i64;
    let mut move_src: Option<u32> = None;

    for op in pend.drain(..) {
        match op {
            Raw::Add(delta, src) => {
                let offset = cur.rem_euclid(tape);
                match cells.iter_mut().find(|(other, ..)| *other == offset) {
                    Some((_, total, _)) => *total += delta,
                    None => cells.push((offset, delta, src)),
                }
            }
            Raw::Move(delta, src) => {
                move_src.get_or_insert(src);
                cur += delta;
            }
            // `flush` only ever sees pointer/current-cell ops.
            Raw::Out(_) | Raw::In(_) | Raw::Loop(_, _) => unreachable!("not a pending op"),
        }
    }

    let mut here = 0i64;
    for (offset, total, src) in cells {
        let delta = total.rem_euclid(256) as u8;
        if delta == 0 {
            // The writes cancel; only reaching the cell would cost an op.
            continue;
        }
        if offset != here {
            let step = (offset - here).rem_euclid(tape);
            if step != 0 {
                // `move_src` is always set here: a cell other than `here` can
                // only be touched after a move. Fall back to the write source.
                out.push(Op::new(Kind::Move(step as u16), move_src.unwrap_or(src)));
            }
            here = offset;
        }
        out.push(Op::new(Kind::Add(delta), src));
    }

    let target = cur.rem_euclid(tape);
    if target != here {
        let step = (target - here).rem_euclid(tape);
        out.push(Op::new(Kind::Move(step as u16), move_src.unwrap_or(0)));
    }
}

fn fold_loop(body: Vec<Raw>, src: u32, cfg: &Config) -> Op {
    // A loop whose body is only pointer moves is a scan: `[>]`, `[<]`,
    // `[>>>>>>>>>]`. The parser emits one `Raw::Move` per command, so a run
    // such as `>>>` arrives as three nodes; only their sum matters because
    // nothing observably happens between them.
    //
    // This must be recognised before `analyse_loop`, which rejects it because
    // the pointer does not return to the control cell. A net move that is a
    // whole number of tape laps leaves the pointer where it started, so it is
    // *not* a scan; fall through and keep it as a loop.
    let mut delta = 0i64;
    let mut moves_only = !body.is_empty();
    for op in &body {
        match op {
            Raw::Move(d, _) => delta += d,
            _ => {
                moves_only = false;
                break;
            }
        }
    }
    // Only stride ±1 gets the dedicated scan code shape. Wider strides need a
    // block-unrolled loop at every source site; on a scan-heavy program such as
    // mandelbrot (105 stride-9 scans) that almost doubles the binary for a few
    // percent of run time. Wider scans stay a compact two-op `Loop`.
    if moves_only && (delta == 1 || delta == -1) {
        let tape = i64::from(cfg.semantics.tape_cells);
        if delta.rem_euclid(tape) != 0 {
            return Op::new(
                Kind::Scan {
                    stride: delta as i16,
                    target: 0,
                },
                src,
            );
        }
    }

    // Fast path: a body without nested loops (and the single nested-loop
    // unwrap, `[[-]]`) folds straight from the raw tree.
    if let Some(kind) = analyse_loop(&body, cfg) {
        return Op::new(kind, src);
    }

    // Bottom-up: lower the body first, so inner loops become straight-line
    // `Clear`/`MulAdd` operations, then try to summarize that IR. If it can not
    // be summarized, the lowered body is still better than the raw tree: it
    // contains no runtime inner loop.
    let lowered = fold_group(body, cfg);
    if let Some(kind) = analyse_lowered(&lowered, cfg) {
        return Op::new(kind, src);
    }
    Op::new(Kind::Loop(lowered), src)
}

/// Try to collapse a loop into straight-line code.
///
/// The loop is modelled as `while cell != 0 { cell += k; target[j] += d[j]; }`.
/// Such a loop runs exactly `t` times where `t = -v * k^-1 (mod 256)`, `v` being
/// the cell value, so `target[j] += v * (m * d[j])` with `m = -k^-1 (mod 256)`.
/// This requires `k` to be odd (otherwise the loop may not terminate at all for
/// some values of `v`) and the pointer to end where it started.
fn analyse_loop(body: &[Raw], cfg: &Config) -> Option<Kind> {
    // `[[-]]` runs its body once and then finds the control cell clear, so the
    // outer loop has exactly the effect of the inner one. This covers `[[-]]`,
    // `[[+]]`, and `[[->+<]]` alike.
    if let [Raw::Loop(inner, _)] = body
        && let Some(kind) = analyse_loop(inner, cfg)
    {
        return Some(kind);
    }

    let tape = i64::from(cfg.semantics.tape_cells);

    // (offset, delta) pairs, with offsets already wrapped onto the tape. A body
    // that moves a whole lap and then writes the cell it started from must
    // contribute to the *control* cell, not to a distinct phantom offset.
    let mut cells: Vec<(i64, i64)> = Vec::new();
    let mut cur: i64 = 0;

    for op in body {
        match op {
            Raw::Add(delta, _) => add_delta(&mut cells, cur.rem_euclid(tape), *delta),
            Raw::Move(delta, _) => cur += delta,
            // I/O and nested loops keep the loop intact.
            Raw::Out(_) | Raw::In(_) | Raw::Loop(_, _) => return None,
        }
    }

    summarize(&cells, cur, tape)
}

/// Try to collapse an already-lowered loop body into straight-line code.
///
/// [`fold_group`] has turned any nested loops into `Clear`/`MulAdd` already, so
/// this can fold shapes the raw analysis refuses. Two shapes are recognized:
///
/// * a body that clears the control cell and only writes other cells through
///   that clearing `MulAdd`; the outer loop then runs its body exactly once
///   whenever it runs at all, so it has the same effect as the clearing op;
/// * a body whose effect is a constant step on the control cell plus constant
///   deltas on other cells (the same linear model as [`analyse_loop`]).
///
/// A `MulAdd` away from the control cell reads a cell whose value is not the
/// loop control, so its contribution is not constant across iterations; such a
/// body is left as a runtime loop. That is still a win, because the inner loop
/// has already been replaced by straight-line code.
fn analyse_lowered(ops: &[Op], cfg: &Config) -> Option<Kind> {
    if let Some(kind) = analyse_once(ops, cfg) {
        return Some(kind);
    }
    analyse_linear(ops, cfg)
}

/// Summarize a body that is guaranteed to run at most once.
///
/// This covers bodies such as `[[-][-]]` and `[[->+<][-]]`, whose inner loops
/// have already been lowered, and generalizes the raw `[[-]]` unwrap. It also
/// recognizes a counting loop whose only side effects on other cells are
/// idempotent: `[>>[-]<<-]` clears a different cell and then counts down, so
/// running the body once is the same as running it to completion, but only
/// when the control cell was nonzero to begin with.
fn analyse_once(ops: &[Op], cfg: &Config) -> Option<Kind> {
    let tape = i64::from(cfg.semantics.tape_cells);
    let mut cur: i64 = 0;
    // Control-cell adds before the clearing op. A `MulAdd` reads the control
    // cell, so these must cancel for it to match the outer loop's `MulAdd`.
    let mut control_before: i64 = 0;
    let mut control_cleared = false;
    let mut after_clearing = false;
    // Cells other than the control that the body clears. Clearing them is
    // idempotent, so the loop needs at most one iteration, but the clear must
    // still be skipped when the control cell starts at zero.
    let mut guard_clears: Vec<u16> = Vec::new();
    let mut mul_add: Option<Kind> = None;

    for op in ops {
        match &op.kind {
            Kind::Add(delta) => {
                if cur.rem_euclid(tape) == 0 {
                    if after_clearing {
                        // Only a no-op keeps the control cell at zero.
                        if *delta != 0 {
                            return None;
                        }
                    } else {
                        control_before += i64::from(*delta);
                    }
                } else {
                    // The write happens once, which the loop summary (scaled by
                    // the control value) can not express.
                    return None;
                }
            }
            Kind::Move(delta) => cur += i64::from(*delta),
            Kind::Clear => {
                if cur.rem_euclid(tape) == 0 {
                    control_cleared = true;
                    after_clearing = true;
                } else {
                    guard_clears.push(cur.rem_euclid(tape) as u16);
                }
            }
            Kind::Set(value) => {
                if cur.rem_euclid(tape) == 0 {
                    if *value != 0 {
                        // A non-zero store leaves the loop running, so the body
                        // is not guaranteed to execute exactly once.
                        return None;
                    }
                    control_cleared = true;
                    after_clearing = true;
                } else if *value == 0 {
                    guard_clears.push(cur.rem_euclid(tape) as u16);
                } else {
                    // Idempotent, but not a clear: leave the loop intact rather
                    // than introduce a second guarded-store form.
                    return None;
                }
            }
            Kind::MulAdd(targets) => {
                if cur.rem_euclid(tape) != 0 {
                    // Depends on a non-control cell's value.
                    return None;
                }
                if after_clearing {
                    // Reads the control cell after it was zeroed: no targets
                    // are written, so this is a no-op.
                    continue;
                }
                // A body that also clears another cell is not a plain
                // `MulAdd`; the clears would have to be guarded separately.
                if !guard_clears.is_empty() {
                    return None;
                }
                // The inner loop read `v + control_before`; it matches the
                // outer loop's `MulAdd` only when the earlier adds cancel.
                if control_before.rem_euclid(256) != 0 {
                    return None;
                }
                // A target on the control cell would be zeroed immediately.
                if targets
                    .iter()
                    .any(|(offset, _)| i64::from(*offset).rem_euclid(tape) == 0)
                {
                    return None;
                }
                mul_add = Some(if targets.is_empty() {
                    Kind::Clear
                } else {
                    Kind::MulAdd(targets.clone())
                });
                control_cleared = true;
                after_clearing = true;
            }
            // I/O is observable, and a surviving loop was not folded. Nest
            // summaries are produced after lowering, so they can not appear
            // here; reject them like any other unknown effect.
            Kind::Out
            | Kind::OutConst(_)
            | Kind::In
            | Kind::Loop(_)
            | Kind::Scan { .. }
            | Kind::TableAdd(_)
            | Kind::GuardedClear(_) => {
                return None;
            }
        }
    }

    if cur.rem_euclid(tape) != 0 {
        return None;
    }

    // A `MulAdd` and a separate guarded clear can not be combined: the
    // `MulAdd` would run once while the clear is conditional on the control.
    if mul_add.is_some() && !guard_clears.is_empty() {
        return None;
    }
    if let Some(kind) = mul_add {
        return Some(kind);
    }

    if control_cleared {
        if guard_clears.is_empty() {
            return Some(Kind::Clear);
        }
    } else {
        let step = control_before.rem_euclid(256) as u8;
        if step.is_multiple_of(2) {
            // The control cell may never reach zero from some starting values.
            return None;
        }
        if guard_clears.is_empty() {
            // `[+]`-style: the body only advances the control cell, so the
            // observable effect is exactly `Clear`.
            return Some(Kind::Clear);
        }
    }

    guard_clears.sort_unstable();
    guard_clears.dedup();
    Some(Kind::GuardedClear(guard_clears))
}

/// Linear analysis of a lowered body: constant control step, constant deltas
/// elsewhere. Only `Add`/`Move` are constant contributions; every other op is
/// rejected (see [`analyse_once`] for bodies whose control cell is zeroed).
fn analyse_linear(ops: &[Op], cfg: &Config) -> Option<Kind> {
    let tape = i64::from(cfg.semantics.tape_cells);
    let mut cells: Vec<(i64, i64)> = Vec::new();
    let mut cur: i64 = 0;

    for op in ops {
        match &op.kind {
            Kind::Add(delta) => add_delta(&mut cells, cur.rem_euclid(tape), i64::from(*delta)),
            Kind::Move(delta) => cur += i64::from(*delta),
            // `Clear`/`Set` overwrite a cell, a `MulAdd` reads one, I/O is
            // observable and a surviving loop is not straight-line: none of
            // them is a constant per-iteration contribution.
            Kind::Clear
            | Kind::GuardedClear(_)
            | Kind::Set(_)
            | Kind::MulAdd(_)
            | Kind::TableAdd(_)
            | Kind::Out
            | Kind::OutConst(_)
            | Kind::In
            | Kind::Loop(_)
            | Kind::Scan { .. } => {
                return None;
            }
        }
    }

    summarize(&cells, cur, tape)
}

/// Add `delta` to the accumulated write for `offset`, preserving first-touch
/// order.
fn add_delta(cells: &mut Vec<(i64, i64)>, offset: i64, delta: i64) {
    match cells.iter_mut().find(|(other, _)| *other == offset) {
        Some((_, total)) => *total += delta,
        None => cells.push((offset, delta)),
    }
}

/// Turn per-cell deltas into the summary of a loop.
///
/// The pointer must end on its starting cell (possibly after whole laps) and
/// the control step must be odd. `m = -step^-1 (mod 256)` converts the control
/// value into an iteration count, so every other cell's delta is scaled by `m`.
fn summarize(cells: &[(i64, i64)], cur: i64, tape: i64) -> Option<Kind> {
    // The pointer has to be back on its starting cell when the body ends. It may
    // have travelled a whole number of laps in the meantime.
    if cur.rem_euclid(tape) != 0 {
        return None;
    }

    let step = cells
        .iter()
        .find(|(off, _)| *off == 0)
        .map(|(_, total)| *total)
        .unwrap_or(0)
        .rem_euclid(256) as u8;
    if step.is_multiple_of(2) {
        return None;
    }

    // m = -step^-1 (mod 256): converts the cell value into an iteration count.
    let inverse = (1u16..256)
        .find(|i| (step as u16 * i) % 256 == 1)
        .expect("odd numbers are invertible mod 256") as u8;
    let factor = inverse.wrapping_neg();

    let mut moves: Vec<(u16, u8)> = Vec::new();
    for &(off, delta) in cells {
        if off == 0 {
            continue;
        }
        let scaled = ((delta.rem_euclid(256) as u16 * factor as u16) % 256) as u8;
        if scaled == 0 {
            continue;
        }
        moves.push((off as u16, scaled));
    }

    if moves.is_empty() {
        return Some(Kind::Clear);
    }
    moves.sort_unstable();
    Some(Kind::MulAdd(moves))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::kinds;
    use crate::ir::op;
    use crate::ir::parse::parse;

    fn ops(src: &str) -> Vec<Kind> {
        kinds(&lower(parse(src).unwrap(), &Config::default()))
    }

    fn ops_with(src: &str, cfg: &Config) -> Vec<Kind> {
        kinds(&lower(parse(src).unwrap(), cfg))
    }

    fn small_tape(cells: u32) -> Config {
        Config {
            semantics: crate::config::Semantics {
                tape_cells: cells,
                ..crate::config::Semantics::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn fuses_runs() {
        assert_eq!(ops("+++"), vec![Kind::Add(3)]);
        assert_eq!(ops(">><<<"), vec![Kind::Move(65535)]);
        assert_eq!(ops("+-+"), vec![Kind::Add(1)]);
        assert_eq!(ops("><"), vec![]);
    }

    #[test]
    fn keeps_order_between_move_and_add() {
        assert_eq!(ops("+>+"), vec![Kind::Add(1), Kind::Move(1), Kind::Add(1)]);
    }

    #[test]
    fn cancel_a_whole_lap() {
        // A whole lap of movement returns to the same cell, so both adds land on
        // cell 0 and become one write; the movement itself is redundant.
        let cfg = small_tape(16);
        let source = format!("+{}+", ">".repeat(16));
        assert_eq!(ops_with(&source, &cfg), vec![Kind::Add(2)]);
    }

    #[test]
    fn aggregate_revisited_cells() {
        // Cell 1 is written on both passes; the intermediate `>` moves are kept
        // only where they are needed to reach a cell.
        assert_eq!(
            ops(">+>+<+<"),
            vec![
                Kind::Move(1),
                Kind::Add(2),
                Kind::Move(1),
                Kind::Add(1),
                Kind::Move(65534),
            ]
        );
    }

    #[test]
    fn remove_pure_movement() {
        // The pointer ends where it started and no cell was written.
        assert_eq!(ops(">><<"), vec![]);
    }

    #[test]
    fn do_not_cross_io() {
        // `Out` is observable, so the runs on either side stay separate.
        assert_eq!(
            ops(">+.<"),
            vec![Kind::Move(1), Kind::Add(1), Kind::Out, Kind::Move(65535)]
        );
    }

    #[test]
    fn do_not_cross_a_loop() {
        // The outer writes are on different cells anyway, but the loop must stay
        // between them rather than being aggregated over.
        assert_eq!(
            ops(">+[->+<]<+"),
            vec![
                Kind::Move(1),
                Kind::Add(1),
                Kind::MulAdd(vec![(1, 1)]),
                Kind::Move(65535),
                Kind::Add(1),
            ]
        );
    }

    #[test]
    fn clears_loops() {
        assert_eq!(ops("[-]"), vec![Kind::Clear]);
        assert_eq!(ops("[+]"), vec![Kind::Clear]);
        assert_eq!(ops("[---]"), vec![Kind::Clear]);
    }

    #[test]
    fn folds_copy_loops() {
        assert_eq!(ops("[->+<]"), vec![Kind::MulAdd(vec![(1, 1)])]);
        assert_eq!(ops("[->++<]"), vec![Kind::MulAdd(vec![(1, 2)])]);
        assert_eq!(ops("[->+>++<<]"), vec![Kind::MulAdd(vec![(1, 1), (2, 2)])]);
    }

    #[test]
    fn folds_loops_that_move_the_pointer() {
        // `[->>+<<]`: two cells to the right.
        assert_eq!(ops("[->>+<<]"), vec![Kind::MulAdd(vec![(2, 1)])]);
        // `[->-<]`: one cell to the right, subtracting.
        assert_eq!(ops("[->-<]"), vec![Kind::MulAdd(vec![(1, 255)])]);
        // Wrapping offsets stay wrapped.
        assert_eq!(ops("[<->-]"), vec![Kind::MulAdd(vec![(65535, 255)])]);
    }

    #[test]
    fn handles_odd_step_sizes() {
        // `[+++...]` runs `(256 - v) * 85` times, so targets scale by 85.
        assert_eq!(ops("[+++>+<]"), vec![Kind::MulAdd(vec![(1, 85)])]);
    }

    #[test]
    fn leaves_non_terminating_loops_alone() {
        // Even steps may loop forever, so they must stay real loops.
        assert!(matches!(ops("[>++<]")[0], Kind::Loop(_)));
        assert!(matches!(ops("[>>++]<<")[0], Kind::Loop(_)));
    }

    #[test]
    fn wrapped_offsets_contribute_to_the_control_cell() {
        // With a 16-cell tape, `>` × 16 is the same cell as the loop's control.
        // Its `++` has to join the control-cell step instead of being discarded.
        let cfg = small_tape(16);
        let source = format!("+[{}++{}+>+<]", ">".repeat(16), "<".repeat(16));
        assert_eq!(
            ops_with(&source, &cfg),
            vec![Kind::Add(1), Kind::MulAdd(vec![(1, 85)])]
        );
    }

    #[test]
    fn wrapped_offsets_that_alias_a_target_are_summed() {
        // Two writes land on cell 1 once the 16-cell tape wraps: +1 at offset 1
        // and +1 at offset 17.
        let cfg = small_tape(16);
        let source = format!("[->+{}+{}<]", ">".repeat(16), "<".repeat(16));
        assert_eq!(ops_with(&source, &cfg), vec![Kind::MulAdd(vec![(1, 2)])]);
    }

    #[test]
    fn folds_a_body_that_returns_after_a_whole_lap() {
        // The pointer ends at offset 16, which is cell 0 on a 16-cell tape.
        let cfg = small_tape(16);
        let source = format!("[{} -]", ">".repeat(16));
        assert_eq!(ops_with(&source, &cfg), vec![Kind::Clear]);
    }

    #[test]
    fn folds_a_loop_whose_only_body_is_a_folding_loop() {
        // The outer test finds the control cell clear after one inner run.
        assert_eq!(ops("[[-]]"), vec![Kind::Clear]);
        assert_eq!(ops("[[+]]"), vec![Kind::Clear]);
        assert_eq!(ops("[[->+<]]"), vec![Kind::MulAdd(vec![(1, 1)])]);
    }

    #[test]
    fn folds_nested_loops_bottom_up() {
        // The inner loops fold first, so the outer body is straight-line IR and
        // the clear at the end lets the outer loop run exactly once.
        assert_eq!(ops("[[-][-]]"), vec![Kind::Clear]);
        assert_eq!(ops("[[->+<][-]]"), vec![Kind::MulAdd(vec![(1, 1)])]);
        assert_eq!(
            ops("[[->+>+<<][-]]"),
            vec![Kind::MulAdd(vec![(1, 1), (2, 1)])]
        );
    }

    #[test]
    fn counts_down_with_an_idempotent_side_effect_once() {
        // `[>>[-]<<-]` clears cell +2 and counts the control cell down. The
        // clear is idempotent, so the loop needs at most one iteration, but it
        // must still be skipped when the control cell starts at zero.
        assert_eq!(ops("[>>[-]<<-]"), vec![Kind::GuardedClear(vec![2])]);
        // A loop whose body reads another cell is not a pure idempotent side
        // effect and stays a runtime loop.
        assert!(matches!(ops("+[>>[->+<]<<-]")[1], Kind::Loop(_)));
    }

    #[test]
    fn control_adds_before_a_clear_do_not_block_folding() {
        // `+[-]` zeroes the control cell on the only iteration, so the outer
        // loop is still a plain clear.
        assert_eq!(ops("[+[-]]"), vec![Kind::Clear]);
        // An add *after* the clear leaves the control cell non-zero, so the
        // loop is not known to run once and must stay.
        assert!(matches!(ops("[[-]+]")[0], Kind::Loop(_)));
    }

    #[test]
    fn keeps_a_nested_loop_when_the_inner_effect_is_not_constant() {
        // The inner loop runs on cell 1, not on the outer control cell. Its
        // result depends on cell 1's value, which the outer summary can not
        // express, so only the inner loop is folded.
        assert_eq!(
            ops("[->[->+<]<]"),
            vec![Kind::Loop(vec![
                op(Kind::Add(255)),
                op(Kind::Move(1)),
                op(Kind::MulAdd(vec![(1, 1)])),
                op(Kind::Move(65535)),
            ])]
        );
    }

    #[test]
    fn folds_the_benchmark_fold_program_bottom_up() {
        // `bench/fold.bf` is four nested loops. The innermost `[>+<-]` folds to
        // `MulAdd`; the three outer loops still depend on a neighbour and stay
        // runtime loops, but no longer contain a runtime loop themselves.
        fn count(ops: &[Op], predicate: fn(&Kind) -> bool) -> usize {
            ops.iter()
                .map(|op| {
                    let mut total = usize::from(predicate(&op.kind));
                    if let Kind::Loop(body) = &op.kind {
                        total += count(body, predicate);
                    }
                    total
                })
                .sum()
        }

        let lowered = lower(
            parse(include_str!("../../bench/fold.bf")).unwrap(),
            &Config::default(),
        );
        assert_eq!(count(&lowered, |kind| matches!(kind, Kind::Loop(_))), 3);
        assert_eq!(count(&lowered, |kind| matches!(kind, Kind::MulAdd(_))), 1);
    }

    #[test]
    fn leaves_io_and_nested_loops_alone() {
        assert!(matches!(ops("[.[-]]")[0], Kind::Loop(_)));
        // A loop whose body moves the pointer and also writes is not a scan.
        assert!(matches!(ops("[>>+]")[0], Kind::Loop(_)));
    }

    #[test]
    fn lowers_pure_move_loops_to_scans() {
        assert_eq!(
            ops("[>]"),
            vec![Kind::Scan {
                stride: 1,
                target: 0
            }]
        );
        assert_eq!(
            ops("[<]"),
            vec![Kind::Scan {
                stride: -1,
                target: 0
            }]
        );
        // Wider strides stay a compact loop: see the size note in `fold_loop`.
        assert!(matches!(ops("[>>>]")[0], Kind::Loop(_)));
        assert!(matches!(ops("[<<<<<<<<<]")[0], Kind::Loop(_)));
    }

    #[test]
    fn does_not_scan_whole_laps() {
        // On a 16-cell tape `[>` x16 `]` cannot move the pointer at all: it is
        // an ordinary loop that only terminates when the cell is zero.
        let cfg = small_tape(16);
        let source = format!("[{}]", ">".repeat(16));
        assert!(matches!(ops_with(&source, &cfg)[0], Kind::Loop(_)));

        // The same source is a 16-lap move on the default 65,536-cell tape;
        // it is not a ±1 scan, so it stays a loop.
        assert!(matches!(ops(&source)[0], Kind::Loop(_)));
    }

    #[test]
    fn wide_stride_stays_a_loop() {
        // Only ±1 scans use the dedicated node. A stride of 19 on 16 cells is
        // still a pure-move loop; leaving it compact avoids a code-size blowup.
        let cfg = small_tape(16);
        let source = format!("[{}]", ">".repeat(19));
        assert!(matches!(ops_with(&source, &cfg)[0], Kind::Loop(_)));
    }

    #[test]
    fn scans_are_not_folded_into_something_that_terminates() {
        // `[>]` may scan forever when the tape has no zero. It must stay a
        // scan (a looping construct), never become straight-line code.
        let lowered = ops("[>]");
        assert_eq!(lowered.len(), 1);
        assert!(matches!(lowered[0], Kind::Scan { .. }));
        // An even-step loop is still a loop: only pure moves become scans.
        assert!(matches!(ops("[>++]")[0], Kind::Loop(_)));
    }

    #[test]
    fn unoptimized_lowering_keeps_every_command() {
        let cfg = Config {
            opt_level: OptLevel::O0,
            ..Config::default()
        };
        assert_eq!(
            kinds(&lower(parse("++[->+<]").unwrap(), &cfg)),
            vec![
                Kind::Add(1),
                Kind::Add(1),
                Kind::Loop(vec![
                    op(Kind::Add(255)),
                    op(Kind::Move(1)),
                    op(Kind::Add(1)),
                    op(Kind::Move(65535)),
                ]),
            ]
        );
    }

    #[test]
    fn uses_the_configured_tape_size_for_wrapping() {
        let cfg = Config {
            semantics: crate::config::Semantics {
                tape_cells: 16,
                ..crate::config::Semantics::default()
            },
            ..Config::default()
        };
        assert_eq!(
            kinds(&lower(parse("<<<").unwrap(), &cfg)),
            vec![Kind::Move(13)]
        );
    }

    #[test]
    fn fused_runs_keep_the_first_offset() {
        let lowered = lower(parse("  +++").unwrap(), &Config::default());
        assert_eq!(lowered[0].src, 2);
    }

    #[test]
    fn folded_loops_point_at_the_bracket() {
        let lowered = lower(parse("+ [->+<]").unwrap(), &Config::default());
        assert_eq!(lowered[1].src, 2);
    }
}
