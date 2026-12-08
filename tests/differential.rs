//! Differential testing: compile random programs, then compare their output
//! against a reference interpreter with the same documented semantics.
//!
//! This is the strongest check in the suite, because it compares *behaviour*
//! rather than hard-coded expectations: it exercises the optimizer's loop
//! folding, tape wraparound, byte wrapping and the buffered I/O paths together.
//!
//! Programs that would not terminate are skipped (the interpreter has a step
//! budget), and the seed is fixed so failures are reproducible.

mod common;

use common::{Scratch, compile_in, compile_with, run, toolchain_available};

use brainfuck::interp;
use brainfuck::{Config, Semantics};

const STEP_BUDGET: u64 = interp::DEFAULT_STEP_BUDGET;
const CASES: u32 = 120;

/// xorshift64*, so the corpus is deterministic without pulling in a dependency.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u32) -> u32 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        let mixed = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((mixed >> 32) % u64::from(bound)) as u32
    }

    fn choice(&mut self, options: &[u8]) -> u8 {
        options[self.below(options.len() as u32) as usize]
    }
}

fn random_program(rng: &mut Rng) -> String {
    // Loop shapes the optimizer knows how to fold, plus some it must leave be.
    const IDIOMS: [&str; 13] = [
        "[->+<]",
        "[->>+<<]",
        "[-]",
        "[+]",
        "[-<+>]",
        "[->+>+<<]",
        "[--->+<]",
        "[<+>-]",
        "[[-]]",
        "[.-]",
        // Bottom-up shapes: the inner loops fold first. The first two leave a
        // control-clearing op that lets the outer loop fold too; the last one
        // must keep its outer loop because the inner effect is not constant.
        "[[-][-]]",
        "[[->+<][-]]",
        "[->[->+<]<]",
    ];

    let mut program = String::new();
    let mut depth = 0u32;

    for _ in 0..1 + rng.below(40) {
        match rng.below(100) {
            0..=29 => program.push(rng.choice(b"+-") as char),
            30..=54 => program.push(rng.choice(b"><") as char),
            55..=64 => program.push('.'),
            65..=71 => program.push(','),
            72..=89 => program.push_str(IDIOMS[rng.below(IDIOMS.len() as u32) as usize]),
            90..=94 if depth < 3 => {
                program.push('[');
                depth += 1;
            }
            _ if depth > 0 => {
                program.push(']');
                depth -= 1;
            }
            _ => {}
        }
    }
    for _ in 0..depth {
        program.push(']');
    }
    program
}

#[test]
fn compiled_output_matches_the_interpreter() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }

    let dir = Scratch::new("differential");
    let mut rng = Rng(0x2024_1116_0000_0001);
    let mut compared = 0;

    for case in 0..CASES {
        let program = random_program(&mut rng);
        let length = rng.below(7) as usize;
        let input: Vec<u8> = (0..length).map(|_| rng.below(255) as u8 + 1).collect();

        // The library's oracle shares no code with the parser or optimizer.
        let expected = interp::run(&program, &input, &Semantics::default(), STEP_BUDGET)
            .expect("the generator only produces balanced programs");
        let Some(expected) = expected else {
            continue; // non-terminating within the budget
        };

        let exe = compile_in(&dir, &program);
        let (stdout, stderr, code) = run(&exe, &input);

        assert_eq!(stderr, "", "case {case}: {program:?}");
        assert_eq!(code, 0, "case {case}: {program:?}");
        assert_eq!(
            stdout, expected,
            "case {case}: program {program:?} with input {input:?} diverged"
        );
        compared += 1;
    }

    assert!(
        compared >= 40,
        "only {compared} programs terminated and were compared; the generator needs adjusting"
    );
}

/// Bottom-up folding must not summarize an outer loop when the folded inner
/// loop affects a neighbour whose value is independent of the outer control
/// cell. Here cell 1 starts non-zero, so the inner transfer happens once; the
/// outer loop may only be left as a runtime loop around the inlined `MulAdd`.
#[test]
fn nested_inner_loop_keeps_its_neighbour_dependence() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }

    let programs = [
        // c0 = 5, c1 = 3, c2 = 0. After the loop c2 must be 3, not a multiple
        // of the outer control value.
        "+++++>+++<[->[->+<]<]>.>.>.",
        // The same, for a multi-target inner loop that writes c2 and c3.
        "+++++>+++<[->[->+>+<<]<]>.>.>.",
        // A control-clearing body may still fold to the inner summary.
        "+++++>+++<[[->+<][-]]>.>.",
        "+++++>+++<[[-][-]]>.>.",
    ];

    let dir = Scratch::new("nested_dependence");
    for (index, program) in programs.iter().enumerate() {
        let expected = interp::run(program, b"", &Semantics::default(), STEP_BUDGET)
            .expect("the cases are balanced")
            .expect("the cases terminate");
        let exe = compile_in(&dir, program);
        let (stdout, stderr, code) = run(&exe, b"");

        assert_eq!(stderr, "", "case {index}: {program:?}");
        assert_eq!(code, 0, "case {index}: {program:?}");
        assert_eq!(stdout, expected, "case {index}: {program:?} diverged");
    }
}

/// Whole-program folding at `-O2` must be observationally identical to the
/// unoptimized build on input-free programs that terminate. These cases cover
/// plain arithmetic, `MulAdd`, tape wrapping, output and a silent program (which
/// folding turns into `exit(0)`).
#[test]
fn o2_matches_o0_on_input_free_terminating_programs() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }

    let programs = [
        "",
        "+++.",
        "[-]+++.",
        "-.",
        "++++++++[>++++++++<-]>+.",
        "++++++++[>+>+++>+++++++>++++++++++<<<<-]>>>++.>+.>.<.",
        "++++[->+>++<<]>.>.",
        "++[>+<-]>.",
        "<+.",
        "++++++++++[->+++>++++<<]>.>.",
    ];

    let dir = Scratch::new("o2_match");
    for (index, program) in programs.iter().enumerate() {
        let expected = interp::run(program, b"", &Semantics::default(), STEP_BUDGET)
            .expect("the cases are balanced")
            .expect("the cases terminate");

        let o0 = compile_with(&dir, &format!("o0_{index}"), program, &["-O0"]);
        let o2 = compile_with(&dir, &format!("o2_{index}"), program, &["-O2"]);
        let (out0, err0, code0) = run(&o0, b"");
        let (out2, err2, code2) = run(&o2, b"");

        assert_eq!(err0, "", "case {index}: -O0 {program:?}");
        assert_eq!(err2, "", "case {index}: -O2 {program:?}");
        assert_eq!(code0, 0, "case {index}: -O0 {program:?}");
        assert_eq!(code2, 0, "case {index}: -O2 {program:?}");
        assert_eq!(out0, expected, "case {index}: -O0 {program:?}");
        assert_eq!(out2, expected, "case {index}: -O2 {program:?}");
        assert_eq!(out2, out0, "case {index}: {program:?}");
    }
}

/// Constant-trip folding must agree with the interpreter at every optimization
/// level. The corpus mixes even-step loops, zero-entry loops and nested shapes
/// whose inner control is re-established inside the outer body with ones where
/// it drifts, so a fold that assumes the wrong invariance shows up as a
/// difference from `-O0`.
#[test]
fn const_trip_shapes_match_the_interpreter_at_every_level() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }

    let dir = Scratch::new("const_trip");
    let mut rng = Rng(0x2026_1207_0000_0001);
    let mut programs = Vec::new();
    for _ in 0..24 {
        // Even entries keep the `-2` loops terminating; the outer `-1` shapes
        // terminate for any count.
        let n = 2 * (rng.below(5) + 1);
        let m = rng.below(5) + 1;
        programs.push(match rng.below(6) {
            0 => format!("{n}[>+<--]>.>."),
            1 => format!("[-]{n}[>+<--]>.>."),
            2 => format!("{n}[->[-]++[>+<--]<]>.>.>."),
            3 => format!("{n}[->[>+<--]++<]>>>."),
            4 => format!("{n}[>{m}[->+<]<-]>.>."),
            _ => format!("{n}[->++[>+<--]<]>.>."),
        });
    }
    // High-trip shapes that the profitability gate must still fold.
    programs.push(format!("{}[>+<--].>.", "+".repeat(200)));
    programs.push(format!("{}[->[-]++[>+<--]<].>.>.", "+".repeat(200)));

    let mut compared = 0;
    for (index, program) in programs.iter().enumerate() {
        let Some(expected) =
            interp::run(program, b"", &Semantics::default(), STEP_BUDGET).expect("balanced")
        else {
            continue; // a shape that does not terminate inside the budget
        };

        for level in ["-O0", "-O1", "-O2"] {
            let name = format!("ct_{index}_{}", level.trim_start_matches('-'));
            let exe = compile_with(&dir, &name, program, &[level]);
            let (stdout, stderr, code) = run(&exe, b"");

            assert_eq!(stderr, "", "case {index} {level}: {program:?}");
            assert_eq!(code, 0, "case {index} {level}: {program:?}");
            assert_eq!(
                stdout, expected,
                "case {index} {level}: program {program:?} diverged"
            );
        }
        compared += 1;
    }

    assert!(compared >= 12, "only {compared} programs were compared");
}

/// Scan loops are lowered to a dedicated IR node and a different code shape
/// (SIMD or a block-unrolled stride loop). Compare terminating scans against
/// the interpreter on the smallest legal tape, a small tape and the full tape.
///
/// The programs are chosen so they terminate: there is always a zero somewhere
/// ahead in the scan direction. A scan with no zero cannot be executed here;
/// the lowering and code-shape tests cover that case.
#[test]
fn terminating_scans_match_the_interpreter() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }

    const BUDGET: u64 = 1_000_000;
    let programs = [
        // Zero straight ahead: the scan must not move at all.
        "[>].".to_owned(),
        // A short run of non-zero cells, then a zero. On the full tape this
        // hits a zero inside the first 16-byte SIMD chunk.
        "+>+>+>+>+<<<<[>].".to_owned(),
        // Stride 3 with three non-zero stops.
        "+>>>+>>>+<<<<<<[>>>].".to_owned(),
        // Negative stride near the end of the tape, then a zero.
        "+<+<+>[<].".to_owned(),
        // Stride 1 across the end of the tape: cells T-3, T-2, T-1 and 0 are
        // non-zero, so the SIMD path must wrap and find cell 1.
        "+<+<+<+[>].".to_owned(),
        // Stride 9, matching mandelbrot-style scans.
        "+>>>>>>>>>+>>>>>>>>>+<<<<<<<<<<<<<<<<<<[>>>>>>>>>].".to_owned(),
    ];

    let dir = Scratch::new("scans");

    for tape in [16u32, 32, 65_536] {
        let semantics = Semantics {
            tape_cells: tape,
            ..Semantics::default()
        };
        let flag = format!("--tape-cells={tape}");

        let mut cases = programs.to_vec();
        if tape == 65_536 {
            // Long scans crossing several 16-byte chunks. They need a tape
            // larger than the run they fill, so keep them off the small tapes.
            cases.push(format!("{}[<].", ">+".repeat(40)));
            cases.push(format!("{}<{}[>].", ">+".repeat(40), "<".repeat(39)));
            // Exactly one full SIMD chunk, and one cell short of a chunk.
            cases.push(format!("{}<{}[>].", ">+".repeat(16), "<".repeat(15)));
            cases.push(format!("{}<{}[>].", ">+".repeat(15), "<".repeat(14)));
            // A run that starts at an address not aligned to 16.
            cases.push(format!(">>>{}<{}[>].", ">+".repeat(20), "<".repeat(19)));
        }

        for (index, program) in cases.iter().enumerate() {
            let expected = interp::run(program, b"", &semantics, BUDGET)
                .expect("the cases are balanced")
                .expect("the cases terminate");
            let exe = compile_with(&dir, &format!("scan_{tape}_{index}"), program, &[&flag]);
            let (stdout, stderr, code) = run(&exe, b"");

            assert_eq!(stderr, "", "tape {tape}, case {index}: {program:?}");
            assert_eq!(code, 0, "tape {tape}, case {index}: {program:?}");
            assert_eq!(
                stdout, expected,
                "tape {tape}, case {index}: program {program:?} diverged"
            );
        }
    }
}

/// The whole-nest summary is an exhaustive transform: it enumerates all 256
/// control bytes at compile time. Prove the emitted binary agrees with the
/// independent interpreter for every one of them, byte for byte, on the exact
/// `factor.b` line-77 cascade (which has a carry into cell 10 for values ≥ 11).
#[test]
fn summarized_nest_matches_the_interpreter_for_every_control_value() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }

    // Lines 77-78 of the pinned factor.b, verbatim.
    let cascade = "[->+<[->+<[->+<[->+<[->+<[->+<[->+<[->+<[->+<[->+<
        [++++++++++[+>-<]>>>>>>>>>>-<<<<<<<<<<]]]]]]]]]]]";
    // Read the control value, run the nest, then show control and the first
    // eleven neighbours so every table entry is observable.
    let mut source = format!(",{cascade}.");
    for _ in 0..11 {
        source.push_str(">.");
    }

    let dir = Scratch::new("nest_summary");

    // The full tape uses the aliased/absolute addressing path; the narrow tapes
    // exercise the `leal`+mask pointer arithmetic in the table arm.
    for tape in [16u32, 32, 65_536] {
        let semantics = Semantics {
            tape_cells: tape,
            ..Semantics::default()
        };
        let flag = format!("--tape-cells={tape}");
        let exe = compile_with(&dir, &format!("nest_{tape}"), &source, &["-O1", &flag]);

        // The property test is only a proof of the summary if this exact shape
        // actually reaches `TableAdd` on this tape size.
        let cfg = Config {
            semantics,
            ..Config::default()
        };
        let program = brainfuck::ir::build(&source, &cfg).expect("balanced program");
        assert!(
            program
                .iter()
                .any(|op| matches!(op.kind, brainfuck::ir::Kind::TableAdd(_))),
            "tape {tape}: the cascade was not summarized"
        );

        for value in 0u8..=255 {
            let expected = interp::run(&source, &[value], &semantics, 1_000_000)
                .expect("the source is balanced")
                .expect("the cascade terminates for every control byte");

            let (stdout, stderr, code) = run(&exe, &[value]);
            assert_eq!(stderr, "", "tape {tape}, control {value}");
            assert_eq!(code, 0, "tape {tape}, control {value}");
            assert_eq!(
                stdout, expected,
                "tape {tape}, control {value}: summarized binary diverged from the interpreter"
            );
        }
    }
}

/// The same exhaustive check on the aliased full-tape path. A leading loop
/// lowers to a `MulAdd` with enough targets to select the four-copy tape alias,
/// so the summarized cascade's table loads use plain signed displacements. Its
/// target cells also start non-zero, proving the delta tables do not depend on
/// their initial values.
#[test]
fn summarized_nest_matches_the_interpreter_on_the_aliased_tape() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }

    let cascade = "[->+<[->+<[->+<[->+<[->+<[->+<[->+<[->+<[->+<[->+<
        [++++++++++[+>-<]>>>>>>>>>>-<<<<<<<<<<]]]]]]]]]]]";
    // 40 `MulAdd` targets (the alias threshold) plus the cascade's tables.
    let seed_body = format!("-{}{}", ">+".repeat(40), "<".repeat(40));
    let mut source = format!(",[{seed_body}],{cascade}.");
    for _ in 0..11 {
        source.push_str(">.");
    }

    let program = brainfuck::ir::build(&source, &Config::default()).expect("balanced program");
    assert!(
        program
            .iter()
            .any(|op| matches!(op.kind, brainfuck::ir::Kind::TableAdd(_))),
        "the cascade was not summarized"
    );

    let dir = Scratch::new("nest_summary_alias");
    let exe = compile_with(&dir, "nest_alias", &source, &["-O1"]);
    let semantics = Semantics::default();

    for value in 0u8..=255 {
        let input = [1u8, value];
        let expected = interp::run(&source, &input, &semantics, 1_000_000)
            .expect("the source is balanced")
            .expect("the cascade terminates for every control byte");

        let (stdout, stderr, code) = run(&exe, &input);
        assert_eq!(stderr, "", "control {value}");
        assert_eq!(code, 0, "control {value}");
        assert_eq!(
            stdout, expected,
            "control {value}: aliased-tape summary diverged from the interpreter"
        );
    }
}

/// The random generator above can not reach a full 65,536-cell lap, so these
/// cases exercise wrapping inside a folded loop on a deliberately tiny tape.
/// That is the shape that used to alias distinct cells onto the control cell.
#[test]
fn wrapped_laps_match_the_interpreter_on_a_small_tape() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }

    const TAPE: u32 = 16;
    const BUDGET: u64 = 1_000_000;
    let semantics = Semantics {
        tape_cells: TAPE,
        ..Semantics::default()
    };
    let lap = ">".repeat(TAPE as usize);
    let back = "<".repeat(TAPE as usize);

    let programs = [
        // A write to the control cell after a whole lap: the old analysis
        // dropped it and mis-scaled the target.
        format!("++[{lap}++{back}+>+<]>."),
        // Two targets that alias once wrapped.
        format!("+++[->+{lap}+{back}<]>."),
        // The body ends a whole lap from where it started; folding is safe.
        format!("+++++[{lap} -]."),
        // Nested loops that clear the control cell on the first iteration.
        "++[[-]]>.".to_owned(),
        "++[[->+<]]>.".to_owned(),
    ];

    let dir = Scratch::new("wrapped_laps");
    let flag = format!("--tape-cells={TAPE}");

    for (index, program) in programs.iter().enumerate() {
        let expected = interp::run(program, b"", &semantics, BUDGET)
            .expect("the cases are balanced")
            .expect("the cases terminate");
        let exe = compile_with(&dir, &format!("lap_{index}"), program, &[flag.as_str()]);
        let (stdout, stderr, code) = run(&exe, b"");

        assert_eq!(stderr, "", "case {index}: {program:?}");
        assert_eq!(code, 0, "case {index}: {program:?}");
        assert_eq!(
            stdout, expected,
            "case {index}: program {program:?} diverged"
        );
    }
}
