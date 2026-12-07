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
/// work on programs that cannot be folded to roughly 50 ms. Expensive
/// whole-program proofs belong to `-O2`.
const O1_STEPS: u64 = 10_000_000;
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
        if contains_in(&program) {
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

/// Run `ops` to completion, or return `None` if a guard trips.
///
/// `Some(bytes)` means the program provably terminated and wrote exactly those
/// bytes. An empty vector is a program that terminated silently.
fn simulate(ops: &[Op], cfg: &Config, step_budget: u64, deadline: Duration) -> Option<Vec<u8>> {
    let tape = cfg.semantics.tape_cells as usize;
    let mut sim = Simulator {
        cells: vec![0; tape],
        mask: tape - 1,
        ptr: 0,
        out: Vec::new(),
        steps: 0,
        step_budget,
        deadline: Instant::now() + deadline,
    };
    sim.exec(ops).then_some(sim.out)
}

struct Simulator {
    cells: Vec<u8>,
    mask: usize,
    ptr: usize,
    out: Vec<u8>,
    steps: u64,
    step_budget: u64,
    deadline: Instant,
}

impl Simulator {
    /// Account for one executed op or loop test.
    ///
    /// The deadline is only sampled every 65,536 steps: `Instant::now` is far
    /// more expensive than the arithmetic it guards.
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
                // A loop spends one step per test, not one per loop node.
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

    /// Apply one non-loop op. Returns `false` if a guard trips.
    fn apply(&mut self, kind: &Kind) -> bool {
        match kind {
            Kind::Add(delta) => {
                let cell = &mut self.cells[self.ptr];
                *cell = cell.wrapping_add(*delta);
            }
            // Moves are stored already wrapped onto the tape by lowering, but
            // masking again is exact for any `u16` and keeps the model total.
            Kind::Move(delta) => {
                self.ptr = (self.ptr + usize::from(*delta)) & self.mask;
            }
            Kind::Set(value) => self.cells[self.ptr] = *value,
            Kind::Clear => self.cells[self.ptr] = 0,
            Kind::MulAdd(moves) => {
                let value = self.cell();
                // Every target reads the original control value; the control
                // cell is cleared afterwards.
                for (offset, factor) in moves {
                    let index = (self.ptr + usize::from(*offset)) & self.mask;
                    self.cells[index] = self.cells[index].wrapping_add(value.wrapping_mul(*factor));
                }
                self.cells[self.ptr] = 0;
            }
            // A scan has no observable effect beyond moving the pointer, so the
            // simulator can execute it directly. Charge one step per tested
            // cell so a runaway scan still trips the budget.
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
            // Screened out before simulation; treat as unprovable just in case.
            Kind::In => return false,
            // Handled by `exec`.
            Kind::Loop(_) => unreachable!("loops are handled by exec"),
        }
        true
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

    /// A terminating program that needs ~13M ticks: more than `O1_STEPS` but far
    /// below `O2_STEPS`. Three nested counters (200 × 160 × 200) make the cost
    /// predictable, and the trailing `A` gives the fold an output byte.
    fn proof_longer_than_o1() -> Vec<Op> {
        use crate::ir::op;
        let decrement = || op(Kind::Add(255)); // wrapping -1
        let inner = vec![op(Kind::Loop(vec![decrement()]))];
        let mut middle_body = vec![op(Kind::Move(1)), op(Kind::Set(200))];
        middle_body.extend(inner);
        middle_body.push(op(Kind::Move(65535))); // back to the middle counter
        middle_body.push(decrement());
        let mut outer_body = vec![op(Kind::Move(1)), op(Kind::Set(160))];
        outer_body.push(op(Kind::Loop(middle_body)));
        outer_body.push(op(Kind::Move(65535))); // back to the outer counter
        outer_body.push(decrement());
        vec![
            op(Kind::Set(200)),
            op(Kind::Loop(outer_body)),
            op(Kind::Set(b'A')),
            op(Kind::Out),
        ]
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
        let folded =
            Fold::with_budget(O1_STEPS, Duration::from_secs(60)).run(program.clone(), &o1);
        assert_eq!(
            kinds(&folded),
            kinds(&program),
            "the O1 step budget must not prove a ~13M-step program"
        );

        let folded = Fold::default().run(program, &o2);
        assert_eq!(kinds(&folded), vec![Kind::OutConst(vec![b'A'])]);
    }

    #[test]
    fn o2_deadline_leaves_headroom_for_the_full_proof() {
        // `mandelbrot` needs ~2.58e9 steps and ~11 s on the reference host, so
        // the step budget must be what stops a proof, with the deadline well
        // above the time the budget actually takes.
        assert!(O2_STEPS > O1_STEPS);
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
}
