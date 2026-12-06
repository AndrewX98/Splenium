# Lane 01 — x86-64 codegen: size and speed

**Owned files:** `src/backend/x86_64.rs` (including its `#[cfg(test)]` module),
`docs/optimizations/results/01-codegen.md`.

**Do not edit:** `src/ir/*`, `src/cli.rs`, `src/lib.rs`, `src/config.rs`,
`src/toolchain.rs`, `Cargo.toml`, `Makefile`, `README.md`, `tests/*`,
`tools/*`, `bench/*`. Other lanes own those files.

**Goal:** emit the same behavior in less code, and remove one branch per loop
iteration, without touching the IR or the CLI.

Baseline on `6e53c6d` (`-O1`): empty 864 B, hello 1512 B, tictactoe 26,848 B,
a134393 23,488 B. `loop.bf` (10^8 non-foldable iterations) runs in ~380 ms.

## A1. Do not emit code or storage a program does not use

Every program currently gets `flush_out`, `refill_in`, the output pointer
registers (`r13`, `r10`), the input registers (`r14`, `r15`), and 64 KiB each of
`out_buf` and `in_buf`, even when it never touches I/O. A no-I/O program pays
for all of it.

- Walk the module once (recursively through `Kind::Loop`) and compute
  `uses_out` and `uses_in`.
- Tracing calls `flush_out` (see `src/backend/trace.rs`), so
  `uses_out |= cfg.trace.is_some()`. Tracing does not read input.
- Make `PRELUDE` a function of `uses_out`/`uses_in`: only initialize
  `r13`/`r10` when output is used and `r14`/`r15` when input is used. Keep
  `xorl %ebx, %ebx` unconditionally.
- In the epilogue, only `call flush_out` when `uses_out` (there is nothing
  buffered otherwise).
- Emit the `flush_out` block only when `uses_out`; the `refill_in` block only
  when `uses_in`.
- In `emit_storage`, emit `out_buf`/`out_buf_end` only when `uses_out` and
  `in_buf` only when `uses_in`. Keep `tape` and its alignment.

Measured target: empty 864 → ~720 B, `+.` 896 → ~808 B. A hand-written ELF with
only `exit` and a tape, linked with the same flags, is 720 B, so do not expect
much below that.

## A2. Use 16-bit pointer updates on a 65,536-cell tape

`Kind::Move` currently emits `leal d(%rbx), %ebx` + `andl $65535, %ebx`
(10 bytes). With the default tape, `%ebx` only ever holds 0..65535 and all
updates preserve the upper bits, so the mask is redundant:

```asm
addw    $-1, %bx        # 4 bytes, wraps 0 -> 65535 exactly like the mask
```

- If `mask == 0xFFFF`, emit `addw $d, %bx` (`d as i16`, so the assembler picks
  the 1-byte immediate); otherwise keep the existing `leal` + `andl`.
- The same applies to each `Kind::MulAdd` target: instead of
  `leal off(%rbx), %edx` + `andl $mask, %edx`, emit
  `movl %ebx, %edx` + `addw $off, %dx` when the mask is `0xFFFF`. The upper
  bits of `rdx` stay zero because `ebx` had zero upper bits.
- Audit every writer of `%ebx`: prelude, `Move`, and the trace routines. Trace
  does not write `rbx`. No other op writes it.
- With a smaller `--tape-cells`, the existing mask path must remain; the
  differential test with a 16-cell tape is the proof.

Measured target on the two large examples: ~908 and ~907 moves plus ~29 and
~297 multiply-add targets, so this alone removes roughly 5–7 KiB per program.

## A3. Put the tape base in `%r9` for untraced builds

Addressing `tape(%rbx)` costs a 32-bit displacement on every cell access:
`movb %al, tape(%rbx)` is 6 bytes. The tape base is a link-time constant, and
`%r9` is scratch and preserved by Linux syscalls. When tracing is off:

```asm
leaq    tape(%rip), %r9     # once, in the prelude
movb    %al, (%rbx,%r9)     # 3 bytes instead of 6
addb    $1, (%rbx,%r9)      # 4 bytes instead of 7
```

- Do this only when `cfg.trace.is_none()`. The tracer clobbers `%r9` (and
  `%r8`, `%r11`) and reserves `%r12` for the source offset; with tracing on,
  keep the existing `tape(%rbx)` form.
- Use it for every cell access: `Add`, `Set`, `Clear`, `Out`, `In`, the
  `MulAdd` source load and targets (`(%rdx,%r9)`), and the loop test.
- Do not use `%r12`: trace owns it.
- Add a small helper on `Generator` (for example `fn cell(&self, ptr: &str)
  -> String`) so the two addressing forms are not duplicated by hand.

This is the largest single size win. `tictactoe.bf` has 1,918 `tape(...)`
references and `a134393.bf` has 1,543; at 2–3 bytes each that is another
3–6 KiB per program.

## A4. One branch per loop iteration

The current loop is:

```asm
.Ltop:
    <body>
    jmp  .Ltop
.Lend:
    cmpb $0, tape(%rbx)
    je   .Lend
```

That is two branches per iteration (one unconditional back edge, one test). Rotate
the loop so the test is at the bottom and only the conditional branch remains:

```asm
    jmp  .Ltest
.Ltop:
    <body>
.Ltest:
    cmpb $0, <cell>
    jne  .Ltop
```

Semantics are identical, including `[]` on a nonzero cell (still infinite).

**Trace ordering:** the tracer expects the loop test to be the first snapshot of
an iteration. Apply the rotation only when `cfg.trace.is_none()`; keep the
current layout in the traced branch. Existing trace tests must not change.

Measured target: `loop.bf` and `move.bf` are dominated by non-foldable loops;
expect roughly 5–15% less time. Confirm, do not assume.

## A5. Micro-encodings

- Replace `movl $0, %eax`/`%edi` in `refill_in` with `xorl %eax, %eax` /
  `xorl %edi, %edi` (2 bytes each instead of 5).
- Use `leaq out_buf(%rip), %r13` instead of `movq $out_buf, %r13` (7 vs 10
  bytes), and the same for `in_buf`, `flush_out` and `refill_in` bases.
- `cmpq $-4, %rax` can be `cmpl $-4, %eax` for the EINTR check (the buffer is
  far below 4 GiB); keep the 64-bit `testq` for the return value.
- Leave alignment directives alone; `.bss` alignment does not affect file size.

## Tests to add or update

Existing tests in `src/backend/x86_64.rs` assert exact fragments. Update them
and add the new invariants:

- `unused_io_helpers_are_not_emitted`: a program with no `.`/`,` has no
  `flush_out:`, no `refill_in:`, no `out_buf`/`in_buf`; a program with `.` has
  `flush_out`, not `refill_in`; the reverse for `,`.
- `tracing_still_emits_and_initialises_the_output_path`: a traced program keeps
  `flush_out`, `out_buf` and the `r13`/`r10` setup.
- `pointer_updates_wrap_with_a_16_bit_add`: default tape assembly contains
  `addw` for moves and `muladd` targets, and no `andl $65535`.
- `small_tapes_keep_the_mask`: `--tape-cells=16` still emits
  `andl $15, %ebx` and matching target masks.
- `untraced_programs_use_a_tape_base_register`: untraced assembly contains
  `leaq tape(%rip), %r9` and `(%rbx,%r9)`; traced assembly contains
  `tape(%rbx)` and no `%r9` base.
- `loops_have_one_back_edge`: an untraced loop has `jne` and no `jmp` back to
  its own top; a traced loop keeps the old order.
- Keep `every_branch_gets_its_own_label`, `io_helpers_retry_interrupted_syscalls`,
  `flushes_output_before_blocking_on_input`, and the interpreter-agreement test
  passing.

## Validation and report

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --tests
cargo test --release --tests
cargo build --release
python3 tools/fuzz.py --cases 200 --seed 21 --compiler target/release/BrainFuck
python3 tools/fuzz.py --cases 100 --seed 22 --tape-cells 32 \
  --compiler target/release/BrainFuck
```

Before editing, save the base record:

```sh
python3 tools/bench_history.py record --label lane-01-before
```

After the change:

```sh
python3 tools/bench_history.py record --label lane-01-after --allow-dirty
python3 tools/bench_history.py compare \
  bench/results/<lane-01-before>.json bench/results/<lane-01-after>.json
```

Write `docs/optimizations/results/01-codegen.md` with the comparison table, the
size of `target/release/BrainFuck`, and the exact commands. Commit the JSON
records if your branch is allowed to; otherwise leave them untracked and say so.

## Acceptance criteria

- No output difference on the test suite, the differential suite, or either
  fuzz run, including `--tape-cells=32`.
- Traced output (`-g`) is byte-for-byte unchanged in ordering.
- `hello` is at least 5% smaller, `tictactoe` and `a134393` at least 25% smaller.
- `loop.bf` is not slower; report the measured change either way.
- No new compiler warnings and no new dependencies.
