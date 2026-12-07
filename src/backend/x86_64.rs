//! x86-64 code generation for the IR.
//!
//! The emitted program is freestanding: it talks to the kernel directly through
//! `syscall` and only needs to be assembled and linked, no libc involved.
//!
//! Register usage inside the generated code:
//!
//! | register | holds                                              |
//! |----------|----------------------------------------------------|
//! | `rbx`    | offset of the current cell inside the tape         |
//! | `r9`     | tape address, unless tracing is on                 |
//! | `r13`    | next free byte of the output buffer (output only)  |
//! | `r10`    | one past the end of the output buffer (output only)|
//! | `r14`    | next unread byte of the input buffer (input only)  |
//! | `r15`    | one past the end of buffered input (input only)    |
//!
//! `rax`, `rcx`, `rdx`, `rdi`, `rsi`, `r8`-`r12` are scratch. `r12` carries the
//! source offset into the `-g` tracer, which also clobbers `r9`; traced builds
//! therefore address cells as `tape(%rbx)` and leave `r9` free for the tracer.
//!
//! On a full 65,536-cell tape without tracing, and only when the program has
//! enough `MulAdd` targets to repay the setup, `r9` points at the *second* of
//! four aliased copies of the tape (see [`ALIAS_PRELUDE`]). That makes every
//! wrapped `u16` offset a plain store/load displacement, so `MulAdd` needs no
//! per-target pointer arithmetic. Narrow tapes, traced builds and programs
//! below [`MUL_ADD_ALIAS_THRESHOLD`] keep the single `.bss` tape and the old
//! absolute addressing. If the alias can not be set up at run time, the
//! generated program prints a diagnostic and exits, because its displaced
//! stores are only safe on the aliased tape.

use crate::backend::{Backend, Emitted, Module, Tool, Toolchain};
use crate::config::Config;
use crate::ir::{Kind, Op};

use super::trace;

/// Freestanding x86-64 Linux, assembled by `as` and linked by `ld`.
pub struct X86_64;

impl Backend for X86_64 {
    fn name(&self) -> &'static str {
        "x86-64"
    }

    fn toolchain(&self) -> Toolchain {
        Toolchain {
            assemble: Tool {
                program: "as",
                // `-mx86-used-note=no` keeps `as` from adding a
                // `.note.gnu.property` section, which costs 248 bytes in every
                // output and is never read.
                flags: &["--64", "-mx86-used-note=no"],
            },
            link: Tool {
                program: "ld",
                // `-s` drops the symbol and string tables; `--nmagic` stops the
                // linker from page-aligning segments, which otherwise insert
                // ~8 KiB of zero padding after the headers and after the code.
                // Neither changes a single instruction, so the binary is ~10x
                // smaller for free. The tradeoff is that text and data share
                // one RWX segment.
                flags: &["-s", "--nmagic"],
            },
        }
    }

    fn emit(&self, module: &Module<'_>, cfg: &Config) -> Emitted {
        Emitted::Assembly(generate(module, cfg))
    }
}

/// Whether the optimized program writes output or reads input anywhere.
///
/// Walking the tree once keeps programs that never touch I/O from paying for
/// the helpers, the buffer storage and the four register setups.
fn io_usage(ops: &[Op]) -> (bool, bool) {
    let mut uses_out = false;
    let mut uses_in = false;
    for op in ops {
        match &op.kind {
            Kind::Out | Kind::OutConst(_) => uses_out = true,
            Kind::In => uses_in = true,
            Kind::Loop(body) => {
                let (out, input) = io_usage(body);
                uses_out |= out;
                uses_in |= input;
            }
            Kind::Scan { .. } => {}
            _ => {}
        }
    }
    (uses_out, uses_in)
}

/// Runtime setup for the aliased full-size tape, emitted before any tape use.
///
/// Four `MAP_SHARED` mappings of one 65,536-byte memfd are placed back to back
/// and `r9` points at the second one. A signed 16-bit displacement in
/// `-32768..32767` added to a pointer in `0..65535` therefore always lands
/// inside the four copies, at the byte the wrapped logical cell would have.
/// `r8` holds the fd and `r12` the reserved base; tracing is off on this path,
/// so both are free.
///
/// This prelude is only emitted when [`mul_add_targets`] says the displaced
/// stores will repay it. Any failure (memfd_create, ftruncate, mmap,
/// MAP_FIXED) closes the fd and falls into the diagnostic below: the displaced
/// store is only valid on the aliased tape, so a `MulAdd` program must not
/// continue on the single `.bss` tape. Programs below the threshold keep the
/// old path and never run this setup at all.
const ALIAS_PRELUDE: &str = "\
	# Four aliased copies of the tape, so a wrapped offset is a displacement.
	movl	$319, %eax		# memfd_create
	leaq	.Ltape_name(%rip), %rdi
	xorl	%esi, %esi
	syscall
	testq	%rax, %rax
	js	.Ltape_setup_fallback
	movq	%rax, %r8		# fd
	movl	$77, %eax		# ftruncate(fd, 65536)
	movq	%r8, %rdi
	movl	$65536, %esi
	syscall
	testq	%rax, %rax
	js	.Ltape_setup_close
	movl	$9, %eax		# reserve 4 * 65536 bytes
	xorl	%edi, %edi
	movl	$262144, %esi
	xorl	%edx, %edx		# PROT_NONE
	movl	$0x22, %r10d		# MAP_PRIVATE|MAP_ANONYMOUS
	xorl	%r9d, %r9d
	# MAP_ANONYMOUS ignores the fd on Linux, so the memfd stays in r8.
	syscall
	testq	%rax, %rax
	js	.Ltape_setup_close
	movq	%rax, %r12		# reserved base
	movq	%r12, %rdi		# next copy address
.Ltape_setup_map:
	movl	$9, %eax		# mmap one copy
	movl	$65536, %esi
	movl	$3, %edx		# PROT_READ|PROT_WRITE
	movl	$0x11, %r10d		# MAP_SHARED|MAP_FIXED
	xorl	%r9d, %r9d
	syscall
	testq	%rax, %rax
	js	.Ltape_setup_close
	addq	$65536, %rdi
	incl	%ebx
	cmpl	$4, %ebx
	jne	.Ltape_setup_map
	movq	%r12, %r9
	addq	$65536, %r9		# cell 0 of the middle copy
	xorl	%ebx, %ebx
	movl	$3, %eax		# close; the mappings survive
	movq	%r8, %rdi
	syscall
	jmp	.Ltape_setup_done
.Ltape_setup_close:
	movl	$3, %eax
	movq	%r8, %rdi
	syscall
.Ltape_setup_fallback:
";

/// Alias setup failed. The displaced stores are only safe on the aliased tape,
/// so write a diagnostic and exit rather than corrupt a wrapped cell.
///
/// A correct `.bss` fallback would need a per-`MulAdd` runtime branch selecting
/// the old pointer arithmetic, which costs more than the alias saves.
fn alias_fallback_exit(diag_len: usize) -> String {
    format!(
        "\
	movl	$1, %eax		# write the diagnostic
	movl	$2, %edi		# stderr
	leaq	.Ltape_diag(%rip), %rsi
	movl	${diag_len}, %edx
	syscall
	movl	$60, %eax		# exit(1)
	movl	$1, %edi
	syscall
.Ltape_setup_done:
"
    )
}

/// The diagnostic written when the alias can not be set up.
const ALIAS_DIAG: &str = "brainfuck: no aliased tape for MulAdd\n";

/// Minimum number of `MulAdd` target stores before the four-way tape alias
/// pays for its prelude.
///
/// The alias adds roughly 180 bytes of setup and a handful of startup
/// syscalls; each displaced store saves about four bytes. Measured target
/// counts at `-O1` in the combined tree are: `long` 1, `sierpinski` 10,
/// `dbfi` 10, `factor` 53, `mandelbrot` 278 and `awib-0.4` 1176. A cutoff of
/// 40 leaves the small programs on the old `.bss` path, keeps the borderline
/// `factor` (whose ~5% speed win is worth keeping) on the alias, and matches
/// where the prelude starts to repay itself.
const MUL_ADD_ALIAS_THRESHOLD: usize = 40;

/// Maximum number of `Scan` sites that still get the inlined SSE/block fast
/// paths.
///
/// One inlined scan is several times the code of the rotated scalar loop, which
/// is a good trade for the scans a program actually runs hot but a losing one
/// when the same expansion is repeated at a hundred sites. `dbfi` has 11 scan
/// sites and keeps the fast paths; `awib-0.4` has 124 and is better off with
/// the scalar scan at every site.
const SCAN_INLINE_SITE_LIMIT: usize = 64;

/// IR op count above which scans are not inlined regardless of site count.
///
/// Large programs are usually large because they are big interpreters or
/// generated code; their scans are spread over a lot of code, so the per-site
/// code growth matters more than the per-iteration speed of any one scan.
const LARGE_PROGRAM_OPS: usize = 4096;

/// Total number of `Scan` sites, nested loops included.
fn scan_sites(ops: &[Op]) -> usize {
    ops.iter()
        .map(|op| match &op.kind {
            Kind::Scan { .. } => 1,
            Kind::Loop(body) => scan_sites(body),
            _ => 0,
        })
        .sum()
}

/// Total number of `MulAdd` target stores in the program, nested loops
/// included.
///
/// This is the size of the work the aliased displacement can remove, and it is
/// known before any code is emitted, so the alias can be selected per program
/// without a flag.
fn mul_add_targets(ops: &[Op]) -> usize {
    ops.iter()
        .map(|op| match &op.kind {
            Kind::MulAdd(moves) => moves.len(),
            Kind::Loop(body) => mul_add_targets(body),
            _ => 0,
        })
        .sum()
}

/// Register setup, trimmed to the paths the program actually uses.
fn prelude(uses_out: bool, uses_in: bool, tape_base: bool, tape_alias: bool) -> String {
    let mut text = String::from(
        "\
# Generated by BrainFuck. x86-64 Linux, freestanding (no libc).
	.text
	.globl	_start
_start:
	xorl	%ebx, %ebx		# tape offset of the current cell
",
    );
    if tape_alias {
        text.push_str(ALIAS_PRELUDE);
        text.push_str(&alias_fallback_exit(ALIAS_DIAG.len()));
    } else if tape_base {
        // `r9` is scratch and survives syscalls, so untraced builds can keep
        // the link-time tape address there and use a 3-byte cell access.
        text.push_str("\tleaq\ttape(%rip), %r9\t\t# tape base\n");
    }
    if uses_out {
        text.push_str("\tleaq\tout_buf(%rip), %r13\t\t# next free output byte\n");
        text.push_str("\tleaq\tout_buf_end(%rip), %r10\n");
    }
    if uses_in {
        text.push_str("\tleaq\tin_buf(%rip), %r14\t\t# next unread input byte\n");
        text.push_str("\tleaq\tin_buf(%rip), %r15\t\t# nothing buffered yet\n");
    }
    text
}

/// Render the whole program as gas (AT&T syntax) assembly.
pub fn generate(module: &Module<'_>, cfg: &Config) -> String {
    // A program that is only constant output needs neither a tape nor any of
    // the buffered I/O machinery, and an empty program is just `exit(0)`. Both
    // come out of whole-program folding; keep their binaries minimal.
    if cfg.trace.is_none()
        && module
            .ops
            .iter()
            .all(|op| matches!(op.kind, Kind::OutConst(_)))
    {
        return generate_constant(module.ops);
    }

    let (mut uses_out, uses_in) = io_usage(module.ops);
    // The tracer flushes before every snapshot and owns the output buffer.
    if cfg.trace.is_some() {
        uses_out = true;
    }
    let tape_base = cfg.trace.is_none();
    // A full tape can be mapped four times so wrapped offsets become plain
    // displacements, but the setup has to be repaid by enough `MulAdd` stores.
    // The tracer clobbers `r9` and needs the absolute symbol, so only untraced
    // full-tape builds are candidates.
    let mul_add_targets = mul_add_targets(module.ops);
    let tape_alias = tape_base
        && cfg.semantics.tape_mask() == 0xFFFF
        && mul_add_targets >= MUL_ADD_ALIAS_THRESHOLD;

    // The SSE/block scan expansions are fast but large, and the cost is paid
    // once per `Scan` site. Past either gate the scalar scan keeps the binary
    // small without changing semantics. The same "small program" decision also
    // controls the short ±1 pointer encoding: in a large program the one-byte
    // shortening shifts hot loops across fetch boundaries and costs more in
    // speed than it saves in size.
    let scan_inline = scan_sites(module.ops) <= SCAN_INLINE_SITE_LIMIT
        && crate::ir::count(module.ops) <= LARGE_PROGRAM_OPS;

    let mut emitter = Generator {
        asm: prelude(uses_out, uses_in, tape_base, tape_alias),
        next_label: 0,
        uses_out,
        uses_in,
        tape_base,
        tape_alias,
        scan_inline,
        compact_moves: scan_inline,
        consts: Vec::new(),
    };
    emitter.emit_ops(module.ops, cfg, 0);
    emitter
        .asm
        .push_str(&epilogue(cfg.semantics.io_buffer_bytes, uses_out, uses_in));
    if cfg.trace.is_some() {
        emitter.asm.push_str(&trace::routines(cfg));
    }
    emitter.emit_storage(module, cfg);
    emitter.asm
}

/// Exit sequence plus only the buffered I/O helpers the program calls.
fn epilogue(io_buffer: usize, uses_out: bool, uses_in: bool) -> String {
    let mut text = String::new();
    if uses_out {
        text.push_str("\tcall\tflush_out\n");
    }
    text.push_str(
        "\
	movl	$60, %eax		# exit(0)
	xorl	%edi, %edi
	syscall
",
    );

    if uses_out {
        text.push_str(
            "
# Write out_buf[0..r13] to stdout, then reset the buffer.
flush_out:
	leaq	out_buf(%rip), %rsi
	movq	%r13, %rdx
	subq	%rsi, %rdx
	jz	.Lflush_done
.Lflush_write:
	movl	$1, %eax		# write
	movl	$1, %edi		# stdout
	syscall
	cmpl	$-4, %eax		# interrupted: retry the same range
	je	.Lflush_write
	testq	%rax, %rax
	jle	.Lflush_done		# error or EOF: drop the rest
	addq	%rax, %rsi
	subq	%rax, %rdx
	jg	.Lflush_write
.Lflush_done:
	leaq	out_buf(%rip), %r13
	ret
",
        );
    }

    if uses_in {
        text.push_str(&format!(
            "
# Refill the input buffer from stdin. Clobbers rax, rdi, rsi, rdx.
refill_in:
.Lrefill_read:
	xorl	%eax, %eax		# read
	xorl	%edi, %edi		# stdin
	leaq	in_buf(%rip), %rsi
	movl	${io_buffer}, %edx
	syscall
	cmpl	$-4, %eax		# interrupted: retry the read
	je	.Lrefill_read
	testq	%rax, %rax
	jle	.Lrefill_eof
	leaq	in_buf(%rip), %r14
	leaq	(%r14,%rax), %r15
	ret
.Lrefill_eof:
	leaq	in_buf(%rip), %r14
	movq	%r14, %r15
	xorl	%eax, %eax
	ret
"
        ));
    }

    text
}

/// Emit a program consisting solely of constant writes plus `exit(0)`.
///
/// Such a program (the result of whole-program folding) needs no tape, no input
/// helper and no output buffer: each blob is written straight from `.rodata`
/// with a loop that retries `EINTR` and advances on short writes. An empty
/// program is reduced to `_start` and `exit(0)`.
fn generate_constant(ops: &[Op]) -> String {
    let mut asm = String::from(
        "# Generated by BrainFuck. x86-64 Linux, freestanding (no libc).\n\
         \t.text\n\
         \t.globl\t_start\n\
         _start:\n",
    );

    let blobs: Vec<&[u8]> = ops
        .iter()
        .filter_map(|op| match &op.kind {
            Kind::OutConst(bytes) if !bytes.is_empty() => Some(bytes.as_slice()),
            _ => None,
        })
        .collect();

    for (blob, bytes) in blobs.iter().enumerate() {
        asm.push_str(&format!(
            "\tleaq\t.Lconst_{blob}(%rip), %rsi\n\tmovq\t${}, %rdx\n",
            bytes.len()
        ));
        asm.push_str(&format!(".Lwrite_{blob}:\n"));
        asm.push_str("\tmovl\t$1, %eax\t\t# write\n");
        asm.push_str("\tmovl\t$1, %edi\t\t# stdout\n");
        asm.push_str("\tsyscall\n");
        asm.push_str("\tcmpl\t$-4, %eax\t\t# interrupted: retry the same range\n");
        asm.push_str(&format!("\tje\t.Lwrite_{blob}\n"));
        asm.push_str("\ttestq\t%rax, %rax\n");
        asm.push_str(&format!("\tjle\t.Lwrite_done_{blob}\n"));
        asm.push_str("\taddq\t%rax, %rsi\n");
        asm.push_str("\tsubq\t%rax, %rdx\n");
        asm.push_str(&format!("\tjg\t.Lwrite_{blob}\n.Lwrite_done_{blob}:\n"));
    }

    asm.push_str("\tmovl\t$60, %eax\t\t# exit(0)\n\txorl\t%edi, %edi\n\tsyscall\n");

    if !blobs.is_empty() {
        asm.push_str("\n\t.section .rodata\n");
        for (blob, bytes) in blobs.iter().enumerate() {
            asm.push_str(&format!(".Lconst_{blob}:\n"));
            append_bytes(&mut asm, bytes);
        }
    }

    asm.push_str("\n\t.section .note.GNU-stack,\"\",@progbits\n");
    asm
}

/// Write `bytes` as a sequence of `.byte` lines, 16 per line.
fn append_bytes(asm: &mut String, bytes: &[u8]) {
    for chunk in bytes.chunks(16) {
        asm.push_str("\t.byte\t");
        for (index, byte) in chunk.iter().enumerate() {
            if index > 0 {
                asm.push_str(", ");
            }
            asm.push_str(&byte.to_string());
        }
        asm.push('\n');
    }
}

struct Generator {
    asm: String,
    next_label: usize,
    uses_out: bool,
    uses_in: bool,
    /// Untraced builds address cells through `r9`.
    tape_base: bool,
    /// `r9` points into a four-way alias of the full-size tape.
    tape_alias: bool,
    /// Whether scans may use the inlined SSE/block fast paths.
    scan_inline: bool,
    /// Whether ±1 pointer moves may use the shorter `incw`/`decw` encoding.
    compact_moves: bool,
    /// Constant output blobs, in emission order, for the `.rodata` section.
    consts: Vec<Vec<u8>>,
}

impl Generator {
    fn label(&mut self) -> String {
        let label = format!(".Lprogram_{}", self.next_label);
        self.next_label += 1;
        label
    }

    fn line(&mut self, depth: usize, text: &str) {
        for _ in 0..depth {
            self.asm.push('\t');
        }
        self.asm.push_str(text);
        self.asm.push('\n');
    }

    /// Address the cell `ptr` points at.
    ///
    /// Untraced builds put the tape base in `%r9`, so the access is a SIB
    /// operand instead of a 32-bit displacement. The tracer clobbers `%r9`,
    /// so traced builds keep the absolute `tape(...)` form.
    fn cell(&self, ptr: &str) -> String {
        if self.tape_base {
            format!("({ptr},%r9)")
        } else {
            format!("tape({ptr})")
        }
    }

    /// Hand the current source offset to the tracer and snapshot the machine.
    fn trace_point(&mut self, src: u32, cfg: &Config, depth: usize) {
        if cfg.trace.is_some() {
            self.line(depth, &format!("movl\t${src}, %r12d"));
            self.line(depth, "call\ttrace");
        }
    }

    /// Move the tape pointer by `delta`, wrapping exactly like the IR `Move`.
    fn emit_pointer_step(&mut self, delta: i16, cfg: &Config, depth: usize) {
        let mask = cfg.semantics.tape_mask();
        if mask == 0xFFFF {
            // On a full 65,536-cell tape `ebx` only ever holds 0..65535, so a
            // 16-bit increment wraps exactly like the mask, and `incw`/`decw`
            // encode one byte shorter than `addw $±1`. The shortcut is only
            // taken in small programs: in a large one the shortening shifts
            // hot loops across fetch boundaries and costs more in speed than
            // it saves in size. It is safe only because no code observes the
            // flags between a pointer step and the next flag-setting
            // instruction: every consumer of a step branches on a freshly
            // computed condition, never on these flags.
            match delta {
                1 if self.compact_moves => self.line(depth, "incw\t%bx"),
                -1 if self.compact_moves => self.line(depth, "decw\t%bx"),
                _ => self.line(depth, &format!("addw\t${delta}, %bx")),
            }
        } else {
            self.line(depth, &format!("leal\t{delta}(%rbx), %ebx"));
            self.line(depth, &format!("andl\t${mask}, %ebx"));
        }
    }

    /// Emit a `Loop` (or, while tracing, the pre-scan shape of a `Scan`).
    fn emit_loop(&mut self, src: u32, body: &[Op], cfg: &Config, depth: usize) {
        let top = self.label();
        if cfg.trace.is_none() {
            // Rotate: test at the bottom, so an iteration costs one
            // conditional branch instead of a jmp plus a test.
            let test = self.label();
            self.line(depth, &format!("jmp\t{test}"));
            self.line(depth, &format!("{top}:"));
            self.emit_ops(body, cfg, depth);
            self.line(depth, &format!("{test}:"));
            let text = format!("cmpb\t$0, {}", self.cell("%rbx"));
            self.line(depth, &text);
            self.line(depth, &format!("jne\t{top}"));
        } else {
            let end = self.label();
            self.line(depth, &format!("{top}:"));
            // The loop test is a step too: it is where `[` shows up in the
            // code view, including the failing test that exits. The tracer
            // needs it first, so no rotation.
            self.trace_point(src, cfg, depth);
            let text = format!("cmpb\t$0, {}", self.cell("%rbx"));
            self.line(depth, &text);
            self.line(depth, &format!("je\t{end}"));
            self.emit_ops(body, cfg, depth);
            self.line(depth, &format!("jmp\t{top}"));
            self.line(depth, &format!("{end}:"));
        }
    }

    /// Emit the untraced implementation of a scan loop.
    fn emit_fast_scan(&mut self, stride: i16, target: u8, cfg: &Config, depth: usize) {
        // Large or scan-heavy programs keep the compact scalar scan at every
        // site; the fast paths are only worth their code once.
        if !self.scan_inline {
            self.emit_scan_scalar(stride, target, cfg, depth);
            return;
        }
        let mask = cfg.semantics.tape_mask();
        let stride32 = i32::from(stride);

        if mask == 0xFFFF {
            if target == 0 && stride32 == 1 {
                // Stride 1 searching for zero is the dbfi/memchr shape: scan
                // 16 cells at a time with SSE2 and only look at the byte mask
                // when a chunk contains a zero. The scan is confined to the
                // tape, so a missing zero wraps exactly like the source loop.
                self.emit_scan_sse_forward(depth);
                return;
            }
            if target == 0 && stride32 == -1 {
                self.emit_scan_sse_backward(depth);
                return;
            }

            // For a stride whose block span still fits on the tape, check a
            // run of cells with fixed displacements and update the pointer
            // once per block. Instructions per cell drop from three to two
            // plus the amortised pointer update, and the block is abandoned
            // near the wrap boundary in favour of one scalar step.
            let magnitude = stride32.unsigned_abs();
            let block = if magnitude <= 4096 {
                8
            } else if magnitude <= 16_384 {
                4
            } else {
                0
            };
            if block >= 4 {
                self.emit_scan_block(stride32, target, block, depth);
                return;
            }
        }

        self.emit_scan_scalar(stride, target, cfg, depth);
    }

    /// Step the pointer inside a scalar scan.
    ///
    /// Unlike [`Self::emit_pointer_step`], the ±1 cases keep the explicit
    /// 16-bit add: a scalar scan is a tight, hot loop, and shortening its body
    /// with `incw`/`decw` shifts the loop across fetch boundaries and
    /// measurably slows long scans such as `awib-0.4`.
    fn emit_scan_step(&mut self, stride: i16, cfg: &Config, depth: usize) {
        let mask = cfg.semantics.tape_mask();
        if mask == 0xFFFF {
            self.line(depth, &format!("addw\t${stride}, %bx"));
        } else {
            self.line(depth, &format!("leal\t{stride}(%rbx), %ebx"));
            self.line(depth, &format!("andl\t${mask}, %ebx"));
        }
    }

    /// A rotated scalar scan, correct for every tape size.
    fn emit_scan_scalar(&mut self, stride: i16, target: u8, cfg: &Config, depth: usize) {
        let top = self.label();
        let test = self.label();
        self.line(depth, &format!("jmp\t{test}"));
        self.line(depth, &format!("{top}:"));
        self.emit_scan_step(stride, cfg, depth);
        self.line(depth, &format!("{test}:"));
        let text = format!("cmpb\t${target}, {}", self.cell("%rbx"));
        self.line(depth, &text);
        self.line(depth, &format!("jne\t{top}"));
    }

    /// Unrolled scan for a full tape: `block` checks, then one pointer add.
    ///
    /// Every displacement in a block is in bounds because the block is skipped
    /// for a scalar step near the wrap boundary. That keeps the pointer update
    /// a single 16-bit add, which wraps for free on a full tape.
    fn emit_scan_block(&mut self, stride: i32, target: u8, block: usize, depth: usize) {
        let top = self.label();
        let scalar = self.label();
        let done = self.label();
        let found: Vec<String> = (0..block).map(|_| self.label()).collect();
        let span = (block as i32 - 1) * stride.abs();

        self.line(depth, &format!("{top}:"));
        if stride > 0 {
            // Highest displacement that still lands inside the tape.
            let limit = 0xFFFF - span;
            self.line(depth, &format!("cmpl\t${limit}, %ebx"));
            self.line(depth, &format!("ja\t{scalar}"));
        } else {
            // Lowest (negative) displacement must not go below cell zero.
            self.line(depth, &format!("cmpl\t${span}, %ebx"));
            self.line(depth, &format!("jb\t{scalar}"));
        }

        for (index, label) in found.iter().enumerate() {
            let offset = index as i32 * stride;
            self.line(depth, &format!("cmpb\t${target}, {offset}(%rbx,%r9)"));
            self.line(depth, &format!("je\t{label}"));
        }

        let step = (block as i32 * stride) as i16;
        self.line(depth, &format!("addw\t${step}, %bx"));
        self.line(depth, &format!("jmp\t{top}"));

        for (index, label) in found.iter().enumerate() {
            let offset = (index as i32 * stride) as i16;
            self.line(depth, &format!("{label}:"));
            if offset != 0 {
                self.line(depth, &format!("addw\t${offset}, %bx"));
            }
            self.line(depth, &format!("jmp\t{done}"));
        }

        // Boundary handling: the block above ends by advancing to a cell it
        // has not checked yet, so test that cell *before* stepping. Testing
        // after the step would skip the cell at the far edge of the wrap
        // (e.g. cell 0 when scanning left).
        self.line(depth, &format!("{scalar}:"));
        self.line(depth, &format!("cmpb\t${target}, {}", self.cell("%rbx")));
        self.line(depth, &format!("je\t{done}"));
        self.line(depth, &format!("addw\t${}, %bx", stride as i16));
        self.line(depth, &format!("jmp\t{top}"));
        self.line(depth, &format!("{done}:"));
    }

    /// SSE2 scan for a full tape, stride 1, target 0.
    ///
    /// The scan has to be forward in the logical (wrapped) order: finish
    /// `[start, 65536)`, then continue with `[0, start)`. If neither contains a
    /// zero the tape has none, so restarting the same lap is an infinite scan,
    /// which is exactly what the source loop does. 16-byte loads never cross
    /// the end of the tape; the last `< 16` cells use scalar checks.
    fn emit_scan_sse_forward(&mut self, depth: usize) {
        let high = self.label();
        let high_hit = self.label();
        let high_tail = self.label();
        let low_start = self.label();
        let low = self.label();
        let low_hit = self.label();
        let low_tail = self.label();
        let wrap = self.label();
        let done = self.label();

        self.line(
            depth,
            "pxor\t%xmm1, %xmm1\t\t# zero bytes to compare against",
        );
        self.line(depth, "movl\t%ebx, %edi\t\t# first cell of this lap");

        self.line(depth, &format!("{high}:"));
        self.line(depth, "movl\t$65536, %eax");
        self.line(depth, "subl\t%ebx, %eax");
        self.line(depth, "cmpl\t$16, %eax");
        self.line(depth, &format!("jl\t{high_tail}"));
        self.line(depth, "movdqu\t(%rbx,%r9), %xmm0");
        self.line(depth, "pcmpeqb\t%xmm1, %xmm0");
        self.line(depth, "pmovmskb\t%xmm0, %eax");
        self.line(depth, "testl\t%eax, %eax");
        self.line(depth, &format!("jnz\t{high_hit}"));
        self.line(depth, "addl\t$16, %ebx");
        self.line(depth, &format!("jmp\t{high}"));
        self.line(depth, &format!("{high_hit}:"));
        self.line(depth, "bsfl\t%eax, %eax");
        self.line(depth, "addl\t%eax, %ebx");
        self.line(depth, &format!("jmp\t{done}"));

        self.line(depth, &format!("{high_tail}:"));
        self.line(depth, "testl\t%eax, %eax");
        self.line(depth, &format!("je\t{low_start}"));
        self.line(depth, "cmpb\t$0, (%rbx,%r9)");
        self.line(depth, &format!("je\t{done}"));
        self.line(depth, "incl\t%ebx");
        self.line(depth, &format!("jmp\t{high}"));

        self.line(depth, &format!("{low_start}:"));
        self.line(depth, "xorl\t%ebx, %ebx");
        self.line(depth, &format!("{low}:"));
        self.line(depth, "movl\t%edi, %eax");
        self.line(depth, "subl\t%ebx, %eax");
        self.line(depth, "cmpl\t$16, %eax");
        self.line(depth, &format!("jl\t{low_tail}"));
        self.line(depth, "movdqu\t(%rbx,%r9), %xmm0");
        self.line(depth, "pcmpeqb\t%xmm1, %xmm0");
        self.line(depth, "pmovmskb\t%xmm0, %eax");
        self.line(depth, "testl\t%eax, %eax");
        self.line(depth, &format!("jnz\t{low_hit}"));
        self.line(depth, "addl\t$16, %ebx");
        self.line(depth, &format!("jmp\t{low}"));
        self.line(depth, &format!("{low_hit}:"));
        self.line(depth, "bsfl\t%eax, %eax");
        self.line(depth, "addl\t%eax, %ebx");
        self.line(depth, &format!("jmp\t{done}"));

        self.line(depth, &format!("{low_tail}:"));
        self.line(depth, "testl\t%eax, %eax");
        self.line(depth, &format!("je\t{wrap}"));
        self.line(depth, "cmpb\t$0, (%rbx,%r9)");
        self.line(depth, &format!("je\t{done}"));
        self.line(depth, "incl\t%ebx");
        self.line(depth, &format!("jmp\t{low}"));

        // A whole lap without a zero: the source loop would repeat forever.
        self.line(depth, &format!("{wrap}:"));
        self.line(depth, "movl\t%edi, %ebx");
        self.line(depth, &format!("jmp\t{high}"));
        self.line(depth, &format!("{done}:"));
    }

    /// SSE2 scan for a full tape, stride -1, target 0, scanning backwards.
    ///
    /// A chunk ending at the pointer is `[ptr - 15, ptr]`; the first zero in
    /// scan order is therefore the *highest* set bit in the mask (`bsrl`).
    /// Chunks never cross below cell 0; the last 15 cells use scalar checks,
    /// and the scalar step wraps with a 16-bit add. That is exactly the
    /// backward scan order, including the infinite case.
    fn emit_scan_sse_backward(&mut self, depth: usize) {
        let top = self.label();
        let hit = self.label();
        let scalar = self.label();
        let done = self.label();

        self.line(
            depth,
            "pxor\t%xmm1, %xmm1\t\t# zero bytes to compare against",
        );
        self.line(depth, &format!("{top}:"));
        self.line(depth, "cmpl\t$15, %ebx");
        self.line(depth, &format!("jb\t{scalar}"));
        self.line(depth, "movdqu\t-15(%rbx,%r9), %xmm0");
        self.line(depth, "pcmpeqb\t%xmm1, %xmm0");
        self.line(depth, "pmovmskb\t%xmm0, %eax");
        self.line(depth, "testl\t%eax, %eax");
        self.line(depth, &format!("jnz\t{hit}"));
        self.line(depth, "subl\t$16, %ebx");
        self.line(depth, &format!("jmp\t{top}"));
        self.line(depth, &format!("{hit}:"));
        // Highest set bit = closest zero in the backwards direction.
        self.line(depth, "bsrl\t%eax, %eax");
        self.line(depth, "subl\t$15, %ebx");
        self.line(depth, "addl\t%eax, %ebx");
        self.line(depth, &format!("jmp\t{done}"));

        self.line(depth, &format!("{scalar}:"));
        self.line(depth, "cmpb\t$0, (%rbx,%r9)");
        self.line(depth, &format!("je\t{done}"));
        // `addw` wraps cell 0 to cell 65,535, unlike a 32-bit subtract.
        self.line(depth, "addw\t$-1, %bx");
        self.line(depth, &format!("jmp\t{top}"));
        self.line(depth, &format!("{done}:"));
    }

    fn emit_ops(&mut self, ops: &[Op], cfg: &Config, depth: usize) {
        let mask = cfg.semantics.tape_mask();

        for op in ops {
            match &op.kind {
                Kind::Add(delta) => {
                    let cell = self.cell("%rbx");
                    let text = match *delta {
                        // `incb`/`decb` encode one byte shorter than the
                        // immediate forms and set the flags the same way.
                        1 => format!("incb\t{cell}"),
                        255 => format!("decb\t{cell}"),
                        // Print other deltas in the signed form so the
                        // assembler picks an imm8 encoding.
                        _ => format!("addb\t${}, {cell}", *delta as i8),
                    };
                    self.line(depth, &text);
                }
                Kind::Set(value) => {
                    let text = format!("movb\t${value}, {}", self.cell("%rbx"));
                    self.line(depth, &text);
                }
                Kind::Clear => {
                    let text = format!("movb\t$0, {}", self.cell("%rbx"));
                    self.line(depth, &text);
                }
                Kind::Move(delta) => {
                    self.emit_pointer_step(*delta as i16, cfg, depth);
                }
                Kind::MulAdd(moves) => {
                    if self.tape_alias {
                        // The four-way mapping makes the wrapped target a
                        // signed displacement: no per-target pointer copy.
                        self.line(depth, "movzbl\t(%rbx,%r9), %ecx\t# source value");
                        for (offset, factor) in moves {
                            let target = format!("{}(%rbx,%r9)", *offset as i16);
                            if *factor == 1 {
                                self.line(depth, &format!("addb\t%cl, {target}"));
                            } else {
                                let text = format!("imull\t${factor}, %ecx, %eax");
                                self.line(depth, &text);
                                self.line(depth, &format!("addb\t%al, {target}"));
                            }
                        }
                        // Only after every target has read the original value.
                        self.line(depth, "movb\t$0, (%rbx,%r9)\t# clear source");
                    } else {
                        let text = format!("movzbl\t{}, %ecx", self.cell("%rbx"));
                        self.line(depth, &text);
                        for (offset, factor) in moves {
                            if mask == 0xFFFF {
                                // `movl` zeroes rdx's upper half and the 16-bit add
                                // wraps the offset, so the result is already masked.
                                self.line(depth, "movl\t%ebx, %edx");
                                self.line(depth, &format!("addw\t${}, %dx", *offset as i16));
                            } else {
                                let text = format!("leal\t{}(%rbx), %edx", *offset as i16);
                                self.line(depth, &text);
                                self.line(depth, &format!("andl\t${mask}, %edx"));
                            }
                            let target = self.cell("%rdx");
                            if *factor == 1 {
                                self.line(depth, &format!("addb\t%cl, {target}"));
                            } else {
                                let text = format!("imull\t${factor}, %ecx, %eax");
                                self.line(depth, &text);
                                self.line(depth, &format!("addb\t%al, {target}"));
                            }
                        }
                        let text = format!("movb\t$0, {}", self.cell("%rbx"));
                        self.line(depth, &text);
                    }
                }
                Kind::Out => {
                    let skip = self.label();
                    let text = format!("movb\t{}, %al", self.cell("%rbx"));
                    self.line(depth, &text);
                    self.line(depth, "movb\t%al, (%r13)");
                    self.line(depth, "incq\t%r13");
                    self.line(depth, "cmpq\t%r10, %r13");
                    self.line(depth, &format!("jne\t{skip}"));
                    self.line(depth, "call\tflush_out");
                    self.line(depth, &format!("{skip}:"));
                }
                Kind::OutConst(bytes) => {
                    // Any buffered `Out` bytes must reach stdout before this
                    // direct write, or the program's output would be reordered.
                    if self.uses_out {
                        self.line(depth, "call\tflush_out");
                    }
                    let index = self.consts.len();
                    self.consts.push(bytes.clone());
                    let again = self.label();
                    let done = self.label();
                    self.line(depth, &format!("leaq\t.Lconst_{index}(%rip), %rsi"));
                    self.line(depth, &format!("movq\t${}, %rdx", bytes.len()));
                    self.line(depth, &format!("{again}:"));
                    self.line(depth, "movl\t$1, %eax\t\t# write");
                    self.line(depth, "movl\t$1, %edi\t\t# stdout");
                    self.line(depth, "syscall");
                    self.line(depth, "cmpl\t$-4, %eax");
                    self.line(depth, &format!("je\t{again}"));
                    self.line(depth, "testq\t%rax, %rax");
                    self.line(depth, &format!("jle\t{done}"));
                    self.line(depth, "addq\t%rax, %rsi");
                    self.line(depth, "subq\t%rax, %rdx");
                    self.line(depth, &format!("jg\t{again}"));
                    self.line(depth, &format!("{done}:"));
                }
                Kind::In => {
                    let buffered = self.label();
                    let store = self.label();
                    self.line(depth, "cmpq\t%r15, %r14");
                    self.line(depth, &format!("jne\t{buffered}"));
                    // About to block on the terminal: show whatever the program
                    // has printed so far, or an interactive program looks dead.
                    // Without output there is no flush helper and nothing to show.
                    if self.uses_out {
                        self.line(depth, "call\tflush_out");
                    }
                    self.line(depth, "call\trefill_in");
                    self.line(depth, &format!("{buffered}:"));
                    self.line(depth, "cmpq\t%r15, %r14");
                    self.line(depth, &format!("je\t{store}"));
                    self.line(depth, "movzbl\t(%r14), %eax");
                    self.line(depth, "incq\t%r14");
                    let text = format!("movb\t%al, {}", self.cell("%rbx"));
                    self.line(depth, &text);
                    let done = self.label();
                    self.line(depth, &format!("jmp\t{done}"));
                    self.line(depth, &format!("{store}:"));
                    if cfg.semantics.eof_value == 0 {
                        let text = format!("movb\t$0, {}\t# EOF", self.cell("%rbx"));
                        self.line(depth, &text);
                    } else {
                        let text = format!(
                            "movb\t${}, {}\t# EOF",
                            cfg.semantics.eof_value,
                            self.cell("%rbx")
                        );
                        self.line(depth, &text);
                    }
                    self.line(depth, &format!("{done}:"));
                }
                Kind::Loop(body) => {
                    self.emit_loop(op.src, body, cfg, depth);
                }
                Kind::Scan { stride, target } => {
                    if cfg.trace.is_some() {
                        // Keep the pre-scan `Loop([Move])` shape while tracing:
                        // the tracer needs one snapshot per iteration, and the
                        // rotated test would skip the first one.
                        let body = [Op::new(Kind::Move(*stride as u16), op.src)];
                        self.emit_loop(op.src, &body, cfg, depth);
                    } else {
                        self.emit_fast_scan(*stride, *target, cfg, depth);
                    }
                }
            }

            // Body operations carry their own trace points, and the loop test
            // is traced above, so `Loop` and its `Scan` lowering add none here.
            if !matches!(op.kind, Kind::Loop(_) | Kind::Scan { .. }) {
                self.trace_point(op.src, cfg, depth);
            }
        }
    }

    fn emit_storage(&mut self, module: &Module<'_>, cfg: &Config) {
        let tape = cfg.semantics.tape_cells;
        let io = cfg.semantics.io_buffer_bytes;
        let mut text = format!(
            "\
	.bss
	.balign	16
tape:
	.zero	{tape}
"
        );
        if self.uses_out {
            text.push_str(&format!(
                "\
	.balign	16
out_buf:
	.zero	{io}
out_buf_end:
"
            ));
        }
        if self.uses_in {
            text.push_str(&format!(
                "\
	.balign	16
in_buf:
	.zero	{io}
"
            ));
        }
        if !self.consts.is_empty() {
            text.push_str("\n\t.section .rodata\n");
            for (index, bytes) in self.consts.iter().enumerate() {
                text.push_str(&format!(".Lconst_{index}:\n"));
                append_bytes(&mut text, bytes);
            }
        }
        if self.tape_alias {
            // Name for memfd_create and the failure diagnostic. Both are only
            // referenced by the aliased prelude.
            text.push_str("\n\t.section .rodata\n.Ltape_name:\n\t.asciz\t\"tape\"\n");
            text.push_str(".Ltape_diag:\n");
            append_bytes(&mut text, ALIAS_DIAG.as_bytes());
        }
        self.asm.push_str(&text);

        if cfg.trace.is_some() {
            self.asm.push_str(&trace::storage(module.source));
        }

        self.asm
            .push_str("\n\t.section .note.GNU-stack,\"\",@progbits\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp;
    use crate::ir;

    fn emit_asm(src: &str, cfg: &Config) -> String {
        let ops = ir::build(src, cfg).unwrap();
        generate(
            &Module {
                ops: &ops,
                source: src,
            },
            cfg,
        )
    }

    /// Emit at `-O0`: one op per command, no whole-program folding. Codegen
    /// tests want to see the instructions a program lowers to, not a constant
    /// blob, so they opt out of the optimizing pipeline.
    fn asm_for(src: &str) -> String {
        let cfg = Config {
            opt_level: crate::config::OptLevel::O0,
            ..Config::default()
        };
        emit_asm(src, &cfg)
    }

    /// Emit an explicit IR program with the default (untraced) configuration.
    fn asm_ops(ops: &[ir::Op], cfg: &Config) -> String {
        generate(&Module { ops, source: "" }, cfg)
    }

    fn trace_cfg() -> Config {
        Config {
            trace: Some(crate::config::Trace::default()),
            ..Config::default()
        }
    }

    /// `count` copies of the stride-1, target-0 scan that inlines to SSE.
    fn repeated_scans(count: usize) -> Vec<ir::Op> {
        (0..count)
            .map(|_| {
                ir::Op::new(
                    Kind::Scan {
                        stride: 1,
                        target: 0,
                    },
                    0,
                )
            })
            .collect()
    }

    /// A `MulAdd` with enough targets to select the alias, padded with distinct
    /// targets so the interesting entries stay visible.
    fn alias_mul_add(mut moves: Vec<(u16, u8)>) -> Vec<ir::Op> {
        let mut next = 100u16;
        while moves.len() < MUL_ADD_ALIAS_THRESHOLD {
            moves.push((next, 1));
            next += 1;
        }
        vec![ir::Op::new(Kind::MulAdd(moves), 0)]
    }

    #[test]
    fn emits_core_moves() {
        let asm = asm_for("+>+.");
        assert!(asm.contains("incb\t(%rbx,%r9)"));
        assert!(asm.contains("incw\t%bx"));
        assert!(!asm.contains("addw\t$1, %bx"));
        assert!(!asm.contains("andl\t$65535"));
        assert!(asm.contains("call\tflush_out"));
        assert!(asm.contains("syscall"));
    }

    #[test]
    fn unit_adds_use_inc_and_dec() {
        let asm = asm_for("+>-");
        assert!(asm.contains("incb\t(%rbx,%r9)"));
        assert!(asm.contains("decb\t(%rbx,%r9)"));
        assert!(!asm.contains("addb\t$1, (%rbx,%r9)"));
        assert!(!asm.contains("addb\t$-1, (%rbx,%r9)"));

        // Every other delta keeps the signed imm8 form. Build the ops directly:
        // `-O0` lowering emits one `Add(1)` per `+`, and the fold pass would
        // remove an input-free `-O1` program entirely.
        let other = asm_ops(
            &[ir::Op::new(Kind::Add(3), 0), ir::Op::new(Kind::Add(254), 0)],
            &Config::default(),
        );
        assert!(other.contains("addb\t$3, (%rbx,%r9)"));
        assert!(other.contains("addb\t$-2, (%rbx,%r9)"));
    }

    #[test]
    fn unit_pointer_moves_use_inc_and_dec() {
        // A one-cell move on a full tape is a 16-bit inc/dec, one byte shorter
        // than the immediate add.
        let forward = asm_for("+>+");
        assert!(forward.contains("incw\t%bx"), "{forward}");
        assert!(!forward.contains("addw\t$1, %bx"), "{forward}");

        let backward = asm_for("+<+");
        assert!(backward.contains("decw\t%bx"), "{backward}");
        assert!(!backward.contains("addw\t$-1, %bx"), "{backward}");

        // Other steps keep the immediate form.
        let two = asm_ops(&[ir::Op::new(Kind::Move(2), 0)], &Config::default());
        assert!(two.contains("addw\t$2, %bx"), "{two}");
        assert!(!two.contains("incw"), "{two}");

        // The shortcut still applies while tracing; the tracer reads no flags.
        let traced = emit_asm("+>+", &trace_cfg());
        assert!(traced.contains("incw\t%bx"), "{traced}");

        // A narrow tape needs the explicit mask and keeps the `leal` path.
        let narrow = Config {
            opt_level: crate::config::OptLevel::O0,
            semantics: crate::config::Semantics {
                tape_cells: 32,
                ..crate::config::Semantics::default()
            },
            ..Config::default()
        };
        let narrow = emit_asm("+>+", &narrow);
        assert!(!narrow.contains("incw\t%bx"), "{narrow}");
        assert!(narrow.contains("leal\t1(%rbx), %ebx"), "{narrow}");
        assert!(narrow.contains("andl\t$31, %ebx"), "{narrow}");
    }

    #[test]
    fn every_branch_gets_its_own_label() {
        let asm = asm_for("[->+<]>>[.[-]]");

        let mut defined: Vec<&str> = asm
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with(".Lprogram_") && line.ends_with(':'))
            .collect();
        let count = defined.len();
        defined.sort_unstable();
        defined.dedup();

        assert!(count >= 3, "expected several labels, found {count}");
        assert_eq!(count, defined.len(), "labels must be unique");
    }

    #[test]
    fn the_configured_tape_and_buffer_sizes_reach_the_output() {
        let cfg = Config {
            semantics: crate::config::Semantics {
                tape_cells: 32,
                io_buffer_bytes: 4096,
                eof_value: 0,
            },
            ..Config::default()
        };
        let asm = emit_asm("+>+.,", &cfg);

        assert!(asm.contains("andl\t$31, %ebx"));
        assert!(asm.contains(".zero\t32"));
        assert!(asm.contains("movl\t$4096, %edx"));
        assert!(!asm.contains("65536"));
    }

    #[test]
    fn io_helpers_retry_interrupted_syscalls() {
        let asm = asm_for(",.");
        // The buffer is far below 4 GiB, so the EINTR check only needs the
        // low half; the return value itself stays 64-bit for the sign test.
        assert!(asm.contains("cmpl\t$-4, %eax"));
        assert!(asm.contains("testq\t%rax, %rax"));
        assert!(asm.contains("je\t.Lflush_write"));
        assert!(asm.contains("je\t.Lrefill_read"));
        // A short write must continue from where it stopped, not drop the rest.
        assert!(asm.contains("addq\t%rax, %rsi"));
        assert!(asm.contains("jg\t.Lflush_write"));
    }

    #[test]
    fn unused_io_helpers_are_not_emitted() {
        let none = asm_for("+>+<");
        assert!(!none.contains("flush_out"));
        assert!(!none.contains("refill_in"));
        assert!(!none.contains("out_buf"));
        assert!(!none.contains("in_buf"));

        let output = asm_for("+.");
        assert!(output.contains("flush_out:"));
        assert!(!output.contains("refill_in"));

        let input = asm_for("+,");
        assert!(input.contains("refill_in:"));
        assert!(!input.contains("flush_out"));
    }

    #[test]
    fn tracing_still_emits_and_initialises_the_output_path() {
        // A traced program with no `.` never writes output on its own, but the
        // tracer flushes before every snapshot, so the path must still exist.
        let traced = emit_asm("+", &trace_cfg());
        assert!(traced.contains("flush_out:"));
        assert!(traced.contains("out_buf:"));
        assert!(traced.contains("leaq\tout_buf(%rip), %r13"));
        assert!(traced.contains("leaq\tout_buf_end(%rip), %r10"));
    }

    #[test]
    fn small_muladds_keep_the_16_bit_pointer_copy() {
        // Below the alias threshold the whole program stays on the old path,
        // including the 16-bit pointer copy for each target.
        let ops = vec![
            ir::Op::new(Kind::Move(1), 0),
            ir::Op::new(Kind::Add(1), 0),
            ir::Op::new(Kind::MulAdd(vec![(1, 1)]), 0),
        ];
        let asm = asm_ops(&ops, &Config::default());
        assert!(asm.contains("incw\t%bx"));
        assert!(!asm.contains("addw\t$1, %bx"));
        assert!(!asm.contains("andl\t$65535"));
        assert!(asm.contains("movl\t%ebx, %edx"));
        assert!(asm.contains("addw\t$1, %dx"));
        assert!(asm.contains("addb\t%cl, (%rdx,%r9)"));
        assert!(!asm.contains(".Ltape_name"));
        assert!(!asm.contains(".Ltape_diag:"));
    }

    #[test]
    fn full_tape_muladd_uses_displaced_stores() {
        let ops = alias_mul_add(vec![(1, 1), (2, 3), (65535, 1), (0, 1)]);
        let asm = asm_ops(&ops, &Config::default());

        assert!(asm.contains("movzbl\t(%rbx,%r9), %ecx"));
        // Factor one is a direct byte add; larger factors scale `ecx` first.
        assert!(asm.contains("addb\t%cl, 1(%rbx,%r9)"));
        assert!(asm.contains("imull\t$3, %ecx, %eax"));
        assert!(asm.contains("addb\t%al, 2(%rbx,%r9)"));
        // 65535 is -1 as a signed 16-bit displacement, reaching the last cell
        // through the copy before the current one.
        assert!(asm.contains("addb\t%cl, -1(%rbx,%r9)"));
        // Offset zero still adds, then the source is cleared last.
        assert!(asm.contains("addb\t%cl, 0(%rbx,%r9)"));
        assert!(asm.contains("movb\t$0, (%rbx,%r9)"));

        // No per-target pointer arithmetic on the alias path.
        assert!(!asm.contains("movl\t%ebx, %edx"));
        assert!(!asm.contains("addw\t$1, %dx"));
        assert!(!asm.contains("andl\t$65535"));
    }

    #[test]
    fn muladd_reads_the_source_before_zeroing_it() {
        let ops = alias_mul_add(vec![(0, 1), (1, 2)]);
        let asm = asm_ops(&ops, &Config::default());

        let read = asm.find("movzbl\t(%rbx,%r9), %ecx").expect("source read");
        let add = asm.find("addb\t%cl, 0(%rbx,%r9)").expect("in-place target");
        let clear = asm.find("movb\t$0, (%rbx,%r9)").expect("source clear");
        assert!(read < add && add < clear, "{asm}");
    }

    #[test]
    fn the_alias_prelude_maps_four_copies() {
        let asm = asm_ops(&alias_mul_add(vec![(1, 1)]), &Config::default());
        assert!(asm.contains("movl\t$319, %eax"));
        assert!(asm.contains("movl\t$77, %eax"));
        assert!(asm.contains("movl\t$262144, %esi"));
        assert!(asm.contains("leaq\t.Ltape_name(%rip), %rdi"));
        assert!(asm.contains(".Ltape_name:"));
        assert!(asm.contains("\t.asciz\t\"tape\""));
        assert!(asm.contains("movq\t%r12, %rdi"));
        // Four MAP_SHARED|MAP_FIXED copies from one mapping loop, then the
        // centred base.
        assert_eq!(asm.matches("movl\t$0x11, %r10d").count(), 1);
        assert!(asm.contains(".Ltape_setup_map:"));
        assert!(asm.contains("cmpl\t$4, %ebx"));
        assert!(asm.contains("jne\t.Ltape_setup_map"));
        assert!(asm.contains("addq\t$65536, %r9"));
        // Failure aborts; the displaced stores must never run on `.bss`.
        assert!(asm.contains(".Ltape_setup_fallback:"));
        assert!(asm.contains(".Ltape_diag:"));
        assert!(!asm.contains("leaq\ttape(%rip), %r9"));
    }

    #[test]
    fn small_programs_do_not_pay_for_the_alias() {
        let asm = asm_for("+>+");
        assert!(asm.contains("leaq\ttape(%rip), %r9"));
        assert!(!asm.contains("movl\t$319, %eax"));
        assert!(!asm.contains(".Ltape_name"));
        assert!(!asm.contains(".Ltape_setup_fallback:"));
        assert!(!asm.contains(".Ltape_diag:"));
    }

    #[test]
    fn optimizing_a_large_muladd_uses_the_alias() {
        // `,` keeps whole-program folding from erasing the loop. The body has
        // enough targets for the alias gate and lowers to one `MulAdd`.
        let mut body = String::from("-");
        for _ in 0..MUL_ADD_ALIAS_THRESHOLD {
            body.push_str(">+");
        }
        for _ in 0..MUL_ADD_ALIAS_THRESHOLD {
            body.push('<');
        }
        let source = format!(",[{}]>.", body);
        let asm = emit_asm(&source, &Config::default());
        assert!(asm.contains("movzbl\t(%rbx,%r9), %ecx"));
        assert!(asm.contains("addb\t%cl, 1(%rbx,%r9)"));
        assert!(!asm.contains("movl\t%ebx, %edx"));
        assert!(!asm.contains("addw\t$1, %dx"));
    }

    #[test]
    fn a_failed_alias_aborts_muladd_programs() {
        // The displaced store is only valid on the alias, so the failure path
        // must not silently continue on the `.bss` tape.
        let asm = asm_ops(&alias_mul_add(vec![(1, 1)]), &Config::default());

        assert!(asm.contains(".Ltape_setup_fallback:"));
        assert!(asm.contains(".Ltape_diag:"));
        assert!(asm.contains(&format!("movl\t${}, %edx", ALIAS_DIAG.len())));
        assert!(asm.contains("movl\t$2, %edi"));
        assert!(asm.contains("movl\t$60, %eax"));
        assert!(!asm.contains("leaq\ttape(%rip), %r9"));
    }

    #[test]
    fn small_muladd_programs_keep_the_bss_path() {
        let asm = emit_asm("<,[>+<-]>.", &Config::default());
        assert!(asm.contains("leaq\ttape(%rip), %r9"));
        assert!(asm.contains("movl\t%ebx, %edx"));
        assert!(!asm.contains(".Ltape_setup_fallback:"));
        assert!(!asm.contains(".Ltape_diag:"));
    }

    #[test]
    fn narrow_tapes_keep_the_old_masked_muladd() {
        let cfg = Config {
            semantics: crate::config::Semantics {
                tape_cells: 16,
                ..crate::config::Semantics::default()
            },
            ..Config::default()
        };
        let ops = vec![ir::Op::new(Kind::MulAdd(vec![(1, 1)]), 0)];
        let asm = asm_ops(&ops, &cfg);

        assert!(!asm.contains("memfd_create"));
        assert!(!asm.contains(".Ltape_name"));
        assert!(!asm.contains("65536"));
        assert!(asm.contains("leal\t1(%rbx), %edx"));
        assert!(asm.contains("andl\t$15, %edx"));
        assert!(asm.contains("addb\t%cl, (%rdx,%r9)"));
        assert!(asm.contains("movb\t$0, (%rbx,%r9)"));
    }

    #[test]
    fn traced_full_tape_muladd_keeps_the_pointer_copy() {
        let ops = vec![ir::Op::new(Kind::MulAdd(vec![(1, 1)]), 0)];
        let asm = asm_ops(&ops, &trace_cfg());

        assert!(!asm.contains("memfd_create"));
        assert!(!asm.contains(".Ltape_name"));
        assert!(!asm.contains("(%rbx,%r9)"));
        assert!(asm.contains("movl\t%ebx, %edx"));
        assert!(asm.contains("addw\t$1, %dx"));
        assert!(asm.contains("addb\t%cl, tape(%rdx)"));
        assert!(asm.contains("movb\t$0, tape(%rbx)"));
    }

    #[test]
    fn small_tapes_keep_the_mask() {
        let cfg = Config {
            semantics: crate::config::Semantics {
                tape_cells: 16,
                ..crate::config::Semantics::default()
            },
            ..Config::default()
        };
        let ops = vec![
            ir::Op::new(Kind::Move(1), 0),
            ir::Op::new(Kind::Add(1), 0),
            ir::Op::new(Kind::MulAdd(vec![(1, 1)]), 0),
        ];
        let asm = asm_ops(&ops, &cfg);
        assert!(asm.contains("andl\t$15, %ebx"));
        assert!(asm.contains("andl\t$15, %edx"));
        assert!(!asm.contains("addw\t$1, %bx"));
        // A partial tape needs the explicit mask, so no 16-bit inc shortcut.
        assert!(!asm.contains("incw\t%bx"));
        assert!(!asm.contains("decw\t%bx"));
    }

    #[test]
    fn untraced_programs_use_a_tape_base_register() {
        let plain = asm_for("+>+");
        // No MulAdd targets: the program keeps the plain .bss base.
        assert!(plain.contains("leaq\ttape(%rip), %r9"));
        assert!(!plain.contains("addq\t$65536, %r9"));
        assert!(plain.contains("(%rbx,%r9)"));

        // Enough MulAdd targets: r9 points at the middle alias copy.
        let alias = asm_ops(&alias_mul_add(vec![(1, 1)]), &Config::default());
        assert!(alias.contains("addq\t$65536, %r9"));
        assert!(alias.contains("(%rbx,%r9)"));

        let traced = emit_asm("+>+", &trace_cfg());
        assert!(traced.contains("tape(%rbx)"));
        assert!(!traced.contains("(%rbx,%r9)"));
        assert!(!traced.contains("leaq\ttape(%rip), %r9"));
    }

    #[test]
    fn loops_have_one_back_edge() {
        // `[>++<]` has an even step, so it cannot be folded into a scan or a
        // multiply-add and stays a real loop.
        let plain = asm_for("[>++<]");
        assert!(plain.contains("jne\t.Lprogram_0"));
        assert!(!plain.contains("jmp\t.Lprogram_0"));

        // The tracer needs the test to be the first snapshot of an iteration.
        let traced = emit_asm("[>++<]", &trace_cfg());
        assert!(traced.contains("jmp\t.Lprogram_0"));
        assert!(traced.contains("je\t.Lprogram_1"));
    }

    #[test]
    fn stride_one_scans_use_a_simd_inner_loop() {
        let scan = [ir::Op::new(
            Kind::Scan {
                stride: 1,
                target: 0,
            },
            0,
        )];
        let asm = asm_ops(&scan, &Config::default());
        assert!(asm.contains("pcmpeqb\t%xmm1, %xmm0"));
        assert!(asm.contains("pmovmskb\t%xmm0, %eax"));
        assert!(asm.contains("bsfl\t%eax, %eax"));
        // A full lap without a zero restarts at the saved lap start, so the
        // scan can never silently terminate.
        assert!(asm.contains("movl\t%edi, %ebx"));
        assert!(asm.contains("jl\t.Lprogram_"));

        // Traced builds must keep the old loop shape.
        let traced = asm_ops(&scan, &trace_cfg());
        assert!(!traced.contains("pcmpeqb"));
        assert!(traced.contains("call\ttrace"));

        // The backward scan mirrors it with `bsrl` and a chunk ending at the
        // pointer.
        let back = asm_ops(
            &[ir::Op::new(
                Kind::Scan {
                    stride: -1,
                    target: 0,
                },
                0,
            )],
            &Config::default(),
        );
        assert!(back.contains("movdqu\t-15(%rbx,%r9), %xmm0"));
        assert!(back.contains("bsrl\t%eax, %eax"));
        assert!(back.contains("addw\t$-1, %bx"));
    }

    #[test]
    fn scan_inlining_is_size_gated() {
        // At the limit the SSE path is still inlined at every site.
        let fast = asm_ops(&repeated_scans(SCAN_INLINE_SITE_LIMIT), &Config::default());
        // Each inlined forward scan has a high-lap and a low-lap block.
        assert_eq!(
            fast.matches("pcmpeqb\t%xmm1, %xmm0").count(),
            2 * SCAN_INLINE_SITE_LIMIT
        );
        assert_eq!(
            fast.matches("pmovmskb\t%xmm0, %eax").count(),
            2 * SCAN_INLINE_SITE_LIMIT
        );

        // One site over the limit switches every scan to the scalar loop.
        let scalar = asm_ops(
            &repeated_scans(SCAN_INLINE_SITE_LIMIT + 1),
            &Config::default(),
        );
        assert!(!scalar.contains("pcmpeqb"), "{scalar}");
        assert!(!scalar.contains("pmovmskb"), "{scalar}");
        assert_eq!(
            scalar.matches("cmpb\t$0, (%rbx,%r9)").count(),
            SCAN_INLINE_SITE_LIMIT + 1
        );
        // The tight scan loop keeps the explicit add.
        assert!(scalar.contains("addw\t$1, %bx"));
        assert!(!scalar.contains("incw\t%bx"));
    }

    #[test]
    fn large_programs_keep_the_immediate_pointer_step() {
        // One ±1 move plus enough filler to cross the op gate: the short
        // encoding is only used in small programs, where it does not disturb
        // the layout of long-running loops.
        let mut ops = vec![ir::Op::new(Kind::Move(1), 0)];
        ops.extend((0..LARGE_PROGRAM_OPS).map(|_| ir::Op::new(Kind::Clear, 0)));
        let asm = asm_ops(&ops, &Config::default());
        assert!(asm.contains("addw\t$1, %bx"), "{asm}");
        assert!(!asm.contains("incw\t%bx"), "{asm}");
    }

    #[test]
    fn large_programs_use_scalar_scans() {
        // A single scan would inline, but the program is over the op budget.
        let mut ops = repeated_scans(1);
        ops.extend((0..LARGE_PROGRAM_OPS).map(|_| ir::Op::new(Kind::Clear, 0)));
        let asm = asm_ops(&ops, &Config::default());

        assert!(!asm.contains("pcmpeqb"), "{asm}");
        assert!(asm.contains("cmpb\t$0, (%rbx,%r9)"));
        assert!(asm.contains("addw\t$1, %bx"));
    }

    #[test]
    fn wide_scans_check_several_cells_per_pointer_update() {
        let asm = asm_ops(
            &[ir::Op::new(
                Kind::Scan {
                    stride: 9,
                    target: 0,
                },
                0,
            )],
            &Config::default(),
        );
        // One pointer update per block, not per checked cell.
        assert!(asm.contains("addw\t$72, %bx"));
        assert!(asm.contains("cmpb\t$0, 63(%rbx,%r9)"));
        assert!(asm.contains("je\t.Lprogram_"));
        // Boundary cells fall back to a scalar step that wraps with addw.
        assert!(asm.contains("addw\t$9, %bx"));

        // Negative strides use negative displacements and a lower bound.
        let back = asm_ops(
            &[ir::Op::new(
                Kind::Scan {
                    stride: -9,
                    target: 0,
                },
                0,
            )],
            &Config::default(),
        );
        assert!(back.contains("cmpb\t$0, -63(%rbx,%r9)"));
        assert!(back.contains("jb\t.Lprogram_"));
    }

    #[test]
    fn scans_on_a_small_tape_keep_the_mask() {
        let cfg = Config {
            semantics: crate::config::Semantics {
                tape_cells: 16,
                ..crate::config::Semantics::default()
            },
            ..Config::default()
        };
        let asm = asm_ops(
            &[ir::Op::new(
                Kind::Scan {
                    stride: 1,
                    target: 0,
                },
                0,
            )],
            &cfg,
        );
        // No SIMD on a partial tape, and every step is masked.
        assert!(!asm.contains("pcmpeqb"));
        assert!(asm.contains("leal\t1(%rbx), %ebx"));
        assert!(asm.contains("andl\t$15, %ebx"));
        assert!(asm.contains("jne\t.Lprogram_0"));
    }

    #[test]
    fn flushes_output_before_blocking_on_input() {
        // A program that prints a prompt and then reads must show the prompt:
        // the flush has to happen before the read, not when the program exits.
        let asm = asm_for(",.");
        let flush = asm.find("call\tflush_out").expect("flush_out call");
        let refill = asm.find("call\trefill_in").expect("refill_in call");

        assert!(
            flush < refill,
            "output must be flushed before blocking on input"
        );
        assert_eq!(
            asm[flush..refill].trim(),
            "call\tflush_out",
            "the flush must come immediately before the read"
        );
    }

    #[test]
    fn tracing_is_only_emitted_on_request() {
        let plain = asm_for("+>.");
        assert!(!plain.contains("call\ttrace"));
        assert!(!plain.contains("trace_buf"));

        let cfg = Config {
            trace: Some(crate::config::Trace {
                limit: 42,
                ..crate::config::Trace::default()
            }),
            ..Config::default()
        };
        let traced = emit_asm("+>.", &cfg);

        // One snapshot after each executed command (`add`, `move`, `out`).
        assert_eq!(traced.matches("call\ttrace\n").count(), 3);
        assert!(traced.contains("movq\t$42, %rcx"));
        assert!(traced.contains("cmpq\t%rcx, %rax"));
        assert!(traced.contains("trace_buf"));
        // The code pointer travels with each snapshot.
        assert!(traced.contains("movl\t$1, %r12d"));
    }

    #[test]
    fn the_interpreter_agrees_on_the_tape_size() {
        // Same program, small tape: moving left from cell 0 must wrap to 31.
        let cfg = Config {
            semantics: crate::config::Semantics {
                tape_cells: 32,
                ..crate::config::Semantics::default()
            },
            opt_level: crate::config::OptLevel::O0,
            ..Config::default()
        };
        assert_eq!(
            ir::kinds(&ir::build("<+.", &cfg).unwrap()),
            vec![Kind::Move(31), Kind::Add(1), Kind::Out]
        );

        let expected =
            interp::run("<+.", b"", &cfg.semantics, interp::DEFAULT_STEP_BUDGET).unwrap();
        assert_eq!(expected, Some(vec![1]));
    }

    #[test]
    fn constant_output_skips_the_tape_and_buffers() {
        let asm = asm_for("+."); // `asm_for` is -O0, so build the folded form.
        assert!(asm.contains("flush_out:"));

        let folded = emit_asm("+.", &Config::default());
        assert!(folded.contains(".Lconst_0:"), "{folded}");
        assert!(
            folded.contains(".byte\t1"),
            "the output byte lives in .rodata"
        );
        assert!(folded.contains("leaq\t.Lconst_0(%rip), %rsi"));
        // No tape, no output buffer, no input helper: the blob is all there is.
        assert!(!folded.contains("tape:"));
        assert!(!folded.contains("out_buf"));
        assert!(!folded.contains("refill_in"));
        assert!(!folded.contains("flush_out"));
        assert!(folded.contains("movl\t$60, %eax"));
    }

    #[test]
    fn constant_writes_retry_eintr_and_short_writes() {
        let asm = emit_asm("+.", &Config::default());
        assert!(asm.contains("cmpl\t$-4, %eax"));
        assert!(asm.contains("je\t.Lwrite_0"));
        assert!(asm.contains("addq\t%rax, %rsi"));
        assert!(asm.contains("subq\t%rax, %rdx"));
        assert!(asm.contains("jg\t.Lwrite_0"));
    }

    #[test]
    fn a_silent_program_emits_only_start_and_exit() {
        let asm = emit_asm("+++", &Config::default());
        assert!(asm.contains("_start:"));
        assert!(asm.contains("movl\t$60, %eax"));
        assert!(!asm.contains("tape:"));
        assert!(!asm.contains(".bss"));
        assert!(!asm.contains("syscall\n\tcall"));
        // Only the exit syscall remains.
        assert_eq!(asm.matches("syscall").count(), 1, "{asm}");
    }
}
