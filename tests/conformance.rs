//! Conformance suite for the documented Brainfuck semantics.
//!
//! `README.md` defines the observable behaviour of a compiled program:
//!
//! * cells are 8-bit and wrap (`-` on 0 gives 255);
//! * the tape is a power-of-two ring, 65,536 cells by default, so moving left
//!   from cell 0 lands on the last cell;
//! * `,` stores 0 when stdin is exhausted;
//! * non-command bytes are comments;
//! * a successful program exits 0.
//!
//! The expected bytes below are hand-computed from that contract, not captured
//! from the compiler. Each case is also replayed through `brainfuck::interp`,
//! which shares no code with the parser or the optimizer, so a front-end bug
//! cannot make both sides agree by accident. Every case is compiled at `-O0`,
//! `-O1` and `-O2`; all three must produce the same bytes, which covers the
//! optimizer, the folding pass and the SIMD scan path together.

mod common;

use brainfuck::{Semantics, interp};
use common::{Scratch, compile_with, run, toolchain_available};

/// One conformance case.
struct Case {
    name: &'static str,
    source: String,
    input: &'static [u8],
    /// Bytes the program must write to stdout.
    expected: Vec<u8>,
    /// Tape size for `--tape-cells`; the compiler default otherwise.
    tape_cells: Option<u32>,
}

impl Case {
    fn new(
        name: &'static str,
        source: impl Into<String>,
        input: &'static [u8],
        expected: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            name,
            source: source.into(),
            input,
            expected: expected.into(),
            tape_cells: None,
        }
    }

    fn tape(mut self, cells: u32) -> Self {
        self.tape_cells = Some(cells);
        self
    }
}

/// The suite. Keep entries small and deterministic; the point is coverage of
/// the contract, not throughput.
fn cases() -> Vec<Case> {
    let mut cases = Vec::new();

    // --- source handling -------------------------------------------------
    cases.push(Case::new("empty_program", "", b"", b"".to_vec()));
    cases.push(Case::new(
        "comments_and_whitespace_are_ignored",
        "  a comment with spaces\n\t+ + + . # and more",
        b"",
        vec![3],
    ));
    cases.push(Case::new(
        "comment_text_between_commands",
        "just some words + + + . trailing comment",
        b"",
        vec![3],
    ));

    // --- cell arithmetic -------------------------------------------------
    cases.push(Case::new("add", "+.", b"", vec![1]));
    cases.push(Case::new("subtract_wraps_to_255", "-.", b"", vec![255]));
    cases.push(Case::new(
        "add_wraps_256_to_zero",
        format!("{}.", "+".repeat(256)),
        b"",
        vec![0],
    ));
    cases.push(Case::new(
        "add_wraps_257_to_one",
        format!("{}.", "+".repeat(257)),
        b"",
        vec![1],
    ));
    cases.push(Case::new(
        "alternating_add_and_subtract",
        "+-+-+.",
        b"",
        vec![1],
    ));

    // --- loops -----------------------------------------------------------
    cases.push(Case::new(
        "hello_world",
        "++++++++[>++++[>++>+++>+++>+<<<<-]>+>+>->>+[<]<-]>>.>---.+++++++..+++.>>.<-.<.+++.------.--------.>>+.>++.",
        b"",
        b"Hello World!\n".to_vec(),
    ));
    cases.push(Case::new(
        "multiply_two_cells",
        "++++[>++++<-]>.",
        b"",
        vec![16],
    ));
    cases.push(Case::new(
        "nested_multiply",
        "++[>++[>++[>++<-]<-]<-]>>>.",
        b"",
        vec![16],
    ));
    cases.push(Case::new(
        "copy_and_clear",
        "+++++[->+<]>.<.",
        b"",
        vec![5, 0],
    ));
    cases.push(Case::new(
        "distribute_to_two_cells",
        "++++[->+>++<<]>.>.",
        b"",
        vec![4, 8],
    ));
    cases.push(Case::new("clear_with_minus", "+++++[-].", b"", vec![0]));
    cases.push(Case::new("clear_with_plus", "+++++[+].", b"", vec![0]));
    cases.push(Case::new("loop_skipped_when_zero", "[+].", b"", vec![0]));
    cases.push(Case::new(
        "nested_loop_skipped_when_zero",
        "[[-]+].",
        b"",
        vec![0],
    ));
    cases.push(Case::new("deeply_nested_fold", "+++[[[-]]].", b"", vec![0]));
    // Constant-trip folding: an even control step lowering leaves alone, but
    // whose entry value makes the trip count exact. The 100-trip case folds;
    // the 2-trip one below is too short to pay for the layout change.
    cases.push(Case::new(
        "const_trip_even_step_loop",
        format!("{}[>+<--].>.", "+".repeat(200)),
        b"",
        vec![0, 100],
    ));
    cases.push(Case::new(
        "const_trip_small_trip_stays_a_loop",
        "++++[>+<--].>.",
        b"",
        vec![0, 2],
    ));
    cases.push(Case::new(
        "const_trip_zero_entry_loop_is_skipped",
        "[>+<--]+++++++++.",
        b"",
        vec![9],
    ));
    cases.push(Case::new(
        "const_trip_nested_control_re_established",
        format!("{}[->[-]++[>+<--]<].>.>.", "+".repeat(200)),
        b"",
        vec![0, 0, 200],
    ));

    // --- input -----------------------------------------------------------
    cases.push(Case::new("echo_one_byte", ",.", b"A", b"A".to_vec()));
    cases.push(Case::new("echo_two_bytes", ",.,.", b"AB", b"AB".to_vec()));
    cases.push(Case::new(
        "replace_cell_with_input",
        "+++++,.",
        b"Z",
        b"Z".to_vec(),
    ));
    cases.push(Case::new("output_then_input", "+.,.", b"Q", vec![1, b'Q']));

    // EOF is specified as 0, and remains 0 for every further read.
    cases.push(Case::new("eof_first_read", ",.", b"", vec![0]));
    cases.push(Case::new("eof_after_one_byte", ",.,.", b"A", vec![b'A', 0]));
    cases.push(Case::new(
        "eof_repeated_reads",
        ",.,.,.",
        b"",
        vec![0, 0, 0],
    ));

    // --- tape wrapping ---------------------------------------------------
    cases.push(Case::new(
        "left_from_zero_wraps_to_last_cell",
        "<+.",
        b"",
        vec![1],
    ));
    cases.push(Case::new("left_wrap_on_a_small_tape", "<+.", b"", vec![1]).tape(16));
    cases.push(
        Case::new(
            "twenty_lefts_and_rights_land_on_zero",
            format!("{}{}+.", "<".repeat(20), ">".repeat(20)),
            b"",
            vec![1],
        )
        .tape(16),
    );
    cases.push(Case::new(
        "write_and_read_separate_cells",
        ">>+++<<.>>.",
        b"",
        vec![0, 3],
    ));
    // `MulAdd` targets are wrapped offsets. Moving left from cell 0 lands on
    // 65,535, so a copy to the right must arrive at cell 0 through the alias.
    // The input keeps the optimizing levels from folding the whole program to a
    // constant, so the multiply-add path actually runs.
    cases.push(Case::new(
        "muladd_crosses_the_tape_wrap",
        "<,[>+<-]>.",
        b"A",
        b"A".to_vec(),
    ));
    cases.push(Case::new(
        "scaled_muladd_crosses_the_tape_wrap",
        "<,[->++<]>.",
        b"A",
        vec![130],
    ));

    // --- bulk output -----------------------------------------------------
    // `-` sets the cell to 255, then the loop writes 255..1 and stops at 0.
    cases.push(Case::new(
        "writes_all_nonzero_bytes",
        "-[.-]",
        b"",
        (1..=255u8).rev().collect::<Vec<u8>>(),
    ));

    cases
}

fn semantics_for(case: &Case) -> Semantics {
    Semantics {
        tape_cells: case.tape_cells.unwrap_or(65_536),
        ..Semantics::default()
    }
}

#[test]
fn compiled_programs_match_the_documented_semantics() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }

    let dir = Scratch::new("conformance");
    let levels = ["-O0", "-O1", "-O2"];
    let mut failures = Vec::new();

    for case in cases() {
        // The independent oracle must agree with the hand-computed bytes.
        let semantics = semantics_for(&case);
        match interp::run(&case.source, case.input, &semantics, 1_000_000) {
            Ok(Some(output)) if output == case.expected => {}
            Ok(Some(output)) => failures.push(format!(
                "{}: interpreter wrote {output:?}, expected {:?}",
                case.name, case.expected
            )),
            Ok(None) => failures.push(format!(
                "{}: interpreter exceeded its step budget",
                case.name
            )),
            Err(error) => failures.push(format!("{}: interpreter error: {error}", case.name)),
        }

        for level in levels {
            let mut flags = vec![level.to_owned()];
            if let Some(cells) = case.tape_cells {
                flags.push(format!("--tape-cells={cells}"));
            }
            let flag_refs: Vec<&str> = flags.iter().map(String::as_str).collect();
            let exe = compile_with(&dir, case.name, &case.source, &flag_refs);
            let (stdout, stderr, code) = run(&exe, case.input);

            if !stderr.is_empty() {
                failures.push(format!("{} {level}: stderr {stderr:?}", case.name));
            }
            if code != 0 {
                failures.push(format!("{} {level}: exit {code}", case.name));
            }
            if stdout != case.expected {
                failures.push(format!(
                    "{} {level}: wrote {stdout:?}, expected {:?}",
                    case.name, case.expected
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "conformance failures:\n{}",
        failures.join("\n")
    );
}
