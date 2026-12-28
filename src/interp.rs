//! Reference interpreter, used as a test oracle.
//!
//! It deliberately shares no code with the parser or optimizer: it walks the
//! source bytes directly and models the documented semantics, so a front-end
//! bug can not hide by being "consistent" with this model. It lives in the
//! library (rather than in `tests/`) so every test binary and future benchmark
//! can use the same oracle.
//!
//! This is *not* a fallback execution mode; the compiler never calls it.

use crate::config::Semantics;
use crate::ir::ParseError;

/// Steps the interpreter may take before deciding a program does not terminate
/// within a reasonable budget.
pub const DEFAULT_STEP_BUDGET: u64 = 200_000;

/// Execute `source` on the reference model.
///
/// * `Ok(Some(output))` - the program terminated and produced these bytes.
/// * `Ok(None)` - it was still running after `step_budget` steps.
/// * `Err(_)` - the brackets do not balance.
pub fn run(
    source: &str,
    input: &[u8],
    semantics: &Semantics,
    step_budget: u64,
) -> Result<Option<Vec<u8>>, ParseError> {
    let code = source.as_bytes();

    let mut jumps = vec![0usize; code.len()];
    let mut open = Vec::new();
    for (pc, &byte) in code.iter().enumerate() {
        match byte {
            b'[' => open.push(pc),
            b']' => match open.pop() {
                Some(start) => {
                    jumps[start] = pc;
                    jumps[pc] = start;
                }
                None => return Err(ParseError::UnmatchedClose(pc)),
            },
            _ => {}
        }
    }
    if let Some(&pos) = open.last() {
        return Err(ParseError::UnmatchedOpen(pos));
    }

    let cells = semantics.tape_cells as usize;
    let mask = semantics.tape_mask() as usize;
    let mut tape = vec![0u8; cells];
    let mut ptr = 0usize;
    let mut pc = 0usize;
    let mut next_input = 0usize;
    let mut output = Vec::new();

    let mut steps = 0u64;
    while pc < code.len() {
        // Only executed commands spend the budget. Comments and whitespace are
        // skipped for free, so a long header can not make a terminating program
        // look like it ran out of steps.
        if matches!(
            code[pc],
            b'+' | b'-' | b'>' | b'<' | b'.' | b',' | b'[' | b']'
        ) {
            if steps >= step_budget {
                return Ok(None);
            }
            steps += 1;
        }

        match code[pc] {
            b'+' => tape[ptr] = tape[ptr].wrapping_add(1),
            b'-' => tape[ptr] = tape[ptr].wrapping_sub(1),
            b'>' => ptr = (ptr + 1) & mask,
            b'<' => ptr = (ptr + cells - 1) & mask,
            b'.' => output.push(tape[ptr]),
            b',' => {
                tape[ptr] = input
                    .get(next_input)
                    .copied()
                    .unwrap_or(semantics.eof_value);
                next_input += 1;
            }
            b'[' if tape[ptr] == 0 => pc = jumps[pc],
            b']' if tape[ptr] != 0 => pc = jumps[pc],
            _ => {}
        }
        pc += 1;
    }

    Ok(Some(output))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_default(source: &str, input: &[u8]) -> Option<Vec<u8>> {
        run(source, input, &Semantics::default(), DEFAULT_STEP_BUDGET).unwrap()
    }

    #[test]
    fn models_wrapping_cells_and_the_circular_tape() {
        assert_eq!(run_default("-.", b""), Some(vec![255]));
        assert_eq!(run_default("<+.", b""), Some(vec![1]));
    }

    #[test]
    fn models_eof_as_zero() {
        assert_eq!(run_default(",.", b""), Some(vec![0]));
        assert_eq!(run_default(",.", b"Z"), Some(vec![b'Z']));
    }

    #[test]
    fn cat_loop_round_trips() {
        assert_eq!(run_default(",[.,]", b"hello"), Some(b"hello".to_vec()));
    }

    #[test]
    fn comments_do_not_spend_the_step_budget() {
        let source = format!("{} +.", "comment ".repeat(20_000));
        assert_eq!(
            run(&source, b"", &Semantics::default(), 10).unwrap(),
            Some(vec![1])
        );
    }

    #[test]
    fn reports_non_termination() {
        assert_eq!(
            run("+[]", b"", &Semantics::default(), 10_000).unwrap(),
            None
        );
    }

    #[test]
    fn reports_unbalanced_brackets() {
        assert_eq!(
            run("[", b"", &Semantics::default(), DEFAULT_STEP_BUDGET).unwrap_err(),
            ParseError::UnmatchedOpen(0)
        );
        assert_eq!(
            run("]", b"", &Semantics::default(), DEFAULT_STEP_BUDGET).unwrap_err(),
            ParseError::UnmatchedClose(0)
        );
    }
}
