//! IR-to-IR optimization passes.
//!
//! A pass is just a function over a program, wrapped in the small [`Pass`]
//! trait so passes can be named and ordered by a [`PassManager`]. Adding an
//! optimization means adding a type here and listing it in [`passes`]; nothing
//! else in the compiler has to change.
//!
//! Passes may drop or merge operations. A merged operation keeps the source
//! offset of the earlier one, so the `-g` code pointer points at the first
//! command that contributed to it.

use super::fold::Fold;
use super::{Kind, Op};
use crate::config::{Config, OptLevel};

/// A single rewrite of the whole program.
pub trait Pass {
    /// Short name, for diagnostics and future `--debug-passes` style output.
    fn name(&self) -> &'static str;

    /// Rewrite `program`. Implementations may assume `program` was produced by
    /// the lowering stage or by an earlier pass at the same optimization level.
    fn run(&self, program: Vec<Op>, cfg: &Config) -> Vec<Op>;
}

/// Ordered list of passes for one optimization level.
pub struct PassManager {
    passes: Vec<Box<dyn Pass>>,
}

impl PassManager {
    pub fn new(passes: Vec<Box<dyn Pass>>) -> Self {
        Self { passes }
    }

    /// Run every pass in order, feeding each one's output to the next.
    pub fn run(&self, mut program: Vec<Op>, cfg: &Config) -> Vec<Op> {
        for pass in &self.passes {
            program = pass.run(program, cfg);
        }
        program
    }

    /// The names of the passes this manager will run, in order.
    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.passes.iter().map(|pass| pass.name())
    }
}

/// The passes that make up an optimization level.
pub fn passes(level: OptLevel) -> PassManager {
    match level {
        OptLevel::O0 => PassManager::new(Vec::new()),
        // Folding runs last: it consumes the fused, peepholed stream and, when
        // it proves the whole program, replaces it with a constant blob.
        OptLevel::O1 | OptLevel::O2 => {
            PassManager::new(vec![Box::new(Peephole), Box::new(Fold::default())])
        }
    }
}

/// Local simplifications across an already-folded operation stream.
pub struct Peephole;

impl Pass for Peephole {
    fn name(&self) -> &'static str {
        "peephole"
    }

    fn run(&self, program: Vec<Op>, _cfg: &Config) -> Vec<Op> {
        peephole(program)
    }
}

fn peephole(ops: Vec<Op>) -> Vec<Op> {
    let mut out: Vec<Op> = Vec::with_capacity(ops.len());

    for op in ops {
        let src = op.src;

        match op.kind {
            Kind::Set(value) => {
                drop_dead_tail(&mut out);
                out.push(Op::new(Kind::Set(value), src));
            }
            Kind::Clear => {
                if matches!(out.last().map(|op| &op.kind), Some(Kind::MulAdd(_))) {
                    // A multiply-add already stores zero into the current cell.
                    continue;
                }
                drop_dead_tail(&mut out);
                out.push(Op::new(Kind::Clear, src));
            }
            Kind::Add(delta) => {
                if delta == 0 {
                    // A zero add is a no-op in every context.
                    continue;
                }
                if matches!(out.last().map(|op| &op.kind), Some(Kind::Set(_))) {
                    if let Some(Op {
                        kind: Kind::Set(value),
                        ..
                    }) = out.last_mut()
                    {
                        *value = value.wrapping_add(delta);
                    }
                } else if matches!(out.last().map(|op| &op.kind), Some(Kind::Clear)) {
                    // A clear followed by an add is just a store; keep the
                    // earlier position so the code pointer stays put.
                    let kept = out.pop().expect("just checked").src;
                    out.push(Op::new(Kind::Set(delta), kept));
                } else if matches!(out.last().map(|op| &op.kind), Some(Kind::MulAdd(_))) {
                    // The multiply-add consumed the current cell, so this add
                    // starts from zero. It can not absorb the multiply-add
                    // itself: that still writes the neighbouring cells.
                    out.push(Op::new(Kind::Set(delta), src));
                } else if matches!(out.last().map(|op| &op.kind), Some(Kind::Add(_))) {
                    // Adjacent adds on the current cell add modulo 256. The
                    // merged op keeps the earlier source offset.
                    let earlier = out.pop().expect("just checked");
                    let Kind::Add(previous) = earlier.kind else {
                        unreachable!("just checked");
                    };
                    let total = previous.wrapping_add(delta);
                    if total != 0 {
                        out.push(Op::new(Kind::Add(total), earlier.src));
                    }
                } else {
                    out.push(Op::new(Kind::Add(delta), src));
                }
            }
            Kind::MulAdd(mut moves) => {
                // Note: no dead-code elimination here. Unlike `Set`/`Clear`, a
                // multiply-add *reads* the current cell, so earlier writes to
                // it are live.
                moves.sort_unstable();
                // Two entries for one cell (possible after tape wrapping) add
                // their factors; dropping one would silently lose its write.
                let mut merged: Vec<(u16, u8)> = Vec::with_capacity(moves.len());
                for (offset, factor) in moves {
                    match merged.last_mut() {
                        Some((last, total)) if *last == offset => {
                            *total = total.wrapping_add(factor);
                        }
                        _ => merged.push((offset, factor)),
                    }
                }
                merged.retain(|(_, factor)| *factor != 0);
                if merged.is_empty() {
                    // An empty target list only zeroes the current cell, so it
                    // is exactly a clear (the earlier writes are dead).
                    if matches!(out.last().map(|op| &op.kind), Some(Kind::MulAdd(_))) {
                        continue;
                    }
                    drop_dead_tail(&mut out);
                    out.push(Op::new(Kind::Clear, src));
                } else {
                    out.push(Op::new(Kind::MulAdd(merged), src));
                }
            }
            Kind::OutConst(bytes) => {
                // Two adjacent constant writes are one write; this also keeps
                // the backend from emitting two tables for one blob.
                if let Some(Op {
                    kind: Kind::OutConst(previous),
                    ..
                }) = out.last_mut()
                {
                    previous.extend_from_slice(&bytes);
                } else {
                    out.push(Op::new(Kind::OutConst(bytes), src));
                }
            }
            Kind::Loop(body) => out.push(Op::new(Kind::Loop(peephole(body)), src)),
            // A scan only reads cells and changes the pointer. It neither
            // reads nor writes the current cell's value, so no peephole rule
            // applies across it; pass it through untouched.
            Kind::Scan { stride, target } => {
                out.push(Op::new(Kind::Scan { stride, target }, src));
            }
            other => out.push(Op::new(other, src)),
        }
    }

    out
}

/// Drop trailing ops whose only effect is on the current cell's value.
fn drop_dead_tail(out: &mut Vec<Op>) {
    while matches!(
        out.last().map(|op| &op.kind),
        Some(Kind::Set(_) | Kind::Add(_) | Kind::Clear)
    ) {
        out.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{kinds, op};

    /// Lower at `-O1` and run only the peephole pass. `build` would also run
    /// folding, which turns these small silent programs into empty output.
    fn ops(src: &str) -> Vec<Kind> {
        let cfg = Config::default();
        let lowered = crate::ir::lower::lower(crate::ir::parse::parse(src).unwrap(), &cfg);
        kinds(&peephole(lowered))
    }

    #[test]
    fn drops_dead_ops_on_the_current_cell() {
        assert_eq!(ops("++[-]"), vec![Kind::Clear]);
        assert_eq!(ops("[-]++"), vec![Kind::Set(2)]);
        assert_eq!(
            ops("[->+<]++++"),
            vec![Kind::MulAdd(vec![(1, 1)]), Kind::Set(4)],
            "the multiply-add leaves the cell at zero, so the add is a store"
        );
    }

    #[test]
    fn keeps_writes_that_a_multiply_add_reads() {
        // The multiply-add consumes the cell, so the `+` run before it is live.
        assert_eq!(
            ops("++++[->+<]"),
            vec![Kind::Add(4), Kind::MulAdd(vec![(1, 1)])]
        );
        assert_eq!(
            ops("+++[->++<]+++"),
            vec![Kind::Add(3), Kind::MulAdd(vec![(1, 2)]), Kind::Set(3)]
        );
    }

    #[test]
    fn clear_after_mul_add_is_dead() {
        // The multiply-add already stores zero into the current cell.
        assert_eq!(ops("[->+<][-]"), vec![Kind::MulAdd(vec![(1, 1)])]);
    }

    #[test]
    fn scans_pass_through_the_peephole() {
        // A scan is a loop: it reads cells along its path, so the peephole may
        // not drop or merge operations across it.
        assert_eq!(
            ops("+[>]++"),
            vec![
                Kind::Add(1),
                Kind::Scan {
                    stride: 1,
                    target: 0
                },
                Kind::Add(2),
            ]
        );
    }

    #[test]
    fn empty_mul_add_is_a_clear() {
        let program = vec![op(Kind::MulAdd(vec![]))];
        assert_eq!(kinds(&peephole(program)), vec![Kind::Clear]);
    }

    #[test]
    fn adjacent_adds_merge() {
        let program = vec![op(Kind::Add(1)), op(Kind::Add(2))];
        assert_eq!(kinds(&peephole(program)), vec![Kind::Add(3)]);

        // The sum wraps to zero, so the pair disappears entirely.
        let program = vec![op(Kind::Add(255)), op(Kind::Add(1))];
        assert!(peephole(program).is_empty());
    }

    #[test]
    fn duplicate_multiply_add_targets_are_summed() {
        let program = vec![op(Kind::MulAdd(vec![(1, 1), (2, 3), (1, 2)]))];
        assert_eq!(
            kinds(&peephole(program)),
            vec![Kind::MulAdd(vec![(1, 3), (2, 3)])]
        );
    }

    #[test]
    fn merged_operations_keep_the_earlier_position() {
        // `[-]` at byte 0 becomes `Set(2)`; the following `++` at bytes 3-4 must
        // not move the code pointer off the loop.
        let cfg = Config::default();
        let program = peephole(crate::ir::lower::lower(
            crate::ir::parse::parse("[-]++").unwrap(),
            &cfg,
        ));
        assert_eq!(program.len(), 1);
        assert_eq!(program[0].src, 0);
    }

    #[test]
    fn adjacent_out_consts_merge() {
        let program = vec![op(Kind::OutConst(vec![1, 2])), op(Kind::OutConst(vec![3]))];
        assert_eq!(
            kinds(&peephole(program)),
            vec![Kind::OutConst(vec![1, 2, 3])]
        );
    }

    #[test]
    fn o0_runs_no_passes() {
        assert_eq!(passes(OptLevel::O0).names().count(), 0);
        assert_eq!(
            passes(OptLevel::O1).names().collect::<Vec<_>>(),
            ["peephole", "fold"]
        );
        assert_eq!(
            passes(OptLevel::O2).names().collect::<Vec<_>>(),
            ["peephole", "fold"]
        );
    }

    #[test]
    fn passes_run_in_order() {
        let manager = PassManager::new(vec![Box::new(Peephole), Box::new(Peephole)]);
        assert_eq!(
            manager.names().collect::<Vec<_>>(),
            ["peephole", "peephole"]
        );
        // Running the same pass twice is idempotent on these examples.
        let program = vec![Op::new(Kind::Set(1), 0), Op::new(Kind::Add(2), 1)];
        assert_eq!(
            kinds(&manager.run(program, &Config::default())),
            vec![Kind::Set(3)]
        );
    }
}
