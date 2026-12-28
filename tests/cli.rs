//! End-to-end tests: compile Brainfuck source and run the produced executable.
//!
//! These need `as` and `ld` on `PATH`, like the compiler itself; they are
//! skipped when binutils is missing.

mod common;

use brainfuck::ir::MAX_DEPTH;
use common::{COMPILER, Scratch, compile_in, compile_with, run, toolchain_available};
use std::process::{Command, Stdio};

/// Compile, run, and assert on the exact stdout bytes.
macro_rules! bf_test {
    ($name:ident, $code:expr, $input:expr, $expected:expr) => {
        #[test]
        fn $name() {
            if !toolchain_available() {
                eprintln!("skipping: `as`/`ld` not found");
                return;
            }
            let dir = Scratch::new(stringify!($name));
            let exe = compile_in(&dir, $code);
            let (stdout, stderr, code) = run(&exe, $input);
            assert_eq!(stderr, "", "unexpected stderr");
            assert_eq!(code, 0, "unexpected exit code");
            assert_eq!(stdout, $expected);
        }
    };
}

bf_test!(
    hello_world,
    "++++++++[>++++[>++>+++>+++>+<<<<-]>+>+>->>+[<]<-]>>.>---.+++++++..+++.>>.<-.<.+++.------.--------.>>+.>++.",
    b"",
    b"Hello World!\n"
);

bf_test!(single_cell_add, "+.", b"", &[1]);
bf_test!(cell_wraps_at_256, "-.", b"", &[255]);
bf_test!(empty_program, "", b"", b"");
bf_test!(
    comments_are_ignored,
    "just some words + + + . trailing comment",
    b"",
    &[3]
);

// `++++++++[>++++++++<-]>+.` = 8 * 8 + 1 = 65.
bf_test!(multiply_loop, "++++++++[>++++++++<-]>+.", b"", b"A");

// Nested multiply chains: 2 -> 4 -> 8 -> 16.
bf_test!(nested_multiply, "++[>++[>++[>++<-]<-]<-]>>>.", b"", &[16]);

// `[->+>++<<]` distributes one cell across its neighbours.
bf_test!(distribute_and_clear, "++++[->+>++<<]>.>.", b"", &[4, 8]);

// `[+]` counts up to zero, so it clears the cell.
bf_test!(clear_with_plus_loop, "+++++[+]+++++.", b"", &[5]);

// Odd step sizes run (256 - v) * 85 times, which the optimizer folds; this
// checks the folded arithmetic against the real loop.
bf_test!(odd_step_loop, "++++++++++[+++>+<]>.<.", b"", &[82, 0]);

// `,` yields 0 at EOF.
bf_test!(eof_yields_zero, ",+.", b"", &[1]);
bf_test!(reads_one_byte, ",.", b"Z", b"Z");
bf_test!(cat_loop, ",[.,]", b"hello, world\n", b"hello, world\n");
// A read after EOF stores 0 rather than blocking or failing.
bf_test!(read_after_eof_is_zero, ",.,.", b"Z", &[b'Z', 0]);

// The tape is circular, so moving left from cell 0 lands on the last cell.
bf_test!(tape_wraparound, "<+>+++++++++.", b"", &[9]);

// Print every byte from 65 up to the wrap point.
#[test]
fn counts_through_the_byte_range() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("byte_range");
    let exe = compile_in(&dir, "++++++++[>++++++++<-]>+[.+]");
    let (stdout, stderr, code) = run(&exe, b"");
    assert_eq!(stderr, "");
    assert_eq!(code, 0);
    let expected: Vec<u8> = (65u16..256).map(|value| value as u8).collect();
    assert_eq!(stdout, expected);
}

// Output larger than the internal buffers must survive the flush path.
#[test]
fn large_input_roundtrip() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("roundtrip");
    let exe = compile_in(&dir, ",[.,]");

    // Bytes 1..=255 only: a 0 byte would (correctly) end the cat loop.
    let input: Vec<u8> = (0..200_000u32).map(|i| (i % 255 + 1) as u8).collect();
    let (stdout, stderr, code) = run(&exe, &input);
    assert_eq!(stderr, "");
    assert_eq!(code, 0);
    assert_eq!(stdout.len(), input.len());
    assert_eq!(stdout, input);
}

// --- debug tracing -------------------------------------------------------

/// Absolute cell index printed at the start of a snapshot.
fn trace_index(line: &str) -> usize {
    line[..5].parse().expect("five-digit index")
}

/// The current cell: the pointer's cell is field `index % 8` of the eight
/// printed cells, each a five-column slot (space, value, space).
fn trace_field(line: &str, field: usize) -> u8 {
    let start = 8 + 5 * field;
    line[start..start + 5]
        .trim_matches([' ', '[', ']'])
        .parse()
        .expect("cell value")
}

// `-g` builds the tracer into the program itself; this checks the shape of what
// it prints, not just that it prints something.
#[test]
fn trace_reports_the_pointer_the_tape_and_the_code() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("trace_shape");
    // -O0 so every source command is its own trace point.
    let source = "++>+<";
    let exe = compile_with(&dir, "traced", source, &["-g", "-O0"]);
    let (stdout, stderr, code) = run(&exe, b"");

    assert_eq!(code, 0);
    assert_eq!(stdout, b"", "the trace must not touch stdout");

    let lines: Vec<&str> = stderr.lines().collect();
    // Five commands, one snapshot each, three lines per snapshot.
    assert_eq!(lines.len(), 15, "unexpected trace:\n{stderr}");

    let mut indices = Vec::new();
    let mut cells = Vec::new();
    let mut carets = Vec::new();

    for snapshot in lines.chunks(3) {
        let (values, code_line, caret_line) = (snapshot[0], snapshot[1], snapshot[2]);
        let index = trace_index(values);

        // Eight cells, five columns each, after an eight-column prefix.
        assert_eq!(values.len(), 48, "value line has drifted: {values:?}");
        assert_eq!(&values[5..8], " | ", "missing separator: {values:?}");

        // The current cell is boxed with no padding inside: `[1]`, `[12]`,
        // `[255]`, right-aligned so its digits still line up with the others.
        let field = index % 8;
        let slot = &values[8 + 5 * field..8 + 5 * field + 5];
        let cell = trace_field(values, field);
        assert!(
            slot.contains(&format!("[{cell}]")),
            "box at {index} should be [{cell}]: {values:?}"
        );
        assert_eq!(values.matches('[').count(), 1, "one box: {values:?}");
        assert_eq!(values.matches(']').count(), 1, "one box: {values:?}");

        // The code line is always the same width, with the caret in place.
        assert_eq!(&code_line[..8], "code  | ", "code prefix: {code_line:?}");
        assert_eq!(code_line.len(), 38, "code line width: {code_line:?}");
        assert_eq!(
            caret_line.find('^'),
            Some(20),
            "caret drifted: {caret_line:?}"
        );

        indices.push(index);
        cells.push(cell);
        carets.push(code_line.as_bytes()[20] as char);
    }

    assert_eq!(indices, [0, 0, 1, 1, 0], "pointer track");
    assert_eq!(cells, [1, 2, 0, 1, 2], "current-cell track");

    // At -O0 the code pointer lands on exactly the command being executed.
    let commands: Vec<char> = source.chars().collect();
    let expected: Vec<char> = [0, 1, 2, 3, 4].iter().map(|at| commands[*at]).collect();
    assert_eq!(carets, expected, "code pointer track");
}

#[test]
fn trace_limit_stops_tracing_without_stopping_the_program() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("trace_limit");
    let exe = compile_with(
        &dir,
        "limited",
        "+++[->+<]>.",
        &["-g", "-O0", "--trace-limit=5"],
    );
    let (stdout, stderr, code) = run(&exe, b"");

    assert_eq!(code, 0, "tracing must not change the exit code");
    assert_eq!(stdout, &[3], "tracing must not change the output");

    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        5 * 3 + 1,
        "expected five snapshots plus the notice:\n{stderr}"
    );
    assert_eq!(lines[lines.len() - 1], "[trace limit reached]");
}

#[test]
fn trace_limits_beyond_32_bits_assemble() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("huge_trace_limit");
    let exe = compile_with(&dir, "limited", "+.", &["-g", "--trace-limit=5000000000"]);
    let (stdout, _, code) = run(&exe, b"");
    assert_eq!(code, 0);
    assert_eq!(stdout, &[1]);
}

#[test]
fn tracing_does_not_change_program_output() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("trace_neutral");
    let plain = compile_with(&dir, "plain", HELLO, &[]);
    let traced = compile_with(&dir, "traced", HELLO, &["-g"]);

    let (plain_out, _, plain_code) = run(&plain, b"");
    let (traced_out, traced_err, traced_code) = run(&traced, b"");

    assert_eq!(plain_code, 0);
    assert_eq!(traced_code, 0);
    assert_eq!(traced_out, plain_out);
    assert!(traced_err.contains(" | "), "expected a trace on stderr");
}

// --- compiler driver behaviour -------------------------------------------

/// The `ops` count from the compiler's summary line.
fn reported_ops(dir: &Scratch, name: &str, code: &str, level: &str) -> usize {
    let exe = dir.join(name);
    let output = Command::new(COMPILER)
        .arg(code)
        .arg(&exe)
        .arg(level)
        .output()
        .expect("run the compiler");
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .split_whitespace()
        .nth(1)
        .expect("ops field")
        .parse()
        .expect("ops count")
}

const HELLO: &str = "++++++++[>++++[>++>+++>+++>+<<<<-]>+>+>->>+[<]<-]>>.>---.+++++++..+++.>>.<-.<.+++.------.--------.>>+.>++.";

// `-O0` disables the optimizer, so the program must survive with one operation
// per command; the summary is the only externally visible difference.
#[test]
fn o0_is_reported_as_more_operations() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("opt_report");
    let plain = reported_ops(&dir, "plain", HELLO, "-O0");
    let folded = reported_ops(&dir, "folded", HELLO, "-O1");
    assert!(
        plain > folded,
        "expected -O0 ({plain} ops) to keep more operations than -O1 ({folded} ops)"
    );
}

// The optimizer must not change what a program does. Compare both levels on
// the shapes the folding passes care about.
#[test]
fn optimization_levels_agree_on_output() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let programs = [
        HELLO,
        "++++[->+>++<<]>.>.",
        "++++++++++[+++>+<]>.<.",
        "++[>++[>++[>++<-]<-]<-]>>>.",
        "+[<->-].",
        "<+>+++++++++.<[-]>.",
        "+++++[-]+++++[+]+++.",
        ",[.,]",
    ];

    let dir = Scratch::new("opt_levels");
    for (index, program) in programs.iter().enumerate() {
        let folded = compile_with(&dir, &format!("o1_{index}"), program, &["-O1"]);
        let plain = compile_with(&dir, &format!("o0_{index}"), program, &["-O0"]);

        let (folded_out, _, folded_code) = run(&folded, b"hello");
        let (plain_out, _, plain_code) = run(&plain, b"hello");

        assert_eq!(folded_code, 0, "program {program:?}");
        assert_eq!(plain_code, 0, "program {program:?}");
        assert_eq!(folded_out, plain_out, "program {program:?}");
    }
}

#[test]
fn keeps_the_assembly_on_request() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("keep_asm");
    let exe = dir.join("prog");
    let output = Command::new(COMPILER)
        .args(["+.", exe.to_str().unwrap(), "-S"])
        .output()
        .expect("run the compiler");
    assert!(output.status.success());

    let asm = std::fs::read_to_string(dir.join("prog.s")).expect("assembly should be kept");
    assert!(asm.contains("_start:"));
    assert!(asm.contains("syscall"));
}

#[test]
fn muladd_alias_is_gated_by_target_count() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("muladd_tape_alias");
    // The input keeps `-O1` from folding the program, so the copy loop becomes
    // a real `MulAdd`. One target is below the alias threshold.
    let small = "<,[>+<-]>.";

    compile_with(&dir, "small", small, &["-O1", "-S"]);
    let asm = std::fs::read_to_string(dir.join("small.s")).expect("small assembly");
    assert!(asm.contains("movl\t%ebx, %edx"), "{asm}");
    assert!(asm.contains("addw\t$1, %dx"), "{asm}");
    assert!(!asm.contains(".Ltape_diag:"), "{asm}");

    // Enough targets repay the alias prelude. Build a loop whose body writes
    // to many consecutive cells and returns to the control cell.
    let mut body = String::from("-");
    for _ in 0..64 {
        body.push_str(">+");
    }
    for _ in 0..64 {
        body.push('<');
    }
    let large = format!(",[{}]>.", body);

    compile_with(&dir, "large", &large, &["-O1", "-S"]);
    let asm = std::fs::read_to_string(dir.join("large.s")).expect("large assembly");
    assert!(asm.contains("addb\t%cl, 1(%rbx,%rbp)"), "{asm}");
    assert!(!asm.contains("movl\t%ebx, %edx"), "{asm}");
    assert!(asm.contains(".Ltape_diag:"), "{asm}");

    // A narrow tape cannot use the four-way alias; it keeps the mask and the
    // per-target pointer copy even when the target count is high.
    compile_with(&dir, "narrow", &large, &["-O1", "--tape-cells=16", "-S"]);
    let narrow = std::fs::read_to_string(dir.join("narrow.s")).expect("narrow assembly");
    assert!(narrow.contains("leal\t1(%rbx), %edx"), "{narrow}");
    assert!(narrow.contains("andl\t$15, %edx"), "{narrow}");
    assert!(
        narrow.contains("addb\t%cl, (%rdx,%rbp)") || narrow.contains("addb\t%al, (%rdx,%rbp)"),
        "{narrow}"
    );
    assert!(!narrow.contains(".Ltape_diag:"), "{narrow}");
}

#[test]
fn accepts_a_source_file() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("source_file");
    let source = dir.join("prog.bf");
    std::fs::write(&source, "+++.").expect("write source");

    let exe = dir.join("prog");
    let output = Command::new(COMPILER)
        .arg(format!("@{}", source.display()))
        .arg(&exe)
        .output()
        .expect("run the compiler");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (stdout, _, _) = run(&exe, b"");
    assert_eq!(stdout, &[3]);
}

#[test]
fn accepts_non_utf8_source_file() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("non_utf8_file");
    let source = dir.join("src.bf");
    std::fs::write(&source, [0xFF, b'+', b'+', b'+', b'.', 0xFE]).expect("write source");

    let exe = dir.join("prog");
    let output = Command::new(COMPILER)
        .arg(format!("@{}", source.display()))
        .arg(&exe)
        .output()
        .expect("run the compiler");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (stdout, _, code) = run(&exe, b"");
    assert_eq!(code, 0);
    assert_eq!(stdout, &[3]);
}

#[test]
fn accepts_non_utf8_source_on_stdin() {
    use std::io::Write;

    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("non_utf8_stdin");
    let exe = dir.join("prog");

    let mut child = Command::new(COMPILER)
        .arg("-")
        .arg(&exe)
        .stdin(Stdio::piped())
        .spawn()
        .expect("run the compiler");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(&[0xFF, b'+', b'+', b'+', b'.', 0xFE])
        .expect("write source");
    assert!(child.wait().expect("wait").success());

    let (stdout, _, code) = run(&exe, b"");
    assert_eq!(code, 0);
    assert_eq!(stdout, &[3]);
}

// The committed OEIS example is exercised end to end so it cannot rot. It
// computes A134393 from its finite differences instead of printing literals.
#[test]
fn oeis_example_computes_the_sequence() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let source =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/a134393.bf"))
            .expect("read examples/a134393.bf");

    let dir = Scratch::new("oeis");
    let exe = compile_in(&dir, &source);
    let (stdout, stderr, code) = run(&exe, b"");

    assert_eq!(stderr, "");
    assert_eq!(code, 0);

    // Expected output straight from a(n) = n(n+1)(n^2 - 3n + 8) / 12. The
    // subtraction is written last so the unsigned intermediate never underflows
    // for n = 1 (debug builds check that; release builds would silently wrap).
    let mut expected = String::new();
    for n in 1..=100u64 {
        if n > 1 {
            expected.push_str(", ");
        }
        expected.push_str(&(n * (n + 1) * (n * n + 8 - 3 * n) / 12).to_string());
    }
    expected.push('\n');
    assert_eq!(stdout, expected.into_bytes());
}

#[test]
fn accepts_source_on_stdin() {
    use std::io::Write;

    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("stdin_source");
    let exe = dir.join("prog");

    let mut child = Command::new(COMPILER)
        .arg("-")
        .arg(&exe)
        .stdin(Stdio::piped())
        .spawn()
        .expect("run the compiler");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(b"++++.")
        .expect("write source");
    assert!(child.wait().expect("wait").success());

    let (stdout, _, _) = run(&exe, b"");
    assert_eq!(stdout, &[4]);
}

#[test]
fn reports_the_output_summary() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let dir = Scratch::new("summary");
    let exe = dir.join("prog");
    let output = Command::new(COMPILER)
        .arg("++++++++[>++++++++<-]>+.")
        .arg(&exe)
        .output()
        .expect("run the compiler");
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let fields: Vec<&str> = stdout.split_whitespace().collect();
    assert_eq!(fields.len(), 5, "unexpected summary: {stdout:?}");
    assert_eq!(fields[0], exe.to_str().unwrap());
    assert!(fields[1].parse::<usize>().is_ok(), "ops: {stdout:?}");
    assert_eq!(fields[2], "ops");
    assert!(fields[3].parse::<u64>().is_ok(), "size: {stdout:?}");
    assert_eq!(fields[4], "B");
}

#[test]
fn rejects_unbalanced_brackets() {
    let dir = Scratch::new("errors");
    let exe = dir.join("prog");

    let output = Command::new(COMPILER)
        .arg("+[->+<")
        .arg(&exe)
        .output()
        .expect("run the compiler");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unmatched '['"), "stderr was: {stderr}");
    assert!(!exe.exists(), "must not leave a binary behind");
}

#[test]
fn rejects_excessive_nesting_without_panicking() {
    let source = "[".repeat(MAX_DEPTH + 1) + &"]".repeat(MAX_DEPTH + 1);
    let dir = Scratch::new("too_deep");
    let exe = dir.join("prog");

    let output = Command::new(COMPILER)
        .arg(&source)
        .arg(&exe)
        .output()
        .expect("run the compiler");

    assert!(!output.status.success());
    assert_eq!(
        output.status.code(),
        Some(1),
        "a rejected program must exit cleanly, not abort"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("nesting"), "stderr was: {stderr}");
    assert!(!stderr.contains("overflow"), "stderr was: {stderr}");
    assert_eq!(
        stderr.lines().count(),
        1,
        "expected one diagnostic line, got: {stderr}"
    );
    assert!(!exe.exists(), "must not leave a binary behind");
}

#[test]
fn compiles_nesting_at_the_limit() {
    if !toolchain_available() {
        eprintln!("skipping: `as`/`ld` not found");
        return;
    }
    let source = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
    let dir = Scratch::new("max_depth");
    let exe = dir.join("prog");

    let output = Command::new(COMPILER)
        .arg(&source)
        .arg(&exe)
        .output()
        .expect("run the compiler");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(exe.is_file(), "no executable produced");
}

#[test]
fn complains_about_missing_arguments() {
    let output = Command::new(COMPILER)
        .arg("+.")
        .output()
        .expect("run the compiler");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("expected 2 arguments"), "stderr: {stderr}");
}

#[test]
fn prints_usage() {
    let output = Command::new(COMPILER)
        .arg("--help")
        .output()
        .expect("run the compiler");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("USAGE"));
}
