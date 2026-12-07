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
        OptLevel::O1 => fold_group(raw, cfg),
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
    if moves_only {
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

    if let Some(kind) = analyse_loop(&body, cfg) {
        return Op::new(kind, src);
    }
    Op::new(Kind::Loop(fold_group(body, cfg)), src)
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
            Raw::Add(delta, _) => {
                let off = cur.rem_euclid(tape);
                match cells.iter_mut().find(|(other, _)| *other == off) {
                    Some((_, total)) => *total += delta,
                    None => cells.push((off, *delta)),
                }
            }
            Raw::Move(delta, _) => cur += delta,
            // I/O and nested loops keep the loop intact.
            Raw::Out(_) | Raw::In(_) | Raw::Loop(_, _) => return None,
        }
    }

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
    for (off, delta) in cells {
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
        assert_eq!(
            ops("[>>>]"),
            vec![Kind::Scan {
                stride: 3,
                target: 0
            }]
        );
        assert_eq!(
            ops("[<<<<<<<<<]"),
            vec![Kind::Scan {
                stride: -9,
                target: 0
            }]
        );
    }

    #[test]
    fn does_not_scan_whole_laps() {
        // On a 16-cell tape `[>` x16 `]` cannot move the pointer at all: it is
        // an ordinary loop that only terminates when the cell is zero.
        let cfg = small_tape(16);
        let source = format!("[{}]", ">".repeat(16));
        assert!(matches!(ops_with(&source, &cfg)[0], Kind::Loop(_)));

        // The same source is a 16-lap scan on the default 65,536-cell tape.
        assert_eq!(
            ops(&source),
            vec![Kind::Scan {
                stride: 16,
                target: 0
            }]
        );
    }

    #[test]
    fn scan_stride_keeps_the_movement_semantics() {
        // A run longer than the tape stays a scan; the backend applies the
        // mask, so a stride of 19 on 16 cells is the same as 3.
        let cfg = small_tape(16);
        let source = format!("[{}]", ">".repeat(19));
        assert_eq!(
            ops_with(&source, &cfg),
            vec![Kind::Scan {
                stride: 19,
                target: 0
            }]
        );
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
