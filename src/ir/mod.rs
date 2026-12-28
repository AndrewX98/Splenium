//! The Brainfuck IR, and the three stages that produce it.
//!
//! ```text
//! source ──parse──▶ Raw tree ──lower──▶ Vec<Op> ──passes──▶ Vec<Op>
//! ```
//!
//! * `parse` turns text into a bracket-matched tree, one node per command;
//! * `lower` turns that tree into [`Op`]s, fusing runs and folding loops into
//!   multiply-adds (or, at [`crate::config::OptLevel::O0`], into a one-to-one
//!   translation);
//! * the [`Pass`]es in `opt` rewrite IR to IR. New optimizations belong there,
//!   as a new `Pass` added to [`passes`].
//!
//! Every operation also carries the source byte offset it came from, so the
//! `-g` tracer can point at the command it is executing. That offset is the only
//! thing an optimization is allowed to move, and it never affects code
//! generation.

mod fold;
mod lower;
mod opt;
mod parse;

pub use opt::{Pass, PassManager, Peephole, passes};
pub use parse::{MAX_DEPTH, ParseError};

use crate::config::Config;

/// One optimized operation, plus its origin in the source.
#[derive(Debug, Clone)]
pub struct Op {
    pub kind: Kind,
    /// Byte offset of the source command that produced this operation.
    ///
    /// For a fused run such as `++++` it is the first `+`; for a folded loop it
    /// is the `[`; for a loop that survived it is the `[` too. Only the `-g`
    /// tracer reads it.
    pub src: u32,
}

impl Op {
    pub fn new(kind: Kind, src: u32) -> Self {
        Self { kind, src }
    }
}

/// What an operation does, independent of where it came from.
///
/// Equality is *structural*: nested loop bodies are compared by the operations
/// they contain, ignoring their source offsets. That makes it possible to write
/// expectations in tests as `Kind::Loop(vec![...])` without inventing offsets.
#[derive(Debug, Clone)]
pub enum Kind {
    /// Add `n` to the current cell (mod 256).
    Add(u8),
    /// Move the pointer by `d` cells, wrapping around the tape.
    Move(u16),
    /// Store an immediate into the current cell.
    Set(u8),
    /// For every `(offset, factor)`: `tape[cur + offset] += tape[cur] * factor`,
    /// then zero the current cell.
    MulAdd(Vec<(u16, u8)>),
    /// For every `(offset, table)`: `tape[cur + offset] += table[tape[cur]]`,
    /// then zero the current cell.
    ///
    /// Produced by summarizing a whole loop nest whose only read is its
    /// control cell. Each table has 256 entries: entry `v` is the total change
    /// the nest makes to that cell when entered with the control cell equal to
    /// `v`. All tables are a pure function of that one byte, so the whole nest
    /// becomes a single table lookup per target.
    TableAdd(Vec<(u16, Vec<u8>)>),
    /// Zero the current cell (`[-]`, `[+]`, `[+++]`, ...).
    Clear,
    /// If the current cell is nonzero, zero these cells and the current cell.
    ///
    /// The offsets are relative to the current cell and wrap on the tape.
    /// Produced by a loop whose body only makes idempotent writes to other
    /// cells and advances the control cell by an odd step, for example
    /// `[>>[-]<<-]`: running the body once is the same as running it until the
    /// control cell reaches zero, but the body must not run at all when the
    /// control cell starts at zero.
    GuardedClear(Vec<u16>),
    /// Write the current cell to stdout.
    Out,
    /// Write a statically known byte string to stdout.
    ///
    /// Produced by whole-program partial evaluation; the bytes are emitted from
    /// `.rodata` and written directly, without touching the tape or the output
    /// buffer.
    OutConst(Vec<u8>),
    /// Read one byte from stdin into the current cell (0 on EOF).
    In,
    /// A plain loop: `while tape[cur] != 0 { body }`.
    Loop(Vec<Op>),
    /// A scan loop: `while tape[cur] != target { cur = (cur + stride) & mask }`.
    ///
    /// Produced from a loop whose body is only pointer moves, such as `[>]`,
    /// `[<]`, `[>>>>>>>>>]`. The pointer may wrap around the tape any number
    /// of times; if no cell ever matches the loop does not terminate, exactly
    /// like the source loop.
    Scan { stride: i16, target: u8 },
}

impl PartialEq for Kind {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Kind::Add(a), Kind::Add(b)) => a == b,
            (Kind::Move(a), Kind::Move(b)) => a == b,
            (Kind::Set(a), Kind::Set(b)) => a == b,
            (Kind::MulAdd(a), Kind::MulAdd(b)) => a == b,
            (Kind::TableAdd(a), Kind::TableAdd(b)) => a == b,
            (Kind::GuardedClear(a), Kind::GuardedClear(b)) => a == b,
            (Kind::OutConst(a), Kind::OutConst(b)) => a == b,
            (Kind::Clear, Kind::Clear) | (Kind::Out, Kind::Out) | (Kind::In, Kind::In) => true,
            (Kind::Loop(a), Kind::Loop(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.kind == y.kind)
            }
            (
                Kind::Scan {
                    stride: a,
                    target: b,
                },
                Kind::Scan {
                    stride: c,
                    target: d,
                },
            ) => a == c && b == d,
            _ => false,
        }
    }
}

impl Eq for Kind {}

/// Parse, lower and optimize `src` in one step.
///
/// This is the entry point the pipeline uses; the individual stages are
/// deliberately not public, so their order can change without breaking callers.
pub fn build(src: &str, cfg: &Config) -> Result<Vec<Op>, ParseError> {
    let raw = parse::parse(src)?;
    let program = lower::lower(raw, cfg);
    Ok(opt::passes(cfg.opt_level).run(program, cfg))
}

/// Number of IR operations, nested loop bodies included.
pub fn count(ops: &[Op]) -> usize {
    ops.iter()
        .map(|op| match &op.kind {
            Kind::Loop(body) => 1 + count(body),
            Kind::Scan { .. } => 1,
            _ => 1,
        })
        .sum()
}

/// The operations without their source offsets, for tests that care about what
/// a program does rather than where it came from.
#[cfg(test)]
pub(crate) fn kinds(ops: &[Op]) -> Vec<Kind> {
    ops.iter().map(|op| op.kind.clone()).collect()
}

/// An operation at offset zero, for building expectations in tests.
#[cfg(test)]
pub(crate) fn op(kind: Kind) -> Op {
    Op::new(kind, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OptLevel;

    fn ops(src: &str) -> Vec<Op> {
        build(src, &Config::default()).unwrap()
    }

    /// The lowered, unfused-by-folding program, before whole-program partial
    /// evaluation can erase it.
    fn lowered(src: &str) -> Vec<Op> {
        lower::lower(parse::parse(src).unwrap(), &Config::default())
    }

    #[test]
    fn unoptimized_build_is_a_straight_translation() {
        let cfg = Config {
            opt_level: OptLevel::O0,
            ..Config::default()
        };
        assert_eq!(
            kinds(&build("+++>[-]", &cfg).unwrap()),
            vec![
                Kind::Add(1),
                Kind::Add(1),
                Kind::Add(1),
                Kind::Move(1),
                Kind::Loop(vec![op(Kind::Add(255))]),
            ]
        );
    }

    #[test]
    fn optimized_build_folds_and_peepholes() {
        // A silent terminating program is dead computation: no output means no
        // observable behaviour, so the whole program disappears.
        assert!(ops("+++").is_empty());
        // A program that prints becomes one constant blob.
        assert_eq!(kinds(&ops("+++.")), vec![Kind::OutConst(vec![3])]);
        assert_eq!(kinds(&ops("++++[->+<]>.")), vec![Kind::OutConst(vec![4])]);
        // Input blocks folding, so the lowered/peepholed program survives.
        assert_eq!(kinds(&ops("+++,")), vec![Kind::Add(3), Kind::In]);
    }

    #[test]
    fn operations_remember_the_first_command_of_a_run() {
        let program = lowered("  +++>>[->+<]");
        // `+++` starts at byte 2, `>>` at 5, the loop at 7.
        assert_eq!(program[0].src, 2);
        assert_eq!(program[1].src, 5);
        assert_eq!(program[2].src, 7);
    }

    #[test]
    fn folded_loops_point_at_the_bracket() {
        let program = lowered("+  [->+<]");
        assert_eq!(program[1].src, 3, "the `[` of a folded loop");
    }
}
