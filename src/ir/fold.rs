//! Bounded whole-program partial evaluation.
//!
//! When a program never reads input, its entire observable behaviour is the
//! bytes it writes to stdout. The pass in this module runs that program on a
//! deterministic model of the documented semantics - 8-bit wrapping cells, a
//! power-of-two circular tape and wrapping pointer moves - and, if it finishes
//! within the budget, replaces the program with the resulting output:
//!
//! * no output at all: an empty program, so codegen emits `_start` + `exit(0)`;
//! * some output: a single [`Kind::OutConst`] blob.
//!
//! Partial prefix snapshots are deliberately *not* implemented. If the program
//! reads input, or any guard trips, it is returned unchanged. Exhausting the
//! budget is never treated as termination: it is the absence of a proof.
//!
//! Guards, all checked while running:
//!
//! * a step budget (one per executed op and per loop test), the deterministic
//!   primary guard,
//! * a wall-clock deadline that only rescues a pathologically slow host,
//! * a cap on the number of output bytes.
//!
//! A program that is still running when any guard fires is left byte-for-byte
//! unchanged, so a non-terminating program still diverges at run time.

use std::time::{Duration, Instant};

use super::opt::Pass;
use super::{Kind, Op};
use crate::config::{Config, OptLevel};

/// Steps allowed under `-O1`: enough for the constant programs we see (the
/// largest, `bench/fold.bf`, needs well under this), while bounding the wasted
/// work on programs that cannot be folded to roughly 100 ms. Expensive
/// whole-program proofs belong to `-O2`.
///
/// `golden` needs between 30 M and 40 M steps after the scan-shape revert; it sits
/// its 38-byte output makes the extra evaluation pay for itself many times
/// over. The ceiling stays far below the programs whose proofs only finish
/// under `-O2` (hundreds of millions of steps), so they still fall back quickly.
const O1_STEPS: u64 = 40_000_000;
/// Steps allowed under `-O2`: large enough to finish computations like
/// `mandelbrot` (2.58×10⁹ executed ops) at the cost of a slower compile.
const O2_STEPS: u64 = 3_000_000_000;
/// Wall-clock ceilings. The step budget is the deterministic guard; the deadline
/// only rescues a slow host from an otherwise bounded but expensive program.
///
/// `-O2` therefore gets 30 s: the full `mandelbrot` proof is ~2.58×10⁹ steps,
/// around 11 s even at ~2.3×10⁸ steps/s, so the step budget decides whether a
/// proof completes and the deadline is only a backstop for an unusually slow
/// host.
const O1_DEADLINE: Duration = Duration::from_secs(5);
const O2_DEADLINE: Duration = Duration::from_secs(30);
/// Never materialise more constant output than this. A program that prints more
/// than the cap is left as executable code.
const OUTPUT_CAP: usize = 16 * 1024 * 1024;

/// The whole-program partial-evaluation pass.
#[derive(Default)]
pub struct Fold {
    /// Test hook: replace the level's budget with an explicit one.
    budget: Option<(u64, Duration)>,
}

impl Fold {
    /// A pass with a fixed budget, for tests that must exhaust it quickly.
    #[cfg(test)]
    pub(crate) fn with_budget(steps: u64, deadline: Duration) -> Self {
        Self {
            budget: Some((steps, deadline)),
        }
    }

    fn budget_for(&self, level: OptLevel) -> Option<(u64, Duration)> {
        if let Some(budget) = self.budget {
            return Some(budget);
        }
        match level {
            OptLevel::O0 => None,
            OptLevel::O1 => Some((O1_STEPS, O1_DEADLINE)),
            OptLevel::O2 => Some((O2_STEPS, O2_DEADLINE)),
        }
    }
}

impl Pass for Fold {
    fn name(&self) -> &'static str {
        "fold"
    }

    fn run(&self, program: Vec<Op>, cfg: &Config) -> Vec<Op> {
        // The tracer maps executed IR ops back to source commands, so folding
        // would erase the very thing it is meant to display.
        if cfg.trace.is_some() {
            return program;
        }
        let Some((steps, deadline)) = self.budget_for(cfg.opt_level) else {
            return program;
        };
        // Only run when the program is fully input-free: partial snapshots that
        // replay a prefix before an `In` are out of scope.
        if contains_in(&program) || contains_table(&program) {
            return program;
        }
        let src = program.first().map(|op| op.src).unwrap_or(0);
        match simulate(&program, cfg, steps, deadline) {
            Some(output) if output.is_empty() => Vec::new(),
            Some(output) if smaller_than_code(output.len(), &program) => {
                vec![Op::new(Kind::OutConst(output), src)]
            }
            // The computation is constant, but its output blob would be larger
            // than the code it replaces. Keep the (already optimized) program.
            Some(_) | None => program,
        }
    }
}

/// Whether replacing `ops` with a constant blob of `output_len` bytes is a size
/// win. The estimate is deliberately conservative (8 bytes per IR op plus the
/// fixed runtime): folding is a runtime win first, but it should not make the
/// binary bigger. `sierpinski` is the motivating case - 71 ops and 1,440 B of
/// code that print 1,744 B, so its output blob would be larger than the code.
fn smaller_than_code(output_len: usize, ops: &[Op]) -> bool {
    output_len <= 80 + 8 * super::count(ops)
}

/// Whether any op, at any nesting depth, reads input.
fn contains_in(ops: &[Op]) -> bool {
    ops.iter().any(|op| match &op.kind {
        Kind::In => true,
        Kind::Loop(body) => contains_in(body),
        _ => false,
    })
}

/// Whether any op is a summarized nest.
///
/// `Fold` runs before `NestSummary`, so this is only a defensive guard: whole-
/// program folding could execute a `TableAdd`, but a summarized program is
/// already fast and supporting it here would duplicate the table semantics.
fn contains_table(ops: &[Op]) -> bool {
    ops.iter().any(|op| match &op.kind {
        Kind::TableAdd(_) => true,
        Kind::Loop(body) => contains_table(body),
        _ => false,
    })
}

/// Run `ops` to completion, or return `None` if a guard trips.
///
/// `Some(bytes)` means the program provably terminated and wrote exactly those
/// bytes. An empty vector is a program that terminated silently.
fn simulate(ops: &[Op], cfg: &Config, step_budget: u64, deadline: Duration) -> Option<Vec<u8>> {
    let outcome = simulate_counted(ops, cfg, step_budget, deadline);
    outcome.completed.then_some(outcome.out)
}

/// The result of one simulation, including the exact number of steps taken.
///
/// Production callers only need `completed`/`out`; tests use `steps` to prove
/// that the flat interpreter charges every operation exactly like the old
/// recursive one.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    steps: u64,
    out: Vec<u8>,
    completed: bool,
}

/// Compile `ops` and run the flat interpreter.
fn simulate_counted(ops: &[Op], cfg: &Config, step_budget: u64, deadline: Duration) -> Outcome {
    let program = compile(ops, cfg);
    run(&program, cfg, step_budget, deadline)
}

/// One micro-operation inside a compiled straight-line block.
///
/// Offsets are relative to the block's entry pointer and already masked onto
/// the tape, so executing a block never updates the pointer per operation.
#[derive(Clone, Copy)]
struct Micro {
    off: u16,
    kind: u8,
    /// Immediate byte for `Add`/`Set`, or a payload index.
    arg: u32,
}

const MICRO_ADD: u8 = 0;
const MICRO_SET: u8 = 1;
const MICRO_CLEAR: u8 = 2;
const MICRO_MUL_ADD: u8 = 3;
const MICRO_GUARDED_CLEAR: u8 = 4;
const MICRO_MUL_ADD1: u8 = 5;
const MICRO_MUL_ADD1_UNIT: u8 = 6;
const MICRO_MUL_ADD1_NEG: u8 = 7;
const MICRO_MUL_ADD1_TWO: u8 = 8;
const MICRO_MUL_ADD2_GEN: u8 = 9;
const MICRO_MUL_ADD2_UU: u8 = 10;
const MICRO_MUL_ADD2_UN: u8 = 11;
const MICRO_MUL_ADD2_NU: u8 = 12;

/// Data attached to a [`Micro`] op too large to fit inline.
enum Payload {
    MulAdd {
        targets: Vec<(u16, u8)>,
        pre: u8,
        post: u8,
    },
    GuardedClear(Vec<u16>),
}

type MulAddData = (Vec<(u16, u8)>, u8, u8);

/// Compact runtime payload. Two-target MulAdds are packed into one `u64`, which
/// is by far the common case for multi-target multiply-adds.
enum RtPayload {
    MulAdd2(u64),
    MulAddN(Box<MulAddData>),
    GuardedClear(Vec<u16>),
}

/// How one cell at a fixed offset changes in a single loop iteration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellTransform {
    Identity,
    Add(u8),
    Const(u8),
}

/// Closed-form summary of a loop body whose net pointer move is zero and whose
/// operations are only pointwise adds/sets/clears.
///
/// Such a body applies the same independent transformation to each touched
/// cell on every iteration. The control cell's evolution alone determines how
/// many iterations run, and every other cell's final value follows in O(1).
struct LoopSummary {
    control: CellTransform,
    cells: Vec<(u16, CellTransform)>,
}

/// Static description of a block, used by fused instructions.
#[derive(Clone, Copy)]
struct BlockInfo {
    start: u32,
    len: u32,
    cost: u32,
    delta: u16,
}

/// One flat instruction.
///
/// The code is a linear stream of these; straight-line runs of cell operations
/// are folded into [`Inst::Block`]s, and a loop whose body is such a run becomes
/// a single [`Inst::LoopBlock`]. Keeping the payload borrowed from the IR avoids
/// copying `OutConst` data per run.
#[derive(Clone, Copy)]
enum Inst<'a> {
    /// A straight-line run of pure operations with no I/O or control flow.
    ///
    /// `start`/`len` index `Program::micros`, `cost` is the number of original
    /// IR operations the run replaces (each charging one step), and `delta` is
    /// the net pointer movement, already masked onto the tape.
    Block {
        start: u32,
        len: u32,
        cost: u32,
        delta: u16,
    },
    /// A loop whose body is a single pure block. Its condition is tested at
    /// `ptr`, exactly like `while tape[ptr] != 0 { body }`.
    LoopBlock {
        start: u32,
        len: u32,
        cost: u32,
        delta: u16,
        /// Index into `Program::summaries`, or `u32::MAX`.
        summary: u32,
    },
    Out,
    OutConst(&'a [u8]),
    In,
    Scan {
        /// Pointer step already reduced modulo the tape size.
        step: u16,
        target: u8,
    },
    /// A loop whose body is one `Move`: a wide-stride scan such as `[>>>>>>>>>]`.
    ///
    /// Lowering keeps these as loops (a dedicated scan instruction would need
    /// block unrolling at every source site), but the simulator can run them
    /// inline. Each iteration still charges one step for the loop test and one
    /// for the move.
    MoveLoop(u16),
    /// `Block; Jnz(target)` fused.
    BlockJnz {
        block: u32,
        target: usize,
    },
    /// `Block; Jz(target)` fused.
    BlockJz {
        block: u32,
        target: usize,
    },
    /// `Block; MoveLoop` fused.
    BlockMoveLoop {
        block: u32,
        delta: u16,
    },
    /// `Block; MoveLoop; Jnz(target)` fused.
    BlockMoveLoopJnz {
        block: u32,
        delta: u16,
        target: usize,
    },
    /// `MoveLoop; Jnz(target)` fused.
    MoveLoopJnz {
        delta: u16,
        target: usize,
    },
    /// `MoveLoop; Block` fused.
    MoveLoopBlock {
        delta: u16,
        block: u32,
    },
    /// Jump to the target when the current cell is zero (loop entry test).
    Jz(usize),
    /// Jump to the target when the current cell is nonzero (loop back-edge test).
    Jnz(usize),
}

/// The compiled fast interpreter program.
struct Program<'a> {
    code: Vec<Inst<'a>>,
    fused_blocks: Vec<BlockInfo>,
    micros: Vec<Micro>,
    payloads: Vec<RtPayload>,
    summaries: Vec<LoopSummary>,
}

/// Builds the flat stream and the micro-op/payload arenas.
struct Compiler {
    fused_blocks: Vec<BlockInfo>,
    micros: Vec<Micro>,
    payloads: Vec<Payload>,
    summaries: Vec<LoopSummary>,
    mask: u16,
}

impl Compiler {
    fn is_pure(kind: &Kind) -> bool {
        matches!(
            kind,
            Kind::Add(_)
                | Kind::Move(_)
                | Kind::Set(_)
                | Kind::Clear
                | Kind::GuardedClear(_)
                | Kind::MulAdd(_)
        )
    }

    /// Append one pure operation to the current block, advancing `off` by any
    /// pointer move. `Move` produces no micro-op, only a step cost and a change
    /// of offset.
    fn encode_pure(&mut self, kind: &Kind, off: &mut u16) {
        let mask = self.mask;
        match kind {
            Kind::Add(delta) => self.micros.push(Micro {
                off: *off,
                kind: MICRO_ADD,
                arg: u32::from(*delta),
            }),
            Kind::Move(delta) => {
                *off = (*off).wrapping_add(*delta) & mask;
            }
            Kind::Set(value) => self.micros.push(Micro {
                off: *off,
                kind: MICRO_SET,
                arg: u32::from(*value),
            }),
            Kind::Clear => self.micros.push(Micro {
                off: *off,
                kind: MICRO_CLEAR,
                arg: 0,
            }),
            Kind::GuardedClear(offsets) => {
                let targets: Vec<u16> = offsets
                    .iter()
                    .map(|offset| (*off).wrapping_add(*offset) & mask)
                    .collect();
                let arg = self.payloads.len() as u32;
                self.payloads.push(Payload::GuardedClear(targets));
                self.micros.push(Micro {
                    off: *off,
                    kind: MICRO_GUARDED_CLEAR,
                    arg,
                });
            }
            Kind::MulAdd(moves) => {
                if let [(offset, factor)] = moves.as_slice() {
                    let target = (*off).wrapping_add(*offset) & mask;
                    let kind = match factor {
                        1 => MICRO_MUL_ADD1_UNIT,
                        255 => MICRO_MUL_ADD1_NEG,
                        2 => MICRO_MUL_ADD1_TWO,
                        _ => MICRO_MUL_ADD1,
                    };
                    let mid = if kind == MICRO_MUL_ADD1 {
                        u32::from(*factor)
                    } else {
                        0
                    };
                    self.micros.push(Micro {
                        off: *off,
                        kind,
                        arg: u32::from(target) | (mid << 16),
                    });
                } else {
                    let targets: Vec<(u16, u8)> = moves
                        .iter()
                        .map(|(offset, factor)| ((*off).wrapping_add(*offset) & mask, *factor))
                        .collect();
                    let arg = self.payloads.len() as u32;
                    self.payloads.push(Payload::MulAdd {
                        targets,
                        pre: 0,
                        post: 0,
                    });
                    self.micros.push(Micro {
                        off: *off,
                        kind: MICRO_MUL_ADD,
                        arg,
                    });
                }
            }
            _ => unreachable!("encode_pure called on a non-pure operation"),
        }
    }

    /// Remove writes killed by a later overwrite in the same block, fuse
    /// post-muladd stores, and combine adjacent writes to the same cell.
    ///
    /// The original IR step cost is preserved in the block's `cost` field; this
    /// only shrinks the number of micro-operations actually executed.
    fn optimize_micros(&mut self, start: usize) {
        if start >= self.micros.len() {
            return;
        }
        let raw: Vec<Micro> = self.micros.drain(start..).collect();
        let mut kept: Vec<Micro> = Vec::with_capacity(raw.len());
        // Offsets whose current value will be overwritten before being read.
        let mut dead: Vec<u16> = Vec::new();

        for mut micro in raw.into_iter().rev() {
            let off = micro.off;
            match micro.kind {
                MICRO_ADD => {
                    if !dead.contains(&off) {
                        dead.retain(|&x| x != off);
                        kept.push(micro);
                    }
                }
                MICRO_SET | MICRO_CLEAR => {
                    if !dead.contains(&off) {
                        dead.push(off);
                        kept.push(micro);
                    }
                }
                MICRO_MUL_ADD1 | MICRO_MUL_ADD1_UNIT | MICRO_MUL_ADD1_NEG | MICRO_MUL_ADD1_TWO => {
                    let target = (micro.arg & 0xFFFF) as u16;
                    let post = (micro.arg >> 24) as u8;
                    if target == off || dead.contains(&target) {
                        micro.kind = if post == 0 { MICRO_CLEAR } else { MICRO_SET };
                        micro.arg = u32::from(post);
                        if !dead.contains(&off) {
                            dead.push(off);
                            kept.push(micro);
                        }
                    } else {
                        dead.retain(|&x| x != target && x != off);
                        kept.push(micro);
                    }
                }
                MICRO_MUL_ADD => {
                    let mut surviving_targets: Vec<u16> = Vec::new();
                    let mut post = 0u8;
                    if let Payload::MulAdd {
                        targets, post: p, ..
                    } = &mut self.payloads[micro.arg as usize]
                    {
                        targets.retain(|&(target, _)| {
                            let live = target != off && !dead.contains(&target);
                            if live {
                                surviving_targets.push(target);
                            }
                            live
                        });
                        post = *p;
                    }
                    if surviving_targets.is_empty() {
                        micro.kind = if post == 0 { MICRO_CLEAR } else { MICRO_SET };
                        micro.arg = u32::from(post);
                        if !dead.contains(&off) {
                            dead.push(off);
                            kept.push(micro);
                        }
                    } else {
                        for target in surviving_targets {
                            dead.retain(|&x| x != target);
                        }
                        dead.retain(|&x| x != off);
                        kept.push(micro);
                    }
                }
                MICRO_GUARDED_CLEAR => {
                    let mut surviving_targets: Vec<u16> = Vec::new();
                    if let Payload::GuardedClear(targets) = &mut self.payloads[micro.arg as usize] {
                        targets.retain(|&target| {
                            let live = target != off && !dead.contains(&target);
                            if live {
                                surviving_targets.push(target);
                            }
                            live
                        });
                    }
                    // A conditional write does not kill earlier writes: if the
                    // guard is false the old value is observed.
                    for target in surviving_targets {
                        dead.retain(|&x| x != target);
                    }
                    dead.retain(|&x| x != off);
                    kept.push(micro);
                }
                _ => kept.push(micro),
            }
        }
        kept.reverse();

        // Forward peephole: merge adjacent writes and fold stores that
        // overwrite the control-clear of a preceding MulAdd.
        let mut merged: Vec<Micro> = Vec::with_capacity(kept.len());
        for micro in kept {
            if let Some(last) = merged.last_mut()
                && last.off == micro.off
            {
                let is_muladd1 = matches!(
                    last.kind,
                    MICRO_MUL_ADD1 | MICRO_MUL_ADD1_UNIT | MICRO_MUL_ADD1_NEG | MICRO_MUL_ADD1_TWO
                );
                match (last.kind, micro.kind) {
                    (MICRO_ADD, MICRO_ADD) => {
                        last.arg = u32::from((last.arg as u8).wrapping_add(micro.arg as u8));
                        continue;
                    }
                    (MICRO_SET, MICRO_ADD) | (MICRO_CLEAR, MICRO_ADD) => {
                        let base = if last.kind == MICRO_CLEAR {
                            0u8
                        } else {
                            last.arg as u8
                        };
                        last.kind = MICRO_SET;
                        last.arg = u32::from(base.wrapping_add(micro.arg as u8));
                        continue;
                    }
                    (MICRO_SET | MICRO_CLEAR, MICRO_SET | MICRO_CLEAR) => {
                        *last = micro;
                        continue;
                    }
                    (_, MICRO_SET) if is_muladd1 => {
                        last.arg = (last.arg & 0x00FF_FFFF) | (micro.arg << 24);
                        continue;
                    }
                    (_, MICRO_ADD) if is_muladd1 => {
                        // The MulAdd leaves `post` in the control cell, so
                        // the add applies on top of it.
                        let post = ((last.arg >> 24) as u8).wrapping_add(micro.arg as u8);
                        last.arg = (last.arg & 0x00FF_FFFF) | (u32::from(post) << 24);
                        continue;
                    }
                    (_, MICRO_CLEAR) if is_muladd1 => {
                        last.arg &= 0x00FF_FFFF;
                        continue;
                    }
                    (MICRO_MUL_ADD, MICRO_SET | MICRO_ADD | MICRO_CLEAR) => {
                        let post = if micro.kind == MICRO_CLEAR {
                            0
                        } else {
                            micro.arg as u8
                        };
                        if let Payload::MulAdd { post: p, .. } =
                            &mut self.payloads[last.arg as usize]
                        {
                            *p = if micro.kind == MICRO_ADD {
                                p.wrapping_add(post)
                            } else {
                                post
                            };
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            merged.push(micro);
        }

        // Delay plain adds until the next read/write of their cell. They can
        // fold into a following MulAdd's pre-add, commute past additive target
        // updates, or disappear entirely under a later Set/Clear.
        let mut pending: Vec<(u16, u8)> = Vec::new();
        let mut final_micros: Vec<Micro> = Vec::with_capacity(merged.len());
        for mut micro in merged {
            let off = micro.off;
            match micro.kind {
                MICRO_ADD => {
                    let delta = micro.arg as u8;
                    if let Some(entry) = pending.iter_mut().find(|(o, _)| *o == off) {
                        entry.1 = entry.1.wrapping_add(delta);
                        if entry.1 == 0 {
                            pending.retain(|(o, _)| *o != off);
                        }
                    } else if delta != 0 {
                        pending.push((off, delta));
                    }
                }
                MICRO_SET | MICRO_CLEAR => {
                    pending.retain(|(o, _)| *o != off);
                    final_micros.push(micro);
                }
                MICRO_GUARDED_CLEAR => {
                    for (o, d) in pending.drain(..) {
                        final_micros.push(Micro {
                            off: o,
                            kind: MICRO_ADD,
                            arg: u32::from(d),
                        });
                    }
                    final_micros.push(micro);
                }
                MICRO_MUL_ADD1 | MICRO_MUL_ADD1_UNIT | MICRO_MUL_ADD1_NEG | MICRO_MUL_ADD1_TWO => {
                    if let Some(pos) = pending.iter().position(|(o, _)| *o == off) {
                        let delta = pending.remove(pos).1;
                        if micro.kind == MICRO_MUL_ADD1 {
                            final_micros.push(Micro {
                                off,
                                kind: MICRO_ADD,
                                arg: u32::from(delta),
                            });
                        } else {
                            let pre = ((micro.arg >> 16) as u8).wrapping_add(delta);
                            micro.arg = (micro.arg & 0x0000_FFFF)
                                | (u32::from(pre) << 16)
                                | (micro.arg & 0xFF00_0000);
                        }
                    }
                    final_micros.push(micro);
                }
                MICRO_MUL_ADD => {
                    if let Some(pos) = pending.iter().position(|(o, _)| *o == off) {
                        let delta = pending.remove(pos).1;
                        if let Payload::MulAdd { pre, .. } = &mut self.payloads[micro.arg as usize]
                        {
                            *pre = pre.wrapping_add(delta);
                        }
                    }
                    final_micros.push(micro);
                }
                _ => {
                    for (o, d) in pending.drain(..) {
                        final_micros.push(Micro {
                            off: o,
                            kind: MICRO_ADD,
                            arg: u32::from(d),
                        });
                    }
                    final_micros.push(micro);
                }
            }
        }
        for (off, delta) in pending {
            final_micros.push(Micro {
                off,
                kind: MICRO_ADD,
                arg: u32::from(delta),
            });
        }

        // Canonicalise single-target generic MulAdds into the packed forms.
        for micro in final_micros.iter_mut() {
            if micro.kind != MICRO_MUL_ADD {
                continue;
            }
            let canonical = match &self.payloads[micro.arg as usize] {
                Payload::MulAdd { targets, pre, post } => {
                    if targets.is_empty() {
                        Some((
                            if *post == 0 { MICRO_CLEAR } else { MICRO_SET },
                            u32::from(*post),
                        ))
                    } else if let [(target, factor)] = targets.as_slice() {
                        let packed = match factor {
                            1 => Some(MICRO_MUL_ADD1_UNIT),
                            255 => Some(MICRO_MUL_ADD1_NEG),
                            2 => Some(MICRO_MUL_ADD1_TWO),
                            _ if *pre == 0 => Some(MICRO_MUL_ADD1),
                            _ => None,
                        };
                        packed.map(|kind| {
                            let mid = if kind == MICRO_MUL_ADD1 {
                                u32::from(*factor)
                            } else {
                                u32::from(*pre)
                            };
                            (
                                kind,
                                u32::from(*target) | (mid << 16) | (u32::from(*post) << 24),
                            )
                        })
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some((kind, arg)) = canonical {
                micro.kind = kind;
                micro.arg = arg;
            }
        }
        self.micros.extend(final_micros);
    }

    /// Try to summarize a pointwise block (after micro optimization) with no
    /// net pointer movement.
    fn summarize_micros(&mut self, start: usize, delta: u16) -> Option<u32> {
        if delta != 0 {
            return None;
        }
        let mut cells: Vec<(u16, CellTransform)> = Vec::new();
        for micro in &self.micros[start..] {
            let off = micro.off;
            let update = match micro.kind {
                MICRO_ADD => CellTransform::Add(micro.arg as u8),
                MICRO_SET => CellTransform::Const(micro.arg as u8),
                MICRO_CLEAR => CellTransform::Const(0),
                _ => return None,
            };
            match cells.iter_mut().find(|(o, _)| *o == off) {
                Some((_, transform)) => {
                    *transform = match (*transform, update) {
                        (CellTransform::Identity, u) => u,
                        (CellTransform::Add(a), CellTransform::Add(d)) => {
                            CellTransform::Add(a.wrapping_add(d))
                        }
                        (CellTransform::Add(a), CellTransform::Const(c)) => {
                            CellTransform::Const(c.wrapping_add(a))
                        }
                        (CellTransform::Const(a), CellTransform::Add(d)) => {
                            CellTransform::Const(a.wrapping_add(d))
                        }
                        (CellTransform::Const(_), CellTransform::Const(c)) => {
                            CellTransform::Const(c)
                        }
                        (t, CellTransform::Identity) => t,
                    };
                }
                None => cells.push((off, update)),
            }
        }
        let control = cells
            .iter()
            .find(|(o, _)| *o == 0)
            .map(|(_, t)| *t)
            .unwrap_or(CellTransform::Identity);
        cells.retain(|(_, t)| !matches!(t, CellTransform::Identity | CellTransform::Add(0)));
        let index = self.summaries.len() as u32;
        self.summaries.push(LoopSummary { control, cells });
        Some(index)
    }

    /// Peephole pass over the flat stream: fuse the most common adjacent
    /// straight-line/control pairs into single instructions.
    fn fuse_code<'a>(&mut self, code: &mut Vec<Inst<'a>>) {
        let mut targeted = vec![false; code.len() + 1];
        for inst in code.iter() {
            match inst {
                Inst::Jz(t) | Inst::Jnz(t) => targeted[*t] = true,
                _ => {}
            }
        }
        let mut map = vec![0usize; code.len() + 1];
        let mut out: Vec<Inst<'a>> = Vec::with_capacity(code.len());
        let mut i = 0;
        while i < code.len() {
            map[i] = out.len();
            let cur = code[i];
            let mut consumed = 1;
            let fused = match cur {
                Inst::Block {
                    start,
                    len,
                    cost,
                    delta,
                } => {
                    let info = BlockInfo {
                        start,
                        len,
                        cost,
                        delta,
                    };
                    if i + 1 < code.len() && !targeted[i + 1] {
                        match code[i + 1] {
                            Inst::Jnz(target) => {
                                let block = self.push_fused_block(info);
                                consumed = 2;
                                Some(Inst::BlockJnz { block, target })
                            }
                            Inst::Jz(target) => {
                                let block = self.push_fused_block(info);
                                consumed = 2;
                                Some(Inst::BlockJz { block, target })
                            }
                            Inst::MoveLoop(d) => {
                                if i + 2 < code.len()
                                    && !targeted[i + 2]
                                    && let Inst::Jnz(target) = code[i + 2]
                                {
                                    let block = self.push_fused_block(info);
                                    consumed = 3;
                                    Some(Inst::BlockMoveLoopJnz {
                                        block,
                                        delta: d,
                                        target,
                                    })
                                } else {
                                    let block = self.push_fused_block(info);
                                    consumed = 2;
                                    Some(Inst::BlockMoveLoop { block, delta: d })
                                }
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                }
                Inst::MoveLoop(d) => {
                    if i + 1 < code.len() && !targeted[i + 1] {
                        match code[i + 1] {
                            Inst::Jnz(target) => {
                                consumed = 2;
                                Some(Inst::MoveLoopJnz { delta: d, target })
                            }
                            Inst::Block {
                                start,
                                len,
                                cost,
                                delta,
                            } => {
                                let info = BlockInfo {
                                    start,
                                    len,
                                    cost,
                                    delta,
                                };
                                let block = self.push_fused_block(info);
                                consumed = 2;
                                Some(Inst::MoveLoopBlock { delta: d, block })
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(inst) = fused {
                for k in 1..consumed {
                    map[i + k] = out.len();
                }
                out.push(inst);
                i += consumed;
            } else {
                out.push(cur);
                i += 1;
            }
        }
        map[code.len()] = out.len();
        for inst in out.iter_mut() {
            match inst {
                Inst::Jz(t)
                | Inst::Jnz(t)
                | Inst::BlockJnz { target: t, .. }
                | Inst::BlockJz { target: t, .. }
                | Inst::BlockMoveLoopJnz { target: t, .. }
                | Inst::MoveLoopJnz { target: t, .. } => *t = map[*t],
                _ => {}
            }
        }
        *code = out;
    }

    fn push_fused_block(&mut self, info: BlockInfo) -> u32 {
        let index = self.fused_blocks.len() as u32;
        self.fused_blocks.push(info);
        index
    }

    fn flush_block(&mut self, code: &mut Vec<Inst>, start: usize, cost: u32, delta: u16) {
        if cost > 0 {
            self.optimize_micros(start);
            code.push(Inst::Block {
                start: start as u32,
                len: (self.micros.len() - start) as u32,
                cost,
                delta,
            });
        }
    }

    fn compile_into<'a>(&mut self, ops: &'a [Op], code: &mut Vec<Inst<'a>>) {
        let mut block_start = self.micros.len();
        let mut block_cost = 0u32;
        let mut block_off = 0u16;

        for op in ops {
            if Self::is_pure(&op.kind) {
                self.encode_pure(&op.kind, &mut block_off);
                block_cost += 1;
                continue;
            }

            self.flush_block(code, block_start, block_cost, block_off);

            match &op.kind {
                Kind::Out => code.push(Inst::Out),
                Kind::OutConst(bytes) => code.push(Inst::OutConst(bytes)),
                Kind::In => code.push(Inst::In),
                Kind::Scan { stride, target } => {
                    let tape = i64::from(self.mask) + 1;
                    let step = i64::from(*stride).rem_euclid(tape) as u16;
                    code.push(Inst::Scan {
                        step,
                        target: *target,
                    });
                }
                // A single-move loop is a wide scan. Give it its own instruction
                // rather than a `Jz`/`Move`/`Jmp` triple: the body is the hottest
                // shape in `mandelbrot` by a wide margin.
                Kind::Loop(body)
                    if let [
                        Op {
                            kind: Kind::Move(delta),
                            ..
                        },
                    ] = body.as_slice() =>
                {
                    code.push(Inst::MoveLoop(*delta))
                }
                Kind::Loop(body) if body.iter().all(|op| Self::is_pure(&op.kind)) => {
                    let start = self.micros.len();
                    let mut off = 0u16;
                    let mut cost = 0u32;
                    for inner in body {
                        self.encode_pure(&inner.kind, &mut off);
                        cost += 1;
                    }
                    self.optimize_micros(start);
                    let summary = self.summarize_micros(start, off).unwrap_or(u32::MAX);
                    code.push(Inst::LoopBlock {
                        start: start as u32,
                        len: (self.micros.len() - start) as u32,
                        cost,
                        delta: off,
                        summary,
                    });
                }
                Kind::Loop(body) => {
                    // Entry test at the top, bottom test jumping back to the
                    // body. There is no unconditional back-edge jump:
                    //
                    //   entry: Jz(after)
                    //   body:  ...
                    //          Jnz(body)
                    //   after:
                    //
                    // The entry `Jz` tests the first iteration and the `Jnz`
                    // tests every following one, so the loop still charges one
                    // step per test. Zero-cost jumps disappear completely.
                    let top = code.len();
                    code.push(Inst::Jz(0));
                    let body_start = code.len();
                    self.compile_into(body, code);
                    code.push(Inst::Jnz(body_start));
                    let end = code.len();
                    code[top] = Inst::Jz(end);
                }
                Kind::TableAdd(_) => unreachable!("folding skips table-summarized programs"),
                _ => unreachable!("pure operations are handled above"),
            }

            block_start = self.micros.len();
            block_cost = 0;
            block_off = 0;
        }

        self.flush_block(code, block_start, block_cost, block_off);
    }
}

/// Compile the IR tree into a flat instruction stream with resolved jumps.
fn compile<'a>(ops: &'a [Op], cfg: &Config) -> Program<'a> {
    let mask = (cfg.semantics.tape_cells - 1) as u16;
    let mut compiler = Compiler {
        fused_blocks: Vec::new(),
        micros: Vec::new(),
        payloads: Vec::new(),
        summaries: Vec::new(),
        mask,
    };
    let mut code = Vec::with_capacity(ops.len());
    compiler.compile_into(ops, &mut code);
    compiler.fuse_code(&mut code);
    let mut rt_payloads: Vec<RtPayload> = Vec::new();
    for micro in compiler.micros.iter_mut() {
        match micro.kind {
            MICRO_MUL_ADD => {
                if let Payload::MulAdd { targets, pre, post } =
                    &compiler.payloads[micro.arg as usize]
                {
                    if let [(t1, f1), (t2, f2)] = targets.as_slice() {
                        let data = u64::from(*t1)
                            | (u64::from(*f1) << 16)
                            | (u64::from(*t2) << 24)
                            | (u64::from(*f2) << 40)
                            | (u64::from(*pre) << 48)
                            | (u64::from(*post) << 56);
                        micro.kind = match (*f1, *f2) {
                            (1, 1) => MICRO_MUL_ADD2_UU,
                            (1, 255) => MICRO_MUL_ADD2_UN,
                            (255, 1) => MICRO_MUL_ADD2_NU,
                            _ => MICRO_MUL_ADD2_GEN,
                        };
                        let index = rt_payloads.len() as u32;
                        rt_payloads.push(RtPayload::MulAdd2(data));
                        micro.arg = index;
                    } else {
                        let index = rt_payloads.len() as u32;
                        rt_payloads.push(RtPayload::MulAddN(Box::new((
                            targets.clone(),
                            *pre,
                            *post,
                        ))));
                        micro.arg = index;
                    }
                }
            }
            MICRO_GUARDED_CLEAR => {
                if let Payload::GuardedClear(targets) = &compiler.payloads[micro.arg as usize] {
                    let index = rt_payloads.len() as u32;
                    rt_payloads.push(RtPayload::GuardedClear(targets.clone()));
                    micro.arg = index;
                }
            }
            _ => {}
        }
    }
    Program {
        code,
        fused_blocks: compiler.fused_blocks,
        micros: compiler.micros,
        payloads: rt_payloads,
        summaries: compiler.summaries,
    }
}

/// Number of iterations before a nonzero control cell reaches zero under
/// `CellTransform`, or `None` if it never will.
fn loop_iterations(control: CellTransform, value: u8) -> Option<u64> {
    match control {
        CellTransform::Identity => None,
        CellTransform::Const(c) => (c == 0).then_some(1),
        CellTransform::Add(d) => {
            if d == 0 {
                return None;
            }
            let tz = d.trailing_zeros();
            let g = 1u16 << tz;
            let v = u16::from(value);
            if v % g != 0 {
                return None;
            }
            let dd = d >> tz;
            let m = 256u16 >> tz;
            // Newton iteration for the inverse of an odd byte mod 256.
            let mut inv = 1u8;
            for _ in 0..3 {
                inv = inv.wrapping_mul(2u8.wrapping_sub(dd.wrapping_mul(inv)));
            }
            let inv = u16::from(inv) & (m - 1);
            let vv = v >> tz;
            let neg_vv = (m - (vv % m)) % m;
            let k = (neg_vv.wrapping_mul(inv)) & (m - 1);
            Some(u64::from(k.max(1)))
        }
    }
}

#[inline(always)]
fn apply_muladd2(data: u64, f1: u8, f2: u8, cells: &mut [u8], idx: usize, ptr: usize, mask: usize) {
    let target1 = (data & 0xFFFF) as usize;
    let target2 = ((data >> 24) & 0xFFFF) as usize;
    let pre = ((data >> 48) & 0xFF) as u8;
    let post = ((data >> 56) & 0xFF) as u8;
    unsafe {
        let value = cells.get_unchecked(idx).wrapping_add(pre);
        let v1 = if f1 == 1 {
            value
        } else if f1 == 255 {
            value.wrapping_neg()
        } else {
            value.wrapping_mul(f1)
        };
        let i1 = (ptr + target1) & mask;
        let c1 = cells.get_unchecked_mut(i1);
        *c1 = c1.wrapping_add(v1);
        let v2 = if f2 == 1 {
            value
        } else if f2 == 255 {
            value.wrapping_neg()
        } else {
            value.wrapping_mul(f2)
        };
        let i2 = (ptr + target2) & mask;
        let c2 = cells.get_unchecked_mut(i2);
        *c2 = c2.wrapping_add(v2);
        *cells.get_unchecked_mut(idx) = post;
    }
}

/// Apply one micro-op to the tape.
#[inline(always)]
fn apply_micro(micro: Micro, payloads: &[RtPayload], cells: &mut [u8], ptr: usize, mask: usize) {
    let idx = (ptr + usize::from(micro.off)) & mask;
    match micro.kind {
        MICRO_ADD => unsafe {
            let cell = cells.get_unchecked_mut(idx);
            *cell = cell.wrapping_add(micro.arg as u8);
        },
        MICRO_SET => unsafe {
            *cells.get_unchecked_mut(idx) = micro.arg as u8;
        },
        MICRO_CLEAR => unsafe {
            *cells.get_unchecked_mut(idx) = 0;
        },
        MICRO_MUL_ADD1 => unsafe {
            let value = *cells.get_unchecked(idx);
            let target = (ptr + (micro.arg & 0xFFFF) as usize) & mask;
            let factor = (micro.arg >> 16) as u8;
            let cell = cells.get_unchecked_mut(target);
            *cell = cell.wrapping_add(value.wrapping_mul(factor));
            *cells.get_unchecked_mut(idx) = (micro.arg >> 24) as u8;
        },
        MICRO_MUL_ADD1_UNIT => unsafe {
            let value = cells
                .get_unchecked(idx)
                .wrapping_add((micro.arg >> 16) as u8);
            let target = (ptr + (micro.arg & 0xFFFF) as usize) & mask;
            let cell = cells.get_unchecked_mut(target);
            *cell = cell.wrapping_add(value);
            *cells.get_unchecked_mut(idx) = (micro.arg >> 24) as u8;
        },
        MICRO_MUL_ADD1_NEG => unsafe {
            let value = cells
                .get_unchecked(idx)
                .wrapping_add((micro.arg >> 16) as u8);
            let target = (ptr + (micro.arg & 0xFFFF) as usize) & mask;
            let cell = cells.get_unchecked_mut(target);
            *cell = cell.wrapping_sub(value);
            *cells.get_unchecked_mut(idx) = (micro.arg >> 24) as u8;
        },
        MICRO_MUL_ADD1_TWO => unsafe {
            let value = cells
                .get_unchecked(idx)
                .wrapping_add((micro.arg >> 16) as u8);
            let target = (ptr + (micro.arg & 0xFFFF) as usize) & mask;
            let cell = cells.get_unchecked_mut(target);
            *cell = cell.wrapping_add(value.wrapping_add(value));
            *cells.get_unchecked_mut(idx) = (micro.arg >> 24) as u8;
        },
        MICRO_MUL_ADD => unsafe {
            if let RtPayload::MulAddN(boxed) = payloads.get_unchecked(micro.arg as usize) {
                let (targets, pre, post) = (&boxed.0, boxed.1, boxed.2);
                let value = cells.get_unchecked(idx).wrapping_add(pre);
                for &(off, factor) in targets {
                    let target = (ptr + usize::from(off)) & mask;
                    let cell = cells.get_unchecked_mut(target);
                    *cell = cell.wrapping_add(value.wrapping_mul(factor));
                }
                *cells.get_unchecked_mut(idx) = post;
            }
        },
        MICRO_MUL_ADD2_UU => unsafe {
            if let RtPayload::MulAdd2(data) = payloads.get_unchecked(micro.arg as usize) {
                apply_muladd2(*data, 1, 1, cells, idx, ptr, mask);
            }
        },
        MICRO_MUL_ADD2_UN => unsafe {
            if let RtPayload::MulAdd2(data) = payloads.get_unchecked(micro.arg as usize) {
                apply_muladd2(*data, 1, 255, cells, idx, ptr, mask);
            }
        },
        MICRO_MUL_ADD2_NU => unsafe {
            if let RtPayload::MulAdd2(data) = payloads.get_unchecked(micro.arg as usize) {
                apply_muladd2(*data, 255, 1, cells, idx, ptr, mask);
            }
        },
        MICRO_MUL_ADD2_GEN => unsafe {
            if let RtPayload::MulAdd2(data) = payloads.get_unchecked(micro.arg as usize) {
                let f1 = ((*data >> 16) & 0xFF) as u8;
                let f2 = ((*data >> 40) & 0xFF) as u8;
                apply_muladd2(*data, f1, f2, cells, idx, ptr, mask);
            }
        },
        MICRO_GUARDED_CLEAR => unsafe {
            if *cells.get_unchecked(idx) != 0 {
                if let RtPayload::GuardedClear(targets) = payloads.get_unchecked(micro.arg as usize)
                {
                    for &off in targets.iter() {
                        let target = (ptr + usize::from(off)) & mask;
                        *cells.get_unchecked_mut(target) = 0;
                    }
                }
                *cells.get_unchecked_mut(idx) = 0;
            }
        },
        _ => unreachable!("unknown micro-op"),
    }
}

/// Execute a compiled straight-line block in place.
///
/// `idx` is always masked onto the tape, whose length is `mask + 1`, so the
/// unchecked accesses in `apply_micro` stay within `cells`.
#[inline(always)]
fn exec_micros(
    micros: &[Micro],
    payloads: &[RtPayload],
    cells: &mut [u8],
    ptr: usize,
    mask: usize,
) {
    debug_assert_eq!(cells.len(), mask + 1);
    match micros {
        [] => {}
        [a] => apply_micro(*a, payloads, cells, ptr, mask),
        [a, b] => {
            apply_micro(*a, payloads, cells, ptr, mask);
            apply_micro(*b, payloads, cells, ptr, mask);
        }
        [a, b, c] => {
            apply_micro(*a, payloads, cells, ptr, mask);
            apply_micro(*b, payloads, cells, ptr, mask);
            apply_micro(*c, payloads, cells, ptr, mask);
        }
        [a, b, c, d] => {
            apply_micro(*a, payloads, cells, ptr, mask);
            apply_micro(*b, payloads, cells, ptr, mask);
            apply_micro(*c, payloads, cells, ptr, mask);
            apply_micro(*d, payloads, cells, ptr, mask);
        }
        _ => {
            for micro in micros {
                apply_micro(*micro, payloads, cells, ptr, mask);
            }
        }
    }
}

/// Execute a compiled block once, charging its IR step cost.
#[inline(always)]
fn run_block(
    info: BlockInfo,
    micros: &[Micro],
    payloads: &[RtPayload],
    cells: &mut [u8],
    ptr: &mut usize,
    mask: usize,
    steps: &mut u64,
) {
    *steps += u64::from(info.cost);
    if info.len > 0 {
        let ops = &micros[info.start as usize..(info.start + info.len) as usize];
        exec_micros(ops, payloads, cells, *ptr, mask);
    }
    *ptr = (*ptr + usize::from(info.delta)) & mask;
}

/// Run a `MoveLoop`: `while tape[ptr] != 0 { ptr = (ptr + delta) & mask }`.
/// Returns `Err(steps)` when a guard trips, in which case the caller reports
/// an incomplete outcome with that step count.
#[inline(always)]
fn run_move_loop(
    cells: &mut [u8],
    ptr: &mut usize,
    mask: usize,
    delta: u16,
    steps: &mut u64,
    step_budget: u64,
    deadline: Instant,
) -> Result<(), u64> {
    if *steps >= step_budget {
        return Err(step_budget + 1);
    }
    *steps += 1;
    if *steps & 0xFFFF == 0 && Instant::now() >= deadline {
        return Err((*steps).min(step_budget));
    }
    if unsafe { *cells.get_unchecked(*ptr) } == 0 {
        return Ok(());
    }
    let delta = usize::from(delta);
    loop {
        let rem = step_budget - *steps;
        if rem < 2 {
            return Err(step_budget + 1);
        }
        const MOVE_BATCH: u64 = 1 << 14;
        let max_moves = if rem >= 2 * MOVE_BATCH {
            MOVE_BATCH
        } else {
            rem / 2
        };
        let probe = *steps;
        let mut count = 0u64;
        let mut stopped = false;
        while count + 4 <= max_moves {
            if unsafe { *cells.get_unchecked(*ptr) } == 0 {
                stopped = true;
                break;
            }
            *ptr = (*ptr + delta) & mask;
            if unsafe { *cells.get_unchecked(*ptr) } == 0 {
                count += 1;
                stopped = true;
                break;
            }
            *ptr = (*ptr + delta) & mask;
            if unsafe { *cells.get_unchecked(*ptr) } == 0 {
                count += 2;
                stopped = true;
                break;
            }
            *ptr = (*ptr + delta) & mask;
            if unsafe { *cells.get_unchecked(*ptr) } == 0 {
                count += 3;
                stopped = true;
                break;
            }
            *ptr = (*ptr + delta) & mask;
            count += 4;
        }
        if !stopped {
            while count < max_moves {
                if unsafe { *cells.get_unchecked(*ptr) } == 0 {
                    break;
                }
                *ptr = (*ptr + delta) & mask;
                count += 1;
            }
        }
        *steps += 2 * count;
        let next_sample = (probe & !0xFFFF) + 0x10000;
        if *steps >= next_sample && Instant::now() >= deadline {
            return Err(next_sample.min(step_budget));
        }
        if unsafe { *cells.get_unchecked(*ptr) } == 0 {
            return Ok(());
        }
    }
}

/// Single-op loop where each iteration's write target is the cell cleared by
/// the previous iteration. From the second iteration on the target's old value
/// is known to be zero, so the load-add disappears.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn run_cleared_target_loop(
    kind: u8,
    pre: u8,
    factor: u8,
    off: usize,
    target_off: usize,
    delta: usize,
    unit: u64,
    cells: &mut [u8],
    mut ptr: usize,
    mask: usize,
    mut steps: u64,
    step_budget: u64,
    deadline: Instant,
) -> Result<(u64, usize), u64> {
    macro_rules! cleared_loop {
        ($update:expr) => {{
            let mut first = true;
            loop {
                if unsafe { *cells.get_unchecked(ptr) } == 0 {
                    if steps >= step_budget {
                        return Err(step_budget + 1);
                    }
                    steps += 1;
                    if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                        return Err(steps);
                    }
                    return Ok((steps, ptr));
                }
                let rem = step_budget - steps;
                if rem < unit {
                    return Err(step_budget + 1);
                }
                const BATCH: u64 = 1 << 14;
                let max_iters = if rem >= unit.saturating_mul(BATCH) {
                    BATCH
                } else {
                    (rem / unit).max(1)
                };
                let probe = steps;
                let mut count = 0u64;
                while count < max_iters {
                    if unsafe { *cells.get_unchecked(ptr) } == 0 {
                        break;
                    }
                    let idx = (ptr + off) & mask;
                    let raw = unsafe { *cells.get_unchecked(idx) };
                    let value = $update(raw.wrapping_add(pre));
                    let target = (ptr + target_off) & mask;
                    unsafe {
                        if first {
                            let cell = cells.get_unchecked_mut(target);
                            *cell = cell.wrapping_add(value);
                            first = false;
                        } else {
                            *cells.get_unchecked_mut(target) = value;
                        }
                        *cells.get_unchecked_mut(idx) = 0;
                    }
                    ptr = (ptr + delta) & mask;
                    count += 1;
                }
                steps += count * unit;
                let next_sample = (probe & !0xFFFF) + 0x10000;
                if steps >= next_sample && Instant::now() >= deadline {
                    return Err(next_sample.min(step_budget));
                }
            }
        }};
    }
    match kind {
        MICRO_MUL_ADD1_UNIT => cleared_loop!(|v: u8| v),
        MICRO_MUL_ADD1_NEG => cleared_loop!(|v: u8| v.wrapping_neg()),
        MICRO_MUL_ADD1_TWO => cleared_loop!(|v: u8| v.wrapping_add(v)),
        _ => cleared_loop!(|v: u8| v.wrapping_mul(factor)),
    }
}

/// Execute compiled code. This is the hot loop: all state is local, except the
/// output buffer, and every instruction is one small `match` arm.
fn run(program: &Program<'_>, cfg: &Config, step_budget: u64, deadline: Duration) -> Outcome {
    let tape = cfg.semantics.tape_cells as usize;
    let mask = tape - 1;
    let mut cells = vec![0u8; tape];
    let mut ptr = 0usize;
    let mut out = Vec::new();
    let mut steps = 0u64;
    let deadline = Instant::now() + deadline;
    let mut pc = 0usize;
    let code = &program.code;
    let micros = &program.micros;
    let payloads = &program.payloads;

    // Charge one loop test and enforce the guards. Blocks can batch several
    // steps ahead, so a budget trip is clamped to `budget + 1` exactly like the
    // reference simulator.
    macro_rules! charge_test {
        () => {
            if steps >= step_budget {
                return Outcome {
                    steps: step_budget + 1,
                    out,
                    completed: false,
                };
            }
            steps += 1;
            if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                return Outcome {
                    steps,
                    out,
                    completed: false,
                };
            }
        };
    }

    while pc < code.len() {
        // Loop tests are the most common control instructions; handle both
        // polarities before the full instruction dispatch.
        if let Inst::Jz(target) = &code[pc] {
            charge_test!();
            if unsafe { *cells.get_unchecked(ptr) } == 0 {
                pc = *target;
            } else {
                pc += 1;
            }
            continue;
        }
        if let Inst::Jnz(target) = &code[pc] {
            charge_test!();
            if unsafe { *cells.get_unchecked(ptr) } != 0 {
                pc = *target;
            } else {
                pc += 1;
            }
            continue;
        }
        match &code[pc] {
            Inst::Block {
                start,
                len,
                cost,
                delta,
            } => {
                // Non-output work is pure state mutation, so the exact point a
                // step budget is crossed is unobservable: the next output,
                // loop or program end reports `budget + 1` instead. This keeps
                // the hot block path free of per-instruction guards.
                steps += u64::from(*cost);
                if *len > 0 {
                    let ops = &micros[*start as usize..(*start + *len) as usize];
                    exec_micros(ops, payloads, &mut cells, ptr, mask);
                }
                ptr = (ptr + usize::from(*delta)) & mask;
                pc += 1;
            }
            Inst::LoopBlock {
                start,
                len,
                cost,
                delta,
                summary,
            } => {
                if steps >= step_budget {
                    return Outcome {
                        steps: step_budget + 1,
                        out,
                        completed: false,
                    };
                }
                let ops = if *len > 0 {
                    &micros[*start as usize..(*start + *len) as usize]
                } else {
                    &[][..]
                };
                let body_cost = u64::from(*cost);
                let delta_raw = *delta;
                let delta = usize::from(delta_raw);

                // A pointwise body with no net pointer movement has a closed
                // form: solve the control cell's modular countdown and apply
                // every other cell's accumulated transformation directly.
                if *summary != u32::MAX {
                    let summary_info = &program.summaries[*summary as usize];
                    let value = cells[ptr];
                    if value == 0 {
                        if steps >= step_budget {
                            return Outcome {
                                steps: step_budget + 1,
                                out,
                                completed: false,
                            };
                        }
                        steps += 1;
                        if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                            return Outcome {
                                steps,
                                out,
                                completed: false,
                            };
                        }
                        pc += 1;
                        continue;
                    }
                    let Some(k) = loop_iterations(summary_info.control, value) else {
                        return Outcome {
                            steps: step_budget + 1,
                            out,
                            completed: false,
                        };
                    };
                    let total = k * (body_cost + 1) + 1;
                    let sample = (steps & !0xFFFF) + 0x10000;
                    if total > step_budget - steps {
                        if sample <= step_budget
                            && sample <= steps + total
                            && Instant::now() >= deadline
                        {
                            return Outcome {
                                steps: sample,
                                out,
                                completed: false,
                            };
                        }
                        return Outcome {
                            steps: step_budget + 1,
                            out,
                            completed: false,
                        };
                    }
                    if sample <= steps + total && Instant::now() >= deadline {
                        return Outcome {
                            steps: sample,
                            out,
                            completed: false,
                        };
                    }
                    let k_byte = k as u8;
                    for &(off, transform) in &summary_info.cells {
                        let idx = (ptr + usize::from(off)) & mask;
                        match transform {
                            CellTransform::Add(d) => unsafe {
                                let cell = cells.get_unchecked_mut(idx);
                                *cell = cell.wrapping_add(k_byte.wrapping_mul(d));
                            },
                            CellTransform::Const(c) => unsafe {
                                *cells.get_unchecked_mut(idx) = c;
                            },
                            CellTransform::Identity => {}
                        }
                    }
                    steps += total;
                    pc += 1;
                    continue;
                }

                let unit = body_cost + 1;

                // Single-op loop bodies are common; avoid the micro-op dispatch
                // loop for them.
                if ops.len() == 1 {
                    let micro = ops[0];
                    let off = usize::from(micro.off);
                    let arg = micro.arg;
                    macro_rules! single_body {
                        ($step:block) => {
                            loop {
                                if unsafe { *cells.get_unchecked(ptr) } == 0 {
                                    if steps >= step_budget {
                                        return Outcome {
                                            steps: step_budget + 1,
                                            out,
                                            completed: false,
                                        };
                                    }
                                    steps += 1;
                                    if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                                        return Outcome {
                                            steps,
                                            out,
                                            completed: false,
                                        };
                                    }
                                    pc += 1;
                                    break;
                                }
                                let rem = step_budget - steps;
                                if rem < unit {
                                    return Outcome {
                                        steps: step_budget + 1,
                                        out,
                                        completed: false,
                                    };
                                }
                                const BATCH: u64 = 1 << 14;
                                let max_iters = if rem >= unit.saturating_mul(BATCH) {
                                    BATCH
                                } else {
                                    (rem / unit).max(1)
                                };
                                let probe = steps;
                                let mut count = 0u64;
                                let mut stopped = false;
                                while count + 4 <= max_iters {
                                    if unsafe { *cells.get_unchecked(ptr) } == 0 {
                                        stopped = true;
                                        break;
                                    }
                                    $step
                                    ptr = (ptr + delta) & mask;
                                    if unsafe { *cells.get_unchecked(ptr) } == 0 {
                                        count += 1;
                                        stopped = true;
                                        break;
                                    }
                                    $step
                                    ptr = (ptr + delta) & mask;
                                    if unsafe { *cells.get_unchecked(ptr) } == 0 {
                                        count += 2;
                                        stopped = true;
                                        break;
                                    }
                                    $step
                                    ptr = (ptr + delta) & mask;
                                    if unsafe { *cells.get_unchecked(ptr) } == 0 {
                                        count += 3;
                                        stopped = true;
                                        break;
                                    }
                                    $step
                                    ptr = (ptr + delta) & mask;
                                    count += 4;
                                }
                                if !stopped {
                                    while count < max_iters {
                                        if unsafe { *cells.get_unchecked(ptr) } == 0 {
                                            break;
                                        }
                                        $step
                                        ptr = (ptr + delta) & mask;
                                        count += 1;
                                    }
                                }
                                steps += count * unit;
                                let next_sample = (probe & !0xFFFF) + 0x10000;
                                if steps >= next_sample && Instant::now() >= deadline {
                                    return Outcome {
                                        steps: next_sample.min(step_budget),
                                        out,
                                        completed: false,
                                    };
                                }
                            }
                        };
                    }
                    match micro.kind {
                        MICRO_ADD => single_body!({
                            let idx = (ptr + off) & mask;
                            unsafe {
                                let cell = cells.get_unchecked_mut(idx);
                                *cell = cell.wrapping_add(arg as u8);
                            }
                        }),
                        MICRO_SET => single_body!({
                            let idx = (ptr + off) & mask;
                            unsafe {
                                *cells.get_unchecked_mut(idx) = arg as u8;
                            }
                        }),
                        MICRO_CLEAR => single_body!({
                            let idx = (ptr + off) & mask;
                            unsafe {
                                *cells.get_unchecked_mut(idx) = 0;
                            }
                        }),
                        MICRO_MUL_ADD1 | MICRO_MUL_ADD1_UNIT | MICRO_MUL_ADD1_NEG
                        | MICRO_MUL_ADD1_TWO => {
                            let target_off = (arg & 0xFFFF) as usize;
                            let post = (arg >> 24) as u8;
                            let kind = micro.kind;
                            let mid = (arg >> 16) as u8;
                            let (factor, pre) = if kind == MICRO_MUL_ADD1 {
                                (mid, 0u8)
                            } else {
                                (1u8, mid)
                            };
                            if post == 0
                                && (delta_raw.wrapping_add(target_off as u16) & mask as u16)
                                    == micro.off
                            {
                                match run_cleared_target_loop(
                                    kind,
                                    pre,
                                    factor,
                                    usize::from(micro.off),
                                    target_off,
                                    delta,
                                    unit,
                                    &mut cells,
                                    ptr,
                                    mask,
                                    steps,
                                    step_budget,
                                    deadline,
                                ) {
                                    Ok((new_steps, new_ptr)) => {
                                        steps = new_steps;
                                        ptr = new_ptr;
                                        pc += 1;
                                    }
                                    Err(err_steps) => {
                                        return Outcome {
                                            steps: err_steps,
                                            out,
                                            completed: false,
                                        };
                                    }
                                }
                                continue;
                            }
                            macro_rules! mul_loop {
                                ($update:expr) => {
                                    single_body!({
                                        let idx = (ptr + off) & mask;
                                        unsafe {
                                            let raw = *cells.get_unchecked(idx);
                                            let value = raw.wrapping_add(pre);
                                            let target = (ptr + target_off) & mask;
                                            let cell = cells.get_unchecked_mut(target);
                                            let value = $update(value);
                                            *cell = cell.wrapping_add(value);
                                            *cells.get_unchecked_mut(idx) = post;
                                        }
                                    })
                                };
                            }
                            match kind {
                                MICRO_MUL_ADD1_UNIT => mul_loop!(|value: u8| value),
                                MICRO_MUL_ADD1_NEG => mul_loop!(|value: u8| value.wrapping_neg()),
                                MICRO_MUL_ADD1_TWO => {
                                    mul_loop!(|value: u8| value.wrapping_add(value))
                                }
                                _ => mul_loop!(|value: u8| value.wrapping_mul(factor)),
                            }
                        }
                        MICRO_MUL_ADD => {
                            let (targets, pre, post): (&[(u16, u8)], u8, u8) =
                                match &payloads[arg as usize] {
                                    RtPayload::MulAddN(boxed) => (&boxed.0, boxed.1, boxed.2),
                                    _ => unreachable!(),
                                };
                            single_body!({
                                let idx = (ptr + off) & mask;
                                unsafe {
                                    let value = cells.get_unchecked(idx).wrapping_add(pre);
                                    for &(target_off, factor) in targets {
                                        let target = (ptr + usize::from(target_off)) & mask;
                                        let cell = cells.get_unchecked_mut(target);
                                        *cell = cell.wrapping_add(value.wrapping_mul(factor));
                                    }
                                    *cells.get_unchecked_mut(idx) = post;
                                }
                            })
                        }
                        MICRO_MUL_ADD2_GEN | MICRO_MUL_ADD2_UU | MICRO_MUL_ADD2_UN
                        | MICRO_MUL_ADD2_NU => {
                            let data = match &payloads[arg as usize] {
                                RtPayload::MulAdd2(data) => *data,
                                _ => unreachable!(),
                            };
                            let target1 = (data & 0xFFFF) as usize;
                            let target2 = ((data >> 24) & 0xFFFF) as usize;
                            let pre = ((data >> 48) & 0xFF) as u8;
                            let post = ((data >> 56) & 0xFF) as u8;
                            let factor1 = ((data >> 16) & 0xFF) as u8;
                            let factor2 = ((data >> 40) & 0xFF) as u8;
                            let kind = micro.kind;
                            macro_rules! mul2_loop {
                                ($f1:expr, $f2:expr) => {
                                    single_body!({
                                        let idx = (ptr + off) & mask;
                                        unsafe {
                                            let value = cells.get_unchecked(idx).wrapping_add(pre);
                                            let v1 = if $f1 == 1 {
                                                value
                                            } else if $f1 == 255 {
                                                value.wrapping_neg()
                                            } else {
                                                value.wrapping_mul($f1)
                                            };
                                            let t1 = (ptr + target1) & mask;
                                            let c1 = cells.get_unchecked_mut(t1);
                                            *c1 = c1.wrapping_add(v1);
                                            let v2 = if $f2 == 1 {
                                                value
                                            } else if $f2 == 255 {
                                                value.wrapping_neg()
                                            } else {
                                                value.wrapping_mul($f2)
                                            };
                                            let t2 = (ptr + target2) & mask;
                                            let c2 = cells.get_unchecked_mut(t2);
                                            *c2 = c2.wrapping_add(v2);
                                            *cells.get_unchecked_mut(idx) = post;
                                        }
                                    })
                                };
                            }
                            match kind {
                                MICRO_MUL_ADD2_UU => mul2_loop!(1u8, 1u8),
                                MICRO_MUL_ADD2_UN => mul2_loop!(1u8, 255u8),
                                MICRO_MUL_ADD2_NU => mul2_loop!(255u8, 1u8),
                                _ => mul2_loop!(factor1, factor2),
                            }
                        }
                        _ => {}
                    }
                    if matches!(
                        micro.kind,
                        MICRO_ADD
                            | MICRO_SET
                            | MICRO_CLEAR
                            | MICRO_MUL_ADD1
                            | MICRO_MUL_ADD1_UNIT
                            | MICRO_MUL_ADD1_NEG
                            | MICRO_MUL_ADD1_TWO
                            | MICRO_MUL_ADD
                            | MICRO_MUL_ADD2_GEN
                            | MICRO_MUL_ADD2_UU
                            | MICRO_MUL_ADD2_UN
                            | MICRO_MUL_ADD2_NU
                    ) {
                        continue;
                    }
                }

                macro_rules! generic_loop {
                    ($body:block) => {
                        loop {
                            if unsafe { *cells.get_unchecked(ptr) } == 0 {
                                if steps >= step_budget {
                                    return Outcome {
                                        steps: step_budget + 1,
                                        out,
                                        completed: false,
                                    };
                                }
                                steps += 1;
                                if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                                    return Outcome {
                                        steps,
                                        out,
                                        completed: false,
                                    };
                                }
                                pc += 1;
                                break;
                            }

                            let rem = step_budget - steps;
                            if rem < unit {
                                return Outcome {
                                    steps: step_budget + 1,
                                    out,
                                    completed: false,
                                };
                            }
                            const BATCH: u64 = 1 << 14;
                            let max_iters = if rem >= unit.saturating_mul(BATCH) {
                                BATCH
                            } else {
                                (rem / unit).max(1)
                            };
                            let probe = steps;
                            let mut count = 0u64;
                            while count < max_iters {
                                if unsafe { *cells.get_unchecked(ptr) } == 0 {
                                    break;
                                }
                                $body
                                ptr = (ptr + delta) & mask;
                                count += 1;
                            }
                            steps += count * unit;
                            let next_sample = (probe & !0xFFFF) + 0x10000;
                            if steps >= next_sample && Instant::now() >= deadline {
                                return Outcome {
                                    steps: next_sample.min(step_budget),
                                    out,
                                    completed: false,
                                };
                            }
                        }
                    };
                }
                match ops {
                    [] => generic_loop!({}),
                    [a] => {
                        let a = *a;
                        generic_loop!({
                            apply_micro(a, payloads, &mut cells, ptr, mask);
                        })
                    }
                    [a, b] => {
                        let a = *a;
                        let b = *b;
                        generic_loop!({
                            apply_micro(a, payloads, &mut cells, ptr, mask);
                            apply_micro(b, payloads, &mut cells, ptr, mask);
                        })
                    }
                    [a, b, c] => {
                        let a = *a;
                        let b = *b;
                        let c = *c;
                        generic_loop!({
                            apply_micro(a, payloads, &mut cells, ptr, mask);
                            apply_micro(b, payloads, &mut cells, ptr, mask);
                            apply_micro(c, payloads, &mut cells, ptr, mask);
                        })
                    }
                    [a, b, c, d] => {
                        let a = *a;
                        let b = *b;
                        let c = *c;
                        let d = *d;
                        generic_loop!({
                            apply_micro(a, payloads, &mut cells, ptr, mask);
                            apply_micro(b, payloads, &mut cells, ptr, mask);
                            apply_micro(c, payloads, &mut cells, ptr, mask);
                            apply_micro(d, payloads, &mut cells, ptr, mask);
                        })
                    }
                    _ => generic_loop!({
                        for micro in ops {
                            apply_micro(*micro, payloads, &mut cells, ptr, mask);
                        }
                    }),
                }
            }
            Inst::Out => {
                if steps >= step_budget {
                    return Outcome {
                        steps: step_budget + 1,
                        out,
                        completed: false,
                    };
                }
                steps += 1;
                if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                if out.len() >= OUTPUT_CAP {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                out.push(unsafe { *cells.get_unchecked(ptr) });
                pc += 1;
            }
            Inst::OutConst(bytes) => {
                if steps >= step_budget {
                    return Outcome {
                        steps: step_budget + 1,
                        out,
                        completed: false,
                    };
                }
                steps += 1;
                if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                if out.len() + bytes.len() > OUTPUT_CAP {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                out.extend_from_slice(bytes);
                pc += 1;
            }
            // Screened out before simulation; treat as unprovable just in case.
            Inst::In => {
                if steps >= step_budget {
                    return Outcome {
                        steps: step_budget + 1,
                        out,
                        completed: false,
                    };
                }
                steps += 1;
                if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                return Outcome {
                    steps,
                    out,
                    completed: false,
                };
            }
            Inst::MoveLoop(delta) => {
                if let Err(steps) = run_move_loop(
                    &mut cells,
                    &mut ptr,
                    mask,
                    *delta,
                    &mut steps,
                    step_budget,
                    deadline,
                ) {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                pc += 1;
            }
            Inst::BlockJnz { block, target } => {
                let info = program.fused_blocks[*block as usize];
                run_block(
                    info, micros, payloads, &mut cells, &mut ptr, mask, &mut steps,
                );
                charge_test!();
                if unsafe { *cells.get_unchecked(ptr) } != 0 {
                    pc = *target;
                } else {
                    pc += 1;
                }
            }
            Inst::BlockJz { block, target } => {
                let info = program.fused_blocks[*block as usize];
                run_block(
                    info, micros, payloads, &mut cells, &mut ptr, mask, &mut steps,
                );
                charge_test!();
                if unsafe { *cells.get_unchecked(ptr) } == 0 {
                    pc = *target;
                } else {
                    pc += 1;
                }
            }
            Inst::BlockMoveLoop { block, delta } => {
                let info = program.fused_blocks[*block as usize];
                run_block(
                    info, micros, payloads, &mut cells, &mut ptr, mask, &mut steps,
                );
                if let Err(steps) = run_move_loop(
                    &mut cells,
                    &mut ptr,
                    mask,
                    *delta,
                    &mut steps,
                    step_budget,
                    deadline,
                ) {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                pc += 1;
            }
            Inst::BlockMoveLoopJnz {
                block,
                delta,
                target,
            } => {
                let info = program.fused_blocks[*block as usize];
                run_block(
                    info, micros, payloads, &mut cells, &mut ptr, mask, &mut steps,
                );
                if let Err(steps) = run_move_loop(
                    &mut cells,
                    &mut ptr,
                    mask,
                    *delta,
                    &mut steps,
                    step_budget,
                    deadline,
                ) {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                charge_test!();
                if unsafe { *cells.get_unchecked(ptr) } != 0 {
                    pc = *target;
                } else {
                    pc += 1;
                }
            }
            Inst::MoveLoopJnz { delta, target } => {
                if let Err(steps) = run_move_loop(
                    &mut cells,
                    &mut ptr,
                    mask,
                    *delta,
                    &mut steps,
                    step_budget,
                    deadline,
                ) {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                charge_test!();
                if unsafe { *cells.get_unchecked(ptr) } != 0 {
                    pc = *target;
                } else {
                    pc += 1;
                }
            }
            Inst::MoveLoopBlock { delta, block } => {
                if let Err(steps) = run_move_loop(
                    &mut cells,
                    &mut ptr,
                    mask,
                    *delta,
                    &mut steps,
                    step_budget,
                    deadline,
                ) {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                let info = program.fused_blocks[*block as usize];
                run_block(
                    info, micros, payloads, &mut cells, &mut ptr, mask, &mut steps,
                );
                pc += 1;
            }
            // A scan has no observable effect beyond moving the pointer, so the
            // simulator can execute it directly. Charge one step per tested
            // cell so a runaway scan still trips the budget.
            Inst::Scan { step, target } => {
                let step = usize::from(*step);
                // The scan operation itself charges one step, then each tested
                // cell charges one more, matching the recursive simulator.
                if steps >= step_budget {
                    return Outcome {
                        steps: step_budget + 1,
                        out,
                        completed: false,
                    };
                }
                steps += 1;
                if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                loop {
                    if steps >= step_budget {
                        return Outcome {
                            steps: step_budget + 1,
                            out,
                            completed: false,
                        };
                    }
                    steps += 1;
                    if steps & 0xFFFF == 0 && Instant::now() >= deadline {
                        return Outcome {
                            steps,
                            out,
                            completed: false,
                        };
                    }
                    if unsafe { *cells.get_unchecked(ptr) } == *target {
                        pc += 1;
                        break;
                    }
                    ptr = (ptr + step) & mask;
                }
            }
            Inst::Jz(_) | Inst::Jnz(_) => unreachable!("handled above"),
        }
    }

    if steps > step_budget {
        return Outcome {
            steps: step_budget + 1,
            out,
            completed: false,
        };
    }
    Outcome {
        steps,
        out,
        completed: true,
    }
}

/// The previous recursive interpreter, kept only as a test oracle.
///
/// Every equivalence test compares the flat interpreter against this code, so a
/// change in step accounting cannot slip through unnoticed.
#[cfg(test)]
struct ReferenceSimulator {
    cells: Vec<u8>,
    mask: usize,
    ptr: usize,
    out: Vec<u8>,
    steps: u64,
    step_budget: u64,
    deadline: Instant,
}

#[cfg(test)]
impl ReferenceSimulator {
    fn tick(&mut self) -> bool {
        self.steps += 1;
        if self.steps > self.step_budget {
            return false;
        }
        if self.steps & 0xFFFF == 0 && Instant::now() >= self.deadline {
            return false;
        }
        true
    }

    fn cell(&self) -> u8 {
        self.cells[self.ptr]
    }

    fn exec(&mut self, ops: &[Op]) -> bool {
        for op in ops {
            match &op.kind {
                Kind::Loop(body) => loop {
                    if !self.tick() {
                        return false;
                    }
                    if self.cell() == 0 {
                        break;
                    }
                    if !self.exec(body) {
                        return false;
                    }
                },
                other => {
                    if !self.tick() {
                        return false;
                    }
                    if !self.apply(other) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn apply(&mut self, kind: &Kind) -> bool {
        match kind {
            Kind::Add(delta) => {
                let cell = &mut self.cells[self.ptr];
                *cell = cell.wrapping_add(*delta);
            }
            Kind::Move(delta) => {
                self.ptr = (self.ptr + usize::from(*delta)) & self.mask;
            }
            Kind::Set(value) => self.cells[self.ptr] = *value,
            Kind::Clear => self.cells[self.ptr] = 0,
            Kind::GuardedClear(offsets) => {
                if self.cell() != 0 {
                    for offset in offsets {
                        let index = (self.ptr + usize::from(*offset)) & self.mask;
                        self.cells[index] = 0;
                    }
                    self.cells[self.ptr] = 0;
                }
            }
            Kind::MulAdd(moves) => {
                let value = self.cell();
                for (offset, factor) in moves {
                    let index = (self.ptr + usize::from(*offset)) & self.mask;
                    self.cells[index] = self.cells[index].wrapping_add(value.wrapping_mul(*factor));
                }
                self.cells[self.ptr] = 0;
            }
            Kind::Scan { stride, target } => {
                let tape = (self.mask + 1) as i64;
                loop {
                    if !self.tick() {
                        return false;
                    }
                    if self.cell() == *target {
                        break;
                    }
                    self.ptr = (self.ptr as i64 + i64::from(*stride)).rem_euclid(tape) as usize;
                }
            }
            Kind::Out => {
                if self.out.len() >= OUTPUT_CAP {
                    return false;
                }
                self.out.push(self.cell());
            }
            Kind::OutConst(bytes) => {
                if self.out.len() + bytes.len() > OUTPUT_CAP {
                    return false;
                }
                self.out.extend_from_slice(bytes);
            }
            Kind::In => return false,
            Kind::TableAdd(_) => unreachable!("folding skips table-summarized programs"),
            Kind::Loop(_) => unreachable!("loops are handled by exec"),
        }
        true
    }
}

#[cfg(test)]
fn reference_simulate(ops: &[Op], cfg: &Config, step_budget: u64, deadline: Duration) -> Outcome {
    let tape = cfg.semantics.tape_cells as usize;
    let mut sim = ReferenceSimulator {
        cells: vec![0; tape],
        mask: tape - 1,
        ptr: 0,
        out: Vec::new(),
        steps: 0,
        step_budget,
        deadline: Instant::now() + deadline,
    };
    let completed = sim.exec(ops);
    Outcome {
        steps: sim.steps,
        out: sim.out,
        completed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Semantics;
    use crate::ir::{build, kinds};

    fn ops(src: &str) -> Vec<Op> {
        build(src, &Config::default()).unwrap()
    }

    fn cfg_with_tape(cells: u32) -> Config {
        Config {
            semantics: Semantics {
                tape_cells: cells,
                ..Semantics::default()
            },
            ..Config::default()
        }
    }

    /// The lowered but *unfolded* program, so tests can feed the pass directly.
    fn lowered(src: &str, cfg: &Config) -> Vec<Op> {
        crate::ir::lower::lower(crate::ir::parse::parse(src).unwrap(), cfg)
    }

    #[test]
    fn a_silent_terminating_program_becomes_empty() {
        let folded = Fold::default().run(lowered("+++", &Config::default()), &Config::default());
        assert!(folded.is_empty(), "no output means dead computation");
    }

    #[test]
    fn a_constant_program_becomes_one_out_const() {
        let folded = Fold::default().run(lowered("+++.", &Config::default()), &Config::default());
        assert_eq!(kinds(&folded), vec![Kind::OutConst(vec![3])]);
    }

    #[test]
    fn loops_and_mul_adds_are_simulated() {
        // 8 * 8 + 1 = 65.
        let folded = Fold::default().run(
            lowered("++++++++[>++++++++<-]>+.", &Config::default()),
            &Config::default(),
        );
        assert_eq!(kinds(&folded), vec![Kind::OutConst(vec![b'A'])]);
    }

    #[test]
    fn tape_wrapping_is_modelled() {
        // On a 16-cell tape `<<<` lands on cell 13; `+` there then `.` prints 1.
        let cfg = cfg_with_tape(16);
        let folded = Fold::default().run(lowered("<<<+.", &cfg), &cfg);
        assert_eq!(kinds(&folded), vec![Kind::OutConst(vec![1])]);
    }

    #[test]
    fn mul_add_targets_wrap_onto_the_low_cells() {
        // On a 16-cell tape, offset 1 from cell 15 is cell 0. `MulAdd` must use
        // the wrapped target, then clear only the control cell.
        use crate::ir::op;
        let cfg = cfg_with_tape(16);
        let program = vec![
            op(Kind::Add(2)),
            op(Kind::Move(15)),
            op(Kind::MulAdd(vec![(1, 1)])),
            op(Kind::Out),     // control cell, now zero
            op(Kind::Move(1)), // cell 0
            op(Kind::Out),     // 2
        ];
        let folded = Fold::default().run(program, &cfg);
        assert_eq!(kinds(&folded), vec![Kind::OutConst(vec![0, 2])]);
    }

    #[test]
    fn a_budget_trip_leaves_the_program_unchanged() {
        let cfg = Config::default();
        let program = lowered("+[]", &cfg);
        // `+[]` never terminates; a tiny budget must report failure, and the
        // pass must return the original program, not a partial result.
        let folded = Fold::with_budget(16, Duration::from_secs(1)).run(program.clone(), &cfg);
        assert_eq!(kinds(&folded), kinds(&program));
    }

    /// A terminating program with three nested counters. The cost is dominated
    /// by `outer × middle × inner` loop iterations, so it is easy to make a
    /// predictable multi-million-step run. The trailing `A` gives folding
    /// something to emit.
    fn nested_counter(outer: u8, middle: u8, inner: u8) -> Vec<Op> {
        use crate::ir::op;
        let decrement = || op(Kind::Add(255)); // wrapping -1
        let innermost = vec![op(Kind::Loop(vec![decrement()]))];
        let mut middle_body = vec![op(Kind::Move(1)), op(Kind::Set(inner))];
        middle_body.extend(innermost);
        middle_body.push(op(Kind::Move(65535))); // back to the middle counter
        middle_body.push(decrement());
        let mut outer_body = vec![op(Kind::Move(1)), op(Kind::Set(middle))];
        outer_body.push(op(Kind::Loop(middle_body)));
        outer_body.push(op(Kind::Move(65535))); // back to the outer counter
        outer_body.push(decrement());
        vec![
            op(Kind::Set(outer)),
            op(Kind::Loop(outer_body)),
            op(Kind::Set(b'A')),
            op(Kind::Out),
        ]
    }

    /// A terminating program that needs more ticks than `O1_STEPS` but far
    /// below `O2_STEPS`. Two passes of the three nested counters
    /// (255 × 255 × 255) make the cost predictable, and each pass ends with an
    /// `A` output byte.
    fn proof_longer_than_o1() -> Vec<Op> {
        let mut program = nested_counter(255, 255, 255);
        program.extend(nested_counter(255, 255, 255));
        program
    }

    #[test]
    fn a_proof_over_the_o1_budget_folds_at_o2() {
        let program = proof_longer_than_o1();
        let o1 = Config {
            opt_level: OptLevel::O1,
            ..Config::default()
        };
        let o2 = Config {
            opt_level: OptLevel::O2,
            ..Config::default()
        };

        // Isolate the step budget from the clock: the proof is rejected by
        // `O1_STEPS`, not by the deadline.
        let folded = Fold::with_budget(O1_STEPS, Duration::from_secs(60)).run(program.clone(), &o1);
        assert_eq!(
            kinds(&folded),
            kinds(&program),
            "the O1 step budget must not prove a program larger than its budget"
        );

        let folded = Fold::default().run(program, &o2);
        assert_eq!(kinds(&folded), vec![Kind::OutConst(vec![b'A', b'A'])]);
    }

    #[test]
    fn o2_deadline_leaves_headroom_for_the_full_proof() {
        // `mandelbrot` needs ~2.58e9 steps and ~11 s on the reference host, so
        // the step budget must be what stops a proof, with the deadline well
        // above the time the budget actually takes.
        const { assert!(O2_STEPS > O1_STEPS) };
        assert!(
            O2_DEADLINE >= Duration::from_secs(30),
            "the O2 deadline must not pre-empt a proof that fits the step budget"
        );
    }

    #[test]
    fn a_program_with_input_is_untouched() {
        let cfg = Config::default();
        for source in ["+,", ",.", ",[.,]", "+[->+<],."] {
            let program = ops(source);
            let folded = Fold::default().run(program.clone(), &cfg);
            assert_eq!(kinds(&folded), kinds(&program), "source {source:?}");
        }
    }

    #[test]
    fn tracing_disables_folding() {
        let cfg = Config {
            trace: Some(crate::config::Trace::default()),
            ..Config::default()
        };
        let program = lowered("+++.", &cfg);
        let folded = Fold::default().run(program.clone(), &cfg);
        assert_eq!(kinds(&folded), kinds(&program));
    }

    #[test]
    fn output_grows_across_loop_iterations() {
        // `[.-]` counts down, printing 5, 4, 3, 2, 1 before the loop exits.
        let folded =
            Fold::default().run(lowered("+++++[.-]", &Config::default()), &Config::default());
        assert_eq!(kinds(&folded), vec![Kind::OutConst(vec![5, 4, 3, 2, 1])]);
    }

    #[test]
    fn keeps_code_when_the_output_blob_would_be_larger() {
        // 71 ops of code can print more bytes than they occupy; emitting that
        // output as `.rodata` would grow the binary, so the guard refuses.
        assert!(!smaller_than_code(1_744, &ops(&"+".repeat(71))));
        // Small outputs still fold: a 13-byte hello is far below the estimate.
        assert!(smaller_than_code(13, &ops(&"+".repeat(46))));
    }

    #[test]
    fn o0_does_not_fold() {
        let cfg = Config {
            opt_level: OptLevel::O0,
            ..Config::default()
        };
        let program = build("+++.", &cfg).unwrap();
        assert_eq!(
            kinds(&program),
            vec![Kind::Add(1), Kind::Add(1), Kind::Add(1), Kind::Out]
        );
    }

    /// The flat interpreter and the recursive reference must agree on the
    /// exact step count, output bytes and completion status.
    fn assert_matches_reference(label: &str, program: &[Op], cfg: &Config, budget: u64) {
        // Long enough that the deadline can never decide the result; these
        // tests are about the deterministic step budget.
        let deadline = Duration::from_secs(3600);
        let flat = simulate_counted(program, cfg, budget, deadline);
        let reference = reference_simulate(program, cfg, budget, deadline);
        assert_eq!(flat, reference, "case {label}");
    }

    #[test]
    fn flat_interpreter_matches_the_reference_on_a_corpus() {
        let cfg = Config::default();
        let sources = [
            // Plain ops and output.
            "+++.",
            // `MulAdd` produced by lowering.
            "+++++[->+<]>.",
            // A loop the simulator must execute for real (even step).
            "++++[>+<--].>.",
            // Three genuinely nested runtime loops.
            "++[>++[>++[>++<--]<--]<--]>>>.",
            // Scans in both directions.
            "+++>+[>]>>+.",
            ">+++[<].",
            // Wide-stride scans: lowering keeps these as `Loop(Move)` rather
            // than a `Scan`, and the simulator runs them inline.
            "+++[>>>>>>>>>]",
            "+++>>>>>>>>+<<<<<<<<<[>>>>>>>>>]",
            // A loop whose body contains a `MulAdd` and depends on a neighbour,
            // so it cannot be folded away.
            "+++++>+++<[->[->+<]<]>.>.>.",
            // Output inside a loop, 255 iterations.
            "-[.-]",
            // A nested pair of clearing loops.
            "+++++[[-][-]].",
        ];

        for source in sources {
            let program = lowered(source, &cfg);
            assert_matches_reference(source, &program, &cfg, 1_000_000);
        }
    }

    #[test]
    fn flat_interpreter_matches_the_reference_with_out_const() {
        use crate::ir::op;
        let cfg = Config::default();
        let program = vec![
            op(Kind::Add(3)),
            op(Kind::OutConst(vec![1, 2, 3])),
            op(Kind::Loop(vec![
                op(Kind::Add(255)),
                op(Kind::OutConst(vec![b'x'])),
            ])),
            op(Kind::OutConst(vec![4, 5])),
        ];

        assert_matches_reference("out_const", &program, &cfg, 1_000);
        let outcome = simulate_counted(&program, &cfg, 1_000, Duration::from_secs(60));
        assert_eq!(outcome.steps, 13);
        assert_eq!(outcome.out, vec![1, 2, 3, b'x', b'x', b'x', 4, 5]);
        assert!(outcome.completed);
    }

    #[test]
    fn flat_interpreter_matches_the_reference_at_the_budget() {
        let cfg = Config::default();
        // Terminating, non-terminating and scan programs, all around the
        // budget boundary, so abort points are compared too.
        for source in [
            "+[]",
            "[]",
            "++[>[]<-]",
            // An infinite loop whose body only runs fused blocks and a skipped
            // nested loop: every iteration must still reach the guard.
            "+[>[+.]<]",
            "+[.-]",
            "++++[>+<--]",
            "+++[>>>>>>>>>]",
            "+++>>>>>>>>+<<<<<<<<<[>>>>>>>>>]",
        ] {
            let program = lowered(source, &cfg);
            for budget in [0, 1, 2, 3, 5, 10, 16, 64, 1_024] {
                assert_matches_reference(&format!("{source} at {budget}"), &program, &cfg, budget);
            }
        }

        // A scan that can never find its target: target 1 on an all-zero tape.
        use crate::ir::op;
        let never = vec![op(Kind::Scan {
            stride: 1,
            target: 1,
        })];
        for budget in [0, 1, 10, 100, 1_000] {
            assert_matches_reference(&format!("never-scan at {budget}"), &never, &cfg, budget);
        }
    }

    #[test]
    fn flat_step_counts_are_pinned_to_the_reference() {
        let cfg = Config::default();

        // Counts derived from the recursive interpreter's accounting: one per
        // op, one per loop test, one per tested scan cell, zero per back-edge.
        let cases: [(&str, u64, Vec<u8>); 4] = [
            ("+++.", 2, vec![3]),
            ("++++[>+<--].>.", 15, vec![0, 2]),
            ("+++>+[>]>>+.", 9, vec![1]),
            // Wide-stride loop: initial add, then the test/move/test sequence.
            ("+++[>>>>>>>>>]", 4, vec![]),
        ];
        for (source, steps, out) in cases {
            let program = lowered(source, &cfg);
            let expected = Outcome {
                steps,
                out,
                completed: true,
            };
            let flat = simulate_counted(&program, &cfg, 1_000, Duration::from_secs(60));
            let reference = reference_simulate(&program, &cfg, 1_000, Duration::from_secs(60));
            assert_eq!(flat, expected, "flat count for {source:?}");
            assert_eq!(reference, expected, "reference count for {source:?}");
        }

        // `-[.-]`: the initial add, 255 iterations of (test, out, decrement)
        // and the final test.
        let counting = lowered("-[.-]", &cfg);
        let expected_out: Vec<u8> = (1..=255u8).rev().collect();
        let expected = Outcome {
            steps: 1 + 255 * 3 + 1,
            out: expected_out,
            completed: true,
        };
        let flat = simulate_counted(&counting, &cfg, 10_000, Duration::from_secs(60));
        assert_eq!(flat, expected, "flat count for \"-[.-]\"");
    }

    /// Rough throughput of the hot interpreter. Ignored by default because it
    /// is a measurement, not a correctness check; run it with
    /// `cargo test --release -- --ignored micro_benchmark`.
    #[test]
    #[ignore = "throughput micro-benchmark; run with --ignored"]
    fn micro_benchmark_steps_per_second() {
        let cfg = Config::default();
        // ~33M steps of nested loop tests, moves and adds: the same instruction
        // mix as the expensive whole-program proofs.
        let program = nested_counter(255, 255, 255);
        let deadline = Duration::from_secs(60);

        // Warm up, then take the best of five runs to damp scheduler noise.
        let _ = simulate_counted(&program, &cfg, O2_STEPS, deadline);
        let mut best = f64::INFINITY;
        let mut steps = 0;
        for _ in 0..5 {
            let start = Instant::now();
            let outcome = simulate_counted(&program, &cfg, O2_STEPS, deadline);
            let elapsed = start.elapsed().as_secs_f64();
            assert!(outcome.completed, "the benchmark program must terminate");
            steps = outcome.steps;
            best = best.min(elapsed);
        }

        let rate = steps as f64 / best / 1e6;
        eprintln!("fold simulator: {steps} steps in {best:.3} s = {rate:.1} M steps/s");
        assert!(steps > 1_000_000, "benchmark must exercise the hot loop");
    }
}
