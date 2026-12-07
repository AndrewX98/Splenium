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

use brainfuck::Semantics;
use brainfuck::interp;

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
