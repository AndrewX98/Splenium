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
//! | `rbp`    | tape address, unless tracing is on                 |
//! | `r13`    | next free byte of the output buffer (output only)  |
//! | `r10`    | one past the end of the output buffer (output only)|
//! | `r14`    | next unread byte of the input buffer (input only)  |
//! | `r15`    | one past the end of buffered input (input only)    |
//!
//! `rax`, `rcx`, `rdx`, `rdi`, `rsi`, `r8`-`r12` are scratch. `r12` carries the
//! source offset into the `-g` tracer, which also clobbers caller-saved
//! registers; traced builds therefore address cells as `tape(%rbx)` and leave
//! `rbp` free for the tracer.
//!
//! On a full 65,536-cell tape without tracing, and only when the program has
//! enough `MulAdd` targets to repay the setup, `rbp` points at the *second* of
//! four aliased copies of the tape (see [`ALIAS_PRELUDE`]). That makes every
//! wrapped `u16` offset a plain store/load displacement, so `MulAdd` needs no
//! per-target pointer arithmetic. Narrow tapes, traced builds and programs
//! below [`MUL_ADD_ALIAS_THRESHOLD`] keep the single `.bss` tape and the old
//! absolute addressing. If the alias can not be set up at run time, the
//! generated program prints a diagnostic and exits, because its displaced
//! stores are only safe on the aliased tape.

use std::collections::HashMap;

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
/// and `rbp` points at the second one. A signed 16-bit displacement in
/// `-32768..32767` added to a pointer in `0..65535` therefore always lands
/// inside the four copies, at the byte the wrapped logical cell would have.
/// `r8` holds the fd and `r12` the reserved base; tracing is off on this path,
/// so both are free. The fd is deliberately left open for the lifetime of the
/// process: the program never opens another descriptor, and the exit syscall
/// closes it.
///
/// This prelude is only emitted when [`mul_add_targets`] says the displaced
/// stores will repay it. Any failure (memfd_create, ftruncate, mmap,
/// MAP_FIXED) falls into the diagnostic below and exits: the displaced store
/// is only valid on the aliased tape, so a `MulAdd` program must not continue
/// on the single `.bss` tape. Programs below the threshold keep the old path
/// and never run this setup at all.
const ALIAS_PRELUDE: &str = "\
	# Four aliased copies of the tape, so a wrapped offset is a displacement.
	movl	$319, %eax		# memfd_create
	leaq	.Ltape_diag(%rip), %rdi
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
	js	.Ltape_setup_fallback
	movl	$9, %eax		# reserve 4 * 65536 bytes
	xorl	%edi, %edi
	movl	$262144, %esi
	xorl	%edx, %edx		# PROT_NONE
	movl	$0x22, %r10d		# MAP_PRIVATE|MAP_ANONYMOUS
	xorl	%r9d, %r9d
	# MAP_ANONYMOUS ignores the fd on Linux, so the memfd stays in r8.
	syscall
	testq	%rax, %rax
	js	.Ltape_setup_fallback
	movq	%rax, %r12		# reserved base
	movq	%r12, %rdi		# next copy address
.Ltape_setup_map:
	movl	$9, %eax		# mmap one copy
	movl	$65536, %esi
	movl	$3, %edx		# PROT_READ|PROT_WRITE
	movl	$0x11, %r10d		# MAP_SHARED|MAP_FIXED
	syscall
	testq	%rax, %rax
	js	.Ltape_setup_fallback
	addq	$65536, %rdi
	incl	%ebx
	cmpl	$4, %ebx
	jne	.Ltape_setup_map
	leaq	65536(%r12), %rbp		# cell 0 of the middle copy
	xorl	%ebx, %ebx
	jmp	.Ltape_setup_done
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
const ALIAS_DIAG: &str = "no alias\n";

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

/// Maximum number of `Scan` sites that still get the fast scan paths.
///
/// The SSE scans are shared routines, so they cost their code once; the block
/// expansions for wider strides are still emitted per site. Above the limit
/// every scan falls back to the compact scalar loop, which keeps large programs
/// small.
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

/// Total number of `Out` sites, nested loops included.
fn out_sites(ops: &[Op]) -> usize {
    ops.iter()
        .map(|op| match &op.kind {
            Kind::Out => 1,
            Kind::Loop(body) => out_sites(body),
            _ => 0,
        })
        .sum()
}

/// Stores of the constant zero, which can use a permanent zero register.
fn zero_stores(ops: &[Op]) -> usize {
    ops.iter()
        .map(|op| match &op.kind {
            Kind::Clear | Kind::MulAdd(_) => 1,
            Kind::Set(0) => 1,
            Kind::Loop(body) => zero_stores(body),
            _ => 0,
        })
        .sum()
}

/// Total number of `In` sites, nested loops included.
fn in_sites(ops: &[Op]) -> usize {
    ops.iter()
        .map(|op| match &op.kind {
            Kind::In => 1,
            Kind::Loop(body) => in_sites(body),
            _ => 0,
        })
        .sum()
}
/// Largest IR for which deferred pointer folding is enabled.
///
/// Folding removes `addw`s but makes cell accesses address `rbx + deferred`,
/// which is a microarchitectural win on small, pointer-heavy programs and a
/// loss on large ones: `awib-0.4` has ~15k ops and gets ~9% slower despite its
/// smaller code, while `factor` (~810 ops) and `mandelbrot` (~2.3k ops) both
/// improve. On top of that, folded displacements are not worth any risk for
/// big programs. The cutoff is the same 4,096-op size budget used elsewhere.
const FOLD_MAX_OPS: usize = 4096;

/// Folded programs above this IR size get their compact loop headers aligned.
///
/// Alignment only changes code placement, but the padding is not free. It pays
/// on loop-heavy programs whose front end is the bottleneck (`mandelbrot`,
/// ~2.3k ops) and costs size in small ones (`factor`, ~800 ops); keeping the
/// threshold at half the folding budget aligns the former and leaves the
/// latter byte-identical.
const COMPACT_ALIGN_MIN_OPS: usize = FOLD_MAX_OPS / 2;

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
            Kind::TableAdd(tables) => tables.len(),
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
        // `rbp` survives syscalls and needs no REX prefix as a SIB index, so
        // untraced builds keep the tape address there and address cells as a
        // short `(disp, rbx, rbp)` operand. REX-free indexed addressing saves a
        // byte on every cell access.
        text.push_str("\tleaq\ttape(%rip), %rbp\t\t# tape base\n");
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
    // The tracer needs the absolute symbol, so only untraced
    // full-tape builds are candidates.
    let mul_add_targets = mul_add_targets(module.ops);
    let tape_alias = tape_base
        && cfg.semantics.tape_mask() == 0xFFFF
        && mul_add_targets >= MUL_ADD_ALIAS_THRESHOLD;
    // Folding pointer moves into cell displacements is only safe when every
    // wrapped offset is a legal displacement into the four-copy alias, which
    // rules out tracing and every tape that is not the full
    // 65,536 cells. It rides on the same `MulAdd` gate as the alias, and only
    // pays off for programs small enough to keep the folded instruction stream
    // in the front end (see [`FOLD_MAX_OPS`]).
    let fold = cfg.trace.is_none()
        && tape_alias
        && cfg.semantics.tape_mask() == 0xFFFF
        && crate::ir::count(module.ops) <= FOLD_MAX_OPS;

    // Fast scans are worth it for programs below the size gates; past either
    // gate the scalar scan keeps the binary small without changing semantics.
    let scan_inline = scan_sites(module.ops) <= SCAN_INLINE_SITE_LIMIT
        && crate::ir::count(module.ops) <= LARGE_PROGRAM_OPS;

    // A shared output routine pays for itself at four sites and up. Replacing
    // the inline buffer check at thousands of sites shifts every later loop by
    // up to 16 bytes each, so bulk-output programs also align the tight loop
    // headers that dominate their run time.
    let out_site_count = out_sites(module.ops);
    let out_helper = cfg.trace.is_none() && out_site_count >= 4;
    let bulk_out = out_helper && out_site_count >= 64;
    // Two layout policies, each paid only where it pays:
    //  * Bulk output replaces 21-byte inline sequences with 5-byte calls,
    //    shifting every later loop; align the tight scan bodies (`16 B`).
    //  * A folded program whose hot loops dominate the front end gets every
    //    compact body (at most three IR ops, so at most one 32-byte fetch
    //    window) aligned to `32 B`. Small folded programs (`factor`) and
    //    aliased-but-unfolded ones (`awib-0.4`) keep the cheaper policy.
    let align: u32 = if bulk_out { 4 } else { 0 };
    let align_compact: u32 = if fold && crate::ir::count(module.ops) > COMPACT_ALIGN_MIN_OPS {
        5
    } else {
        0
    };
    // `%r12` stays zero for `movb %r12b, cell` stores. It must be set after
    // the alias prelude, which borrows it as the reserved mapping base.
    let zero_reg = bulk_out && cfg.trace.is_none() && zero_stores(module.ops) > 4;
    // A shared input routine trades a ~38-byte inline block for a 5-byte call.
    // Input-heavy programs pay a call per byte, so keep it for many sites.
    let in_site_count = in_sites(module.ops);
    let in_helper = cfg.trace.is_none() && (in_site_count >= 4 || (fold && in_site_count >= 3));

    let mut emitter = Generator {
        asm: {
            let mut text = prelude(uses_out, uses_in, tape_base, tape_alias);
            if zero_reg {
                text.push_str("\txorl\t%r12d, %r12d\t\t# zero register\n");
            }
            text
        },
        next_label: 0,
        uses_out,
        uses_in,
        tape_base,
        tape_alias,
        scan_inline,
        fold,
        deferred: 0,
        consts: Vec::new(),
        const_index: HashMap::new(),
        table_index: HashMap::new(),
        out_helper,
        align,
        align_compact,
        compact_moves: true,
        zero_reg,
        signed_imul: true,
        in_helper,
        out_cur_used: false,
        in_cur_used: false,
        scan_fwd_used: false,
        scan_bwd_used: false,
    };
    emitter.emit_ops(module.ops, cfg, 0);
    emitter
        .asm
        .push_str(&epilogue(cfg.semantics.io_buffer_bytes, uses_out, uses_in));
    if emitter.out_cur_used {
        emitter.asm.push_str(
            "\n# Load the current cell, buffer it, and flush when the buffer is full.\nout_cur:\n\tmovb\t(%rbx,%rbp), %al\n\tmovb\t%al, (%r13)\n\tincq\t%r13\n\tcmpq\t%r10, %r13\n\tjne\t.Lout_cur_done\n\tcall\tflush_out\n.Lout_cur_done:\n\tret\n",
        );
    }
    if emitter.in_cur_used {
        let mut helper = String::from(
            "\n# Read one byte into the current cell.\nin_cur:\n\tcmpq\t%r15, %r14\n\tjne\t.Lin_have\n",
        );
        if uses_out {
            helper.push_str("\tcall\tflush_out\n");
        }
        helper.push_str(
            "\tcall\trefill_in\n.Lin_have:\n\tcmpq\t%r15, %r14\n\tje\t.Lin_eof\n\tmovzbl\t(%r14), %eax\n\tincq\t%r14\n\tmovb\t%al, (%rbx,%rbp)\n\tret\n.Lin_eof:\n",
        );
        if cfg.semantics.eof_value == 0 && emitter.zero_reg {
            helper.push_str("\tmovb\t%r12b, (%rbx,%rbp)\n");
        } else {
            helper.push_str(&format!(
                "\tmovb\t${}, (%rbx,%rbp)\n",
                cfg.semantics.eof_value
            ));
        }
        helper.push_str("\tret\n");
        emitter.asm.push_str(&helper);
    }
    if emitter.scan_fwd_used {
        emitter.asm.push_str(scan_forward_helper());
    }
    if emitter.scan_bwd_used {
        emitter.asm.push_str(scan_backward_helper());
    }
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
# Preserves rbx and rbp, so a folded pointer displacement survives the call.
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
	testl	%eax, %eax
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
# Preserves rbx and rbp, so a folded pointer displacement survives the call.
refill_in:
.Lrefill_read:
	xorl	%eax, %eax		# read
	xorl	%edi, %edi		# stdin
	leaq	in_buf(%rip), %rsi
	movl	${io_buffer}, %edx
	syscall
	cmpl	$-4, %eax		# interrupted: retry the read
	je	.Lrefill_read
	testl	%eax, %eax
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

/// A `.rodata` constant entry.
enum ConstBlob {
    /// Raw bytes, used by constant output and general lookup tables.
    Full(Vec<u8>),
    /// A 256-bit predicate packed as 32 bytes, whose nonzero entries all equal
    /// `value`.
    Bitmap { bitmap: Vec<u8>, value: u8 },
}

/// Shared forward SSE2 scan for a full tape, stride 1, target 0.
///
/// Entered with the pointer in `%rbx` and the tape base in `%rbp`; returns
/// with `%rbx` on the first zero byte in forward wrapped order. The scan is
/// confined to the tape; a missing zero restarts the same lap, matching the
/// source loop's infinite scan.
fn scan_forward_helper() -> &'static str {
    "\
# Scan forward for a zero byte, wrapping around the full tape.
# In/out: %rbx pointer, %rbp tape base. Clobbers rax, rdi, rsi, rdx, xmm0/1.
.Lscan_fwd0:
	pxor	%xmm1, %xmm1
	movl	%ebx, %edi		# first cell of this lap
	movl	$65520, %edx
	cmpl	%edx, %ebx
	ja	.Lscan_fwd_high_entry
.Lscan_fwd_chunk:
	movdqu	(%rbx,%rbp), %xmm0
	pcmpeqb	%xmm1, %xmm0
	pmovmskb	%xmm0, %eax
	testl	%eax, %eax
	jnz	.Lscan_fwd_hit
	addl	$16, %ebx
	cmpl	%edx, %ebx
	jbe	.Lscan_fwd_chunk
	cmpl	$65520, %edx
	jne	.Lscan_fwd_tail
.Lscan_fwd_high_entry:
	movl	$65536, %esi
.Lscan_fwd_tail:
	cmpl	%esi, %ebx
	jae	.Lscan_fwd_range_done
	cmpb	$0, (%rbx,%rbp)
	je	.Lscan_fwd_done
	incl	%ebx
	jmp	.Lscan_fwd_tail
.Lscan_fwd_range_done:
	cmpl	$65536, %esi
	jne	.Lscan_fwd_wrap
	xorl	%ebx, %ebx
	movl	%edi, %esi		# low lap ends at the saved start
	cmpl	$16, %edi
	jb	.Lscan_fwd_tail
	leal	-16(%rdi), %edx
	jmp	.Lscan_fwd_chunk
.Lscan_fwd_hit:
	bsfl	%eax, %eax
	addl	%eax, %ebx
.Lscan_fwd_done:
	ret
.Lscan_fwd_wrap:
	movl	%edi, %ebx
	movl	$65520, %edx
	cmpl	%edx, %ebx
	ja	.Lscan_fwd_high_entry
	jmp	.Lscan_fwd_chunk
"
}

/// Shared backward SSE2 scan for a full tape, stride -1, target 0.
///
/// Entered with the pointer in `%rbx` and the tape base in `%rbp`; returns
/// with `%rbx` on the first zero byte in backward wrapped order.
fn scan_backward_helper() -> &'static str {
    "\
# Scan backward for a zero byte, wrapping around the full tape.
# In/out: %rbx pointer, %rbp tape base. Clobbers rax, xmm0/1.
.Lscan_bwd0:
	pxor	%xmm1, %xmm1
	cmpl	$15, %ebx
	jb	.Lscan_bwd_scalar
.Lscan_bwd_loop:
	movdqu	-15(%rbx,%rbp), %xmm0
	pcmpeqb	%xmm1, %xmm0
	pmovmskb	%xmm0, %eax
	testl	%eax, %eax
	jnz	.Lscan_bwd_hit
	addw	$-16, %bx
	cmpl	$15, %ebx
	jae	.Lscan_bwd_loop
.Lscan_bwd_scalar:
	cmpb	$0, (%rbx,%rbp)
	je	.Lscan_bwd_done
	addw	$-1, %bx
	cmpl	$15, %ebx
	jb	.Lscan_bwd_scalar
	jmp	.Lscan_bwd_loop
.Lscan_bwd_hit:
	bsrl	%eax, %eax
	subl	$15, %ebx
	addl	%eax, %ebx
.Lscan_bwd_done:
	ret
"
}

struct Generator {
    asm: String,
    next_label: usize,
    uses_out: bool,
    uses_in: bool,
    /// Untraced builds address cells through `rbp`.
    tape_base: bool,
    /// `rbp` points into a four-way alias of the full-size tape.
    tape_alias: bool,
    /// Whether scans may use the inlined SSE/block fast paths.
    scan_inline: bool,
    /// Fold intra-region `Move`s into this cell displacement.
    ///
    /// Only set for untraced, aliased full-tape builds. While it is set the
    /// logical current cell is `(rbx + deferred) mod 65536`, with `deferred`
    /// canonical in `[-32768, 32767]` and, in practice, held inside the signed
    /// 8-bit displacement range so `addw` can flush it with an imm8.
    fold: bool,
    /// The folded displacement described above; always zero when `!fold`.
    deferred: i32,
    /// Constant output blobs and table summaries for the `.rodata` section.
    consts: Vec<ConstBlob>,
    /// Lookup of already interned full blobs, so identical blobs are emitted
    /// only once.
    const_index: HashMap<Vec<u8>, usize>,
    /// Lookup of already interned table summaries (including compressed ones).
    table_index: HashMap<Vec<u8>, usize>,
    /// Whether `Out` sites may call a shared output routine.
    out_helper: bool,
    /// Alignment for tight loop headers, or zero to leave them alone.
    align: u32,
    /// Alignment for every compact loop body, or zero to leave them alone.
    align_compact: u32,
    /// Whether ±1 pointer steps use the one-byte-shorter `incw`/`decw`.
    compact_moves: bool,
    /// `%r12` is permanently zero and available as a store source.
    zero_reg: bool,
    /// Print multiply factors in signed form so gas picks the imm8 encoding.
    signed_imul: bool,
    /// Whether `In` sites may call a shared input routine.
    in_helper: bool,
    /// Which shared helpers the emitted code actually calls.
    out_cur_used: bool,
    in_cur_used: bool,
    scan_fwd_used: bool,
    scan_bwd_used: bool,
}

/// `imull` immediate for a wrapping multiply factor.
///
/// A factor above 127 is the same multiplication modulo 256 as its signed
/// byte value, and gas picks the three-byte imm8 form only for the signed
/// spelling.
fn imul_imm(factor: u8, signed: bool) -> String {
    if signed {
        format!("imull\t${}, %ecx, %eax", factor as i8)
    } else {
        format!("imull\t${factor}, %ecx, %eax")
    }
}

/// Wrap a logical pointer offset into a signed 16-bit displacement.
///
/// A `u16` offset such as `65535` means one cell *before* the current one, so
/// it has to become `-1` for the assembler rather than a positive `65535`
/// (which would be a disp32). The same canonicalisation keeps a folded
/// displacement inside the four-copy alias window.
/// A `(base, %rbp)` memory operand, omitting a zero displacement.
fn indexed(base: &str, disp: i32) -> String {
    if disp == 0 {
        format!("({base},%rbp)")
    } else {
        format!("{disp}({base},%rbp)")
    }
}

/// A full-tape loop body that definitely leaves its tested cell zero runs at
/// most once, given a nonzero entry.
///
/// Recognises straight-line bodies (including `MulAdd`, `TableAdd` and
/// `GuardedClear`) that track a definitely-zero cell set and finish with the
/// control cell at the final pointer position inside it. The returned value is
/// the final pointer displacement from the loop entry, when the body also
/// clears that cell on every path.
fn pointer_preserving(ops: &[Op], tape: i64) -> bool {
    let mut net = 0i64;
    for op in ops {
        match &op.kind {
            Kind::Move(delta) => net += i64::from(*delta),
            Kind::Loop(inner) => {
                if !pointer_preserving(inner, tape) {
                    return false;
                }
            }
            Kind::Scan { .. } => return false,
            _ => {}
        }
    }
    net.rem_euclid(tape) == 0
}

fn loop_runs_once(body: &[Op], tape: i64) -> Option<i64> {
    let mut cur = 0i64;
    let mut zeros: Vec<i64> = Vec::new();
    let clear = |zeros: &mut Vec<i64>, offset: i64| {
        if !zeros.contains(&offset) {
            zeros.push(offset);
        }
    };
    let forget = |zeros: &mut Vec<i64>, offset: i64| {
        zeros.retain(|&cell| cell != offset);
    };
    for op in body {
        match &op.kind {
            Kind::Move(delta) => cur = (cur + i64::from(*delta)).rem_euclid(tape),
            Kind::Add(delta) => {
                if *delta != 0 {
                    forget(&mut zeros, cur);
                }
            }
            Kind::Set(0) | Kind::Clear => clear(&mut zeros, cur),
            Kind::Set(_) => forget(&mut zeros, cur),
            Kind::MulAdd(moves) => {
                for (offset, factor) in moves {
                    if *factor != 0 {
                        let target = (cur + i64::from(*offset)).rem_euclid(tape);
                        forget(&mut zeros, target);
                    }
                }
                clear(&mut zeros, cur);
            }
            Kind::TableAdd(tables) => {
                for (offset, _) in tables {
                    let target = (cur + i64::from(*offset)).rem_euclid(tape);
                    forget(&mut zeros, target);
                }
                clear(&mut zeros, cur);
            }
            Kind::GuardedClear(offsets) => {
                for offset in offsets {
                    let target = (cur + i64::from(*offset)).rem_euclid(tape);
                    forget(&mut zeros, target);
                }
                clear(&mut zeros, cur);
            }
            Kind::Out | Kind::OutConst(_) => {}
            Kind::Loop(inner) => {
                // A pointer-preserving loop leaves the pointer where it was and
                // exits only when that cell is zero; other cells it touched are
                // unknown.
                if !pointer_preserving(inner, tape) {
                    return None;
                }
                zeros.clear();
                clear(&mut zeros, cur);
            }
            Kind::In => forget(&mut zeros, cur),
            // A scan moves the pointer to an unknown place.
            Kind::Scan { .. } => return None,
        }
    }
    zeros.contains(&cur).then_some(cur)
}

fn canonical_disp(d: i32) -> i32 {
    let wrapped = d.rem_euclid(65_536);
    if wrapped >= 32_768 {
        wrapped - 65_536
    } else {
        wrapped
    }
}

/// Recognize the stride loop that distributes the control byte into a fixed
/// number of neighbouring cells.
///
/// The shape is `Add(255)` (the control counts down), then one `MulAdd` per
/// source cell `0..n` with a common target offset `S`, and a net pointer move
/// of `S`:
///
/// ```text
/// Loop([Add(255), MulAdd([(S, 1)]), Move(1), MulAdd([(S, 1)]), Move(3)])
/// ```
///
/// The sources may be visited in any order (`life` has both `0,1` and `1,0`),
/// as long as each appears exactly once and the net advance is the target
/// offset. Only the full 65,536-cell aliased tape qualifies, so wrapped offsets
/// are plain displacements.
fn distribute_shape(body: &[Op]) -> Option<(i16, usize)> {
    const TAPE: i64 = 65_536;
    let mut cur = 0i64;
    let mut offset: Option<i16> = None;
    let mut sources: Vec<i64> = Vec::new();

    for (index, op) in body.iter().enumerate() {
        match &op.kind {
            Kind::Add(255) if index == 0 && cur.rem_euclid(TAPE) == 0 && sources.is_empty() => {}
            Kind::Move(delta) => cur += i64::from(*delta),
            Kind::MulAdd(targets) => {
                let [(target, factor)] = targets.as_slice() else {
                    return None;
                };
                if *factor != 1 {
                    return None;
                }
                let target = *target as i16;
                match offset {
                    Some(previous) if previous != target => return None,
                    None => offset = Some(target),
                    Some(_) => {}
                }
                sources.push(cur.rem_euclid(TAPE));
                if sources.len() > 4 {
                    return None;
                }
            }
            _ => return None,
        }
    }

    let stride = offset?;
    let count = sources.len();
    if count == 0 || stride == 0 {
        return None;
    }
    if cur.rem_euclid(TAPE) != i64::from(stride).rem_euclid(TAPE) {
        return None;
    }

    // Sources must be exactly `0..count`, each once.
    let mut seen = vec![false; count];
    for source in sources {
        if source < 0 || source >= count as i64 || seen[source as usize] {
            return None;
        }
        seen[source as usize] = true;
    }
    // A target cell must not alias a source cell: the source clear would
    // otherwise clobber the next control or a value another `MulAdd` reads.
    for index in 0..count as i64 {
        let target = (i64::from(stride) + index).rem_euclid(TAPE);
        if target < count as i64 {
            return None;
        }
    }

    Some((stride, count))
}

impl Generator {
    fn label(&mut self) -> String {
        let label = format!(".Lprogram_{}", self.next_label);
        self.next_label += 1;
        label
    }

    /// Pad the next instruction to the configured loop-header boundary.
    ///
    /// Only emitted after the entry `jmp` and before the loop `top` label, so
    /// the padding is unreachable: the entry jump and the back edge both skip
    /// it. It changes placement only.
    fn align_here(&mut self, depth: usize) {
        if self.align > 0 {
            let text = format!(".p2align {}", self.align);
            self.line(depth, &text);
        }
    }

    /// Intern an exact `.rodata` blob, returning its label index.
    ///
    /// Whole-nest summaries and constant output often repeat identical blobs;
    /// one copy in `.rodata` serves every site.
    fn intern_const(&mut self, bytes: &[u8]) -> usize {
        if let Some(&index) = self.const_index.get(bytes) {
            return index;
        }
        let index = self.consts.len();
        let owned = bytes.to_vec();
        self.const_index.insert(owned.clone(), index);
        self.consts.push(ConstBlob::Full(owned));
        index
    }

    /// Intern a `TableAdd` table summary.
    ///
    /// A table whose entries are only `0` and one nonzero value `v` is a
    /// 256-bit predicate, so it is stored as a 32-byte bitmap and read with
    /// `bt`. Returns the label index and, for a bitmap, the value `v`.
    fn intern_table(&mut self, bytes: &[u8]) -> (usize, Option<u8>) {
        if let Some(&index) = self.table_index.get(bytes) {
            let value = match &self.consts[index] {
                ConstBlob::Full(_) => None,
                ConstBlob::Bitmap { value, .. } => Some(*value),
            };
            return (index, value);
        }
        let mut nonzero = None;
        let mut binary = bytes.len() == 256;
        if binary {
            for &byte in bytes {
                match nonzero {
                    None if byte != 0 => nonzero = Some(byte),
                    Some(value) if byte != 0 && byte != value => {
                        binary = false;
                        break;
                    }
                    _ => {}
                }
            }
        }
        if binary && let Some(value) = nonzero {
            let mut bitmap = vec![0u8; 32];
            for (index, &byte) in bytes.iter().enumerate() {
                if byte != 0 {
                    bitmap[index / 8] |= 1 << (index % 8);
                }
            }
            let index = self.consts.len();
            self.consts.push(ConstBlob::Bitmap { bitmap, value });
            self.table_index.insert(bytes.to_vec(), index);
            return (index, Some(value));
        }
        let index = self.intern_const(bytes);
        self.table_index.insert(bytes.to_vec(), index);
        (index, None)
    }

    /// Emit consecutive zero stores, coalescing adjacent cells and skipping
    /// the moves between them.
    ///
    /// Only used on the aliased full tape while pointer moves are folded, so
    /// the logical cells addressed by `deferred` are plain offsets from the
    /// unchanged `%rbx`; sorting and combining the stores across intervening
    /// `Move`s is safe because a move observes no memory. Returns how many
    /// operations were consumed.
    fn emit_zero_run(&mut self, ops: &[Op], start: usize, depth: usize) -> usize {
        let mut deferred = self.deferred;
        let mut offsets = vec![canonical_disp(deferred)];
        let mut end = start + 1;
        while end < ops.len() {
            match &ops[end].kind {
                Kind::Clear | Kind::Set(0) => {
                    offsets.push(canonical_disp(deferred));
                    end += 1;
                }
                Kind::Move(delta) => {
                    let delta = i32::from(*delta as i16);
                    if !(-128..=127).contains(&delta) || !(-128..=127).contains(&(deferred + delta))
                    {
                        break;
                    }
                    deferred = canonical_disp(deferred + delta);
                    end += 1;
                }
                _ => break,
            }
        }
        self.deferred = deferred;
        offsets.sort_unstable();
        offsets.dedup();
        let mut index = 0;
        while index < offsets.len() {
            let mut run = 1;
            while index + run < offsets.len() && offsets[index + run] == offsets[index] + run as i32
            {
                run += 1;
            }
            let mut left = run;
            let mut advanced = 0i32;
            while left >= 8 {
                self.line(
                    depth,
                    &format!("movq\t$0, {}", indexed("%rbx", offsets[index] + advanced)),
                );
                advanced += 8;
                left -= 8;
            }
            if left >= 4 {
                self.line(
                    depth,
                    &format!("movl\t$0, {}", indexed("%rbx", offsets[index] + advanced)),
                );
                advanced += 4;
                left -= 4;
            }
            if left >= 2 {
                self.line(
                    depth,
                    &format!("movw\t$0, {}", indexed("%rbx", offsets[index] + advanced)),
                );
                advanced += 2;
                left -= 2;
            }
            if left == 1 {
                self.line(
                    depth,
                    &format!(
                        "movb\t{}, {}",
                        self.zero(),
                        indexed("%rbx", offsets[index] + advanced)
                    ),
                );
            }
            index += run;
        }
        end - start
    }

    fn line(&mut self, depth: usize, text: &str) {
        for _ in 0..depth {
            self.asm.push('\t');
        }
        self.asm.push_str(text);
        self.asm.push('\n');
    }

    /// Source operand for a store of zero: the zero register when available.
    fn zero(&self) -> &'static str {
        if self.zero_reg { "%r12b" } else { "$0" }
    }

    /// Address the cell `ptr` points at.
    ///
    /// Untraced builds put the tape base in `%rbp`, so the access is a SIB
    /// operand instead of a 32-bit displacement. The tracer needs the absolute
    /// `tape(...)` form, so traced builds keep that.
    ///
    /// While [`Self::fold`] is set, `%rbx` addresses `rbx + deferred` instead
    /// of `rbx`: an intra-region `Move` only changes the displacement, and the
    /// real `addw` is deferred until a boundary that needs a canonical pointer.
    /// Other pointer registers (the non-aliased `MulAdd` path's `%rdx`) are
    /// never folded.
    fn cell(&self, ptr: &str) -> String {
        if self.tape_base {
            if self.fold && ptr == "%rbx" && self.deferred != 0 {
                format!("{}({ptr},%rbp)", self.deferred)
            } else {
                format!("({ptr},%rbp)")
            }
        } else {
            format!("tape({ptr})")
        }
    }

    /// Address a cell `offset` cells from the current one on the aliased tape.
    ///
    /// The four-copy mapping makes every wrapped offset a legal signed
    /// displacement, so no pointer copy is needed. `deferred` is normally zero
    /// at a loop boundary; including it keeps the helper correct if a caller
    /// has a pending fold.
    fn alias_cell(&self, offset: i32) -> String {
        let disp = canonical_disp(offset + self.deferred);
        indexed("%rbx", disp)
    }

    /// Emit the deferred pointer movement, leaving `%rbx` canonical again.
    ///
    /// Only plain `addw` is used: the 16-bit add wraps exactly like the tape
    /// mask, which `leal` plus a mask would not preserve on this path (and the
    /// flush must always be inside the alias window). A zero displacement needs
    /// no instruction, so a flush at a clean boundary is free.
    fn flush(&mut self, depth: usize) {
        if self.fold && self.deferred != 0 {
            match self.deferred {
                1 => self.line(depth, "incw\t%bx"),
                -1 => self.line(depth, "decw\t%bx"),
                delta => self.line(depth, &format!("addw\t${delta}, %bx")),
            }
        }
        self.deferred = 0;
    }

    /// Store zero to the cell `offset` cells from the current one.
    ///
    /// `offset` is signed and wrapping, exactly like a `MulAdd` target. The
    /// current cell is not changed, and a pending deferred pointer movement is
    /// preserved for the caller's next access.
    fn emit_clear_at(&mut self, offset: i32, cfg: &Config, depth: usize) {
        let mask = cfg.semantics.tape_mask();
        if self.tape_alias {
            let disp = canonical_disp(offset + self.deferred);
            self.line(
                depth,
                &format!("movb\t{}, {}", self.zero(), indexed("%rbx", disp)),
            );
        } else if mask == 0xFFFF {
            self.line(depth, "movl\t%ebx, %edx");
            self.line(depth, &format!("addw\t${}, %dx", offset as i16));
            let target = if self.tape_base {
                "(%rdx,%rbp)"
            } else {
                "tape(%rdx)"
            };
            self.line(depth, &format!("movb\t{}, {target}", self.zero()));
        } else {
            self.line(depth, &format!("leal\t{offset}(%rbx), %edx"));
            self.line(depth, &format!("andl\t${mask}, %edx"));
            let target = if self.tape_base {
                "(%rdx,%rbp)"
            } else {
                "tape(%rdx)"
            };
            self.line(depth, &format!("movb\t{}, {target}", self.zero()));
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
            if self.fold {
                let delta = i32::from(delta);
                // A move that can not itself be a disp8 is not worth folding:
                // flush the pending offset, then do the move directly. `addw`
                // keeps the 16-bit wrap, unlike `leal`.
                if !(-128..=127).contains(&delta) {
                    self.flush(depth);
                    self.line(depth, &format!("addw\t${delta}, %bx"));
                    return;
                }
                // Only every cell between the two states must stay inside the
                // disp8 window. Crossing it means flushing the old displacement
                // first, after which the move fits again.
                if !(-128..=127).contains(&(self.deferred + delta)) {
                    self.flush(depth);
                }
                self.deferred = canonical_disp(self.deferred + delta);
            } else if self.compact_moves && delta == 1 {
                // One byte shorter than `addw $1`, and the 16-bit increment
                // wraps at 65,536 exactly like the tape mask.
                self.line(depth, "incw\t%bx");
            } else if self.compact_moves && delta == -1 {
                self.line(depth, "decw\t%bx");
            } else {
                // On a full 65,536-cell tape `ebx` only ever holds 0..65535, so
                // a 16-bit add wraps exactly like the mask.
                self.line(depth, &format!("addw\t${delta}, %bx"));
            }
        } else {
            self.line(depth, &format!("leal\t{delta}(%rbx), %ebx"));
            self.line(depth, &format!("andl\t${mask}, %ebx"));
        }
    }

    /// Emit an `Loop` whose body advances the pointer by a fixed stride while
    /// distributing the control byte into neighbouring cells.
    fn emit_loop(&mut self, src: u32, body: &[Op], cfg: &Config, depth: usize) {
        let top = self.label();
        if cfg.trace.is_none() {
            // Rotate: test at the bottom, so an iteration costs one
            // conditional branch instead of a jmp plus a test.
            let test = self.label();
            // Both paths into the test (the initial `jmp` and the fall-through
            // after the body) must see a canonical pointer, and the back edge
            // enters `top` with that same canonical state.
            self.flush(depth);
            // A stride loop that distributes the control byte into a few
            // neighbours is the hot shape in `life`. Keep the control in a
            // register across the back edge instead of storing it and loading
            // it again; the full tape alias makes the neighbouring cells plain
            // displacements.
            if self.tape_alias
                && let Some((stride, sources)) = distribute_shape(body)
            {
                self.emit_distribute(stride, sources, cfg, depth);
                return;
            }
            // A body that definitely leaves the tested cell zero cannot loop:
            // guard it once and drop the back-edge test.
            if loop_runs_once(body, i64::from(cfg.semantics.tape_cells)).is_some() {
                let end = self.label();
                let text = format!("cmpb\t$0, {}", self.cell("%rbx"));
                self.line(depth, &text);
                self.line(depth, &format!("je\t{end}"));
                self.emit_ops(body, cfg, depth);
                self.flush(depth);
                self.line(depth, &format!("{end}:"));
                return;
            }
            let aligned =
                self.align > 0 && body.len() == 1 && matches!(body[0].kind, Kind::Move(_))
                    || self.align_compact > 0 && body.len() <= 3;
            if !aligned {
                // Peel the guard into the fall-through path instead of
                // jumping to it. Loop invocations with a small trip count save
                // the entry jump; the bottom test remains the back edge.
                let end = self.label();
                let text = format!("cmpb\t$0, {}", self.cell("%rbx"));
                self.line(depth, &text);
                self.line(depth, &format!("je\t{end}"));
                self.line(depth, &format!("{top}:"));
                self.emit_ops(body, cfg, depth);
                self.flush(depth);
                let text = format!("cmpb\t$0, {}", self.cell("%rbx"));
                self.line(depth, &text);
                self.line(depth, &format!("jne\t{top}"));
                self.line(depth, &format!("{end}:"));
            } else {
                self.line(depth, &format!("jmp\t{test}"));
                // Wide scans (`[>>>>>>]`) stay ordinary loops and are usually
                // the hottest loops in an interpreter; align just these tight
                // bodies, not every loop, so the padding is paid where it
                // matters.
                if body.len() == 1 && matches!(body[0].kind, Kind::Move(_)) {
                    self.align_here(depth);
                }
                if self.align_compact > 0 && body.len() <= 3 {
                    let text = format!(".p2align {}", self.align_compact);
                    self.line(depth, &text);
                }
                self.line(depth, &format!("{top}:"));
                self.emit_ops(body, cfg, depth);
                self.flush(depth);
                self.line(depth, &format!("{test}:"));
                let text = format!("cmpb\t$0, {}", self.cell("%rbx"));
                self.line(depth, &text);
                self.line(depth, &format!("jne\t{top}"));
            }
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

    /// Emit the register-carrying form of a [`distribute_shape`] loop.
    ///
    /// The control byte is decremented once and used by the source-0
    /// `MulAdd`, whose target is the next iteration's control cell. Keeping
    /// that value in `%dl` across the back edge removes the store→load chain
    /// the generic rotated loop pays on every iteration.
    fn emit_distribute(&mut self, stride: i16, sources: usize, cfg: &Config, depth: usize) {
        let top = self.label();
        let test = self.label();
        let done = self.label();
        let stride32 = i32::from(stride);
        let aligned = self.align > 0;

        if aligned {
            self.line(depth, &format!("jmp\t{test}"));
            self.align_here(depth);
        } else {
            self.line(depth, &format!("movzbl\t{}, %edx", self.alias_cell(0)));
            self.line(depth, "testb\t%dl, %dl");
            self.line(depth, &format!("je\t{done}"));
        }
        self.line(depth, &format!("{top}:"));
        self.line(depth, "subb\t$1, %dl");

        // Source 0 is the control cell; its target is the next control.
        let target = self.alias_cell(stride32);
        self.line(depth, &format!("movzbl\t{target}, %eax"));
        self.line(depth, "addb\t%dl, %al");
        self.line(depth, &format!("movb\t%al, {target}"));

        for source in 1..sources {
            let source = source as i32;
            self.line(depth, &format!("movzbl\t{}, %ecx", self.alias_cell(source)));
            let target = self.alias_cell(stride32 + source);
            self.line(depth, &format!("addb\t%cl, {target}"));
        }

        // The value written to the first target is the next control.
        self.line(depth, "movb\t%al, %dl");
        // Clear the contiguous source cells; pack up to four into wider
        // stores where the alignment-free x86 allows it.
        match sources {
            4 => self.line(depth, &format!("movl\t$0, {}", indexed("%rbx", 0))),
            3 => {
                self.line(depth, &format!("movw\t$0, {}", indexed("%rbx", 0)));
                self.line(depth, &format!("movb\t$0, {}", indexed("%rbx", 2)));
            }
            2 => self.line(depth, &format!("movw\t$0, {}", indexed("%rbx", 0))),
            _ => {
                for source in 0..sources {
                    self.emit_clear_at(source as i32, cfg, depth);
                }
            }
        }
        self.line(depth, &format!("addw\t${stride}, %bx"));
        self.line(depth, "testb\t%dl, %dl");
        self.line(depth, &format!("jne\t{top}"));
        if aligned {
            self.line(depth, &format!("jmp\t{done}"));
            self.line(depth, &format!("{test}:"));
            self.line(depth, &format!("movzbl\t{}, %edx", self.alias_cell(0)));
            self.line(depth, "testb\t%dl, %dl");
            self.line(depth, &format!("je\t{done}"));
            self.line(depth, &format!("jmp\t{top}"));
        }
        self.line(depth, &format!("{done}:"));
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
                // when a chunk contains a zero. One shared routine keeps the
                // expansion out of every call site.
                self.scan_fwd_used = true;
                self.line(depth, "call\t.Lscan_fwd0");
                return;
            }
            if target == 0 && stride32 == -1 {
                self.scan_bwd_used = true;
                self.line(depth, "call\t.Lscan_bwd0");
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

    /// A rotated scalar scan, correct for every tape size.
    fn emit_scan_scalar(&mut self, stride: i16, target: u8, cfg: &Config, depth: usize) {
        let top = self.label();
        let test = self.label();
        self.line(depth, &format!("jmp\t{test}"));
        self.align_here(depth);
        self.line(depth, &format!("{top}:"));
        self.emit_pointer_step(stride, cfg, depth);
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
            self.line(
                depth,
                &format!("cmpb\t${target}, {}", indexed("%rbx", offset)),
            );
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

    fn emit_ops(&mut self, ops: &[Op], cfg: &Config, depth: usize) {
        let mask = cfg.semantics.tape_mask();

        let mut op_index = 0;
        while op_index < ops.len() {
            let op = &ops[op_index];
            let mut consumed = 1;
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
                    if *value == 0 && self.fold && self.tape_alias && op_index + 1 < ops.len() {
                        consumed = self.emit_zero_run(ops, op_index, depth);
                    } else {
                        let source = if *value == 0 {
                            self.zero().to_string()
                        } else {
                            format!("${value}")
                        };
                        let text = format!("movb\t{source}, {}", self.cell("%rbx"));
                        self.line(depth, &text);
                    }
                }
                Kind::Clear => {
                    if self.fold && self.tape_alias && op_index + 1 < ops.len() {
                        consumed = self.emit_zero_run(ops, op_index, depth);
                    } else {
                        let text = format!("movb\t{}, {}", self.zero(), self.cell("%rbx"));
                        self.line(depth, &text);
                    }
                }
                Kind::GuardedClear(offsets) => {
                    let skip = self.label();
                    let text = format!("cmpb\t$0, {}", self.cell("%rbx"));
                    self.line(depth, &text);
                    self.line(depth, &format!("je\t{skip}"));
                    for offset in offsets {
                        self.emit_clear_at(i32::from(*offset as i16), cfg, depth);
                    }
                    let text = format!(
                        "movb\t{}, {}\t# clear control",
                        self.zero(),
                        self.cell("%rbx")
                    );
                    self.line(depth, &text);
                    self.line(depth, &format!("{skip}:"));
                }
                Kind::Move(delta) => {
                    self.emit_pointer_step(*delta as i16, cfg, depth);
                }
                Kind::MulAdd(moves) => {
                    if self.tape_alias {
                        // The four-way mapping makes the wrapped target a
                        // signed displacement: no per-target pointer copy. The
                        // source and every target are offset by the folded
                        // pointer state, and the final displacement is
                        // canonicalised so it never leaves the alias window.
                        let source = self.cell("%rbx");
                        self.line(depth, &format!("movzbl\t{source}, %ecx\t# source value"));
                        let mut cached_factor: Option<u8> = None;
                        for (offset, factor) in moves {
                            // `*offset` is a wrapping `u16`: reinterpret it as
                            // `i16` (65535 -> -1) before adding the folded
                            // displacement, never format it as a positive u16.
                            let disp = canonical_disp(i32::from(*offset as i16) + self.deferred);
                            let target = indexed("%rbx", disp);
                            if *factor == 1 {
                                self.line(depth, &format!("addb\t%cl, {target}"));
                            } else if self.signed_imul && *factor == 255 {
                                // `-1`: one byte shorter than multiply + add.
                                self.line(depth, &format!("subb\t%cl, {target}"));
                            } else {
                                if cached_factor != Some(*factor) {
                                    let text = imul_imm(*factor, self.signed_imul);
                                    self.line(depth, &text);
                                    cached_factor = Some(*factor);
                                }
                                self.line(depth, &format!("addb\t%al, {target}"));
                            }
                        }
                        // Only after every target has read the original value.
                        self.line(
                            depth,
                            &format!("movb\t{}, {source}\t# clear source", self.zero()),
                        );
                    } else {
                        let text = format!("movzbl\t{}, %ecx", self.cell("%rbx"));
                        self.line(depth, &text);
                        let mut cached_factor: Option<u8> = None;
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
                            } else if self.signed_imul && *factor == 255 {
                                self.line(depth, &format!("subb\t%cl, {target}"));
                            } else {
                                if cached_factor != Some(*factor) {
                                    let text = imul_imm(*factor, self.signed_imul);
                                    self.line(depth, &text);
                                    cached_factor = Some(*factor);
                                }
                                self.line(depth, &format!("addb\t%al, {target}"));
                            }
                        }
                        let text = format!("movb\t{}, {}", self.zero(), self.cell("%rbx"));
                        self.line(depth, &text);
                    }
                }
                Kind::TableAdd(tables) => {
                    // The control value indexes every table; read it once,
                    // before any target is written. `%ecx` holds it and `%r11`
                    // the current table base on the non-aliased path.
                    let source = self.cell("%rbx");
                    self.line(depth, &format!("movzbl\t{source}, %ecx\t# control value"));
                    // A zero control value means the original loop never ran,
                    // so the whole nest is a no-op: skip the table loads and
                    // the clear. Many call sites see zero most of the time.
                    let skip = self.label();
                    self.line(depth, "testb\t%cl, %cl");
                    self.line(depth, &format!("je\t{skip}"));
                    for (offset, table) in tables {
                        let (index, bitmap_value) = self.intern_table(table);
                        let target = if self.tape_alias {
                            // The four-way alias makes the wrapped target a
                            // signed displacement, exactly as for `MulAdd`.
                            let disp = canonical_disp(i32::from(*offset as i16) + self.deferred);
                            indexed("%rbx", disp)
                        } else {
                            // Mirror `MulAdd`'s non-aliased pointer arithmetic.
                            if mask == 0xFFFF {
                                self.line(depth, "movl\t%ebx, %edx");
                                self.line(depth, &format!("addw\t${}, %dx", *offset as i16));
                            } else {
                                self.line(depth, &format!("leal\t{}(%rbx), %edx", *offset as i16));
                                self.line(depth, &format!("andl\t${mask}, %edx"));
                            }
                            self.cell("%rdx")
                        };
                        if let Some(value) = bitmap_value {
                            self.line(depth, &format!("btl\t%ecx, .Lconst_{index}(%rip)"));
                            match value {
                                1 => self.line(depth, "setc\t%al"),
                                255 => self.line(depth, "sbbl\t%eax, %eax"),
                                _ => {
                                    self.line(depth, "sbbl\t%eax, %eax");
                                    self.line(depth, &format!("andb\t${value}, %al"));
                                }
                            }
                        } else if self.tape_alias {
                            // The binary is non-PIE, so the table label is a
                            // 32-bit absolute displacement and needs no base
                            // register or `leaq`.
                            self.line(depth, &format!("movzbl\t.Lconst_{index}(,%rcx), %eax"));
                        } else {
                            self.line(depth, &format!("leaq\t.Lconst_{index}(%rip), %r11"));
                            self.line(depth, "movzbl\t(%r11,%rcx), %eax");
                        }
                        self.line(depth, &format!("addb\t%al, {target}"));
                    }
                    self.line(depth, &format!("movb\t$0, {source}\t# clear control"));
                    self.line(depth, &format!("{skip}:"));
                }
                // `flush_out` (and `refill_in` in the `In` branch) preserve
                // %rbx and %rbp, so a folded displacement may safely stay
                // pending across any of the I/O operations.
                Kind::Out => {
                    if self.out_helper {
                        self.flush(depth);
                        self.out_cur_used = true;
                        self.line(depth, "call\tout_cur");
                    } else {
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
                }
                Kind::OutConst(bytes) => {
                    // Any buffered `Out` bytes must reach stdout before this
                    // direct write, or the program's output would be reordered.
                    if self.uses_out {
                        self.line(depth, "call\tflush_out");
                    }
                    let index = self.intern_const(bytes);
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
                    if self.in_helper {
                        self.flush(depth);
                        self.in_cur_used = true;
                        self.line(depth, "call\tin_cur");
                    } else {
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
                            let text =
                                format!("movb\t{}, {}\t# EOF", self.zero(), self.cell("%rbx"));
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
                        // Every scan routine updates `%ebx` itself (and assumes
                        // it is canonical), so it neither starts from a folded
                        // displacement nor leaves one behind.
                        self.flush(depth);
                        let fold = self.fold;
                        self.fold = false;
                        self.emit_fast_scan(*stride, *target, cfg, depth);
                        self.fold = fold;
                    }
                }
            }

            // Body operations carry their own trace points, and the loop test
            // is traced above, so `Loop` and its `Scan` lowering add none here.
            if consumed == 1 && !matches!(op.kind, Kind::Loop(_) | Kind::Scan { .. }) {
                self.trace_point(op.src, cfg, depth);
            }
            op_index += consumed;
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
            for (index, blob) in self.consts.iter().enumerate() {
                text.push_str(&format!(".Lconst_{index}:\n"));
                match blob {
                    ConstBlob::Full(bytes) => append_bytes(&mut text, bytes),
                    ConstBlob::Bitmap { bitmap, .. } => append_bytes(&mut text, bitmap),
                }
            }
        }
        if self.tape_alias {
            // The diagnostic doubles as the NUL-terminated memfd name.
            text.push_str("\n\t.section .rodata\n.Ltape_diag:\n");
            append_bytes(&mut text, ALIAS_DIAG.as_bytes());
            text.push_str("\t.byte\t0\n");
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
        assert!(asm.contains("incb\t(%rbx,%rbp)"));
        assert!(asm.contains("incw\t%bx"));
        assert!(!asm.contains("andl\t$65535"));
        assert!(asm.contains("call\tflush_out"));
        assert!(asm.contains("syscall"));
    }

    #[test]
    fn unit_adds_use_inc_and_dec() {
        let asm = asm_for("+>-");
        assert!(asm.contains("incb\t(%rbx,%rbp)"));
        assert!(asm.contains("decb\t(%rbx,%rbp)"));
        assert!(!asm.contains("addb\t$1, (%rbx,%rbp)"));
        assert!(!asm.contains("addb\t$-1, (%rbx,%rbp)"));

        // Every other delta keeps the signed imm8 form. Build the ops directly:
        // `-O0` lowering emits one `Add(1)` per `+`, and the fold pass would
        // remove an input-free `-O1` program entirely.
        let other = asm_ops(
            &[ir::Op::new(Kind::Add(3), 0), ir::Op::new(Kind::Add(254), 0)],
            &Config::default(),
        );
        assert!(other.contains("addb\t$3, (%rbx,%rbp)"));
        assert!(other.contains("addb\t$-2, (%rbx,%rbp)"));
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
        assert!(asm.contains("testl\t%eax, %eax"));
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
        assert!(!asm.contains("andl\t$65535"));
        assert!(asm.contains("movl\t%ebx, %edx"));
        assert!(asm.contains("addw\t$1, %dx"));
        assert!(asm.contains("addb\t%cl, (%rdx,%rbp)"));
        assert!(!asm.contains(".Ltape_diag:"));
        assert!(!asm.contains(".Ltape_diag:"));
    }

    #[test]
    fn full_tape_muladd_uses_displaced_stores() {
        let ops = alias_mul_add(vec![(1, 1), (2, 3), (65535, 1), (0, 1)]);
        let asm = asm_ops(&ops, &Config::default());

        assert!(asm.contains("movzbl\t(%rbx,%rbp), %ecx"));
        // Factor one is a direct byte add; larger factors scale `ecx` first.
        assert!(asm.contains("addb\t%cl, 1(%rbx,%rbp)"));
        assert!(asm.contains("imull\t$3, %ecx, %eax"));
        assert!(asm.contains("addb\t%al, 2(%rbx,%rbp)"));
        // 65535 is -1 as a signed 16-bit displacement, reaching the last cell
        // through the copy before the current one.
        assert!(asm.contains("addb\t%cl, -1(%rbx,%rbp)"));
        // Offset zero still adds, then the source is cleared last.
        assert!(asm.contains("addb\t%cl, (%rbx,%rbp)"));
        assert!(asm.contains("movb\t$0, (%rbx,%rbp)"));

        // No per-target pointer arithmetic on the alias path.
        assert!(!asm.contains("movl\t%ebx, %edx"));
        assert!(!asm.contains("addw\t$1, %dx"));
        assert!(!asm.contains("andl\t$65535"));
    }

    #[test]
    fn muladd_reads_the_source_before_zeroing_it() {
        let ops = alias_mul_add(vec![(0, 1), (1, 2)]);
        let asm = asm_ops(&ops, &Config::default());

        let read = asm.find("movzbl\t(%rbx,%rbp), %ecx").expect("source read");
        let add = asm.find("addb\t%cl, (%rbx,%rbp)").expect("in-place target");
        let clear = asm.find("movb\t$0, (%rbx,%rbp)").expect("source clear");
        assert!(read < add && add < clear, "{asm}");
    }

    #[test]
    fn table_add_has_a_zero_control_fast_path() {
        // The hand-built op keeps the pass from replacing all-zero tables with
        // a `Clear`; codegen must still show the intended shape.
        let table = vec![0u8; 256];
        let ops = vec![ir::Op::new(
            Kind::TableAdd(vec![(1, table.clone()), (2, table)]),
            0,
        )];
        let asm = asm_ops(&ops, &Config::default());

        let read = asm.find("movzbl\t(%rbx,%rbp), %ecx").expect("control read");
        let test = asm.find("testb\t%cl, %cl").expect("zero test");
        let branch = asm.find("je\t.Lprogram_0").expect("fast-path branch");
        let load = asm.find("movzbl\t(%r11,%rcx), %eax").expect("table load");
        let add = asm.find("addb\t%al, (%rdx,%rbp)").expect("table add");
        let clear = asm.find("movb\t$0, (%rbx,%rbp)").expect("control clear");
        assert!(
            read < test && test < branch && branch < load && load < add && add < clear,
            "{asm}"
        );
        assert!(asm.contains(".Lprogram_0:"));
        assert!(
            asm.contains("movl\t%ebx, %edx"),
            "non-aliased target pointer"
        );
    }

    #[test]
    fn a_large_table_add_uses_the_aliased_tape() {
        // Enough table targets to select the same four-way alias the `MulAdd`
        // path uses; the target becomes a plain displacement.
        let tables: Vec<(u16, Vec<u8>)> = (1..=MUL_ADD_ALIAS_THRESHOLD as u16)
            .map(|offset| (offset, vec![0u8; 256]))
            .collect();
        let ops = vec![ir::Op::new(Kind::TableAdd(tables), 0)];
        let asm = asm_ops(&ops, &Config::default());

        assert!(asm.contains("movl\t$319, %eax"), "alias prelude selected");
        assert!(asm.contains("movzbl\t.Lconst_0(,%rcx), %eax"));
        assert!(asm.contains("addb\t%al, 1(%rbx,%rbp)"));
        assert!(!asm.contains("leaq\t.Lconst_0(%rip), %r11"));
    }

    #[test]
    fn the_alias_prelude_maps_four_copies() {
        let asm = asm_ops(&alias_mul_add(vec![(1, 1)]), &Config::default());
        assert!(asm.contains("movl\t$319, %eax"));
        assert!(asm.contains("movl\t$77, %eax"));
        assert!(asm.contains("movl\t$262144, %esi"));
        assert!(asm.contains("leaq\t.Ltape_diag(%rip), %rdi"));
        assert!(asm.contains(".Ltape_diag:"));
        assert!(!asm.contains(".Ltape_setup_close"));
        assert!(asm.contains("movq\t%r12, %rdi"));
        // Four MAP_SHARED|MAP_FIXED copies from one mapping loop, then the
        // centred base.
        assert_eq!(asm.matches("movl\t$0x11, %r10d").count(), 1);
        assert!(asm.contains(".Ltape_setup_map:"));
        assert!(asm.contains("cmpl\t$4, %ebx"));
        assert!(asm.contains("jne\t.Ltape_setup_map"));
        assert!(asm.contains("leaq\t65536(%r12), %rbp"));
        // Failure aborts; the displaced stores must never run on `.bss`.
        assert!(asm.contains(".Ltape_setup_fallback:"));
        assert!(asm.contains(".Ltape_diag:"));
        assert!(!asm.contains("leaq\ttape(%rip), %rbp"));
    }

    #[test]
    fn small_programs_do_not_pay_for_the_alias() {
        let asm = asm_for("+>+");
        assert!(asm.contains("leaq\ttape(%rip), %rbp"));
        assert!(!asm.contains("movl\t$319, %eax"));
        assert!(!asm.contains(".Ltape_diag:"));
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
        assert!(asm.contains("movzbl\t(%rbx,%rbp), %ecx"));
        assert!(asm.contains("addb\t%cl, 1(%rbx,%rbp)"));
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
        assert!(!asm.contains("leaq\ttape(%rip), %rbp"));
    }

    #[test]
    fn small_muladd_programs_keep_the_bss_path() {
        let asm = emit_asm("<,[>+<-]>.", &Config::default());
        assert!(asm.contains("leaq\ttape(%rip), %rbp"));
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
        assert!(!asm.contains(".Ltape_diag:"));
        assert!(!asm.contains("65536"));
        assert!(asm.contains("leal\t1(%rbx), %edx"));
        assert!(asm.contains("andl\t$15, %edx"));
        assert!(asm.contains("addb\t%cl, (%rdx,%rbp)"));
        assert!(asm.contains("movb\t$0, (%rbx,%rbp)"));
    }

    #[test]
    fn traced_full_tape_muladd_keeps_the_pointer_copy() {
        let ops = vec![ir::Op::new(Kind::MulAdd(vec![(1, 1)]), 0)];
        let asm = asm_ops(&ops, &trace_cfg());

        assert!(!asm.contains("memfd_create"));
        assert!(!asm.contains(".Ltape_diag:"));
        assert!(!asm.contains("(%rbx,%rbp)"));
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
    }

    #[test]
    fn untraced_programs_use_a_tape_base_register() {
        let plain = asm_for("+>+");
        // No MulAdd targets: the program keeps the plain .bss base.
        assert!(plain.contains("leaq\ttape(%rip), %rbp"));
        assert!(!plain.contains("addq\t$65536, %rbp"));
        assert!(plain.contains("(%rbx,%rbp)"));

        // Enough MulAdd targets: rbp points at the middle alias copy.
        let alias = asm_ops(&alias_mul_add(vec![(1, 1)]), &Config::default());
        assert!(alias.contains("leaq\t65536(%r12), %rbp"));
        assert!(alias.contains("(%rbx,%rbp)"));

        let traced = emit_asm("+>+", &trace_cfg());
        assert!(traced.contains("tape(%rbx)"));
        assert!(!traced.contains("(%rbx,%rbp)"));
        assert!(!traced.contains("leaq\ttape(%rip), %rbp"));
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
        assert!(asm.contains(".Lscan_fwd0:"));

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
        assert!(back.contains("movdqu\t-15(%rbx,%rbp), %xmm0"));
        assert!(back.contains("bsrl\t%eax, %eax"));
        assert!(back.contains("addw\t$-1, %bx"));
    }

    #[test]
    fn scan_inlining_is_size_gated() {
        // At the limit every site calls the shared SSE routine, emitted once.
        let fast = asm_ops(&repeated_scans(SCAN_INLINE_SITE_LIMIT), &Config::default());
        assert_eq!(fast.matches(".Lscan_fwd0:").count(), 1);
        assert_eq!(fast.matches("pcmpeqb\t%xmm1, %xmm0").count(), 1);
        assert_eq!(fast.matches("pmovmskb\t%xmm0, %eax").count(), 1);
        assert_eq!(
            fast.matches("call\t.Lscan_fwd0").count(),
            SCAN_INLINE_SITE_LIMIT
        );

        // One site over the limit switches every scan to the scalar loop.
        let scalar = asm_ops(
            &repeated_scans(SCAN_INLINE_SITE_LIMIT + 1),
            &Config::default(),
        );
        assert!(!scalar.contains("pcmpeqb"), "{scalar}");
        assert!(!scalar.contains("pmovmskb"), "{scalar}");
        assert!(!scalar.contains(".Lscan_fwd0"), "{scalar}");
        assert_eq!(
            scalar.matches("cmpb\t$0, (%rbx,%rbp)").count(),
            SCAN_INLINE_SITE_LIMIT + 1
        );
        // The scalar scan uses the compact one-byte pointer step on a full tape.
        assert!(scalar.contains("incw\t%bx"));
    }

    #[test]
    fn large_programs_use_scalar_scans() {
        // A single scan would inline, but the program is over the op budget.
        let mut ops = repeated_scans(1);
        ops.extend((0..LARGE_PROGRAM_OPS).map(|_| ir::Op::new(Kind::Clear, 0)));
        let asm = asm_ops(&ops, &Config::default());

        assert!(!asm.contains("pcmpeqb"), "{asm}");
        assert!(asm.contains("cmpb\t$0, (%rbx,%rbp)"));
        assert!(asm.contains("incw\t%bx"));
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
        assert!(asm.contains("cmpb\t$0, 63(%rbx,%rbp)"));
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
        assert!(back.contains("cmpb\t$0, -63(%rbx,%rbp)"));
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
    fn recognizes_the_distribute_loop() {
        // `life`'s hot shape: decrement the control, distribute it into two
        // neighbours, advance by four.
        let ops = ir::build("+[-[->>>>+<<<<]>[->>>>+<<<<]>>>],.", &Config::default()).unwrap();
        let body = ops
            .iter()
            .find_map(|op| match &op.kind {
                Kind::Loop(body) => Some(body),
                _ => None,
            })
            .expect("the outer loop survives");
        assert_eq!(distribute_shape(body), Some((4, 2)));
    }

    #[test]
    fn distributes_with_a_register_carried_control() {
        // Force the aliased-tape path with enough MulAdd targets, then emit the
        // shape directly. The control must stay in %dl across the back edge.
        let mut ops = Vec::new();
        for _ in 0..40 {
            ops.push(ir::Op::new(Kind::MulAdd(vec![(1, 1)]), 0));
        }
        ops.push(ir::Op::new(
            Kind::Loop(vec![
                ir::Op::new(Kind::Add(255), 0),
                ir::Op::new(Kind::MulAdd(vec![(4, 1)]), 0),
                ir::Op::new(Kind::Move(1), 0),
                ir::Op::new(Kind::MulAdd(vec![(4, 1)]), 0),
                ir::Op::new(Kind::Move(3), 0),
            ]),
            0,
        ));
        ops.push(ir::Op::new(Kind::In, 0));

        let asm = asm_ops(&ops, &Config::default());
        assert!(asm.contains("subb\t$1, %dl"), "{asm}");
        assert!(asm.contains("movb\t%al, %dl"), "{asm}");
        assert!(asm.contains("addw\t$4, %bx"), "{asm}");
        // The generic rotated loop would decrement the tape cell in memory.
        assert!(!asm.contains("decb\t(%rbx,%rbp)"), "{asm}");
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

    #[test]
    fn folded_displacements_are_canonical_signed_16_bit_values() {
        assert_eq!(canonical_disp(0), 0);
        assert_eq!(canonical_disp(65_535), -1);
        assert_eq!(canonical_disp(-1), -1);
        assert_eq!(canonical_disp(32_767), 32_767);
        assert_eq!(canonical_disp(32_768), -32_768);
        assert_eq!(canonical_disp(65_536), 0);
        assert_eq!(canonical_disp(-32_769), 32_767);
    }

    #[test]
    fn folded_moves_cross_to_and_flush_at_the_disp8_boundary() {
        // Alias gate first, so folding is on for the moves that follow.
        let mut ops = alias_mul_add(vec![(1, 1)]);
        // 5 + 5 + 5 fits, so only one 15-byte flush is needed when 200 pushes
        // the pending displacement out of the signed 8-bit range.
        for _ in 0..3 {
            ops.push(ir::Op::new(Kind::Move(5), 0));
        }
        ops.push(ir::Op::new(Kind::Move(200), 0));
        let asm = asm_ops(&ops, &Config::default());

        assert!(asm.contains("addw\t$15, %bx"), "{asm}");
        assert!(asm.contains("addw\t$200, %bx"), "{asm}");
        // Individual moves were folded, not emitted one at a time.
        assert!(!asm.contains("addw\t$5, %bx"), "{asm}");
        assert!(!asm.contains("addw\t$10, %bx"), "{asm}");

        // Two 100-cell moves can not both fit in the pending displacement:
        // the first is flushed before the second is folded.
        let mut crossing = alias_mul_add(vec![(1, 1)]);
        crossing.push(ir::Op::new(Kind::Move(100), 0));
        crossing.push(ir::Op::new(Kind::Move(100), 0));
        let asm = asm_ops(&crossing, &Config::default());
        assert_eq!(asm.matches("addw\t$100, %bx").count(), 1, "{asm}");
    }

    #[test]
    fn loops_flush_the_folded_pointer_on_both_paths_to_the_test() {
        let mut ops = alias_mul_add(vec![(1, 1)]);
        ops.push(ir::Op::new(Kind::Move(3), 0));
        ops.push(ir::Op::new(
            Kind::Loop(vec![
                ir::Op::new(Kind::Move(2), 0),
                ir::Op::new(Kind::Add(3), 0),
            ]),
            0,
        ));
        let asm = asm_ops(&ops, &Config::default());

        // The entry flush and the body-end flush.
        assert!(asm.contains("addw\t$3, %bx"), "{asm}");
        assert!(asm.contains("addw\t$2, %bx"), "{asm}");
        // The body reads its cell through the folded displacement, while the
        // rotated test reads the canonical cell it re-enters at.
        assert!(asm.contains("addb\t$3, 2(%rbx,%rbp)"), "{asm}");
        assert!(asm.contains("cmpb\t$0, (%rbx,%rbp)"), "{asm}");
    }

    #[test]
    fn folded_muladd_targets_normalise_wrapped_offsets() {
        let mut ops = alias_mul_add(vec![(1, 1)]);
        ops.push(ir::Op::new(Kind::Move(5), 0));
        // -1 (65535) and 0 relative to a pointer already 5 cells ahead.
        ops.push(ir::Op::new(Kind::MulAdd(vec![(65_535, 1), (0, 1)]), 0));
        let asm = asm_ops(&ops, &Config::default());

        assert!(asm.contains("movzbl\t5(%rbx,%rbp), %ecx"), "{asm}");
        assert!(asm.contains("addb\t%cl, 4(%rbx,%rbp)"), "{asm}");
        assert!(asm.contains("addb\t%cl, 5(%rbx,%rbp)"), "{asm}");
        assert!(!asm.contains("65535("), "{asm}");
    }

    #[test]
    fn scans_flush_the_folded_pointer_and_keep_their_own_steps() {
        let mut ops = alias_mul_add(vec![(1, 1)]);
        ops.push(ir::Op::new(Kind::Move(7), 0));
        ops.push(ir::Op::new(
            Kind::Scan {
                stride: 1,
                target: 0,
            },
            0,
        ));
        ops.push(ir::Op::new(Kind::Add(3), 0));
        let asm = asm_ops(&ops, &Config::default());

        // Flush at the scan boundary, then the scan addresses the canonical
        // pointer and updates it itself.
        assert!(asm.contains("addw\t$7, %bx"), "{asm}");
        assert!(asm.contains("movdqu\t(%rbx,%rbp), %xmm0"), "{asm}");
        // The add after the scan starts from displacement zero again.
        assert!(asm.contains("addb\t$3, (%rbx,%rbp)"), "{asm}");
    }

    #[test]
    fn folding_is_disabled_outside_the_untraced_aliased_full_tape() {
        let ops = vec![ir::Op::new(Kind::Move(1), 0), ir::Op::new(Kind::Set(1), 0)];

        // Full tape without enough `MulAdd` targets: no alias, no folding.
        let plain = asm_ops(&ops, &Config::default());
        assert!(plain.contains("incw\t%bx"), "{plain}");
        assert!(plain.contains("movb\t$1, (%rbx,%rbp)"), "{plain}");
        assert!(!plain.contains("movb\t$1, 1(%rbx,%rbp)"), "{plain}");

        // A narrow tape keeps the masked pointer and never folds.
        let small_cfg = Config {
            semantics: crate::config::Semantics {
                tape_cells: 16,
                ..crate::config::Semantics::default()
            },
            ..Config::default()
        };
        let small = asm_ops(&ops, &small_cfg);
        assert!(small.contains("leal\t1(%rbx), %ebx"), "{small}");
        assert!(small.contains("andl\t$15, %ebx"), "{small}");
        assert!(small.contains("movb\t$1, (%rbx,%rbp)"), "{small}");

        // The tracer keeps the absolute tape and emits the move directly.
        let traced = asm_ops(&ops, &trace_cfg());
        assert!(traced.contains("incw\t%bx"), "{traced}");
        assert!(traced.contains("movb\t$1, tape(%rbx)"), "{traced}");
    }

    #[test]
    fn folding_is_gated_to_small_programs() {
        // A small aliased program still folds: the three +5 moves collapse
        // into a single +15 flush.
        let mut folds = alias_mul_add(vec![(1, 1)]);
        for _ in 0..3 {
            folds.push(ir::Op::new(Kind::Move(5), 0));
        }
        folds.push(ir::Op::new(Kind::Move(200), 0));
        assert!(crate::ir::count(&folds) <= FOLD_MAX_OPS);
        let asm = asm_ops(&folds, &Config::default());
        assert!(asm.contains("addw\t$15, %bx"), "{asm}");
        assert!(!asm.contains("addw\t$5, %bx"), "{asm}");

        // Over the cap: still aliased, but every move is emitted directly and
        // no deferred displacement reaches a cell access.
        let mut large = alias_mul_add(vec![(1, 1)]);
        for _ in 0..FOLD_MAX_OPS {
            large.push(ir::Op::new(Kind::Move(1), 0));
        }
        assert!(crate::ir::count(&large) > FOLD_MAX_OPS);
        let asm = asm_ops(&large, &Config::default());
        assert_eq!(asm.matches("incw\t%bx").count(), FOLD_MAX_OPS, "{asm}");
        assert!(!asm.contains("addw\t$4096, %bx"), "{asm}");
        // The aliased MulAdd keeps canonical displacements when folding is off.
        assert!(asm.contains("movzbl\t(%rbx,%rbp), %ecx"), "{asm}");
        assert!(asm.contains("addb\t%cl, 1(%rbx,%rbp)"), "{asm}");
    }

    /// `count` output sites, enough to select the shared output routine.
    fn repeated_out(count: usize) -> Vec<ir::Op> {
        (0..count).map(|_| ir::Op::new(Kind::Out, 0)).collect()
    }

    /// A bulk-output program: enough `Out` sites for every size gate, with
    /// `extra` appended at the end.
    fn bulk_ops(mut extra: Vec<ir::Op>) -> Vec<ir::Op> {
        let mut ops = repeated_out(64);
        ops.append(&mut extra);
        ops
    }

    #[test]
    fn shared_output_helper_is_emitted_once() {
        let asm = asm_ops(&repeated_out(70), &Config::default());

        assert_eq!(asm.matches("out_cur:").count(), 1, "{asm}");
        assert_eq!(asm.matches("call\tout_cur").count(), 70, "{asm}");
        // Only the helper performs the inline load/store/count sequence.
        assert_eq!(asm.matches("movb\t%al, (%r13)").count(), 1, "{asm}");
        assert_eq!(asm.matches("cmpq\t%r10, %r13").count(), 1, "{asm}");
        // One flush inside the helper, one at exit.
        assert_eq!(asm.matches("call\tflush_out").count(), 2, "{asm}");
        assert!(asm.contains(".Lout_cur_done:"), "{asm}");
    }

    #[test]
    fn output_helper_needs_four_sites() {
        let three = asm_ops(&repeated_out(3), &Config::default());
        assert!(!three.contains("out_cur:"), "{three}");
        assert_eq!(three.matches("movb\t%al, (%r13)").count(), 3, "{three}");

        let four = asm_ops(&repeated_out(4), &Config::default());
        assert_eq!(four.matches("out_cur:").count(), 1, "{four}");
        assert_eq!(four.matches("call\tout_cur").count(), 4, "{four}");
    }

    #[test]
    fn tracing_keeps_the_inline_output_path() {
        let asm = asm_ops(&repeated_out(70), &trace_cfg());

        assert!(!asm.contains("out_cur:"), "{asm}");
        assert_eq!(asm.matches("movb\ttape(%rbx), %al").count(), 70, "{asm}");
        assert_eq!(asm.matches("movb\t%al, (%r13)").count(), 70, "{asm}");
    }

    #[test]
    fn shared_input_helper_is_gated_to_four_sites() {
        let mut three = repeated_out(64);
        three.extend((0..3).map(|_| ir::Op::new(Kind::In, 0)));
        let three = asm_ops(&three, &Config::default());
        assert!(!three.contains("in_cur:"), "{three}");
        assert_eq!(three.matches("call\trefill_in").count(), 3, "{three}");

        let mut four = repeated_out(64);
        four.extend((0..4).map(|_| ir::Op::new(Kind::In, 0)));
        let four = asm_ops(&four, &Config::default());
        assert_eq!(four.matches("in_cur:").count(), 1, "{four}");
        assert_eq!(four.matches("call\tin_cur").count(), 4, "{four}");
        assert_eq!(four.matches("call\trefill_in").count(), 1, "{four}");
        // The helper stores through the same canonical cell form and returns.
        assert!(four.contains("\tmovb\t%al, (%rbx,%rbp)\n\tret\n"), "{four}");

        // Four input sites are enough with or without output sites.
        let mut inline = (0..4).map(|_| ir::Op::new(Kind::In, 0)).collect::<Vec<_>>();
        inline.push(ir::Op::new(Kind::Out, 0));
        let inline = asm_ops(&inline, &Config::default());
        assert_eq!(inline.matches("in_cur:").count(), 1, "{inline}");
        assert_eq!(inline.matches("call\tin_cur").count(), 4, "{inline}");
    }

    #[test]
    fn compact_pointer_steps_are_used_on_a_full_tape() {
        let small = asm_ops(
            &[
                ir::Op::new(Kind::Move(1), 0),
                ir::Op::new(Kind::Move(65535), 0),
            ],
            &Config::default(),
        );
        assert!(small.contains("incw\t%bx"), "{small}");
        assert!(small.contains("decw\t%bx"), "{small}");
        assert!(!small.contains("addw\t$1, %bx"), "{small}");

        let bulk = asm_ops(
            &bulk_ops(vec![
                ir::Op::new(Kind::Move(1), 0),
                ir::Op::new(Kind::Move(65535), 0),
            ]),
            &Config::default(),
        );
        assert!(bulk.contains("incw\t%bx"), "{bulk}");
        assert!(bulk.contains("decw\t%bx"), "{bulk}");
        assert!(!bulk.contains("addw\t$1, %bx"), "{bulk}");
    }

    #[test]
    fn zero_register_is_gated_to_bulk_untraced_builds() {
        let stores = vec![
            ir::Op::new(Kind::Clear, 0),
            ir::Op::new(Kind::Clear, 0),
            ir::Op::new(Kind::Clear, 0),
            ir::Op::new(Kind::Clear, 0),
            ir::Op::new(Kind::Clear, 0),
            ir::Op::new(Kind::Set(0), 0),
        ];

        let bulk = asm_ops(&bulk_ops(stores.clone()), &Config::default());
        assert!(bulk.contains("xorl\t%r12d, %r12d"), "{bulk}");
        assert_eq!(
            bulk.matches("movb\t%r12b, (%rbx,%rbp)").count(),
            6,
            "{bulk}"
        );
        assert!(!bulk.contains("movb\t$0, (%rbx,%rbp)"), "{bulk}");

        let small = asm_ops(&stores, &Config::default());
        assert!(!small.contains("xorl\t%r12d, %r12d"), "{small}");
        assert_eq!(small.matches("movb\t$0, (%rbx,%rbp)").count(), 6, "{small}");

        // Traced builds use `%r12` as the source offset, so the zero register
        // must stay off even when the program has bulk output.
        let traced = asm_ops(&bulk_ops(stores), &trace_cfg());
        assert!(!traced.contains("xorl\t%r12d, %r12d"), "{traced}");
    }

    #[test]
    fn zero_register_is_initialised_after_the_alias_prelude() {
        // Alias, no folding (over the op budget), bulk output and enough zero
        // stores: the only case where both features are active at once.
        let mut ops = repeated_out(64);
        ops.extend((0..5).map(|_| ir::Op::new(Kind::Clear, 0)));
        ops.extend(alias_mul_add(vec![(1, 1)]));
        ops.extend((0..FOLD_MAX_OPS).map(|_| ir::Op::new(Kind::Move(1), 0)));
        let asm = asm_ops(&ops, &Config::default());

        assert!(asm.contains(".Ltape_setup_done:"), "{asm}");
        assert!(asm.contains("xorl\t%r12d, %r12d"), "{asm}");
        let done = asm.find(".Ltape_setup_done:").unwrap();
        let zero = asm.find("xorl\t%r12d, %r12d").unwrap();
        assert!(done < zero, "zeroing must follow the alias setup:\n{asm}");
        // The prelude still uses `r12` as its reserved base before zeroing it.
        assert!(asm.find("leaq\t65536(%r12), %rbp").unwrap() < zero, "{asm}");
    }

    #[test]
    fn signed_multiply_immediates_wrap_mod_256() {
        let moves = vec![(1, 128), (2, 249), (3, 255)];
        let extra = vec![
            ir::Op::new(Kind::Set(3), 0),
            ir::Op::new(Kind::MulAdd(moves.clone()), 0),
        ];

        for asm in [
            asm_ops(&bulk_ops(extra.clone()), &Config::default()),
            asm_ops(&extra, &Config::default()),
        ] {
            assert!(asm.contains("imull\t$-128, %ecx, %eax"), "{asm}");
            assert!(asm.contains("imull\t$-7, %ecx, %eax"), "{asm}");
            assert!(asm.contains("subb\t%cl, "), "{asm}");
            assert!(!asm.contains("imull\t$128"), "{asm}");
            assert!(!asm.contains("imull\t$249"), "{asm}");
            assert!(!asm.contains("imull\t$255"), "{asm}");
        }

        // Sign-extending the immediate changes the product by a multiple of
        // 256, so the low byte -- the only one `addb` observes -- is identical.
        for factor in 0..=255u8 {
            for value in 0..=255u32 {
                let signed = (i32::from(factor as i8) * value as i32) as u8;
                let unsigned = (i32::from(factor) * value as i32) as u8;
                assert_eq!(signed, unsigned, "factor {factor}, value {value}");
            }
        }
    }

    #[test]
    fn binary_tables_use_a_compact_bitmap() {
        let table: Vec<u8> = (0..256).map(|i| u8::from(i % 3 == 0)).collect();
        let ops = vec![ir::Op::new(Kind::TableAdd(vec![(1, table)]), 0)];
        let asm = asm_ops(&ops, &Config::default());
        assert!(asm.contains("btl\t%ecx, .Lconst_0(%rip)"), "{asm}");
        assert!(asm.contains("setc\t%al"), "{asm}");
        let start = asm.find(".Lconst_0:\n").unwrap();
        let bytes: usize = asm[start..]
            .lines()
            .skip(1)
            .take_while(|line| line.starts_with("\t.byte"))
            .map(|line| line.split(',').count())
            .sum();
        assert_eq!(bytes, 32, "{asm}");

        let negated: Vec<u8> = (0..256).map(|i| if i == 7 { 255 } else { 0 }).collect();
        let ops = vec![ir::Op::new(
            Kind::TableAdd(vec![(1, negated.clone()), (2, negated)]),
            0,
        )];
        let asm = asm_ops(&ops, &Config::default());
        assert!(asm.contains("sbbl\t%eax, %eax"), "{asm}");
        assert!(!asm.contains("setc"), "{asm}");
    }

    #[test]
    fn loops_that_clear_their_control_compile_once() {
        let ops = vec![ir::Op::new(
            Kind::Loop(vec![ir::Op::new(Kind::Clear, 0)]),
            0,
        )];
        let asm = asm_ops(&ops, &Config::default());
        assert_eq!(asm.matches("cmpb\t$0,").count(), 1, "{asm}");
        assert!(!asm.contains("jne"), "{asm}");

        // A pointer-preserving nested loop leaves its control cell zero too.
        let nested = vec![ir::Op::new(
            Kind::Loop(vec![ir::Op::new(
                Kind::Loop(vec![ir::Op::new(Kind::Clear, 0)]),
                0,
            )]),
            0,
        )];
        let asm = asm_ops(&nested, &Config::default());
        assert!(!asm.contains("jne"), "{asm}");
    }

    #[test]
    fn adjacent_zero_stores_merge_across_folded_moves() {
        let mut ops = alias_mul_add(vec![(1, 1)]);
        ops.push(ir::Op::new(Kind::Clear, 0));
        ops.push(ir::Op::new(Kind::Move(1), 0));
        ops.push(ir::Op::new(Kind::Clear, 0));
        ops.push(ir::Op::new(Kind::Move(1), 0));
        ops.push(ir::Op::new(Kind::Clear, 0));
        ops.push(ir::Op::new(Kind::Move(1), 0));
        ops.push(ir::Op::new(Kind::Set(0), 0));
        let asm = asm_ops(&ops, &Config::default());
        assert!(asm.contains("movl\t$0, (%rbx,%rbp)"), "{asm}");
        assert!(!asm.contains("movw\t$0,"), "{asm}");
    }
}
