//! The instruction tracer emitted by `-g`.
//!
//! This is a small assembly runtime linked into the generated program, not a
//! debugger and not an interpreter: after every operation the program calls the
//! tracer itself and prints what its own tape, pointer and source position look
//! like. There is no snapshot before the program starts, so straight-line code
//! produces exactly one snapshot per command, and a loop adds one more per test
//! of its condition.
//!
//! Each snapshot is three lines on stderr:
//!
//! ```text
//! 00005 |    0    0    0   [3]   1    0    0    0
//! code  | >++++[>++>+++>+++>+<<<<-]>+>
//!                         ^
//! ```
//!
//! * `00005 |` is the pointer's absolute cell index, zero padded to five digits
//!   so the columns never shift;
//! * the fields are the *page* of the tape that contains the pointer: eight
//!   cells by default, or whatever `--trace-window` asks for. Cells are
//!   right-aligned in three columns, so `255` still lines up with `0`;
//! * because the window is anchored to a page rather than to the pointer, the
//!   bracketed cell moves as the pointer moves, and only flips to the next page
//!   when the pointer leaves the current one;
//! * `code  |` shows a 30-character window of the source with `^` under the
//!   command that produced this snapshot. The window start is clamped only by
//!   padding, so the caret is always in the same column.

use crate::config::Config;

// Cells are printed in five-column slots (a space, three digits, a space), so
// the row never changes width and `255` lines up with `0`.

/// Blank cells emitted before the source so the window never reads below the
/// start of the buffer, and after it so it never reads past the end.
const PAD_LEFT: usize = 16;
const PAD_RIGHT: usize = 20;

/// Characters of source shown, and the caret's index within that window.
const CODE_WINDOW: usize = 30;
const CODE_CARET: usize = 12;

/// Buffers and tables used by the tracer.
///
/// `trace_src` is the source itself, one byte per source byte, with
/// non-printable bytes turned into spaces so the code line keeps its width.
pub(super) fn storage(source: &str) -> String {
    let mut text = String::from(
        "\
\t.bss
\t.balign\t8
trace_steps:
\t.zero\t8
trace_notice:
\t.zero\t1
trace_buf:
\t.zero\t1024

\t.section .rodata
trace_capped_msg:
\t.ascii\t\"[trace limit reached]\\n\"
trace_code_prefix:
\t.ascii\t\"code  | \"
trace_src:
",
    );

    // Emitted as bytes rather than an `ascii` string: no escaping rules, so the
    // padding and the caret offsets stay exactly one byte per source byte.
    let mut bytes: Vec<u8> = Vec::with_capacity(source.len() + PAD_LEFT + PAD_RIGHT);
    bytes.resize(PAD_LEFT, b' ');
    bytes.extend(source.bytes().map(|byte| match byte {
        0x20..=0x7e => byte,
        _ => b' ',
    }));
    bytes.resize(bytes.len() + PAD_RIGHT, b' ');

    for chunk in bytes.chunks(32) {
        text.push_str("\t.byte\t");
        for (index, byte) in chunk.iter().enumerate() {
            if index > 0 {
                text.push(',');
            }
            text.push_str(&byte.to_string());
        }
        text.push('\n');
    }

    text
}

/// Render the tracer routines for one configuration.
pub(super) fn routines(cfg: &Config) -> String {
    let trace = cfg.trace.expect("routines are only emitted while tracing");
    let window = trace.window as usize;
    let limit = trace.limit;

    // The page trick needs the tape to be a whole number of pages long.
    debug_assert!(
        window.is_power_of_two(),
        "trace window must be a power of two"
    );
    debug_assert!(
        (cfg.semantics.tape_cells as usize).is_multiple_of(window),
        "tape size must be a multiple of the trace window"
    );

    // One block per visible cell. A normal cell is a space, the value, a space;
    // the current cell is a boxed slot (`[1]`, `[12]`, `[255]`) padded on the
    // left so its digits line up with every other cell in the row.
    let page_mask = window - 1;
    let mut fields = String::new();
    for index in 0..window {
        fields.push_str(&format!(
            "\
\tmovl\t%ebx, %eax\t\t# is this the current cell?
\tandl\t${page_mask}, %eax
\tcmpl\t${index}, %eax
\tje\t.Lboxed_{index}
\tmovb\t$32, (%rdi)
\tincq\t%rdi
\tmovzbl\t{index}(%r11), %eax
\tcall\ttrace_cell
\tmovb\t$32, (%rdi)
\tincq\t%rdi
\tjmp\t.Lfield_{index}
.Lboxed_{index}:
\tmovzbl\t{index}(%r11), %eax
\tcall\ttrace_boxed_cell
.Lfield_{index}:
"
        ));
    }

    format!(
        "\n# --- instruction tracing (-g) -------------------------------------------
# Print the pointer's page of the tape, then the running command.
# The current cell is boxed as [  1]; the code line is marked with '^'.
# Clobbers every register except rbx, r10, r12, r13, r14 and r15; all of
# those are dead at an operation boundary, so callers save nothing.
trace:
\tmovq\ttrace_steps(%rip), %rax
\tmovq\t${limit}, %rcx\t\t# 64-bit immediate: cmpq only takes imm32
\tcmpq\t%rcx, %rax
\tjae\ttrace_capped
\tincq\ttrace_steps(%rip)

\tcall\tflush_out\t\t# keep program output in order
\tleaq\ttrace_buf(%rip), %rdi

\tmovl\t%ebx, %eax\t\t# cell index, five digits
\txorl\t%edx, %edx
\tmovl\t$10000, %ecx
\tdivl\t%ecx
\taddb\t$48, %al
\tmovb\t%al, (%rdi)
\tincq\t%rdi
\tmovl\t%edx, %eax
\txorl\t%edx, %edx
\tmovl\t$1000, %ecx
\tdivl\t%ecx
\taddb\t$48, %al
\tmovb\t%al, (%rdi)
\tincq\t%rdi
\tmovl\t%edx, %eax
\txorl\t%edx, %edx
\tmovl\t$100, %ecx
\tdivl\t%ecx
\taddb\t$48, %al
\tmovb\t%al, (%rdi)
\tincq\t%rdi
\tmovl\t%edx, %eax
\txorl\t%edx, %edx
\tmovl\t$10, %ecx
\tdivl\t%ecx
\taddb\t$48, %al
\tmovb\t%al, (%rdi)
\tincq\t%rdi
\taddb\t$48, %dl
\tmovb\t%dl, (%rdi)
\tincq\t%rdi
\tmovb\t$32, (%rdi)\t\t# space, pipe, space
\tincq\t%rdi
\tmovb\t$124, (%rdi)
\tincq\t%rdi
\tmovb\t$32, (%rdi)
\tincq\t%rdi

\tmovl\t%ebx, %eax\t\t# base of the pointer's page
\tandl\t$-{window}, %eax
\tleaq\ttape(%rax), %r11
{fields}
\tmovb\t$10, (%rdi)
\tincq\t%rdi

\tleaq\ttrace_code_prefix(%rip), %rsi
\tmovl\t$8, %ecx
\trep movsb

\tleaq\ttrace_src(%rip), %rsi\t# source window around this command
\tmovl\t%r12d, %eax
\tleaq\t{start}(%rsi,%rax), %rsi
\tmovl\t${code_window}, %ecx
\trep movsb
\tmovb\t$10, (%rdi)
\tincq\t%rdi

\tmovl\t${caret}, %ecx\t\t# caret under the command
\tmovb\t$32, %al
\trep stosb
\tmovb\t$94, (%rdi)\t\t# '^'
\tincq\t%rdi
\tmovb\t$10, (%rdi)
\tincq\t%rdi

\tleaq\ttrace_buf(%rip), %rsi
\tmovq\t%rdi, %rdx
\tsubq\t%rsi, %rdx
\tmovl\t$1, %eax\t\t# write
\tmovl\t$2, %edi\t\t# stderr
\tsyscall
\tret

trace_capped:
\tcmpb\t$0, trace_notice(%rip)
\tjne\ttrace_ret
\tmovb\t$1, trace_notice(%rip)
\tmovl\t$1, %eax\t\t# write
\tmovl\t$2, %edi\t\t# stderr
\tleaq\ttrace_capped_msg(%rip), %rsi
\tmovl\t$22, %edx
\tsyscall
trace_ret:
\tret

# Format the byte in %al as three right-aligned decimal digits at (%rdi).
trace_cell:
\tmovzbl\t%al, %eax
\txorl\t%edx, %edx
\tmovl\t$100, %ecx
\tdivl\t%ecx\t\t\t# eax = hundreds, edx = rest
\tmovl\t%eax, %r8d
\taddb\t$48, %al
\ttestl\t%r8d, %r8d
\tjnz\t.Lcell_hundreds
\tmovb\t$32, %al
.Lcell_hundreds:
\tmovb\t%al, (%rdi)
\tincq\t%rdi
\tmovl\t%edx, %eax
\txorl\t%edx, %edx
\tmovl\t$10, %ecx
\tdivl\t%ecx\t\t\t# eax = tens, edx = ones
\tmovl\t%eax, %r9d
\taddb\t$48, %al
\ttestl\t%r8d, %r8d
\tjnz\t.Lcell_tens
\ttestl\t%r9d, %r9d
\tjnz\t.Lcell_tens
\tmovb\t$32, %al
.Lcell_tens:
\tmovb\t%al, (%rdi)
\tincq\t%rdi
\taddb\t$48, %dl
\tmovb\t%dl, (%rdi)
\tincq\t%rdi
\tret

# Format the byte in %al as a boxed five-column slot: [value], padded on the
# left so the digits sit in the same columns as every unboxed cell.
trace_boxed_cell:
\tmovzbl\t%al, %r8d
\tcmpl\t$100, %r8d
\tjae\t.Lbox_three
\tcmpl\t$10, %r8d
\tjae\t.Lbox_two
\tmovl\t$2, %ecx		# one digit: two blanks, then [d]
\tjmp\t.Lbox_pad
.Lbox_two:
\tmovl\t$1, %ecx
\tjmp\t.Lbox_pad
.Lbox_three:
\txorl\t%ecx, %ecx
.Lbox_pad:
\tmovb\t$32, %al
\trep stosb
\tmovb\t$91, (%rdi)		# '['
\tincq\t%rdi
\tmovl\t%r8d, %eax
\tcall\ttrace_digits
\tmovb\t$93, (%rdi)		# ']'
\tincq\t%rdi
\tret

# Write the byte in %al in decimal, with no leading padding.
trace_digits:
\txorl\t%edx, %edx
\tmovl\t$100, %ecx
\tdivl\t%ecx
\tmovl\t%eax, %r8d
\tmovl\t%edx, %r9d
\ttestl\t%r8d, %r8d
\tjz\t.Ldigits_after_hundreds
\taddb\t$48, %al
\tmovb\t%al, (%rdi)
\tincq\t%rdi
.Ldigits_after_hundreds:
\tmovl\t%r9d, %eax
\txorl\t%edx, %edx
\tmovl\t$10, %ecx
\tdivl\t%ecx
\ttestl\t%r8d, %r8d
\tjnz\t.Ldigits_tens
\ttestl\t%eax, %eax
\tjz\t.Ldigits_ones
.Ldigits_tens:
\taddb\t$48, %al
\tmovb\t%al, (%rdi)
\tincq\t%rdi
.Ldigits_ones:
\taddb\t$48, %dl
\tmovb\t%dl, (%rdi)
\tincq\t%rdi
\tret
",
        window = window,
        start = PAD_LEFT - CODE_CARET,
        code_window = CODE_WINDOW,
        caret = 8 + CODE_CARET,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Semantics, Trace};

    fn trace_cfg(tape_cells: u32) -> Config {
        Config {
            semantics: Semantics {
                tape_cells,
                ..Semantics::default()
            },
            trace: Some(Trace::default()),
            ..Config::default()
        }
    }

    /// The embedded source bytes, in order.
    fn source_bytes(storage: &str) -> Vec<u8> {
        storage
            .lines()
            .filter(|line| line.starts_with("\t.byte\t"))
            .flat_map(|line| line.trim_start_matches("\t.byte\t").split(','))
            .map(|value| value.parse::<u8>().expect("byte literal"))
            .collect()
    }

    #[test]
    fn the_current_cell_is_boxed_without_padding() {
        // The branch and the brackets are computed at run time, not baked in.
        let cfg = trace_cfg(64);
        let asm = routines(&cfg);
        assert!(asm.contains("andl\t$-8, %eax"));
        assert!(asm.contains("andl\t$7, %eax"));
        assert!(asm.contains("cmpl\t$3, %eax"));
        assert!(asm.contains("call\ttrace_boxed_cell"));
        // Brackets hug the digits: [1], [12], [255] — no inner padding.
        assert!(asm.contains("movb\t$91, (%rdi)"));
        assert!(asm.contains("movb\t$93, (%rdi)"));
        // The code line keeps its caret.
        assert!(asm.contains("movb\t$94, (%rdi)"));
        // Load the limit instead of using it as a cmp immediate, which would
        // reject values that do not fit in a sign-extended 32-bit field.
        assert!(asm.contains("movq\t$10000, %rcx"));
        assert!(asm.contains("cmpq\t%rcx, %rax"));
        assert_eq!(
            asm.matches("call\ttrace_cell").count(),
            cfg.trace.unwrap().window as usize
        );
        assert_eq!(
            asm.matches("call\ttrace_boxed_cell").count(),
            cfg.trace.unwrap().window as usize
        );
    }

    #[test]
    fn the_window_width_comes_from_the_configuration() {
        for window in [4u32, 16, 32, 64] {
            let mut cfg = trace_cfg(128);
            cfg.trace.as_mut().unwrap().window = window;
            let asm = routines(&cfg);

            assert_eq!(
                asm.matches("call\ttrace_cell").count(),
                window as usize,
                "window {window}"
            );
            assert_eq!(
                asm.matches("call\ttrace_boxed_cell").count(),
                window as usize,
                "boxed cell for window {window}"
            );
            assert!(
                asm.contains(&format!("andl\t$-{window}, %eax")),
                "page mask for window {window}"
            );
            assert!(
                asm.contains(&format!("andl\t${}, %eax", window - 1)),
                "cell index mask for window {window}"
            );
        }
    }

    #[test]
    fn limits_beyond_32_bits_reach_the_tracer() {
        let mut cfg = trace_cfg(64);
        cfg.trace.as_mut().unwrap().limit = 5_000_000_000;
        let asm = routines(&cfg);
        assert!(asm.contains("movq\t$5000000000, %rcx"));
        assert!(asm.contains("cmpq\t%rcx, %rax"));
        assert!(!asm.contains("cmpq\t$5000000000"));
    }

    #[test]
    fn the_code_window_never_reads_out_of_bounds() {
        // The caret must sit under the command: PAD_LEFT before it inside the
        // buffer, and the window must still fit for the last command.
        assert_eq!(PAD_LEFT - CODE_CARET, 4);
        assert_eq!(8 + CODE_CARET, 20);

        let source = "x".repeat(50);
        let bytes = source_bytes(&storage(&source));
        assert_eq!(bytes.len(), PAD_LEFT + 50 + PAD_RIGHT);

        // First command: the window starts inside the left padding.
        let first = PAD_LEFT - CODE_CARET;
        assert_eq!(bytes[first + CODE_CARET], b'x');

        // Last command: the window must still fit in the padded buffer.
        let last = PAD_LEFT + (source.len() - 1) - CODE_CARET;
        assert_eq!(bytes[last + CODE_CARET], b'x');
        assert!(
            last + CODE_WINDOW <= bytes.len(),
            "the code window runs past the buffer"
        );
    }

    #[test]
    fn non_printable_source_bytes_become_spaces_without_shifting() {
        let storage = storage("+\n\t\u{00e9}");
        let bytes = source_bytes(&storage);

        assert_eq!(bytes.len(), PAD_LEFT + 5 + PAD_RIGHT);
        assert_eq!(&bytes[PAD_LEFT..PAD_LEFT + 5], b"+    ");
    }
}
