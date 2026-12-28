//! Bounded whole-program partial evaluation.
//!
//! When a program never reads input, its entire observable behaviour is the
//! bytes it writes to stdout. The pass in this module runs that program on a
//! deterministic model of the documented semantics — 8-bit wrapping cells, a
//! power-of-two circular tape and wrapping pointer moves — and, if it finishes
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
/// binary bigger. `sierpinski` is the motivating case — 71 ops and 1,440 B of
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
    let code = compile(ops);
    run(&code, cfg, step_budget, deadline)
}

/// One flat instruction.
///
/// The code is a linear stream of these; loops become an explicit conditional
/// jump at the top and an unconditional jump at the bottom. Keeping the payload
/// borrowed from the IR avoids copying `MulAdd`/`OutConst` data per run.
enum Inst<'a> {
    Add(u8),
    Move(u16),
    Set(u8),
    Clear,
    GuardedClear(&'a [u16]),
    MulAdd(&'a [(u16, u8)]),
    Out,
    OutConst(&'a [u8]),
    In,
    Scan {
        stride: i16,
        target: u8,
    },
    /// A loop whose body is one `Move`: a wide-stride scan such as `[>>>>>>>>>]`.
    ///
    /// Lowering keeps these as loops (a dedicated scan instruction would need
    /// block unrolling at every source site), but the simulator can run them
    /// inline. Each iteration still charges one step for the loop test and one
    /// for the move.
    MoveLoop(u16),
    /// Jump to the target when the current cell is zero (the loop test).
    Jz(usize),
    /// Jump to the target unconditionally (the loop back-edge, zero steps).
    Jmp(usize),
}

/// Compile the IR tree into a flat instruction stream with resolved jumps.
fn compile(ops: &[Op]) -> Vec<Inst<'_>> {
    let mut code = Vec::with_capacity(ops.len());
    compile_into(ops, &mut code);
    code
}

fn compile_into<'a>(ops: &'a [Op], code: &mut Vec<Inst<'a>>) {
    for op in ops {
        match &op.kind {
            Kind::Add(delta) => code.push(Inst::Add(*delta)),
            Kind::Move(delta) => code.push(Inst::Move(*delta)),
            Kind::Set(value) => code.push(Inst::Set(*value)),
            Kind::Clear => code.push(Inst::Clear),
            Kind::GuardedClear(offsets) => code.push(Inst::GuardedClear(offsets)),
            Kind::MulAdd(moves) => code.push(Inst::MulAdd(moves)),
            Kind::TableAdd(_) => unreachable!("folding skips table-summarized programs"),
            Kind::Out => code.push(Inst::Out),
            Kind::OutConst(bytes) => code.push(Inst::OutConst(bytes)),
            Kind::In => code.push(Inst::In),
            Kind::Scan { stride, target } => code.push(Inst::Scan {
                stride: *stride,
                target: *target,
            }),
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
            Kind::Loop(body) => {
                // `Jz(end); body; Jmp(top); end:`. The `Jz` is the loop test
                // and costs one step per iteration; the `Jmp` costs none, so
                // the accounting is the same as the recursive `exec`.
                let top = code.len();
                code.push(Inst::Jz(0));
                compile_into(body, code);
                code.push(Inst::Jmp(top));
                let end = code.len();
                code[top] = Inst::Jz(end);
            }
        }
    }
}

/// Execute flat code. This is the hot loop: all state is local, except the
/// output buffer, and every instruction is one small `match` arm.
fn run(code: &[Inst<'_>], cfg: &Config, step_budget: u64, deadline: Duration) -> Outcome {
    let tape = cfg.semantics.tape_cells as usize;
    let mask = tape - 1;
    let tape_i64 = tape as i64;
    let mut cells = vec![0u8; tape];
    let mut ptr = 0usize;
    let mut out = Vec::new();
    let mut steps = 0u64;
    let deadline = Instant::now() + deadline;
    let mut pc = 0usize;

    // Account for one executed instruction. The deadline is sampled every
    // 65,536 steps, exactly as the recursive simulator did; `Instant::now` is
    // far too expensive to call per op. Macro rather than a closure because it
    // must return from this function while borrowing the local counters.
    macro_rules! tick {
        () => {
            steps += 1;
            if steps > step_budget {
                return Outcome {
                    steps,
                    out,
                    completed: false,
                };
            }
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
        let inst = &code[pc];

        // A back-edge is free: the loop test at the target pays the step.
        if let Inst::Jmp(target) = inst {
            pc = *target;
            continue;
        }

        tick!();

        match inst {
            Inst::Add(delta) => {
                cells[ptr] = cells[ptr].wrapping_add(*delta);
            }
            // Moves are stored already wrapped onto the tape by lowering, but
            // masking again is exact for any `u16` and keeps the model total.
            Inst::Move(delta) => {
                ptr = (ptr + usize::from(*delta)) & mask;
            }
            Inst::Set(value) => cells[ptr] = *value,
            Inst::Clear => cells[ptr] = 0,
            Inst::GuardedClear(offsets) => {
                if cells[ptr] != 0 {
                    for &offset in *offsets {
                        let index = (ptr + usize::from(offset)) & mask;
                        cells[index] = 0;
                    }
                    cells[ptr] = 0;
                }
            }
            Inst::MulAdd(moves) => {
                let value = cells[ptr];
                // Every target reads the original control value; the control
                // cell is cleared afterwards.
                for &(offset, factor) in *moves {
                    let index = (ptr + usize::from(offset)) & mask;
                    cells[index] = cells[index].wrapping_add(value.wrapping_mul(factor));
                }
                cells[ptr] = 0;
            }
            Inst::Out => {
                if out.len() >= OUTPUT_CAP {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                out.push(cells[ptr]);
            }
            Inst::OutConst(bytes) => {
                if out.len() + bytes.len() > OUTPUT_CAP {
                    return Outcome {
                        steps,
                        out,
                        completed: false,
                    };
                }
                out.extend_from_slice(bytes);
            }
            // Screened out before simulation; treat as unprovable just in case.
            Inst::In => {
                return Outcome {
                    steps,
                    out,
                    completed: false,
                };
            }
            // `while cell != 0 { move }`: one step for each loop test and one
            // for each move, exactly like the generic loop below. The dispatch
            // tick above is the entry test, so the body loop starts by looking
            // at the cell without charging it again.
            //
            // The common case then charges the move and the following test
            // together. The `0xFFFE` guard keeps a combined step from skipping
            // a deadline sample: one lands on the move when
            // `steps & 0xFFFF == 0xFFFF` and on the next test when it is
            // `0xFFFE`. Otherwise the scalar path runs, so abort points are
            // unchanged.
            Inst::MoveLoop(delta) => loop {
                if cells[ptr] == 0 {
                    break;
                }
                let residue = steps & 0xFFFF;
                if steps + 2 <= step_budget && residue < 0xFFFE {
                    steps += 2;
                    ptr = (ptr + usize::from(*delta)) & mask;
                } else {
                    tick!(); // the body's move
                    ptr = (ptr + usize::from(*delta)) & mask;
                    tick!(); // the next loop test
                }
            },
            // A scan has no observable effect beyond moving the pointer, so the
            // simulator can execute it directly. Charge one step per tested
            // cell so a runaway scan still trips the budget.
            Inst::Scan { stride, target } => {
                if *stride == 1 {
                    loop {
                        tick!();
                        if cells[ptr] == *target {
                            break;
                        }
                        ptr = (ptr + 1) & mask;
                    }
                } else if *stride == -1 {
                    loop {
                        tick!();
                        if cells[ptr] == *target {
                            break;
                        }
                        // `ptr - 1` on the power-of-two ring.
                        ptr = (ptr + mask) & mask;
                    }
                } else {
                    loop {
                        tick!();
                        if cells[ptr] == *target {
                            break;
                        }
                        ptr = (ptr as i64 + i64::from(*stride)).rem_euclid(tape_i64) as usize;
                    }
                }
            }
            // The loop test itself already paid for one step above.
            Inst::Jz(target) => {
                if cells[ptr] == 0 {
                    pc = *target;
                    continue;
                }
            }
            Inst::Jmp(_) => unreachable!("back-edges are handled above"),
        }

        pc += 1;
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
