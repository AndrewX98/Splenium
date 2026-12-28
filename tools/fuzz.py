#!/usr/bin/env python3
"""Differential fuzzer: compare compiled programs against a reference interpreter.

Generates random Brainfuck programs, runs them through both a straightforward
interpreter and the native code produced by this compiler, and reports any
divergence. Both sides use the same semantics: 8-bit wrapping cells, a 65536
cell circular tape, and `,` yielding 0 at end of input.

Usage:
    python3 tools/fuzz.py [--cases N] [--seed S] [--compiler PATH]
"""

import argparse
import os
import random
import subprocess
import sys
import tempfile

DEFAULT_TAPE_SIZE = 65536
STEP_LIMIT = 500_000
RUN_TIMEOUT = 10.0


class LoopLimit(Exception):
    """The program ran longer than STEP_LIMIT steps."""


def interpret(program, stdin, tape_size=DEFAULT_TAPE_SIZE):
    if tape_size & (tape_size - 1) or not 0 < tape_size <= 65536:
        raise ValueError(f"invalid tape size {tape_size}")
    tape = bytearray(tape_size)
    out = bytearray()
    ptr = 0
    pc = 0

    # Precompute matching brackets.
    jumps = {}
    stack = []
    for index, char in enumerate(program):
        if char == "[":
            stack.append(index)
        elif char == "]":
            if not stack:
                raise ValueError("unbalanced brackets")
            start = stack.pop()
            jumps[start] = index
            jumps[index] = start
    if stack:
        raise ValueError("unbalanced brackets")

    steps = 0
    read = 0
    while pc < len(program):
        steps += 1
        if steps > STEP_LIMIT:
            raise LoopLimit()
        char = program[pc]
        if char == "+":
            tape[ptr] = (tape[ptr] + 1) & 0xFF
        elif char == "-":
            tape[ptr] = (tape[ptr] - 1) & 0xFF
        elif char == ">":
            ptr = (ptr + 1) % tape_size
        elif char == "<":
            ptr = (ptr - 1) % tape_size
        elif char == ".":
            out.append(tape[ptr])
        elif char == ",":
            tape[ptr] = stdin[read] if read < len(stdin) else 0
            read += 1
        elif char == "[":
            if tape[ptr] == 0:
                pc = jumps[pc]
        elif char == "]":
            if tape[ptr] != 0:
                pc = jumps[pc]
        pc += 1

    return bytes(out)


def lap_cases(tape_size):
    """Programs whose loop bodies move a whole tape lap and come back.

    The random generator is far too short to reach 65,536 cells, so these are
    generated on purpose. Only useful on a small `--tape-cells` setting.
    """
    lap = ">" * tape_size
    back = "<" * tape_size
    return [
        f"++[{lap}++{back}+>+<]>.",
        f"+++[->+{lap}+{back}<]>.",
        f"+++++[{lap} -].",
        "++[[-]]>.",
        "++[[->+<]]>.",
    ]


def random_program(rng, tape_size=DEFAULT_TAPE_SIZE, max_length=60):
    """A random, usually-terminating program."""
    out = []
    depth = 0
    length = rng.randint(5, max_length)
    idioms = ["[->+<]", "[->>+<<]", "[-]", "[+]", "[-<+>]", "[->+>+<<]"]
    if tape_size <= 256:
        lap = ">" * tape_size
        back = "<" * tape_size
        idioms += [f"[{lap}-]", f"[->+{lap}+{back}<]"]
    for _ in range(length):
        roll = rng.random()
        if roll < 0.30:
            out.append(rng.choice("+-"))
        elif roll < 0.55:
            out.append(rng.choice("><"))
        elif roll < 0.65:
            out.append(".")
        elif roll < 0.72:
            out.append(",")
        elif roll < 0.88:
            # Sprinkle loop idioms that the optimizer is known to fold.
            out.append(rng.choice(idioms))
        elif roll < 0.94 and depth < 3:
            out.append("[")
            depth += 1
        elif depth > 0:
            out.append("]")
            depth -= 1
    out.append("]" * depth)
    return "".join(out)


def run_case(compiler, workdir, program, stdin, tape_size=DEFAULT_TAPE_SIZE):
    source = os.path.join(workdir, "case.bin")
    output = os.path.join(workdir, "case.out")
    command = [compiler, program, source]
    if tape_size != DEFAULT_TAPE_SIZE:
        command.append(f"--tape-cells={tape_size}")
    result = subprocess.run(command, capture_output=True, timeout=60)
    if result.returncode != 0:
        raise RuntimeError(f"compile failed: {result.stderr.decode(errors='replace')}")

    with open(output, "wb") as handle:
        run = subprocess.run(
            [source],
            input=stdin,
            stdout=handle,
            stderr=subprocess.PIPE,
            timeout=RUN_TIMEOUT,
        )
    if run.returncode != 0:
        raise RuntimeError(f"compiled program exited with {run.returncode}")

    with open(output, "rb") as handle:
        return handle.read()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cases", type=int, default=200)
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--compiler", default="./BrainFuck")
    parser.add_argument(
        "--tape-cells",
        type=int,
        default=DEFAULT_TAPE_SIZE,
        help="tape size to compile and interpret with (power of two, up to 65536)",
    )
    options = parser.parse_args()

    rng = random.Random(options.seed)
    checked = skipped = 0

    with tempfile.TemporaryDirectory() as workdir:
        if options.tape_cells <= 256:
            for program in lap_cases(options.tape_cells):
                stdin = b""
                expected = interpret(program, stdin, options.tape_cells)
                actual = run_case(
                    options.compiler, workdir, program, stdin, options.tape_cells
                )
                if actual != expected:
                    print(f"MISMATCH on lap case {program!r}")
                    print(f"  expected: {expected!r}")
                    print(f"  actual:   {actual!r}")
                    return 1
                checked += 1

        for case in range(options.cases):
            program = random_program(rng, options.tape_cells)
            stdin = bytes(rng.randrange(1, 256) for _ in range(rng.randint(0, 6)))

            try:
                expected = interpret(program, stdin, options.tape_cells)
            except LoopLimit:
                skipped += 1
                continue

            actual = run_case(
                options.compiler, workdir, program, stdin, options.tape_cells
            )
            if actual != expected:
                print(f"MISMATCH on case {case}")
                print(f"  program: {program!r}")
                print(f"  stdin:   {stdin!r}")
                print(f"  expected: {expected!r}")
                print(f"  actual:   {actual!r}")
                return 1
            checked += 1

    print(f"ok: {checked} programs matched ({skipped} skipped as non-terminating)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
