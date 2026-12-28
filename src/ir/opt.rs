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

use std::collections::{BTreeMap, HashMap, HashSet};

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
        // Constant-trip folding sits between two peepholes: the first exposes
        // stores the pass can use as control values, the second cleans up the
        // straight-line code it emits.
        OptLevel::O1 | OptLevel::O2 => PassManager::new(vec![
            Box::new(Peephole),
            // Drop writes that a later overwrite in the same straight-line
            // block makes unobservable, then collapse flat loops whose effect
            // is a constant step on the control cell plus idempotent writes.
            Box::new(DeadStore),
            Box::new(Peephole),
            Box::new(LoopCompact),
            Box::new(BlockCompact),
            Box::new(Peephole),
            Box::new(ConstTrip),
            Box::new(BlockCompact),
            Box::new(Peephole),
            Box::new(Fold::default()),
            // After folding: a program Fold can prove constant should still
            // disappear entirely rather than run through a summary table.
            Box::new(NestSummary),
        ]),
    }
}

/// Summarize a whole loop nest whose only read is its shared control cell.
///
/// Lowering fuses the innermost `[->+<]` into a `MulAdd` but leaves the
/// enclosing loop levels as runtime loops, so a ten-deep unary copy/carry
/// cascade still costs one test and a few writes per level. Every level tests
/// the same cell and only adds to other cells, so the whole nest's effect is a
/// function of that one byte: for each written cell, a 256-entry table of
/// deltas. Replacing the nest with one [`Kind::TableAdd`] turns the cascade
/// into a constant number of table lookups.
///
/// The tables are produced by exhaustively simulating the nest for every
/// possible control byte on the actual tape semantics (8-bit wrapping cells, a
/// circular tape). That is a proof, not a sample, *given* [`check`]'s static
/// guarantee that the control cell is the only value read.
pub struct NestSummary;

/// Lower bound on the number of IR operations a nest must have before it is
/// worth a table. Shorter nests are already cheap, and a table would trade a
/// couple of fused ops for a load and extra code size.
const NEST_MIN_OPS: usize = 8;

/// Largest total table payload one nest may produce. Four kilobytes is enough
/// for a handful of targets; beyond that the replacement would grow the binary
/// more than the speedup is worth.
const NEST_MAX_TABLE_BYTES: usize = 4096;

/// Steps the whole-nest simulation may take, across all values and nests in one
/// program. `factor`'s nine nests use about 0.3 M in total, so this only stops
/// pathological programs from making compilation slow.
const NEST_STEP_BUDGET: u64 = 2_000_000;

/// IR op count above which whole nests are not summarized.
///
/// Large programs are usually interpreters or generated code. Their hot paths
/// are spread over a lot of code, so the table growth and the layout shift cost
/// more than a summarized nest saves; `awib-0.4` (14,767 ops) regresses ~15%
/// without this gate. The cutoff matches the scan and pointer-folding budgets.
const NEST_SUMMARY_MAX_OPS: usize = 4096;

impl Pass for NestSummary {
    fn name(&self) -> &'static str {
        "nest-summary"
    }

    fn run(&self, program: Vec<Op>, cfg: &Config) -> Vec<Op> {
        // The `-g` tracer maps every executed op back to a source command and
        // snapshots the machine after it. A summarized nest has no per-iteration
        // ops to trace, and a single `TableAdd` trace point would describe the
        // whole nest instead of the individual loops. Disable the pass under
        // tracing: keeping the real loops is honest and costs only debug speed.
        if cfg.trace.is_some() {
            return program;
        }
        if crate::ir::count(&program) > NEST_SUMMARY_MAX_OPS {
            return program;
        }
        let mut budget = NEST_STEP_BUDGET;
        rewrite(program, cfg, &mut budget)
    }
}

fn rewrite(ops: Vec<Op>, cfg: &Config, budget: &mut u64) -> Vec<Op> {
    ops.into_iter()
        .map(|op| {
            let src = op.src;
            match op.kind {
                Kind::Loop(body) => match summarize_nest(&body, cfg, budget) {
                    Some(tables) if tables.is_empty() => Op::new(Kind::Clear, src),
                    Some(tables) => Op::new(Kind::TableAdd(tables), src),
                    None => Op::new(Kind::Loop(rewrite(body, cfg, budget)), src),
                },
                other => Op::new(other, src),
            }
        })
        .collect()
}

fn count_ops(ops: &[Op]) -> usize {
    ops.iter()
        .map(|op| match &op.kind {
            Kind::Loop(body) => 1 + count_ops(body),
            _ => 1,
        })
        .sum()
}

fn has_nested_loop(ops: &[Op]) -> bool {
    ops.iter().any(|op| matches!(op.kind, Kind::Loop(_)))
}

/// Check that a body is a control-only nest and return its net pointer move.
///
/// Every read must be the loop control itself: `MulAdd` and a nested loop are
/// only allowed while the pointer is on the control cell. `Set`/`Clear` of a
/// non-control cell would make its final value independent of its initial
/// value, which a delta table can not express, so those are rejected too.
///
/// A nested loop's net pointer movement is checked before it is accepted, so a
/// scan-like child (`[->>+<<]` style movement inside a loop) can not make its
/// parent look control-only.
fn check(ops: &[Op], mask: usize) -> Option<usize> {
    let mut cur = 0usize;
    for op in ops {
        match &op.kind {
            Kind::Add(_) => {}
            Kind::Move(delta) => cur = (cur + usize::from(*delta)) & mask,
            Kind::Set(_) | Kind::Clear => {
                if cur != 0 {
                    return None;
                }
            }
            Kind::MulAdd(_) => {
                if cur != 0 {
                    return None;
                }
            }
            Kind::Loop(body) => {
                if cur != 0 {
                    return None;
                }
                if check(body, mask)? != 0 {
                    return None;
                }
            }
            // I/O and scans are observable or read arbitrary cells, so a nest
            // containing one is never a pure function of the control byte.
            _ => return None,
        }
    }
    Some(cur)
}

/// The exact tape model used to enumerate a nest's effect.
struct Sim<'a> {
    tape: Vec<u8>,
    mask: usize,
    cur: usize,
    /// Cells written at least once, in first-touch order, across every value.
    touched: Vec<u16>,
    seen: Vec<bool>,
    steps: u64,
    budget: &'a mut u64,
}

impl Sim<'_> {
    fn touch(&mut self, offset: usize) {
        if !self.seen[offset] {
            self.seen[offset] = true;
            self.touched.push(offset as u16);
        }
    }

    fn exec(&mut self, ops: &[Op]) -> Option<()> {
        for op in ops {
            self.steps += 1;
            if self.steps > *self.budget {
                return None;
            }
            let cur = self.cur;
            match &op.kind {
                Kind::Add(delta) => {
                    self.touch(cur);
                    self.tape[cur] = self.tape[cur].wrapping_add(*delta);
                }
                Kind::Move(delta) => self.cur = (cur + usize::from(*delta)) & self.mask,
                Kind::Set(value) => {
                    self.touch(cur);
                    self.tape[cur] = *value;
                }
                Kind::Clear => {
                    self.touch(cur);
                    self.tape[cur] = 0;
                }
                Kind::MulAdd(targets) => {
                    self.touch(cur);
                    let value = self.tape[cur];
                    for (offset, factor) in targets {
                        let target = (cur + usize::from(*offset)) & self.mask;
                        self.touch(target);
                        self.tape[target] =
                            self.tape[target].wrapping_add(value.wrapping_mul(*factor));
                    }
                    self.tape[cur] = 0;
                }
                Kind::Loop(body) => {
                    while self.tape[self.cur] != 0 {
                        self.steps += 1;
                        if self.steps > *self.budget {
                            return None;
                        }
                        self.exec(body)?;
                    }
                }
                // `check` rejected these before any simulation started.
                _ => return None,
            }
        }
        Some(())
    }
}

fn summarize_nest(body: &[Op], cfg: &Config, budget: &mut u64) -> Option<Vec<(u16, Vec<u8>)>> {
    if count_ops(body) < NEST_MIN_OPS || !has_nested_loop(body) {
        return None;
    }
    let tape = cfg.semantics.tape_cells as usize;
    let mask = tape - 1;
    if check(body, mask)? != 0 {
        return None;
    }
    let mut sim = Sim {
        tape: vec![0u8; tape],
        mask,
        cur: 0,
        touched: Vec::new(),
        seen: vec![false; tape],
        steps: 0,
        budget,
    };
    let mut tables: BTreeMap<u16, [u8; 256]> = BTreeMap::new();
    for value in 0u16..=255 {
        sim.tape[0] = value as u8;
        sim.cur = 0;
        while sim.tape[0] != 0 {
            sim.steps += 1;
            if sim.steps > *sim.budget {
                return None;
            }
            sim.exec(body)?;
        }
        // The replacement clears the control at the end; a nest that leaves it
        // nonzero (or does not return the pointer) can not be expressed.
        if sim.cur != 0 || sim.tape[0] != 0 {
            return None;
        }
        // Existing entries need an explicit zero for values that did not touch
        // them; new entries start zeroed and only record this value.
        for (offset, table) in tables.iter_mut() {
            table[value as usize] = sim.tape[*offset as usize];
        }
        for &offset in &sim.touched {
            if offset == 0 || tables.contains_key(&offset) {
                continue;
            }
            let mut table = [0u8; 256];
            table[value as usize] = sim.tape[offset as usize];
            tables.insert(offset, table);
        }
        for &offset in &sim.touched {
            sim.tape[offset as usize] = 0;
        }
    }
    let mut out: Vec<(u16, Vec<u8>)> = Vec::new();
    for (offset, table) in tables {
        if table.iter().all(|byte| *byte == 0) {
            continue;
        }
        out.push((offset, table.to_vec()));
    }
    if out.len() * 256 > NEST_MAX_TABLE_BYTES {
        return None;
    }
    Some(out)
}

/// Drop writes that a later overwrite in the same straight-line block kills.
///
/// The pass walks each block of non-control operations backwards with a set of
/// cells whose current value is already known to be overwritten before any
/// read. An `Add`, `Set`, `Clear` or individual `MulAdd` target on such a cell
/// has no observable effect and is removed. Moves are kept: they determine the
/// pointer position seen by later code even when the write they reached is
/// gone.
///
/// Only pure straight-line spans between barriers (loops, scans, I/O, guarded
/// clears, table lookups) are analyzed. That keeps the rewrite local and sound
/// without a full liveness model across control flow.
pub struct DeadStore;

impl Pass for DeadStore {
    fn name(&self) -> &'static str {
        "dead-store"
    }

    fn run(&self, program: Vec<Op>, cfg: &Config) -> Vec<Op> {
        // The tracer shows the tape after every operation; removing a write it
        // could observe would change the debug view.
        if cfg.trace.is_some() {
            return program;
        }
        let tape = cfg.semantics.tape_cells as usize;
        dead_store(program, tape)
    }
}

fn dead_store(ops: Vec<Op>, tape: usize) -> Vec<Op> {
    let mask = tape - 1;
    let mut result: Vec<Op> = Vec::with_capacity(ops.len());
    let mut block: Vec<Op> = Vec::new();

    for op in ops {
        let src = op.src;
        let op = match op.kind {
            Kind::Loop(body) => Op::new(Kind::Loop(dead_store(body, tape)), src),
            other => Op::new(other, src),
        };
        if is_dse_barrier(&op.kind) {
            let finished = std::mem::take(&mut block);
            result.extend(dead_store_block(finished, mask));
            result.push(op);
        } else {
            block.push(op);
        }
    }
    result.extend(dead_store_block(block, mask));
    result
}

fn is_dse_barrier(kind: &Kind) -> bool {
    matches!(
        kind,
        Kind::Loop(_)
            | Kind::Scan { .. }
            | Kind::Out
            | Kind::OutConst(_)
            | Kind::In
            | Kind::GuardedClear(_)
            | Kind::TableAdd(_)
    )
}

fn dead_store_block(ops: Vec<Op>, mask: usize) -> Vec<Op> {
    if ops.is_empty() {
        return ops;
    }

    // Pointer offset of each operation, relative to the start of this block.
    let mut offsets = Vec::with_capacity(ops.len());
    let mut cur = 0usize;
    for op in &ops {
        offsets.push(cur);
        if let Kind::Move(delta) = &op.kind {
            cur = (cur + usize::from(*delta)) & mask;
        }
    }

    let mut overwritten: HashSet<usize> = HashSet::new();
    let mut keep = vec![true; ops.len()];
    let mut replacements: Vec<Option<Kind>> = vec![None; ops.len()];

    for index in (0..ops.len()).rev() {
        let here = offsets[index];
        match &ops[index].kind {
            Kind::Move(_) => {}
            Kind::Add(_) => {
                if overwritten.contains(&here) {
                    keep[index] = false;
                } else {
                    // The add reads its previous value, so earlier writes are
                    // live.
                    overwritten.remove(&here);
                }
            }
            Kind::Clear | Kind::Set(_) => {
                if overwritten.contains(&here) {
                    keep[index] = false;
                } else {
                    // A pure store discards the previous value.
                    overwritten.insert(here);
                }
            }
            Kind::MulAdd(targets) => {
                // Aggregate duplicate targets exactly as the peephole does;
                // a target on the control cell itself is overwritten by the
                // trailing clear of the control and is always dead.
                let mut aggregated: BTreeMap<usize, u8> = BTreeMap::new();
                for (offset, factor) in targets {
                    let cell = (here + usize::from(*offset)) & mask;
                    if cell == here {
                        continue;
                    }
                    let entry = aggregated.entry(cell).or_insert(0);
                    *entry = entry.wrapping_add(*factor);
                }

                let mut kept: Vec<(u16, u8)> = Vec::new();
                for (cell, factor) in aggregated {
                    if factor == 0 || overwritten.contains(&cell) {
                        continue;
                    }
                    // The target add reads the old value, so that value is
                    // live.
                    overwritten.remove(&cell);
                    let offset = cell.wrapping_sub(here) & mask;
                    kept.push((offset as u16, factor));
                }

                if kept.is_empty() {
                    // With every target dead, only the control clear remains.
                    if overwritten.contains(&here) {
                        keep[index] = false;
                    } else {
                        overwritten.insert(here);
                        replacements[index] = Some(Kind::Clear);
                    }
                } else {
                    // The targets read the control byte, so its old value is
                    // live.
                    overwritten.remove(&here);
                    replacements[index] = Some(Kind::MulAdd(kept));
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::with_capacity(ops.len());
    for (index, op) in ops.into_iter().enumerate() {
        if !keep[index] {
            continue;
        }
        match replacements[index].take() {
            Some(kind) => out.push(Op::new(kind, op.src)),
            None => out.push(op),
        }
    }
    out
}

/// Compact straight-line blocks of pure cell writes and pointer moves.
///
/// Within such a block (between loops, scans, I/O, multiply-adds and guarded
/// clears), writes to different cells commute. The pass folds all writes to a
/// cell into one final effect, then visits the surviving cells in the order
/// that needs the fewest pointer moves from the block's entry offset to its
/// final pointer offset. On programs whose pointer moves are not folded into
/// displacements by code generation, that removes both redundant stores and
/// back-and-forth pointer traffic.
pub struct BlockCompact;

impl Pass for BlockCompact {
    fn name(&self) -> &'static str {
        "block-compact"
    }

    fn run(&self, program: Vec<Op>, cfg: &Config) -> Vec<Op> {
        if cfg.trace.is_some() {
            return program;
        }
        let tape = cfg.semantics.tape_cells as usize;
        compact_blocks(program, tape)
    }
}

fn is_block_barrier(kind: &Kind) -> bool {
    !matches!(
        kind,
        Kind::Add(_) | Kind::Move(_) | Kind::Set(_) | Kind::Clear
    )
}

fn compact_blocks(ops: Vec<Op>, tape: usize) -> Vec<Op> {
    let mut out: Vec<Op> = Vec::with_capacity(ops.len());
    let mut block: Vec<Op> = Vec::new();
    for op in ops {
        let src = op.src;
        let op = match op.kind {
            Kind::Loop(body) => Op::new(Kind::Loop(compact_blocks(body, tape)), src),
            other => Op::new(other, src),
        };
        if is_block_barrier(&op.kind) {
            let finished = std::mem::take(&mut block);
            out.extend(compact_block(finished, tape));
            out.push(op);
        } else {
            block.push(op);
        }
    }
    out.extend(compact_block(block, tape));
    out
}

#[derive(Clone, Copy)]
enum CellEffect {
    Add(u8),
    Const(u8),
}

fn compact_block(ops: Vec<Op>, tape: usize) -> Vec<Op> {
    if ops.len() <= 1 {
        return ops;
    }
    let default_src = ops[0].src;
    let mut cur = 0usize;
    let mut effects: BTreeMap<usize, (CellEffect, u32)> = BTreeMap::new();
    for op in &ops {
        match &op.kind {
            Kind::Move(delta) => {
                cur = (cur + usize::from(*delta)) % tape;
            }
            Kind::Add(delta) => {
                let entry = effects.entry(cur).or_insert((CellEffect::Add(0), op.src));
                match &mut entry.0 {
                    CellEffect::Add(total) => *total = total.wrapping_add(*delta),
                    CellEffect::Const(value) => *value = value.wrapping_add(*delta),
                }
            }
            Kind::Clear => {
                effects.insert(cur, (CellEffect::Const(0), op.src));
            }
            Kind::Set(value) => {
                effects.insert(cur, (CellEffect::Const(*value), op.src));
            }
            _ => unreachable!("barrier leaked into compact_block"),
        }
    }
    let end = cur;

    let mut items: Vec<(usize, Kind, u32)> = Vec::with_capacity(effects.len());
    for (offset, (effect, src)) in effects {
        let kind = match effect {
            CellEffect::Add(0) => continue,
            CellEffect::Add(delta) => Kind::Add(delta),
            CellEffect::Const(0) => Kind::Clear,
            CellEffect::Const(value) => Kind::Set(value),
        };
        items.push((offset, kind, src));
    }
    items.sort_by_key(|(offset, _, _)| *offset);

    // Pick the visit order that minimizes pointer updates (then travel
    // distance). Points live on a circle, so try both directions and every
    // rotation around the sorted ring; for very large blocks keep it linear.
    let count = items.len();
    let mut best: Vec<usize> = (0..count).collect();
    if count > 1 {
        let mut candidates: Vec<Vec<usize>> = Vec::new();
        let mut ascending: Vec<usize> = (0..count).collect();
        ascending.sort_by_key(|&index| circular_key(items[index].0, tape));
        let descending: Vec<usize> = ascending.iter().rev().copied().collect();
        candidates.push(ascending.clone());
        candidates.push(descending.clone());
        if count <= 32 {
            for rotation in 1..count {
                let mut order = Vec::with_capacity(count);
                order.extend_from_slice(&ascending[rotation..]);
                order.extend_from_slice(&ascending[..rotation]);
                candidates.push(order);
                let mut order = Vec::with_capacity(count);
                order.extend_from_slice(&descending[rotation..]);
                order.extend_from_slice(&descending[..rotation]);
                candidates.push(order);
            }
        }
        let mut best_cost = route_cost(&items, &best, end, tape);
        for candidate in candidates {
            let cost = route_cost(&items, &candidate, end, tape);
            if cost < best_cost {
                best_cost = cost;
                best = candidate;
            }
        }
    }

    let mut out: Vec<Op> = Vec::with_capacity(count * 2 + 2);
    let mut here = 0usize;
    for index in best {
        let (offset, ref kind, src) = items[index];
        push_move(&mut out, &mut here, offset, src, tape);
        out.push(Op::new(kind.clone(), src));
    }
    push_move(&mut out, &mut here, end, default_src, tape);
    out
}

fn circular_key(offset: usize, tape: usize) -> i64 {
    let offset = offset as i64;
    let tape = tape as i64;
    if offset * 2 <= tape {
        offset
    } else {
        offset - tape
    }
}

fn route_cost(
    items: &[(usize, Kind, u32)],
    order: &[usize],
    end: usize,
    tape: usize,
) -> (u32, u64) {
    let mut here = 0usize;
    let mut moves = 0u32;
    let mut travel = 0u64;
    for &index in order {
        let offset = items[index].0;
        if let Some(delta) = signed_delta(here, offset, tape) {
            moves += 1;
            travel += delta.unsigned_abs();
            here = offset;
        }
    }
    if let Some(delta) = signed_delta(here, end, tape) {
        moves += 1;
        travel += delta.unsigned_abs();
    }
    (moves, travel)
}

fn signed_delta(from: usize, to: usize, tape: usize) -> Option<i64> {
    let difference = (to as i64 - from as i64).rem_euclid(tape as i64);
    if difference == 0 {
        return None;
    }
    if difference * 2 > tape as i64 {
        Some(difference - tape as i64)
    } else {
        Some(difference)
    }
}

fn push_move(out: &mut Vec<Op>, here: &mut usize, to: usize, src: u32, tape: usize) {
    if let Some(delta) = signed_delta(*here, to, tape) {
        out.push(Op::new(Kind::Move(delta.rem_euclid(65_536) as u16), src));
        *here = to;
    }
}

/// Collapse flat loops into their closed form.
///
/// Lowering already folds the simplest shapes: a pointer-neutral body of
/// `Add`/`Move` becomes a `MulAdd`, and a body that only clears idempotent
/// cells becomes `GuardedClear`. This pass re-runs that analysis on IR after
/// dead-store elimination and after nested loops have themselves collapsed, so
/// mixed bodies (constant step on the control cell plus adds and/or constant
/// writes on other cells) are summarized too.
///
/// The closed form needs one guard because constant writes only happen when
/// the loop runs at all. For an odd control step, a `MulAdd` encodes the
/// linear part (`target += c * factor`, control becomes zero). Constant writes
/// are then placed inside a `Loop` whose body zeroes the control cell: that
/// loop executes once if the entry control was non-zero and skips otherwise.
/// Pure clears use `GuardedClear` instead. A body that ends by clearing the
/// control cell likewise runs at most once and is canonicalized the same way.
pub struct LoopCompact;

impl Pass for LoopCompact {
    fn name(&self) -> &'static str {
        "loop-compact"
    }

    fn run(&self, program: Vec<Op>, cfg: &Config) -> Vec<Op> {
        // Summaries and scans remove per-iteration trace points.
        if cfg.trace.is_some() {
            return program;
        }
        let tape = cfg.semantics.tape_cells as usize;
        loop_compact(program, tape)
    }
}

fn loop_compact(ops: Vec<Op>, tape: usize) -> Vec<Op> {
    ops.into_iter()
        .map(|op| {
            let src = op.src;
            match op.kind {
                Kind::Loop(body) => {
                    let body = loop_compact(body, tape);
                    Op::new(compact_loop(body, src, tape), src)
                }
                other => Op::new(other, src),
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoopEffect {
    /// Net addition to the cell per iteration (mod 256).
    Add(u8),
    /// Final constant the cell is set to on any iteration.
    Const(u8),
}

fn compact_loop(body: Vec<Op>, src: u32, tape: usize) -> Kind {
    if let Some(kind) = summarize_flat_loop(&body, src, tape) {
        return kind;
    }
    Kind::Loop(body)
}

fn summarize_flat_loop(body: &[Op], src: u32, tape: usize) -> Option<Kind> {
    let mut cur = 0usize;
    let mut effects: BTreeMap<usize, LoopEffect> = BTreeMap::new();

    for op in body {
        match &op.kind {
            Kind::Add(delta) => {
                let entry = effects.entry(cur).or_insert(LoopEffect::Add(0));
                match entry {
                    LoopEffect::Add(total) => *total = total.wrapping_add(*delta),
                    LoopEffect::Const(value) => *value = value.wrapping_add(*delta),
                }
            }
            Kind::Clear => {
                effects.insert(cur, LoopEffect::Const(0));
            }
            Kind::Set(value) => {
                effects.insert(cur, LoopEffect::Const(*value));
            }
            Kind::Move(delta) => {
                cur = (cur + usize::from(*delta)) % tape;
            }
            // Not flat: a nested loop, multiply-add, I/O or scan changes the
            // analysis completely.
            _ => return None,
        }
    }
    if cur != 0 {
        return None;
    }

    let control = effects.remove(&0);
    let others: Vec<(usize, LoopEffect)> = effects.into_iter().collect();

    match control {
        Some(LoopEffect::Add(step)) => {
            if step == 0 || step.is_multiple_of(2) {
                // An even or zero step can fail to terminate for some entry
                // values; leave the loop as it is.
                return None;
            }
            let inverse = modular_inverse(i64::from(step), 256)? as u8;
            // t = -c * step^-1 (mod 256), so each per-iteration delta scales by
            // `-step^-1`.
            let factor = inverse.wrapping_neg();
            let mut targets: Vec<(u16, u8)> = Vec::new();
            let mut constants: Vec<(usize, u8)> = Vec::new();
            for (offset, effect) in others {
                match effect {
                    LoopEffect::Add(delta) => {
                        let scaled = delta.wrapping_mul(factor);
                        if scaled != 0 {
                            targets.push((offset as u16, scaled));
                        }
                    }
                    LoopEffect::Const(value) => constants.push((offset, value)),
                }
            }

            if constants.is_empty() {
                if targets.is_empty() {
                    return Some(Kind::Clear);
                }
                if kind_cost(&Kind::MulAdd(targets.clone())) <= body.len() {
                    return Some(Kind::MulAdd(targets));
                }
                return None;
            }

            // Pure clears are exactly `GuardedClear`.
            if targets.is_empty() && constants.iter().all(|(_, value)| *value == 0) {
                let mut offsets: Vec<u16> =
                    constants.iter().map(|(offset, _)| *offset as u16).collect();
                offsets.sort_unstable();
                offsets.dedup();
                let kind = Kind::GuardedClear(offsets);
                if kind_cost(&kind) <= body.len() {
                    return Some(kind);
                }
                return None;
            }

            // Mixed effects: one guarded iteration performs the whole summary.
            let mut once: Vec<Op> = Vec::with_capacity(constants.len() + 4);
            if targets.is_empty() {
                once.push(Op::new(Kind::Clear, src));
            } else {
                once.push(Op::new(Kind::MulAdd(targets), src));
            }
            let items: Vec<(usize, Kind)> = constants
                .into_iter()
                .map(|(offset, value)| {
                    let kind = if value == 0 {
                        Kind::Clear
                    } else {
                        Kind::Set(value)
                    };
                    (offset, kind)
                })
                .collect();
            let end = emit_items(&mut once, items, src, tape, 0);
            if end != 0 {
                once.push(Op::new(Kind::Move(((tape - end) % tape) as u16), src));
            }
            if seq_cost(&once) < body.len() {
                Some(Kind::Loop(once))
            } else {
                None
            }
        }
        Some(LoopEffect::Const(0)) => {
            // The body clears its control cell, so the loop runs at most once.
            let mut constants: Vec<(usize, u8)> = Vec::new();
            let mut all_clears = true;
            let mut has_add = false;
            for (offset, effect) in &others {
                match effect {
                    LoopEffect::Add(delta) => {
                        if *delta != 0 {
                            all_clears = false;
                            has_add = true;
                        }
                    }
                    LoopEffect::Const(value) => {
                        if *value != 0 {
                            all_clears = false;
                        }
                        constants.push((*offset, *value));
                    }
                }
            }
            if all_clears && !has_add {
                if constants.is_empty() {
                    return Some(Kind::Clear);
                }
                let mut offsets: Vec<u16> =
                    constants.iter().map(|(offset, _)| *offset as u16).collect();
                offsets.sort_unstable();
                offsets.dedup();
                let kind = Kind::GuardedClear(offsets);
                if kind_cost(&kind) <= body.len() {
                    return Some(kind);
                }
                return None;
            }

            let mut once: Vec<Op> = Vec::with_capacity(others.len() + 4);
            once.push(Op::new(Kind::Clear, src));
            let mut items: Vec<(usize, Kind)> = Vec::new();
            for (offset, effect) in others {
                match effect {
                    LoopEffect::Add(delta) if delta != 0 => {
                        items.push((offset, Kind::Add(delta)));
                    }
                    LoopEffect::Const(value) => {
                        items.push((
                            offset,
                            if value == 0 {
                                Kind::Clear
                            } else {
                                Kind::Set(value)
                            },
                        ));
                    }
                    _ => {}
                }
            }
            let end = emit_items(&mut once, items, src, tape, 0);
            if end != 0 {
                once.push(Op::new(Kind::Move(((tape - end) % tape) as u16), src));
            }
            if seq_cost(&once) < body.len() {
                Some(Kind::Loop(once))
            } else {
                None
            }
        }
        // A non-zero constant on the control cell never reaches zero once
        // entered; a body that leaves the control unchanged never terminates.
        Some(LoopEffect::Const(_)) | None => None,
    }
}

/// Emit `items` (sorted by offset) starting at pointer position `here` and
/// return the pointer position after the last write. Leaves the pointer at the
/// last item's offset; the caller decides whether to move back.
fn emit_items(
    out: &mut Vec<Op>,
    items: Vec<(usize, Kind)>,
    src: u32,
    tape: usize,
    mut here: usize,
) -> usize {
    for (offset, kind) in items {
        if offset != here {
            let step = (offset + tape - here) % tape;
            if step != 0 {
                out.push(Op::new(Kind::Move(step as u16), src));
            }
            here = offset;
        }
        out.push(Op::new(kind, src));
    }
    here
}

/// Rough instruction/byte cost of one operation, used only to avoid replacing
/// a short loop body with a larger summary.
fn kind_cost(kind: &Kind) -> usize {
    match kind {
        Kind::MulAdd(targets) => 1 + 2 * targets.len(),
        Kind::GuardedClear(offsets) => 2 + offsets.len(),
        Kind::Set(_) | Kind::Clear | Kind::Add(_) | Kind::Move(_) => 1,
        _ => 2,
    }
}

fn seq_cost(ops: &[Op]) -> usize {
    ops.iter().map(|op| kind_cost(&op.kind)).sum()
}

/// Local simplifications across an already-folded operation stream.
pub struct Peephole;

impl Pass for Peephole {
    fn name(&self) -> &'static str {
        "peephole"
    }

    fn run(&self, program: Vec<Op>, cfg: &Config) -> Vec<Op> {
        peephole_tape(program, cfg.semantics.tape_cells as usize)
    }
}

#[cfg(test)]
fn peephole(ops: Vec<Op>) -> Vec<Op> {
    peephole_tape(ops, 65_536)
}

fn peephole_tape(ops: Vec<Op>, tape: usize) -> Vec<Op> {
    let mut out: Vec<Op> = Vec::with_capacity(ops.len());

    for op in ops {
        let src = op.src;

        match op.kind {
            Kind::Move(delta) => {
                let delta = usize::from(delta) % tape;
                if delta == 0 {
                    continue;
                }
                if let Some(Op {
                    kind: Kind::Move(previous),
                    ..
                }) = out.last()
                {
                    let total = (usize::from(*previous) + delta) % tape;
                    if total == 0 {
                        out.pop();
                    } else if let Some(Op {
                        kind: Kind::Move(value),
                        ..
                    }) = out.last_mut()
                    {
                        *value = total as u16;
                    }
                } else {
                    out.push(Op::new(Kind::Move(delta as u16), src));
                }
            }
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
            Kind::Loop(body) => out.push(Op::new(Kind::Loop(peephole_tape(body, tape)), src)),
            Kind::TableAdd(tables) => {
                // Produced after this pass runs, but treat it conservatively if
                // the order ever changes: it reads the control and writes every
                // target, so no earlier value-only write may be dropped or
                // merged across it.
                out.push(Op::new(Kind::TableAdd(tables), src));
            }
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

/// Fold loops whose entry control value is statically known.
///
/// Lowering already folds loops whose control step is odd, because then the
/// loop runs `-v * k^-1 (mod 256)` times. This pass is the generalization for
/// loops lowering leaves alone: it tracks the tape abstractly from the
/// zero-initialised start of the program, so it knows the control value at a
/// loop's entry even when the step is even. It then proves a constant trip
/// count and replaces the whole loop with straight-line writes.
///
/// The state is a sparse "known value per cell" map: a value is either a
/// definite constant plus its provenance, or unknown. The pass is deliberately
/// all-or-nothing per loop: anything it can not prove about a body (I/O, a
/// multiply-add, a scan, a pointer that does not return) leaves the loop in
/// place.
///
/// A loop is only summarised when its body flattens to `Add`/`Move`/`Set`/
/// `Clear`, returns the pointer to its start, and only ever *adds* to its
/// control cell. Nested loops are folded speculatively from the first outer
/// iteration's values, so their trip counts must repeat in every later
/// iteration. Values written by `Set`/`Clear`/`MulAdd` inside the body are
/// "stable" and satisfy that by construction; for anything inherited or built
/// with `Add` the pass walks a second iteration and rejects the summary unless
/// it produces a structurally identical body. That comparison is a proof, not
/// a spot check: if the flattened body is the same for two consecutive
/// iterations, the per-iteration transfer at every folded loop is a fixed
/// affine map, so a trip count that repeated once repeats forever.
pub struct ConstTrip;

impl Pass for ConstTrip {
    fn name(&self) -> &'static str {
        "const-trip"
    }

    fn run(&self, program: Vec<Op>, cfg: &Config) -> Vec<Op> {
        // Folding erases the ops the tracer maps back to source commands, so
        // leave the program alone when tracing.
        if cfg.trace.is_some() {
            return program;
        }
        let mut state = Abstract::new(i64::from(cfg.semantics.tape_cells));
        let mut log = WalkLog::default();
        state.walk(&program, false, &mut log)
    }
}

/// A cell value the abstract state can see, plus where it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KnownCell {
    value: u8,
    /// Whether this value was definitely established by `Set`, `Clear` or
    /// `MulAdd` inside the body iteration currently being walked. A stable
    /// value is the same at the same point of every iteration; an inherited or
    /// derived one may drift.
    stable: bool,
}

/// Sparse abstract tape state, relative to a frame whose pointer position is
/// `cur`. Cells not in `cells` hold `base`.
#[derive(Clone)]
struct Abstract {
    tape: i64,
    cur: i64,
    base: Option<KnownCell>,
    cells: HashMap<i64, Option<KnownCell>>,
}

impl Abstract {
    /// The tape is zero-initialised, but those zeros are *inherited*: a loop
    /// nested in a body may only rely on them once the body re-establishes
    /// them.
    fn new(tape: i64) -> Self {
        Self {
            tape,
            cur: 0,
            base: Some(KnownCell {
                value: 0,
                stable: false,
            }),
            cells: HashMap::new(),
        }
    }

    fn norm(&self, offset: i64) -> i64 {
        offset.rem_euclid(self.tape)
    }

    fn get(&self, offset: i64) -> Option<KnownCell> {
        match self.cells.get(&self.norm(offset)) {
            Some(value) => *value,
            None => self.base,
        }
    }

    fn set(&mut self, offset: i64, value: Option<KnownCell>) {
        let key = self.norm(offset);
        if value == self.base {
            self.cells.remove(&key);
        } else {
            self.cells.insert(key, value);
        }
    }

    /// Everything is unknown, so start a fresh relative frame at offset 0.
    fn reset_unknown(&mut self) {
        self.base = None;
        self.cells.clear();
        self.cur = 0;
    }

    /// Values in scope when a body starts are inherited from before it; only
    /// an operation inside the body can make them repeat every iteration.
    fn begin_body(&mut self) {
        if let Some(cell) = &mut self.base {
            cell.stable = false;
        }
        for cell in self.cells.values_mut().flatten() {
            cell.stable = false;
        }
    }

    /// Rewrite `ops`, updating the abstract state as if they execute once.
    ///
    /// With `in_body`, loop decisions are logged so the caller can check that
    /// the body repeats; see [`Abstract::try_fold`].
    fn walk(&mut self, ops: &[Op], in_body: bool, log: &mut WalkLog) -> Vec<Op> {
        let mut out = Vec::with_capacity(ops.len());

        for op in ops {
            match &op.kind {
                Kind::Add(delta) => {
                    let current = self.cur;
                    let updated = self.get(current).map(|cell| KnownCell {
                        value: cell.value.wrapping_add(*delta),
                        stable: cell.stable,
                    });
                    self.set(current, updated);
                    out.push(op.clone());
                }
                Kind::Set(value) => {
                    let current = self.cur;
                    self.set(
                        current,
                        Some(KnownCell {
                            value: *value,
                            stable: true,
                        }),
                    );
                    out.push(op.clone());
                }
                Kind::Clear => {
                    let current = self.cur;
                    self.set(
                        current,
                        Some(KnownCell {
                            value: 0,
                            stable: true,
                        }),
                    );
                    out.push(op.clone());
                }
                Kind::GuardedClear(offsets) => {
                    let control = self.cur;
                    match self.get(control) {
                        Some(known) if known.value == 0 => {
                            // The loop never ran, so no other cell changed.
                        }
                        Some(_) => {
                            for offset in offsets {
                                self.set(
                                    control + i64::from(*offset),
                                    Some(KnownCell {
                                        value: 0,
                                        stable: true,
                                    }),
                                );
                            }
                        }
                        None => {
                            for offset in offsets {
                                self.set(control + i64::from(*offset), None);
                            }
                        }
                    }
                    // Whatever the starting value, the control cell ends at 0.
                    self.set(
                        control,
                        Some(KnownCell {
                            value: 0,
                            stable: true,
                        }),
                    );
                    out.push(op.clone());
                }
                Kind::MulAdd(targets) => {
                    let control = self.cur;
                    match self.get(control) {
                        Some(known) => {
                            for (offset, factor) in targets {
                                if *factor == 0 {
                                    continue;
                                }
                                let target = control + i64::from(*offset);
                                let updated = self.get(target).map(|cell| KnownCell {
                                    value: cell
                                        .value
                                        .wrapping_add(known.value.wrapping_mul(*factor)),
                                    // The result is a constant only if both the
                                    // source and the target already were.
                                    stable: cell.stable && known.stable,
                                });
                                self.set(target, updated);
                            }
                        }
                        None => {
                            for (offset, _) in targets {
                                self.set(control + i64::from(*offset), None);
                            }
                        }
                    }
                    // The control cell is always zeroed, even if a target
                    // aliased it.
                    self.set(
                        control,
                        Some(KnownCell {
                            value: 0,
                            stable: true,
                        }),
                    );
                    out.push(op.clone());
                }
                Kind::Move(delta) => {
                    self.cur += i64::from(*delta);
                    out.push(op.clone());
                }
                Kind::Out | Kind::OutConst(_) => out.push(op.clone()),
                Kind::In => {
                    let current = self.cur;
                    self.set(current, None);
                    out.push(op.clone());
                }
                Kind::Scan { .. } => {
                    // The scan leaves the pointer at an unknown cell. Start a
                    // fresh frame relative to wherever it stopped.
                    self.reset_unknown();
                    out.push(op.clone());
                }
                Kind::TableAdd(tables) => {
                    // The summary reads the control and adds each table entry
                    // to its target, then zeroes the control. Keep it opaque:
                    // the values it writes depend on the control byte.
                    let control = self.cur;
                    for (offset, _) in tables {
                        self.set(control + i64::from(*offset), None);
                    }
                    self.set(
                        control,
                        Some(KnownCell {
                            value: 0,
                            stable: true,
                        }),
                    );
                    out.push(op.clone());
                }
                Kind::Loop(body) => {
                    let start = self.cur;
                    match self.get(start) {
                        Some(control) if control.value == 0 => {
                            // The loop never runs: drop it without rewriting
                            // the body.
                            if in_body {
                                log.record(control);
                            }
                        }
                        Some(control) => {
                            let folded = self.try_fold(body, control.value, op.src, in_body);
                            if let Some(flat) = folded {
                                if in_body {
                                    log.record(control);
                                }
                                let emitted = self.walk(&flat, in_body, log);
                                out.extend(emitted);
                            } else {
                                self.keep_loop(body, op.src, &mut out);
                            }
                        }
                        None => self.keep_loop(body, op.src, &mut out),
                    }
                }
            }
        }

        out
    }

    /// Emit a loop we could not summarise, with its body optimized in a fresh
    /// relative frame. Only constants re-established inside the body may be
    /// used there, never facts from the enclosing frame.
    fn keep_loop(&mut self, body: &[Op], src: u32, out: &mut Vec<Op>) {
        self.reset_unknown();
        let mut log = WalkLog::default();
        let rewritten = self.walk(body, false, &mut log);
        out.push(Op::new(Kind::Loop(rewritten), src));
        self.reset_unknown();
    }

    /// Try to replace a loop with a known, non-zero control value by the
    /// straight-line body of all its iterations.
    ///
    /// `speculative` is true while walking the body of an enclosing loop that
    /// may itself fold. Such inner folds are not emitted on their own, so the
    /// profitability gate waits for the enclosing fold instead.
    fn try_fold(&self, body: &[Op], control: u8, src: u32, speculative: bool) -> Option<Vec<Op>> {
        if control == 0 {
            return None;
        }

        // First iteration, from the loop's entry state.
        let mut first = self.clone();
        first.begin_body();
        let mut log = WalkLog::default();
        let flat = first.walk(body, true, &mut log);

        if !is_flat(&flat) || net_displacement(&flat, self.tape) != 0 {
            return None;
        }

        if log.used_derived {
            // Some nested loop was folded from a value that was not
            // re-established inside the body. Walk one more iteration from the
            // state the first one produced; if the flattened body is identical
            // then every such value repeats (see the type-level docs).
            let mut second = first.clone();
            second.begin_body();
            let mut second_log = WalkLog::default();
            let flat_again = second.walk(body, true, &mut second_log);
            if !same_ops(&flat, &flat_again) {
                return None;
            }
        }

        summarize(&flat, control, self.tape, src, body.len(), !speculative)
    }
}

/// Provenance log for one speculative body walk.
#[derive(Default)]
struct WalkLog {
    /// Set when a nested loop decision used a value that was not stable at
    /// that point.
    used_derived: bool,
}

impl WalkLog {
    fn record(&mut self, control: KnownCell) {
        if !control.stable {
            self.used_derived = true;
        }
    }
}

/// Whether `ops` only contain the operations a loop summary can reason about.
fn is_flat(ops: &[Op]) -> bool {
    ops.iter().all(|op| {
        matches!(
            &op.kind,
            Kind::Add(_) | Kind::Move(_) | Kind::Set(_) | Kind::Clear
        )
    })
}

/// Net pointer movement of a flat body, wrapped onto the tape.
fn net_displacement(ops: &[Op], tape: i64) -> i64 {
    let mut cur = 0i64;
    for op in ops {
        if let Kind::Move(delta) = &op.kind {
            cur += i64::from(*delta);
        }
    }
    cur.rem_euclid(tape)
}

/// Structural comparison of two flattened bodies. Source offsets are ignored.
fn same_ops(left: &[Op], right: &[Op]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| left.kind == right.kind)
}

/// The final effect on one non-control cell across a whole loop.
enum Effect {
    /// `total` added on every iteration, so the final delta is `t * total`.
    Add(i64),
    /// The cell was overwritten by `Set`/`Clear`, so its final value is this
    /// constant regardless of the trip count.
    Const(u8),
}

/// Smallest trip count that pays for replacing a loop with its summary.
///
/// Folding a loop saves `t * body_ops` dynamic ops but changes the layout of
/// the surrounding code. Measured at `-O1` on the merged build:
///
/// * `awib-0.4` had exactly one fold, `[---->+<]` at source 58,586 with
///   `t = 10`, a 4-op body and a 4-op summary. It cost about 200 ms: the
///   folded code shifts a hot outer loop, and the dynamic win does not
///   compensate. (Disabling just this fold: 924 ms -> 661 ms.)
/// * `hanoi` folds `t = 200` loops and goes from 81 ms to 0.4 ms.
/// * `loop` folds `t = 100` loops and goes from 371 ms to 0.4 ms.
///
/// So 100 is the smallest observed trip count that pays for the layout change.
/// Shorter folds are rejected unless their flat form is strictly smaller than
/// the loop body, in which case the code shrinks and the trade-off is safe.
/// The gate only applies to folds that become emitted code; a speculative
/// inner fold is judged together with the enclosing loop that emits it.
const MIN_TRIP: i64 = 100;

/// Turn a flat, pointer-neutral body into the straight-line code for all `t`
/// iterations of a loop whose entry control value is `control`.
fn summarize(
    flat: &[Op],
    control: u8,
    tape: i64,
    src: u32,
    body_ops: usize,
    enforce_profitability: bool,
) -> Option<Vec<Op>> {
    let mut cur = 0i64;
    let mut step = 0i64;
    let mut effects: Vec<(i64, Effect)> = Vec::new();

    for op in flat {
        match &op.kind {
            Kind::Add(delta) => {
                let offset = cur.rem_euclid(tape);
                if offset == 0 {
                    step += i64::from(*delta);
                } else {
                    add_effect(&mut effects, offset, *delta);
                }
            }
            Kind::Move(delta) => cur += i64::from(*delta),
            Kind::Clear => {
                let offset = cur.rem_euclid(tape);
                if offset == 0 {
                    // The control cell may only be added to: a store inside
                    // the body makes the trip count depend on the body itself.
                    return None;
                }
                set_effect(&mut effects, offset, 0);
            }
            Kind::Set(value) => {
                let offset = cur.rem_euclid(tape);
                if offset == 0 {
                    return None;
                }
                set_effect(&mut effects, offset, *value);
            }
            // `try_fold` already screens these out; stay defensive.
            _ => return None,
        }
    }

    if cur.rem_euclid(tape) != 0 {
        return None;
    }
    let step = step.rem_euclid(256) as u8;
    if step == 0 {
        return None;
    }

    // Solve `control + t * step == 0 (mod 256)` for the smallest positive `t`.
    let g = gcd(i64::from(step), 256);
    if i64::from(control) % g != 0 {
        // The control value never reaches zero: the loop does not terminate
        // when it runs, so no straight-line replacement is valid.
        return None;
    }
    let modulus = 256 / g;
    let inverse = modular_inverse(i64::from(step) / g, modulus)?;
    let t = ((-i64::from(control) / g).rem_euclid(modulus) * inverse).rem_euclid(modulus);
    let t = if t == 0 { modulus } else { t };

    let mut items: Vec<(i64, Kind)> = Vec::new();
    for (offset, effect) in effects {
        let kind = match effect {
            Effect::Const(0) => Kind::Clear,
            Effect::Const(value) => Kind::Set(value),
            Effect::Add(total) => {
                let written = (total.rem_euclid(256) * (t.rem_euclid(256))).rem_euclid(256) as u8;
                if written == 0 {
                    continue;
                }
                Kind::Add(written)
            }
        };
        items.push((offset, kind));
    }
    items.sort_by_key(|(offset, _)| *offset);

    let mut out = Vec::with_capacity(items.len() + 4);
    let mut here = 0i64;
    for (offset, kind) in items {
        if offset != here {
            out.push(Op::new(
                Kind::Move((offset - here).rem_euclid(tape) as u16),
                src,
            ));
            here = offset;
        }
        out.push(Op::new(kind, src));
    }
    if here != 0 {
        out.push(Op::new(Kind::Move((-here).rem_euclid(tape) as u16), src));
    }
    // A terminating loop always leaves its control cell at zero.
    out.push(Op::new(Kind::Clear, src));

    // Short folds are only worthwhile when they shrink the code: a loop with a
    // large body but a small flat summary. Otherwise the layout change costs
    // more than the few iterations saved; see MIN_TRIP.
    if enforce_profitability && t < MIN_TRIP && out.len() >= body_ops {
        return None;
    }
    Some(out)
}

/// Accumulate a per-iteration add for `offset`.
fn add_effect(effects: &mut Vec<(i64, Effect)>, offset: i64, delta: u8) {
    match effects.iter_mut().find(|(other, _)| *other == offset) {
        Some((_, Effect::Add(total))) => *total += i64::from(delta),
        Some((_, Effect::Const(value))) => *value = value.wrapping_add(delta),
        None => effects.push((offset, Effect::Add(i64::from(delta)))),
    }
}

/// Record that `offset` ends at a constant, overwriting any earlier effect.
fn set_effect(effects: &mut Vec<(i64, Effect)>, offset: i64, value: u8) {
    match effects.iter_mut().find(|(other, _)| *other == offset) {
        Some((_, effect)) => *effect = Effect::Const(value),
        None => effects.push((offset, Effect::Const(value))),
    }
}

fn gcd(mut a: i64, mut b: i64) -> i64 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a.abs()
}

/// The multiplicative inverse of `value` modulo `modulus`, if it exists.
fn modular_inverse(value: i64, modulus: i64) -> Option<i64> {
    (1..modulus).find(|candidate| (value * candidate).rem_euclid(modulus) == 1)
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

    fn lowered_ops(src: &str) -> Vec<Op> {
        let cfg = Config::default();
        crate::ir::lower::lower(crate::ir::parse::parse(src).unwrap(), &cfg)
    }

    fn lowered_kinds(src: &str) -> Vec<Kind> {
        kinds(&lowered_ops(src))
    }

    /// Lower, then run only the constant-trip pass.
    fn const_trip(src: &str) -> Vec<Op> {
        let cfg = Config::default();
        ConstTrip.run(lowered_ops(src), &cfg)
    }

    fn const_trip_kinds(src: &str) -> Vec<Kind> {
        kinds(&const_trip(src))
    }

    /// Execute the small IR subset the pass produces, for tape-level checks.
    fn execute(ops: &[Op], cells: &mut [u8], ptr: &mut usize) {
        let mask = cells.len() - 1;
        for op in ops {
            match &op.kind {
                Kind::Add(delta) => cells[*ptr] = cells[*ptr].wrapping_add(*delta),
                Kind::Move(delta) => *ptr = (*ptr + usize::from(*delta)) & mask,
                Kind::Set(value) => cells[*ptr] = *value,
                Kind::Clear => cells[*ptr] = 0,
                Kind::MulAdd(targets) => {
                    let value = cells[*ptr];
                    for (offset, factor) in targets {
                        let target = (*ptr + usize::from(*offset)) & mask;
                        cells[target] = cells[target].wrapping_add(value.wrapping_mul(*factor));
                    }
                    cells[*ptr] = 0;
                }
                Kind::TableAdd(tables) => {
                    let value = cells[*ptr];
                    for (offset, table) in tables {
                        let target = (*ptr + usize::from(*offset)) & mask;
                        cells[target] = cells[target].wrapping_add(table[usize::from(value)]);
                    }
                    cells[*ptr] = 0;
                }
                Kind::Loop(body) => {
                    while cells[*ptr] != 0 {
                        execute(body, cells, ptr);
                    }
                }
                other => panic!("test evaluator does not handle {other:?}"),
            }
        }
    }

    #[test]
    fn folds_a_high_trip_even_step_loop() {
        // Entry 200 and a step of -2: the loop runs exactly 100 times, adding
        // 100 to the neighbouring cell. This is the `loop` benchmark shape.
        let source = format!("{}[>+<--]", "+".repeat(200));
        let folded = const_trip(&source);
        assert_eq!(
            kinds(&folded),
            vec![
                Kind::Add(200),
                Kind::Move(1),
                Kind::Add(100),
                Kind::Move(65535),
                Kind::Clear,
            ]
        );

        // Every emitted op points at the `[` of the folded loop.
        assert!(folded.iter().skip(1).all(|op| op.src == 200));

        let mut cells = vec![0u8; 65_536];
        let mut ptr = 0;
        execute(&folded, &mut cells, &mut ptr);
        assert_eq!((cells[0], cells[1]), (0, 100));
        assert_eq!(ptr, 0, "the summary returns to the control cell");
    }

    #[test]
    fn keeps_a_small_trip_loop_when_the_summary_is_not_smaller() {
        // Entry 4, step -2: the loop runs twice. The 4-op summary is not
        // smaller than the 4-op body, and measurements show such short folds
        // cost more in code layout than they save, so it must stay a loop.
        let before = lowered_kinds("++++[>+<--]");
        let after = const_trip_kinds("++++[>+<--]");
        assert_eq!(after, before);
        assert!(after.iter().any(|kind| matches!(kind, Kind::Loop(_))));

        let mut cells = vec![0u8; 65_536];
        let mut ptr = 0;
        execute(&const_trip("++++[>+<--]"), &mut cells, &mut ptr);
        assert_eq!((cells[0], cells[1]), (0, 2), "the loop still runs twice");
    }

    #[test]
    fn keeps_a_small_trip_loop_whose_summary_is_larger() {
        // The outer loop runs twice, but its summary has to touch two cells:
        // a 6-op flat form replaces a 5-op body. Folding shortens neither the
        // code nor the layout, so the loop must stay. The inner loop is folded
        // speculatively first, then the outer gate rejects the result.
        let before = lowered_kinds("++++[>++[>+<--]<--]");
        let after = const_trip_kinds("++++[>++[>+<--]<--]");
        assert_eq!(after, before);
        assert!(after.iter().any(|kind| matches!(kind, Kind::Loop(_))));
    }

    #[test]
    fn drops_a_loop_whose_entry_control_is_zero() {
        // `[>+<--]` is an even-step loop lowering leaves alone. Its cell is
        // zero at entry, so it never runs and the whole loop disappears.
        assert!(const_trip_kinds("[>+<--]").is_empty());
        assert!(const_trip_kinds("[.[-]]").is_empty());
    }

    #[test]
    fn keeps_an_even_step_loop_that_can_not_terminate() {
        // 1 + t * -2 is never 0 modulo 256, so the loop must stay a loop.
        let before = lowered_kinds("+[>+<--]");
        let after = const_trip_kinds("+[>+<--]");
        assert_eq!(after, before);
        assert!(after.iter().any(|kind| matches!(kind, Kind::Loop(_))));
    }

    #[test]
    fn folds_a_nested_loop_that_re_establishes_its_control() {
        // The outer body clears cell 1 and sets it to 2 through `++` before
        // the inner even-step loop, so the inner trip count is the same every
        // iteration. The outer trip count (200) pays for the whole nest.
        let source = format!("{}[->[-]++[>+<--]<]", "+".repeat(200));
        let folded = const_trip_kinds(&source);
        assert!(
            !folded.iter().any(|kind| matches!(kind, Kind::Loop(_))),
            "expected a straight-line summary, got {folded:?}"
        );

        let mut cells = vec![0u8; 65_536];
        let mut ptr = 0;
        let source = format!("{}[->[-]++[>+<--]<]", "+".repeat(200));
        execute(&const_trip(&source), &mut cells, &mut ptr);
        assert_eq!((cells[0], cells[1], cells[2]), (0, 0, 200));
    }

    #[test]
    fn keeps_a_nested_loop_whose_control_drifts() {
        // Cell 1 starts at 0, so the first inner iteration is skipped; `++`
        // afterwards leaves 2, so later outer iterations run it once. The
        // inner trip count is not invariant, so the outer loop must stay even
        // though its own trip count (200) would pass the profitability gate.
        let source = format!("{}[->[>+<--]++<]", "+".repeat(200));
        let before = lowered_kinds(&source);
        let after = const_trip_kinds(&source);
        assert_eq!(after, before);
        assert!(after.iter().any(|kind| matches!(kind, Kind::Loop(_))));
    }

    #[test]
    fn tracing_disables_const_trip() {
        let cfg = Config {
            trace: Some(crate::config::Trace::default()),
            ..Config::default()
        };
        let program = lowered_ops("++++[>+<--]");
        let rewritten = ConstTrip.run(program.clone(), &cfg);
        assert_eq!(kinds(&rewritten), kinds(&program));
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

    /// The `[->+<[...]]` cascade from `factor.b` lines 77–78, verbatim. All
    /// levels test the same cell and only add to neighbours.
    const FACTOR_CASCADE: &str = "[->+<[->+<[->+<[->+<[->+<[->+<[->+<[->+<[->+<[->+<
        [++++++++++[+>-<]>>>>>>>>>>-<<<<<<<<<<]]]]]]]]]]]";

    fn table_adds(ops: &[Op]) -> usize {
        kinds(ops)
            .iter()
            .filter(|kind| matches!(kind, Kind::TableAdd(_)))
            .count()
    }

    #[test]
    fn summarizes_the_factor_unary_cascade() {
        // The leading `,` keeps whole-program folding out of the way, so the
        // nest reaches `NestSummary` as the real program's would.
        let source = format!(",{FACTOR_CASCADE}.>.>.>.>.>.>.>.>.>.>.>.");
        let program = crate::ir::build(&source, &Config::default()).unwrap();
        let kinds = kinds(&program);
        assert_eq!(table_adds(&program), 1, "{kinds:?}");
        assert!(
            !kinds.iter().any(|kind| matches!(kind, Kind::Loop(_))),
            "the whole cascade was summarized: {kinds:?}"
        );
    }

    #[test]
    fn table_add_has_the_expected_carry() {
        // Entered with 11, the line-77 cascade leaves 21 in cell 1 and -1 in
        // cell 10. This pins the table's contents, not just its existence.
        let source = format!(",{FACTOR_CASCADE}.>.>.>.>.>.>.>.>.>.>.>.");
        let program = crate::ir::build(&source, &Config::default()).unwrap();
        let tables: Vec<_> = program
            .iter()
            .filter_map(|op| match &op.kind {
                Kind::TableAdd(tables) => Some(tables.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(tables.len(), 1, "{program:?}");
        let table = |offset: u16| {
            tables[0]
                .iter()
                .find(|(off, _)| *off == offset)
                .map(|(_, bytes)| bytes[11])
                .unwrap_or(0)
        };
        assert_eq!(table(1), 21, "cell 1 for control 11");
        assert_eq!(table(10), 255, "cell 10 for control 11");
    }

    #[test]
    fn nest_summary_rejects_reads_of_a_side_cell() {
        // `[->+<]` inside the outer body reads and clears cell 1, so the nest
        // is not a function of the control byte alone.
        let source = ",[>+[->+<]<]";
        let program = crate::ir::build(source, &Config::default()).unwrap();
        let kinds = kinds(&program);
        assert_eq!(table_adds(&program), 0, "{kinds:?}");
        assert!(kinds.iter().any(|kind| matches!(kind, Kind::Loop(_))));
    }

    #[test]
    fn nest_summary_respects_the_large_program_gate() {
        // A minimal control-only nest: the inner loop clears the control, so
        // every outer level runs at most once per control value.
        let nest = |src| {
            Op::new(
                Kind::Loop(vec![
                    Op::new(Kind::Add(255), src),
                    Op::new(Kind::Move(1), src),
                    Op::new(Kind::Add(1), src),
                    Op::new(Kind::Move(65535), src),
                    Op::new(
                        Kind::Loop(vec![
                            Op::new(Kind::Add(255), src),
                            Op::new(Kind::Move(1), src),
                            Op::new(Kind::Add(1), src),
                            Op::new(Kind::Move(65535), src),
                            Op::new(Kind::MulAdd(vec![(1, 1)]), src),
                        ]),
                        src,
                    ),
                ]),
                src,
            )
        };

        let cfg = Config::default();
        let mut program = vec![op(Kind::Add(1)), nest(0)];
        let base = crate::ir::count(&program);
        assert!(base < NEST_SUMMARY_MAX_OPS);
        program.extend((0..NEST_SUMMARY_MAX_OPS - base).map(|_| op(Kind::Add(1))));

        // Exactly at the budget the nest is still summarized.
        assert_eq!(crate::ir::count(&program), NEST_SUMMARY_MAX_OPS);
        let at_limit = NestSummary.run(program.clone(), &cfg);
        assert_eq!(table_adds(&at_limit), 1, "{:?}", kinds(&at_limit));

        // One op over and the whole pass is disabled.
        program.push(op(Kind::Add(1)));
        assert_eq!(crate::ir::count(&program), NEST_SUMMARY_MAX_OPS + 1);
        let gated = NestSummary.run(program, &cfg);
        assert_eq!(table_adds(&gated), 0, "gate must keep the runtime loop");
        assert!(
            kinds(&gated)
                .iter()
                .any(|kind| matches!(kind, Kind::Loop(_)))
        );
    }

    #[test]
    fn tracing_disables_nest_summary() {
        // The tracer needs one snapshot per loop iteration; a summary would
        // erase them. Keep the real loops, as documented on `NestSummary`.
        let program = lowered_ops(&format!(",{FACTOR_CASCADE}"));
        // First prove this lowered shape would otherwise be summarized, so the
        // tracing assertion below is not vacuous.
        let summarized = NestSummary.run(program.clone(), &Config::default());
        assert_eq!(table_adds(&summarized), 1, "{:?}", kinds(&summarized));

        let cfg = Config {
            trace: Some(crate::config::Trace::default()),
            ..Config::default()
        };
        let rewritten = NestSummary.run(program.clone(), &cfg);
        assert_eq!(kinds(&rewritten), kinds(&program));
        assert_eq!(table_adds(&rewritten), 0);
    }

    #[test]
    fn o0_runs_no_passes() {
        assert_eq!(passes(OptLevel::O0).names().count(), 0);
        assert_eq!(
            passes(OptLevel::O1).names().collect::<Vec<_>>(),
            [
                "peephole",
                "dead-store",
                "peephole",
                "loop-compact",
                "block-compact",
                "peephole",
                "const-trip",
                "block-compact",
                "peephole",
                "fold",
                "nest-summary",
            ]
        );
        assert_eq!(
            passes(OptLevel::O2).names().collect::<Vec<_>>(),
            [
                "peephole",
                "dead-store",
                "peephole",
                "loop-compact",
                "block-compact",
                "peephole",
                "const-trip",
                "block-compact",
                "peephole",
                "fold",
                "nest-summary",
            ]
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

    #[test]
    fn dead_store_drops_an_overwritten_mul_add_target() {
        let program = vec![
            op(Kind::Move(1)),
            op(Kind::MulAdd(vec![(1, 1)])),
            op(Kind::Move(1)),
            op(Kind::Clear),
        ];
        let before = {
            let mut cells = vec![0u8; 16];
            cells[1] = 7;
            cells[2] = 3;
            let mut ptr = 4;
            execute(&program, &mut cells, &mut ptr);
            (cells, ptr)
        };
        let rewritten = DeadStore.run(program, &Config::default());
        assert_eq!(
            kinds(&rewritten),
            vec![Kind::Move(1), Kind::Clear, Kind::Move(1), Kind::Clear]
        );
        let mut cells = vec![0u8; 16];
        cells[1] = 7;
        cells[2] = 3;
        let mut ptr = 4;
        execute(&rewritten, &mut cells, &mut ptr);
        assert_eq!((cells, ptr), before);
    }

    #[test]
    fn loop_compact_collapses_a_mixed_add_and_clear_loop() {
        let body = vec![
            op(Kind::Move(65535)),
            op(Kind::Add(3)),
            op(Kind::Move(1)),
            op(Kind::Add(255)),
            op(Kind::Move(5)),
            op(Kind::Clear),
            op(Kind::Move(1)),
            op(Kind::Clear),
            op(Kind::Move(65530)),
        ];
        let before = vec![op(Kind::Loop(body))];
        let rewritten = LoopCompact.run(before.clone(), &Config::default());
        assert_eq!(
            kinds(&rewritten),
            vec![Kind::Loop(vec![
                op(Kind::MulAdd(vec![(65535, 3)])),
                op(Kind::Move(5)),
                op(Kind::Clear),
                op(Kind::Move(1)),
                op(Kind::Clear),
                op(Kind::Move(65530)),
            ])]
        );
        for control in [0u8, 1, 7, 128, 255] {
            let mut left = vec![0u8; 32];
            left[0] = control;
            left[1] = 11;
            left[5] = 9;
            left[6] = 13;
            let mut right = left.clone();
            let mut lp = 0;
            let mut rp = 0;
            execute(&before, &mut left, &mut lp);
            execute(&rewritten, &mut right, &mut rp);
            assert_eq!((left, lp), (right, rp), "control {control}");
        }
    }

    #[test]
    fn loop_compact_keeps_a_non_terminating_even_step_loop() {
        // 1 + t * -2 never reaches zero, so the loop must not be summarised.
        let source = lowered_ops("+[>+<--]");
        let rewritten = LoopCompact.run(source.clone(), &Config::default());
        assert_eq!(kinds(&rewritten), kinds(&source));
    }

    #[test]
    fn block_compact_preserves_effects_and_final_pointer() {
        // Two separate writes to offset 1 fold into one, removing a detour.
        let program = vec![
            op(Kind::Move(1)),
            op(Kind::Add(1)),
            op(Kind::Move(1)),
            op(Kind::Add(1)),
            op(Kind::Move(65535)),
            op(Kind::Add(1)),
            op(Kind::Move(65535)),
        ];
        let mut before_cells = vec![0u8; 32];
        before_cells[11] = 200;
        before_cells[12] = 7;
        let before_ptr = 10;
        let mut left = before_cells.clone();
        let mut lp = before_ptr;
        execute(&program, &mut left, &mut lp);
        let rewritten = BlockCompact.run(program, &Config::default());
        assert!(kinds(&rewritten).len() < 7, "expected fewer ops");
        let mut right = before_cells;
        let mut rp = before_ptr;
        execute(&rewritten, &mut right, &mut rp);
        assert_eq!((left, lp), (right, rp));
    }

    #[test]
    fn peephole_merges_adjacent_moves() {
        let program = vec![op(Kind::Move(1)), op(Kind::Move(2))];
        assert_eq!(kinds(&peephole(program)), vec![Kind::Move(3)]);
        let wrapping = vec![op(Kind::Move(65535)), op(Kind::Move(1))];
        assert!(peephole(wrapping).is_empty());
    }

    #[test]
    fn tracing_disables_the_cleanup_passes() {
        let cfg = Config {
            trace: Some(crate::config::Trace::default()),
            ..Config::default()
        };
        let program = vec![op(Kind::Move(1)), op(Kind::Move(2))];
        assert_eq!(
            kinds(&DeadStore.run(program.clone(), &cfg)),
            kinds(&program)
        );
        assert_eq!(
            kinds(&LoopCompact.run(program.clone(), &cfg)),
            kinds(&program)
        );
        assert_eq!(
            kinds(&BlockCompact.run(program.clone(), &cfg)),
            kinds(&program)
        );
    }
}
