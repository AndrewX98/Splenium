#!/usr/bin/env python3
"""Generate `examples/a134393.bf`.

OEIS A134393 (row sums of triangle A134392) starts

    1, 3, 8, 20, 45, 91, 168, 288, 465, 715, 1056, ...

and closes as a(n) = n(n+1)(n^2 - 3n + 8) / 12 for n >= 1.  The generated
Brainfuck program prints the first hundred terms.  It does not store them: it
carries the finite difference table of the sequence and advances it once per
printed term.

    a(n+1) = a(n) + b(n)      b(n+1) = b(n) + c(n)
    c(n+1) = c(n) + d(n)      d(n+1) = d(n) + 2

    a(1) = 1   b(1) = 2   c(1) = 3   d(1) = 4

A cell holds a byte, but a(100) is 8170900, so `a`, `b`, `c` and `d` are arrays
of decimal digit cells rather than single cells.  Each digit has a companion
cell holding `10 - digit`, which reaches zero exactly when the digit rolls
over; that is how carries are spotted without any comparison.

Every routine below starts and ends with the pointer on cell 0.  That is the
one rule that keeps the pointer bookkeeping honest.  Comments in the emitted
program avoid the eight command characters so nothing can execute by accident.

Run from the repository root:

    python3 tools/gen_sequence.py
"""

import pathlib

COMMANDS = set("+-<>[].,")

# --- tape layout ----------------------------------------------------------

_next = 0


def alloc(count):
    """Reserve `count` cells and return their indices."""
    global _next
    block = list(range(_next, _next + count))
    _next += count
    return block


class Number:
    """A decimal number held as digit cells plus `10 - digit` companions."""

    def __init__(self, name, width):
        self.name = name
        self.width = width
        self.digits = alloc(width)   # least significant first
        self.comps = alloc(width)


A = Number("a", 7)   # 8170900 at the hundredth term
B = Number("b", 6)   # 333401
C = Number("c", 5)   # 10101
D = Number("d", 3)   # 204

K, W, P, Q, R, F, S, ST = alloc(8)
CELLS = _next


# --- assembly helpers -----------------------------------------------------


def mv(a, b):
    """Pointer moves from cell a to cell b."""
    step = b - a
    return ">" * step if step > 0 else "<" * -step


def clear(cell):
    return mv(0, cell) + "[-]" + mv(cell, 0)


def setc(cell, value):
    return clear(cell) + mv(0, cell) + "+" * value + mv(cell, 0)


def copy_val(a, b):
    """`b += a`, leaving `a` intact; R is the scratch cell.  Pointer in/out at a."""
    return (
        "[" + mv(a, b) + "+" + mv(b, R) + "+" + mv(R, a) + "-]"
        + mv(a, R) + "[" + mv(R, a) + "+" + mv(a, R) + "-]" + mv(R, a)
    )


def ifnz(a, action):
    """If cell a is non-zero, run `action` once.  Everything anchored at 0."""
    return (
        mv(0, a) + copy_val(a, Q)
        + mv(a, Q) + "[" + "[-]" + mv(Q, 0) + action() + mv(0, Q) + "]" + mv(Q, 0)
    )


def ifz(a, action):
    """If cell a is zero, run `action` once.  Everything anchored at 0."""
    return (
        mv(0, a) + copy_val(a, Q)
        + mv(a, F) + "+"
        + mv(F, Q) + "[" + "[-]" + mv(Q, F) + "-" + mv(F, Q) + "]"
        + mv(Q, F) + "[" + "-" + mv(F, 0) + action() + mv(0, F) + "]"
        + mv(F, 0)
    )


def repeat(cell, body):
    """Run `body` `cell` times, decrementing that cell each pass.

    `body` is anchored at 0 and the pointer is at 0 on entry and exit, which
    keeps nesting safe: only the bracketing code touches the counter.
    """
    return (
        mv(0, cell) + "[" + mv(cell, 0) + body + mv(0, cell) + "-" + "]"
        + mv(cell, 0)
    )


def put_char(ch):
    """P = ch, print it, P = 0.  Anchored at 0."""
    return mv(0, P) + "[-]" + "+" * ch + "." + "[-]" + mv(P, 0)


def put_digit(cell):
    """Print the character for digit cell `cell`, which stays intact."""
    return (
        mv(0, P) + "[-]" + "+" * 48
        + mv(P, cell) + copy_val(cell, P)
        + mv(cell, P) + "." + "[-]" + mv(P, 0)
    )


# --- arithmetic on a decimal number --------------------------------------


def inc_digit(num, index):
    """Add one to digit `index` of `num`, cascading the carry.  Anchored at 0."""
    digit, comp = num.digits[index], num.comps[index]

    def roll_over():
        code = mv(0, digit) + "[-]" + mv(digit, comp) + "+" * 10 + mv(comp, 0)
        if index + 1 < num.width:
            code += inc_digit(num, index + 1)
        return code

    return (
        mv(0, digit) + "+"
        + mv(digit, comp) + "-"
        + mv(comp, 0)
        + ifz(comp, roll_over)
    )


def add(dst, src):
    """`dst += src`, both decimal arrays, digit by digit.  Anchored at 0.

    Only the digits of `src` are visited, so this costs a few dozen increments
    rather than one per unit of `src`.
    """
    code = ""
    for index, cell in enumerate(src.digits):
        code += clear(W) + mv(0, cell) + copy_val(cell, W) + mv(cell, 0)
        code += repeat(W, inc_digit(dst, index))
    return code


def print_number(num):
    """Print `num` in decimal without leading zeros.  Anchored at 0."""
    out = clear(S)
    for index in range(num.width - 1, 0, -1):
        cell = num.digits[index]
        out += ifnz(cell, lambda: mv(0, S) + "[-]+" + mv(S, 0))
        out += ifnz(S, lambda cell=cell: put_digit(cell))
    out += put_digit(num.digits[0])
    return out


# --- the program ----------------------------------------------------------


def init_number(num, value):
    """Load `value` into a Number, companions included."""
    digits = [(value // 10**i) % 10 for i in range(num.width)]
    code = ""
    for index in range(num.width):
        code += setc(num.digits[index], digits[index])
        code += setc(num.comps[index], 10 - digits[index])
    return code


HEADER = [
    "OEIS A134393: the first hundred terms",
    "a(n) = n(n plus 1)(n^2 = 3n plus 8) / 12 for n from 1",
    " ",
    "This program computes the terms rather than storing them; it keeps the",
    "finite difference table of the sequence and adds B to A each pass;",
    "nothing is hardcoded beyond the four starting values",
    " ",
    "A cell holds a byte but the hundredth term is 8170900 so A B C D are",
    "arrays of decimal digit cells; each digit has a companion cell holding",
    "10 minus digit which reaches zero exactly when the digit rolls over;",
    "that is how a carry is spotted without comparing anything",
    " ",
    "cells: A B C D are the numbers; K counts terms; W counts digit repeats;",
    "P prints; Q R F are scratch; S and ST guard leading zeros and the",
    "separator",
    " ",
    "generated by the gen_sequence script in tools",
]


def note(text):
    """A comment on its own line that cannot execute."""
    assert not (COMMANDS & set(text)), f"comment would execute: {text!r}"
    return "; " + text + "\n"


def section(text):
    """A note that starts a new block of code."""
    return "\n" + note(text)


def terms(count):
    """Yield the terms the program prints, then the table state it stops in."""
    a, b, c, d = 1, 2, 3, 4
    for _ in range(count):
        yield a
        a, b, c, d = a + b, b + c, c + d, d + 2
    yield (a, b, c, d)


def check_capacity(count):
    """The digit widths must cover every value the program reaches."""
    state = list(terms(count))[-1]
    for num, value in zip((A, B, C, D), state):
        limit = 10**num.width
        assert value < limit, f"{num.name} reaches {value}, needs {num.width + 1} digits"


def program(count):
    out = "".join(note(line) for line in HEADER) + "\n"

    out += section("start from zero everywhere")
    out += "".join(clear(cell) for cell in range(CELLS))

    out += section("a = 1 b = 2 c = 3 d = 4")
    out += init_number(A, 1) + init_number(B, 2) + init_number(C, 3) + init_number(D, 4)

    out += section(f"{count} terms to print")
    out += setc(K, count)

    body = (
        section("separator before every number but the first")
        + ifnz(ST, lambda: put_char(ord(",")) + put_char(ord(" ")))
        + mv(0, ST) + "[-]+" + mv(ST, 0)
        + section("print a in decimal with no leading zeros")
        + print_number(A)
        + section("a becomes a plus b")
        + add(A, B)
        + section("b becomes b plus c and c becomes c plus d")
        + add(B, C) + add(C, D)
        + section("d grows by two")
        + inc_digit(D, 0) + inc_digit(D, 0)
    )
    out += section("one pass per term") + repeat(K, body)
    out += section("newline") + put_char(10)
    return out


def main():
    count = 100
    check_capacity(count)
    root = pathlib.Path(__file__).resolve().parent.parent
    target = root / "examples" / "a134393.bf"
    source = program(count)
    target.write_text(source)

    found = list(terms(count))[:-1]
    print(f"wrote {target.relative_to(root)} ({len(source)} bytes, {CELLS} cells)")
    print(f"first terms: {found[:6]}")
    print(f"last terms:  {found[-3:]}")


if __name__ == "__main__":
    main()
