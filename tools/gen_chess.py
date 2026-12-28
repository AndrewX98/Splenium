#!/usr/bin/env python3
"""Generate a complete two-player chess game as a single Brainfuck program.

The output is pure BF (`,+-<>[]` only).  This Python file is a build tool: it
lays out the tape, emits the move generator, legality tester, board renderer and
interactive loop, and writes the resulting source.

Usage:
    python3 tools/gen_chess.py [-o examples/chess.bf] [--board-only]
"""

from __future__ import annotations

import argparse
import sys


# ---------------------------------------------------------------------------
# Tape layout
# ---------------------------------------------------------------------------

BOARD = 0                 # 64 squares, a1=0 .. h8=63

# Hot cells sit immediately after the board so the 64-way board switch uses
# short pointer moves.  These are the destinations/sources used by read_board
# and write_board, plus the board-switch scratch cells.
RD_WORK = 64
RD_BACKUP = 65
RD_FLAG = 66
AT_PIECE = 67
AT_TARGET = 68
AT_NORM = 69
AT_SQ = 70
AT_R = 71
AT_F = 72
AT_TR = 73
AT_TF = 74
AT_BY_WHITE = 75
AT_OFF = 76
AT_CONT = 77
AT_PROCEED = 78
AT_ATTACKED = 79
AT_FLAG = 80
MG_PIECE = 81
MG_TPIECE = 82
MG_MP = 83
MG_TP = 84
MG_TARGET = 85
MG_FROM = 86
MG_TO = 87
LG_MP = 88
LG_TP = 89
LG_FROM = 90
LG_TO = 91
ZERO = 92
PRINT_TMP = 93
READ_EOF = 94

# Move-generation state (96..143)
MG_SQ = 96
MG_RANK = 97
MG_FILE = 98
MG_NORM = 99
MG_MINE = 100
MG_COUNTER = 101
MG_TR = 102
MG_TF = 103
MG_TPNORM = 104
MG_FRIENDLY = 105
MG_CONT = 106
MG_PROCEED = 107
MG_STEP_TARGET = 108
MG_STEP_PIECE = 109
MG_FLAG = 110
MG_TMP0 = 111
MG_TMP1 = 112
MG_TMP2 = 113
MG_TMP3 = 114
MG_TMP4 = 115
MG_TMP5 = 116
MG_TMP6 = 117
MG_TMP7 = 118
MG_TMP8 = 119
MG_TMP9 = 120
MG_MODE = 121             # 0 = mate search, 1 = validate one move
MG_TARGET_FROM = 122
MG_TARGET_TO = 123
MG_MOVE_VALID = 124
MG_HAVE_LEGAL = 125
MG_IN_CHECK = 126
MG_STATUS = 127           # 0 = normal, 1 = checkmate, 2 = stalemate
MG_PROMO_CHAR = 128
MG_PROMO_PIECE = 129
MG_TO_RANK = 130
MG_SIDE_SAVED = 131
MG_SPARE0 = 132
MG_SPARE1 = 133
MG_SPARE2 = 134
MG_SPARE3 = 135

# One-candidate-at-a-time scanner.
MG_SKIP = 136
MG_FOUND = 137
MG_SCAN_CONT = 138
RC_ELIG = 139
RC_F0 = 140
RC_T0 = 141
REC_T1 = 142
MG_CHOSEN_FROM = 143
MG_CHOSEN_TO = 95
MG_SAVED_SKIP = 186
MG_CHOSEN_MP = 187
MG_CHOSEN_TP = 188

# Legality workspace (144..175)
LG_SAVED_TP = 144
LG_IS_EP = 145
LG_EP_SQ = 146
LG_SAVED_EP = 147
LG_IS_CASTLE = 148
LG_SAVED_ROOK = 149
LG_KSQ = 150
LG_LEGAL = 151
LG_T0 = 152
LG_T1 = 153
LG_T2 = 154
LG_T3 = 155
LG_T4 = 156
LG_T5 = 157
LG_T6 = 158
LG_T7 = 159
LG_T8 = 160
LG_T9 = 161

# Attack-scan workspace (176..207)
AT_T0 = 176
AT_T1 = 177
AT_T2 = 178
AT_T3 = 179
AT_T4 = 180
AT_T5 = 181
AT_T6 = 182
AT_T7 = 183
AT_T8 = 184
AT_T9 = 185

# Game state (208..231)
SIDE = 208                # 0 = white to move, 1 = black to move
EP_SQ = 209               # en-passant target square, 0 = none
WK_CASTLE = 210
WQ_CASTLE = 211
BK_CASTLE = 212
BQ_CASTLE = 213
WK_SQ = 214
BK_SQ = 215
RUNNING = 216
INPUT_LEN = 217

# General temporaries.
T0, T1, T2, T3, T4, T5, T6, T7, T8, T9 = range(218, 228)

# Draw bookkeeping (228..236).
HALFMOVE = 228             # plies since the last pawn move or capture
REP_COUNT = 229            # occurrences of the current position in the window
MAT_MAJOR = 230            # any pawn/rook/queen on the board
MAT_KNIGHT = 231
MAT_BL = 232               # bishops on light squares
MAT_BD = 233               # bishops on dark squares
MAT_RESULT = 234           # 1 = insufficient material
MAT_TMP = 235
MAT_TMP2 = 236

# Position hash and repetition window (256 plies).  The hash cells and all
# equality scratch live next to the history so the comparison loops keep their
# pointer moves short.
EQ_A0, EQ_A1, EQ_A2, EQ_A3 = 302, 303, 304, 305
HASH1 = 306
HASH2 = 307
HIST_A = 308               # 308..563
HIST_LEN = 256
EQ_B0, EQ_B1, EQ_B2, EQ_B3 = 564, 565, 566, 567
NB2 = 569                  # copy of HASH2 next to HIST_B
HIST_B = 570               # 570..825

# Conditional control cells (240..260), see the pool below.
CTRL_BASE = 240
CTRL_TMP = 259
CTRL_TMP2 = 260

# Input buffer (264..295)
INPUT_BUF = 264
INPUT_CAP = 32


# ---------------------------------------------------------------------------
# Piece codes and board
# ---------------------------------------------------------------------------

EMPTY = 0
WHITE_PAWN, WHITE_KNIGHT, WHITE_BISHOP, WHITE_ROOK, WHITE_QUEEN, WHITE_KING = range(1, 7)
BLACK_PAWN, BLACK_KNIGHT, BLACK_BISHOP, BLACK_ROOK, BLACK_QUEEN, BLACK_KING = range(7, 13)

# Board index 0 = a1, index 63 = h8.
INITIAL_BOARD = [
    WHITE_ROOK, WHITE_KNIGHT, WHITE_BISHOP, WHITE_QUEEN,
    WHITE_KING, WHITE_BISHOP, WHITE_KNIGHT, WHITE_ROOK,
    WHITE_PAWN, WHITE_PAWN, WHITE_PAWN, WHITE_PAWN,
    WHITE_PAWN, WHITE_PAWN, WHITE_PAWN, WHITE_PAWN,
    EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY,
    EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY,
    EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY,
    EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY,
    BLACK_PAWN, BLACK_PAWN, BLACK_PAWN, BLACK_PAWN,
    BLACK_PAWN, BLACK_PAWN, BLACK_PAWN, BLACK_PAWN,
    BLACK_ROOK, BLACK_KNIGHT, BLACK_BISHOP, BLACK_QUEEN,
    BLACK_KING, BLACK_BISHOP, BLACK_KNIGHT, BLACK_ROOK,
]


# 7x4 cell art.  Key 0 = light square, 1 = dark square.
GLYPHS = {
    (1, 0): ["   _   ", "  ( )  ", "  / \\  ", " (___) "],
    (1, 1): [":::::::", "::( )::", "::/ \\::", ":(___):"],
    (2, 0): ["  _,/| ", " /_ )\\ ", "  / \\\\ ", " (___) "],
    (2, 1): ["::_,/|:", ":/_ )\\:", "::/ \\\\:", ":(___):"],
    (3, 0): ["  /\\\\  ", "  \\ /  ", "  ( )  ", " (___) "],
    (3, 1): ["::/\\\\::", "::\\ /::", "::( )::", ":(___):"],
    (4, 0): [" [_|_] ", "  [ ]  ", "  [ ]  ", " (___) "],
    (4, 1): [":[_|_]:", "::[ ]::", "::[ ]::", ":(___):"],
    (5, 0): ["  \\|/  ", "  ( )  ", "  ( )  ", " (___) "],
    (5, 1): ["::\\|/::", "::( )::", "::( )::", ":(___):"],
    (6, 0): ["  \\+/  ", "  { }  ", "  { }  ", " (___) "],
    (6, 1): ["::\\+/::", "::{ }::", "::{ }::", ":(___):"],
    (7, 0): ["   _   ", "  (#)  ", "  /#\\  ", " (###) "],
    (7, 1): [":::::::", "::(#)::", "::/#\\::", ":(###):"],
    (8, 0): ["  _,/| ", " /_#)\\ ", "  /#\\\\ ", " (###) "],
    (8, 1): ["::_,/|:", ":/_#)\\:", "::/#\\\\:", ":(###):"],
    (9, 0): ["  /\\\\  ", "  \\#/  ", "  (#)  ", " (###) "],
    (9, 1): ["::/\\\\::", "::\\#/::", "::(#)::", ":(###):"],
    (10, 0): [" [_|_] ", "  [#]  ", "  [#]  ", " (###) "],
    (10, 1): [":[_|_]:", "::[#]::", "::[#]::", ":(###):"],
    (11, 0): ["  \\|/  ", "  (#)  ", "  (#)  ", " (###) "],
    (11, 1): ["::\\|/::", "::(#)::", "::(#)::", ":(###):"],
    (12, 0): ["  \\+/  ", "  {#}  ", "  {#}  ", " (###) "],
    (12, 1): ["::\\+/::", "::{#}::", "::{#}::", ":(###):"],
}


BORDER = "+" + "-------+" * 8 + "\n"
BOTTOM_BORDER = "+-------+-------+-------+-------+-------+-------+----[) /\\/\\ (--+\n"


# ---------------------------------------------------------------------------
# Emitter
# ---------------------------------------------------------------------------

class BFEmitter:
    def __init__(self) -> None:
        self.code: list[str] = []
        self.ptr = 0
        self.print_val = 0

    def emit(self, text: str) -> None:
        self.code.append(text)

    def move_to(self, cell: int) -> None:
        d = cell - self.ptr
        if d > 0:
            self.emit(">" * d)
        elif d < 0:
            self.emit("<" * (-d))
        self.ptr = cell

    def inc(self, cell: int, n: int = 1) -> None:
        self.move_to(cell)
        self.emit("+" * (n % 256))

    def dec(self, cell: int, n: int = 1) -> None:
        self.move_to(cell)
        self.emit("-" * (n % 256))

    def clear(self, cell: int) -> None:
        self.move_to(cell)
        self.emit("[-]")

    def set_cell(self, cell: int, value: int) -> None:
        self.clear(cell)
        value %= 256
        if value <= 128:
            self.inc(cell, value)
        else:
            self.dec(cell, 256 - value)

    def copy_to(self, src: int, dst: int, tmp: int) -> None:
        """dst = src, preserving src.  dst and tmp are cleared first."""
        self.clear(dst)
        self.clear(tmp)
        self.move_to(src)
        self.emit("[")
        self.move_to(dst)
        self.emit("+")
        self.move_to(tmp)
        self.emit("+")
        self.move_to(src)
        self.emit("-")
        self.emit("]")
        self.move_to(tmp)
        self.emit("[")
        self.move_to(src)
        self.emit("+")
        self.move_to(tmp)
        self.emit("-")
        self.emit("]")

    def move_cell(self, src: int, dst: int) -> None:
        """dst += src, src = 0.  dst must start at 0."""
        self.move_to(src)
        self.emit("[")
        self.move_to(dst)
        self.emit("+")
        self.move_to(src)
        self.emit("-")
        self.emit("]")

    def add_to(self, src: int, dst: int) -> None:
        self.move_cell(src, dst)

    def open_loop(self, cell: int) -> None:
        self.move_to(cell)
        self.emit("[")

    def close_loop(self, cell: int) -> None:
        self.move_to(cell)
        self.emit("]")

    def output(self, cell: int) -> None:
        self.move_to(cell)
        self.emit(".")

    def input(self, cell: int) -> None:
        self.move_to(cell)
        self.emit(",")

    def print_char(self, ch: str) -> None:
        # Absolute assignment: print_string is used inside conditional branches,
        # so a running "last value" would be wrong when a branch is skipped.
        self.set_cell(PRINT_TMP, ord(ch))
        self.move_to(PRINT_TMP)
        self.emit(".")

    def print_string(self, text: str) -> None:
        for ch in text:
            self.print_char(ch)

    def get_output(self) -> str:
        return "".join(self.code)


# ---------------------------------------------------------------------------
# Primitive helpers
# ---------------------------------------------------------------------------

def compare_cells(e: BFEmitter, a: int, b: int, result: int, tmp: int) -> None:
    """result = 1 if a == b else 0.  Preserves a and b."""
    e.copy_to(a, result, tmp)
    e.copy_to(b, tmp, T0)
    e.move_to(tmp)
    e.emit("[")
    e.dec(result)
    e.dec(tmp)
    e.move_to(tmp)
    e.emit("]")
    # result == 0 iff equal.  Turn that into 1 iff equal.
    e.set_cell(tmp, 1)
    e.move_to(result)
    e.emit("[")
    e.clear(tmp)
    e.clear(result)
    e.move_to(result)
    e.emit("]")
    e.move_cell(tmp, result)


def compare_eq(e: BFEmitter, cell: int, value: int, result: int, tmp: int) -> None:
    """result = 1 if cell == value else 0.  Preserves cell."""
    e.copy_to(cell, result, tmp)
    e.dec(result, value)
    e.set_cell(tmp, 1)
    e.move_to(result)
    e.emit("[")
    e.clear(tmp)
    e.clear(result)
    e.move_to(result)
    e.emit("]")
    e.move_cell(tmp, result)


def is_in_1_6(e: BFEmitter, cell: int, result: int, tmp: int) -> None:
    """result = 1 if cell in 1..6 else 0."""
    e.clear(result)
    for v in range(1, 7):
        compare_eq(e, cell, v, tmp, T0)
        e.add_to(tmp, result)


# Conditional control cells.  Bodies can freely use every other cell, including
# the tested cell, because the loop condition lives in this dedicated pool.
_ctrl_depth = 0


def _ctrl_alloc() -> int:
    global _ctrl_depth
    cell = CTRL_BASE + _ctrl_depth
    _ctrl_depth += 1
    return cell


def _ctrl_free(n: int = 1) -> None:
    global _ctrl_depth
    _ctrl_depth -= n


def if_nonzero(e: BFEmitter, cell: int, body) -> None:
    """Run body if cell is nonzero.  Destroys cell."""
    ctrl = _ctrl_alloc()
    e.copy_to(cell, ctrl, CTRL_TMP)
    e.move_to(ctrl)
    e.emit("[")
    body(e)
    e.clear(ctrl)
    e.move_to(ctrl)
    e.emit("]")
    e.clear(cell)
    _ctrl_free()


def if_nonzero_fast(e: BFEmitter, cell: int, body) -> None:
    """Compact form for bodies that never touch `cell`."""
    e.move_to(cell)
    e.emit("[")
    body(e)
    e.clear(cell)
    e.move_to(cell)
    e.emit("]")


def if_zero(e: BFEmitter, cell: int, body, tmp: int) -> None:
    """Run body if cell is zero.  Destroys cell."""
    ctrl = _ctrl_alloc()
    e.set_cell(ctrl, 1)
    e.copy_to(cell, CTRL_TMP, CTRL_TMP2)
    e.move_to(CTRL_TMP)
    e.emit("[")
    e.clear(ctrl)
    e.clear(CTRL_TMP)
    e.move_to(CTRL_TMP)
    e.emit("]")
    e.move_to(ctrl)
    e.emit("[")
    body(e)
    e.clear(ctrl)
    e.move_to(ctrl)
    e.emit("]")
    e.clear(cell)
    _ctrl_free()


def if_else(e: BFEmitter, cell: int, on_true, on_false, tmp: int) -> None:
    """Run on_true if cell nonzero, else on_false.  Destroys cell."""
    t = _ctrl_alloc()
    f = _ctrl_alloc()
    e.copy_to(cell, t, CTRL_TMP)
    e.set_cell(f, 1)
    e.move_to(t)
    e.emit("[")
    e.clear(f)
    e.clear(t)
    e.move_to(t)
    e.emit("]")

    e.copy_to(cell, t, CTRL_TMP)
    e.move_to(t)
    e.emit("[")
    on_true(e)
    e.clear(t)
    e.move_to(t)
    e.emit("]")

    e.move_to(f)
    e.emit("[")
    on_false(e)
    e.clear(f)
    e.move_to(f)
    e.emit("]")
    e.clear(cell)
    _ctrl_free(2)


def subtract_cell(e: BFEmitter, dst: int, amount: int, tmp: int) -> None:
    """dst -= amount, amount is a runtime cell.  Clears amount."""
    e.move_to(amount)
    e.emit("[")
    e.dec(dst)
    e.dec(amount)
    e.move_to(amount)
    e.emit("]")


def normalize_piece(e: BFEmitter, piece: int, side: int, out: int, tmp: int) -> None:
    """out = piece - 6 if side is black, else piece.

    White pieces become 1..6 on white's turn and 251..250 on black's; black
    pieces become 1..6 on black's turn and 7..12 on white's.  So `out in 1..6`
    is exactly "this piece belongs to the side to move".
    """
    e.copy_to(piece, out, tmp)
    e.copy_to(side, tmp, T0)
    e.move_to(tmp)
    e.emit("[")
    e.dec(out, 6)
    e.dec(tmp)
    e.move_to(tmp)
    e.emit("]")


# ---------------------------------------------------------------------------
# Dynamic board access
# ---------------------------------------------------------------------------

def read_board(e: BFEmitter, sq: int, dest: int) -> None:
    """dest = BOARD[sq], sq is a runtime cell.  Preserves sq."""
    e.copy_to(sq, RD_WORK, RD_BACKUP)
    e.clear(dest)
    for i in range(64):
        if i:
            e.dec(RD_WORK)
        e.clear(RD_BACKUP)
        e.clear(RD_FLAG)
        e.move_to(RD_WORK)
        e.emit("[")
        e.inc(RD_BACKUP)
        e.inc(RD_FLAG)
        e.dec(RD_WORK)
        e.move_to(RD_WORK)
        e.emit("]")
        e.set_cell(RD_WORK, 1)
        e.move_to(RD_BACKUP)
        e.emit("[")
        e.clear(RD_WORK)
        e.clear(RD_BACKUP)
        e.move_to(RD_BACKUP)
        e.emit("]")
        e.move_to(RD_WORK)
        e.emit("[")
        e.copy_to(BOARD + i, dest, RD_BACKUP)
        e.clear(RD_WORK)
        e.move_to(RD_WORK)
        e.emit("]")
        e.move_cell(RD_FLAG, RD_WORK)


def write_board(e: BFEmitter, sq: int, value: int) -> None:
    """BOARD[sq] = value, sq is a runtime cell.  Preserves sq and value."""
    e.copy_to(sq, RD_WORK, RD_BACKUP)
    for i in range(64):
        if i:
            e.dec(RD_WORK)
        e.clear(RD_BACKUP)
        e.clear(RD_FLAG)
        e.move_to(RD_WORK)
        e.emit("[")
        e.inc(RD_BACKUP)
        e.inc(RD_FLAG)
        e.dec(RD_WORK)
        e.move_to(RD_WORK)
        e.emit("]")
        e.set_cell(RD_WORK, 1)
        e.move_to(RD_BACKUP)
        e.emit("[")
        e.clear(RD_WORK)
        e.clear(RD_BACKUP)
        e.move_to(RD_BACKUP)
        e.emit("]")
        e.move_to(RD_WORK)
        e.emit("[")
        e.clear(BOARD + i)
        e.copy_to(value, BOARD + i, RD_BACKUP)
        e.clear(RD_WORK)
        e.move_to(RD_WORK)
        e.emit("]")
        e.move_cell(RD_FLAG, RD_WORK)


def divmod8(e: BFEmitter, value: int, quotient: int, remainder: int) -> None:
    """quotient = value // 8, remainder = value % 8.  Preserves value."""
    e.copy_to(value, remainder, T0)
    e.clear(quotient)
    for _ in range(8):
        # flag = remainder in 0..7
        in_range = T1
        e.clear(in_range)
        for v in range(8):
            compare_eq(e, remainder, v, T2, T3)
            e.add_to(T2, in_range)
        # if not in_range: remainder -= 8; quotient += 1
        e.set_cell(T0, 1)
        e.move_to(in_range)
        e.emit("[")
        e.clear(T0)
        e.clear(in_range)
        e.move_to(in_range)
        e.emit("]")
        e.move_to(T0)
        e.emit("[")
        e.dec(remainder, 8)
        e.inc(quotient)
        e.clear(T0)
        e.move_to(T0)
        e.emit("]")


# ---------------------------------------------------------------------------
# Board rendering
# ---------------------------------------------------------------------------

def print_board(e: BFEmitter) -> None:
    e.print_string(BORDER)
    for r in range(7, -1, -1):
        for line in range(4):
            for f in range(8):
                sq = r * 8 + f
                dark = 1 if (r + f) % 2 == 0 else 0
                e.print_char("|")
                # Dispatch on the static board cell.
                for code in range(13):
                    compare_eq(e, BOARD + sq, code, MG_FLAG, MG_TMP0)

                    def body(e, code=code, line=line, dark=dark):
                        if code == 0:
                            e.print_string(":" * 7 if dark else " " * 7)
                        else:
                            e.print_string(GLYPHS[(code, dark)][line])

                    if_nonzero_fast(e, MG_FLAG, body)
            e.print_char("|")
            e.print_char("\n")
        e.print_string(BOTTOM_BORDER if r == 0 else BORDER)


# ---------------------------------------------------------------------------
# Program
# ---------------------------------------------------------------------------

def init_board(e: BFEmitter) -> None:
    for i, piece in enumerate(INITIAL_BOARD):
        e.set_cell(BOARD + i, piece)
    e.set_cell(SIDE, 0)
    e.set_cell(EP_SQ, 0)
    e.set_cell(WK_CASTLE, 1)
    e.set_cell(WQ_CASTLE, 1)
    e.set_cell(BK_CASTLE, 1)
    e.set_cell(BQ_CASTLE, 1)
    e.set_cell(WK_SQ, 4)
    e.set_cell(BK_SQ, 60)
    e.set_cell(HALFMOVE, 0)
    e.set_cell(ZERO, 0)


# ---------------------------------------------------------------------------
# Extra helpers
# ---------------------------------------------------------------------------

def is_in_0_7(e: BFEmitter, cell: int, result: int, tmp: int) -> None:
    e.clear(result)
    for v in range(8):
        compare_eq(e, cell, v, tmp, T0)
        e.add_to(tmp, result)


def mul8_add(e: BFEmitter, tr: int, tf: int, out: int, work: int, tmp: int) -> None:
    """out = tr * 8 + tf."""
    e.clear(out)
    e.copy_to(tr, work, tmp)
    e.move_to(work)
    e.emit("[")
    e.inc(out, 8)
    e.dec(work)
    e.move_to(work)
    e.emit("]")
    e.copy_to(tf, work, tmp)
    e.move_cell(work, out)


def bounds_ok(e: BFEmitter, tr: int, tf: int, dr: int, df: int,
              proceed: int, cont: int | None) -> None:
    """proceed = 1 if (tr+dr, tf+df) stays on the board."""
    e.set_cell(proceed, 1)
    bad_r = {1: [7], -1: [0], 2: [6, 7], -2: [0, 1]}.get(dr, [])
    bad_f = {1: [7], -1: [0], 2: [6, 7], -2: [0, 1]}.get(df, [])
    for v in bad_r:
        compare_eq(e, tr, v, T0, T1)
        if_nonzero_fast(e, T0, lambda e: e.clear(proceed))
    for v in bad_f:
        compare_eq(e, tf, v, T0, T1)
        if_nonzero_fast(e, T0, lambda e: e.clear(proceed))
    if cont is not None:
        e.copy_to(proceed, T0, T1)
        if_zero(e, T0, lambda e: e.clear(cont), T1)


# ---------------------------------------------------------------------------
# Input
# ---------------------------------------------------------------------------

def read_line(e: BFEmitter) -> None:
    """Read one line into INPUT_BUF, set INPUT_LEN and READ_EOF."""
    e.clear(READ_EOF)
    for i in range(INPUT_CAP):
        e.clear(INPUT_BUF + i)

    idx, cont, ch = T0, T1, T2
    e.clear(idx)
    e.set_cell(cont, 1)
    e.move_to(cont)
    e.emit("[")
    e.clear(ch)
    e.input(ch)

    # EOF
    compare_eq(e, ch, 0, T3, T4)
    def on_eof(e):
        e.set_cell(READ_EOF, 1)
        e.clear(cont)
    if_nonzero(e, T3, on_eof)

    # newline
    compare_eq(e, ch, 10, T3, T4)
    if_nonzero(e, T3, lambda e: e.clear(cont))

    # carriage return: ignore (do not store)
    store = T5
    e.set_cell(store, 1)
    for term in (0, 10, 13):
        compare_eq(e, ch, term, T3, T4)
        if_nonzero(e, T3, lambda e: e.clear(store))

    e.copy_to(cont, T3, T4)
    def maybe_store(e):
        e.copy_to(store, T3, T4)
        def do_store(e):
            # write ch to INPUT_BUF[idx]
            for i in range(INPUT_CAP):
                compare_eq(e, idx, i, T4, T6)
                if_nonzero(e, T4, lambda e, i=i: e.move_cell(ch, INPUT_BUF + i))
            e.inc(idx)
            compare_eq(e, idx, INPUT_CAP, T4, T6)
            if_nonzero(e, T4, lambda e: e.clear(cont))
        if_nonzero(e, T3, do_store)
    if_nonzero(e, T3, maybe_store)

    e.move_to(cont)
    e.emit("]")
    e.copy_to(idx, INPUT_LEN, T3)


# ---------------------------------------------------------------------------
# Attack detection
# ---------------------------------------------------------------------------

def normalize_attack_piece(e: BFEmitter, piece: int, out: int) -> None:
    """out = piece - AT_OFF (AT_OFF is 0 for white attackers, 6 for black)."""
    e.copy_to(piece, out, AT_T0)
    e.copy_to(AT_OFF, AT_T0, AT_T1)
    e.move_to(AT_T0)
    e.emit("[")
    e.dec(out)
    e.dec(AT_T0)
    e.move_to(AT_T0)
    e.emit("]")


def attack_step(e: BFEmitter, dr: int, df: int, types: tuple[int, ...],
                sliding: bool) -> None:
    """Advance AT_TR/AT_TF/AT_TARGET once and test the piece there."""
    offset = dr * 8 + df
    bounds_ok(e, AT_TR, AT_TF, dr, df, AT_PROCEED, AT_CONT)
    e.copy_to(AT_PROCEED, AT_T0, AT_T1)
    def body(e):
        if dr > 0:
            e.inc(AT_TR, dr)
        elif dr < 0:
            e.dec(AT_TR, -dr)
        if df > 0:
            e.inc(AT_TF, df)
        elif df < 0:
            e.dec(AT_TF, -df)
        if offset > 0:
            e.inc(AT_TARGET, offset)
        elif offset < 0:
            e.dec(AT_TARGET, -offset)
        read_board(e, AT_TARGET, AT_PIECE)
        e.copy_to(AT_PIECE, AT_T0, AT_T1)
        def occupied(e):
            normalize_attack_piece(e, AT_PIECE, AT_NORM)
            for typ in types:
                compare_eq(e, AT_NORM, typ, AT_T0, AT_T1)
                if_nonzero(e, AT_T0, lambda e: e.set_cell(AT_ATTACKED, 1))
            if sliding:
                e.clear(AT_CONT)
        if_nonzero(e, AT_T0, occupied)
    if_nonzero(e, AT_T0, body)


def attack_offset(e: BFEmitter, dr: int, df: int, types: tuple[int, ...]) -> None:
    """One non-sliding step from AT_SQ."""
    e.copy_to(AT_SQ, AT_TARGET, AT_T0)
    e.copy_to(AT_R, AT_TR, AT_T0)
    e.copy_to(AT_F, AT_TF, AT_T0)
    attack_step(e, dr, df, types, sliding=False)


def is_square_attacked(e: BFEmitter, sq_cell: int, by_white_cell: int,
                       result_cell: int) -> None:
    """result = 1 if sq is attacked by the side selected by by_white."""
    e.copy_to(sq_cell, AT_SQ, AT_T0)
    e.copy_to(by_white_cell, AT_BY_WHITE, AT_T0)
    divmod8(e, AT_SQ, AT_R, AT_F)

    # AT_OFF = 0 for white attackers, 6 for black attackers
    e.copy_to(AT_BY_WHITE, AT_T0, AT_T1)
    if_else(e, AT_T0,
            lambda e: e.set_cell(AT_OFF, 0),
            lambda e: e.set_cell(AT_OFF, 6),
            AT_T1)

    e.clear(AT_ATTACKED)

    # Sliding rays: orthogonal (rook=4, queen=5), diagonal (bishop=3, queen=5)
    for dr, df, types in (
        (-1, 0, (4, 5)), (1, 0, (4, 5)), (0, -1, (4, 5)), (0, 1, (4, 5)),
        (-1, -1, (3, 5)), (-1, 1, (3, 5)), (1, -1, (3, 5)), (1, 1, (3, 5)),
    ):
        e.copy_to(AT_SQ, AT_TARGET, AT_T0)
        e.copy_to(AT_R, AT_TR, AT_T0)
        e.copy_to(AT_F, AT_TF, AT_T0)
        e.set_cell(AT_CONT, 1)
        e.move_to(AT_CONT)
        e.emit("[")
        attack_step(e, dr, df, types, sliding=True)
        e.move_to(AT_CONT)
        e.emit("]")

    # Knights
    for dr, df in ((1, 2), (2, 1), (-1, 2), (-2, 1),
                   (1, -2), (2, -1), (-1, -2), (-2, -1)):
        attack_offset(e, dr, df, (2,))

    # Pawns.  A white pawn attacks from one rank below the target.
    e.copy_to(AT_BY_WHITE, AT_T0, AT_T1)
    def white_pawns(e):
        attack_offset(e, -1, -1, (1,))
        attack_offset(e, -1, 1, (1,))
    def black_pawns(e):
        attack_offset(e, 1, -1, (1,))
        attack_offset(e, 1, 1, (1,))
    if_else(e, AT_T0, white_pawns, black_pawns, AT_T1)

    # Kings
    for dr, df in ((-1, -1), (-1, 0), (-1, 1), (0, -1),
                   (0, 1), (1, -1), (1, 0), (1, 1)):
        attack_offset(e, dr, df, (6,))

    e.copy_to(AT_ATTACKED, result_cell, AT_T0)


# ---------------------------------------------------------------------------
# Make / unmake for legality testing
# ---------------------------------------------------------------------------

def castle_rook_move(e: BFEmitter, rf: int, rt: int) -> None:
    e.copy_to(BOARD + rf, LG_SAVED_ROOK, LG_T0)
    e.clear(BOARD + rf)
    e.copy_to(LG_SAVED_ROOK, BOARD + rt, LG_T0)


def make_move(e: BFEmitter) -> None:
    e.copy_to(LG_TP, LG_SAVED_TP, LG_T0)
    e.clear(LG_IS_EP)
    e.clear(LG_IS_CASTLE)

    # En passant: moving pawn, empty target, target == EP_SQ, EP_SQ != 0.
    normalize_piece(e, LG_MP, SIDE, LG_T0, LG_T1)
    compare_eq(e, LG_T0, 1, LG_T1, LG_T2)          # pawn?
    e.copy_to(LG_T1, LG_T2, LG_T3)
    def ep_check(e):
        compare_eq(e, LG_TP, 0, LG_T3, LG_T4)
        e.copy_to(LG_T3, LG_T4, LG_T5)
        def ep_check2(e):
            compare_cells(e, LG_TO, EP_SQ, LG_T5, LG_T6)
            e.copy_to(LG_T5, LG_T6, LG_T7)
            def ep_check3(e):
                e.copy_to(EP_SQ, LG_T7, LG_T8)
                def do_ep(e):
                    e.set_cell(LG_IS_EP, 1)
                    e.copy_to(LG_TO, LG_EP_SQ, LG_T8)
                    e.copy_to(SIDE, LG_T8, LG_T9)
                    def black_ep(e):
                        e.inc(LG_EP_SQ, 8)
                    def white_ep(e):
                        e.dec(LG_EP_SQ, 8)
                    if_else(e, LG_T8, black_ep, white_ep, LG_T9)
                    read_board(e, LG_EP_SQ, LG_SAVED_EP)
                    write_board(e, LG_EP_SQ, ZERO)
                if_nonzero(e, LG_T7, do_ep)
            if_nonzero(e, LG_T6, ep_check3)
        if_nonzero(e, LG_T4, ep_check2)
    if_nonzero(e, LG_T2, ep_check)

    # Castling: moving king two squares.
    normalize_piece(e, LG_MP, SIDE, LG_T0, LG_T1)
    compare_eq(e, LG_T0, 6, LG_T1, LG_T2)
    e.copy_to(LG_T1, LG_T2, LG_T3)
    def castle_check(e):
        # TO == FROM+2 ?
        e.copy_to(LG_FROM, LG_T3, LG_T4)
        e.inc(LG_T3, 2)
        compare_cells(e, LG_T3, LG_TO, LG_T4, LG_T5)
        e.copy_to(LG_T4, LG_T5, LG_T6)
        def castle_ks(e):
            e.set_cell(LG_IS_CASTLE, 1)
            for target, rf, rt in ((6, 7, 5), (62, 63, 61)):
                compare_eq(e, LG_TO, target, LG_T6, LG_T7)
                if_nonzero(e, LG_T6, lambda e, rf=rf, rt=rt: castle_rook_move(e, rf, rt))
        if_nonzero(e, LG_T5, castle_ks)
        # TO == FROM-2 ?
        e.copy_to(LG_FROM, LG_T3, LG_T4)
        e.dec(LG_T3, 2)
        compare_cells(e, LG_T3, LG_TO, LG_T4, LG_T5)
        e.copy_to(LG_T4, LG_T5, LG_T6)
        def castle_qs(e):
            e.set_cell(LG_IS_CASTLE, 1)
            for target, rf, rt in ((2, 0, 3), (58, 56, 59)):
                compare_eq(e, LG_TO, target, LG_T6, LG_T7)
                if_nonzero(e, LG_T6, lambda e, rf=rf, rt=rt: castle_rook_move(e, rf, rt))
        if_nonzero(e, LG_T5, castle_qs)
    if_nonzero(e, LG_T2, castle_check)

    write_board(e, LG_FROM, ZERO)
    write_board(e, LG_TO, LG_MP)


def unmake_move(e: BFEmitter) -> None:
    write_board(e, LG_FROM, LG_MP)
    write_board(e, LG_TO, LG_SAVED_TP)

    e.copy_to(LG_IS_EP, LG_T0, LG_T1)
    if_nonzero(e, LG_T0, lambda e: write_board(e, LG_EP_SQ, LG_SAVED_EP))

    e.copy_to(LG_IS_CASTLE, LG_T0, LG_T1)
    def undo_castle(e):
        for target, rf, rt in ((6, 5, 7), (2, 3, 0), (62, 61, 63), (58, 59, 56)):
            compare_eq(e, LG_TO, target, LG_T1, LG_T2)
            if_nonzero(e, LG_T1, lambda e, rf=rf, rt=rt: (
                e.clear(BOARD + rf),
                e.copy_to(LG_SAVED_ROOK, BOARD + rt, LG_T2),
            ))
    if_nonzero(e, LG_T0, undo_castle)


def set_king_square(e: BFEmitter) -> None:
    normalize_piece(e, LG_MP, SIDE, LG_T0, LG_T1)
    compare_eq(e, LG_T0, 6, LG_T1, LG_T2)
    e.copy_to(LG_T1, LG_T2, LG_T3)
    def is_king(e):
        e.copy_to(LG_TO, LG_KSQ, LG_T3)
    def not_king(e):
        e.copy_to(SIDE, LG_T3, LG_T4)
        def black_king_sq(e):
            e.copy_to(BK_SQ, LG_KSQ, LG_T4)
        def white_king_sq(e):
            e.copy_to(WK_SQ, LG_KSQ, LG_T4)
        if_else(e, LG_T3, black_king_sq, white_king_sq, LG_T4)
    if_else(e, LG_T2, is_king, not_king, LG_T3)


# ---------------------------------------------------------------------------
# Candidate processing
# ---------------------------------------------------------------------------

def do_legality(e: BFEmitter) -> None:
    e.copy_to(MG_FROM, LG_FROM, MG_TMP0)
    e.copy_to(MG_TO, LG_TO, MG_TMP0)
    e.copy_to(MG_MP, LG_MP, MG_TMP0)
    e.copy_to(MG_TP, LG_TP, MG_TMP0)

    # by_white = SIDE: white moves are tested against black attackers, etc.
    e.copy_to(SIDE, MG_TMP0, MG_TMP1)

    # Castling may not start in, or pass through, check.
    normalize_piece(e, LG_MP, SIDE, LG_T0, LG_T1)
    compare_eq(e, LG_T0, 6, LG_T1, LG_T2)
    e.copy_to(LG_T1, LG_T2, LG_T3)
    castle_ok = MG_TMP3
    e.set_cell(castle_ok, 1)
    def check_castle(e):
        e.copy_to(LG_FROM, LG_T3, LG_T4)
        e.inc(LG_T3, 2)
        compare_cells(e, LG_T3, LG_TO, LG_T4, LG_T5)
        e.copy_to(LG_T4, LG_T5, LG_T6)
        def castle_yes(e):
            # from-square must not be attacked
            is_square_attacked(e, LG_FROM, MG_TMP0, LG_T6)
            e.copy_to(LG_T6, LG_T7, LG_T8)
            if_nonzero(e, LG_T7, lambda e: e.clear(castle_ok))
            # intermediate square
            e.copy_to(LG_FROM, LG_T7, LG_T8)
            e.inc(LG_T7)
            is_square_attacked(e, LG_T7, MG_TMP0, LG_T8)
            e.copy_to(LG_T8, LG_T9, LG_T3)
            if_nonzero(e, LG_T9, lambda e: e.clear(castle_ok))
        if_nonzero(e, LG_T5, castle_yes)
        # Also handle queenside: TO == FROM-2
        e.copy_to(LG_FROM, LG_T3, LG_T4)
        e.dec(LG_T3, 2)
        compare_cells(e, LG_T3, LG_TO, LG_T4, LG_T5)
        e.copy_to(LG_T4, LG_T5, LG_T6)
        def castle_qs(e):
            is_square_attacked(e, LG_FROM, MG_TMP0, LG_T6)
            e.copy_to(LG_T6, LG_T7, LG_T8)
            if_nonzero(e, LG_T7, lambda e: e.clear(castle_ok))
            e.copy_to(LG_FROM, LG_T7, LG_T8)
            e.dec(LG_T7)
            is_square_attacked(e, LG_T7, MG_TMP0, LG_T8)
            e.copy_to(LG_T8, LG_T9, LG_T3)
            if_nonzero(e, LG_T9, lambda e: e.clear(castle_ok))
        if_nonzero(e, LG_T5, castle_qs)
    if_nonzero(e, LG_T2, check_castle)

    def do_make_and_test(e):
        make_move(e)
        set_king_square(e)
        is_square_attacked(e, LG_KSQ, MG_TMP0, LG_LEGAL)
        unmake_move(e)

        e.copy_to(LG_LEGAL, LG_T0, LG_T1)
        def legal(e):
            e.copy_to(MG_MODE, LG_T1, LG_T2)
            def validate_mode(e):
                e.set_cell(MG_MOVE_VALID, 1)
            def search_mode(e):
                e.set_cell(MG_HAVE_LEGAL, 1)
            if_else(e, LG_T1, validate_mode, search_mode, LG_T2)
        if_zero(e, LG_T0, legal, LG_T1)

    e.copy_to(castle_ok, MG_TMP4, MG_TMP5)
    if_nonzero(e, MG_TMP4, do_make_and_test)


def record_candidate(e: BFEmitter) -> None:
    """Store the current pseudo-legal candidate if it is the next one wanted.

    MG_SKIP counts how many eligible candidates to skip.  MG_FOUND is cleared at
    the start of each generate_one() pass and set when this pass stored one.
    In validate mode only the requested from/to pair is eligible.
    """
    e.set_cell(RC_ELIG, 1)

    e.copy_to(MG_MODE, RC_F0, RC_T0)
    def validate_mode(e):
        compare_cells(e, MG_FROM, MG_TARGET_FROM, RC_F0, RC_T0)
        e.copy_to(RC_F0, RC_T0, REC_T1)          # RC_T0 = from-match flag
        def from_matches(e):
            compare_cells(e, MG_TARGET, MG_TARGET_TO, RC_F0, RC_T0)
            e.copy_to(RC_F0, RC_T0, REC_T1)      # RC_T0 = to-match flag
            if_zero(e, RC_T0, lambda e: e.clear(RC_ELIG), REC_T1)
        def from_mismatch(e):
            e.clear(RC_ELIG)
        if_else(e, RC_T0, from_matches, from_mismatch, REC_T1)
    if_nonzero(e, RC_F0, validate_mode)

    e.copy_to(MG_FOUND, RC_F0, RC_T0)
    def not_found(e):
        e.copy_to(RC_ELIG, RC_F0, RC_T0)
        def eligible(e):
            e.copy_to(MG_SKIP, RC_F0, RC_T0)
            def skip_zero(e):
                e.copy_to(MG_FROM, MG_CHOSEN_FROM, RC_T0)
                e.copy_to(MG_TARGET, MG_CHOSEN_TO, RC_T0)
                e.copy_to(MG_MP, MG_CHOSEN_MP, RC_T0)
                e.copy_to(MG_TPIECE, MG_CHOSEN_TP, RC_T0)
                e.copy_to(MG_TARGET, MG_TO, RC_T0)
                e.copy_to(MG_TPIECE, MG_TP, RC_T0)
                e.set_cell(MG_FOUND, 1)
            def skip_more(e):
                e.dec(MG_SKIP)
            if_else(e, RC_F0, skip_more, skip_zero, RC_T0)
        if_nonzero(e, RC_F0, eligible)
    if_zero(e, RC_F0, not_found, RC_T0)


# ---------------------------------------------------------------------------
# Move generation
# ---------------------------------------------------------------------------

def handle_target(e: BFEmitter, stop_on_block: bool) -> None:
    normalize_piece(e, MG_TPIECE, SIDE, MG_TPNORM, MG_TMP0)
    is_in_1_6(e, MG_TPNORM, MG_FRIENDLY, MG_TMP0)

    process = MG_TMP1
    e.clear(process)
    e.copy_to(MG_TPIECE, MG_TMP2, MG_TMP3)
    def occupied_target(e):
        e.copy_to(MG_FRIENDLY, MG_TMP3, MG_TMP4)
        def not_friendly(e):
            e.set_cell(process, 1)
        if_zero(e, MG_TMP3, not_friendly, MG_TMP4)
    def empty_target(e):
        e.set_cell(process, 1)
    if_else(e, MG_TMP2, occupied_target, empty_target, MG_TMP3)

    if_nonzero_fast(e, process, lambda e: record_candidate(e))

    if stop_on_block:
        e.copy_to(MG_TPIECE, MG_TMP2, MG_TMP3)
        if_nonzero(e, MG_TMP2, lambda e: e.clear(MG_CONT))


def single_step(e: BFEmitter, dr: int, df: int) -> None:
    e.copy_to(MG_SQ, MG_TARGET, MG_TMP0)
    e.copy_to(MG_RANK, MG_TR, MG_TMP0)
    e.copy_to(MG_FILE, MG_TF, MG_TMP0)
    bounds_ok(e, MG_TR, MG_TF, dr, df, MG_PROCEED, None)
    e.copy_to(MG_PROCEED, MG_TMP0, MG_TMP1)
    offset = dr * 8 + df
    def body(e):
        if dr > 0:
            e.inc(MG_TR, dr)
        elif dr < 0:
            e.dec(MG_TR, -dr)
        if df > 0:
            e.inc(MG_TF, df)
        elif df < 0:
            e.dec(MG_TF, -df)
        if offset > 0:
            e.inc(MG_TARGET, offset)
        elif offset < 0:
            e.dec(MG_TARGET, -offset)
        read_board(e, MG_TARGET, MG_TPIECE)
        handle_target(e, stop_on_block=False)
    if_nonzero(e, MG_TMP0, body)


def slide_ray(e: BFEmitter, dr: int, df: int) -> None:
    e.copy_to(MG_SQ, MG_TARGET, MG_TMP0)
    e.copy_to(MG_RANK, MG_TR, MG_TMP0)
    e.copy_to(MG_FILE, MG_TF, MG_TMP0)
    e.set_cell(MG_CONT, 1)
    e.move_to(MG_CONT)
    e.emit("[")
    bounds_ok(e, MG_TR, MG_TF, dr, df, MG_PROCEED, MG_CONT)
    e.copy_to(MG_PROCEED, MG_TMP0, MG_TMP1)
    offset = dr * 8 + df
    def body(e):
        if dr > 0:
            e.inc(MG_TR, dr)
        elif dr < 0:
            e.dec(MG_TR, -dr)
        if df > 0:
            e.inc(MG_TF, df)
        elif df < 0:
            e.dec(MG_TF, -df)
        if offset > 0:
            e.inc(MG_TARGET, offset)
        elif offset < 0:
            e.dec(MG_TARGET, -offset)
        read_board(e, MG_TARGET, MG_TPIECE)
        handle_target(e, stop_on_block=True)
    if_nonzero(e, MG_TMP0, body)
    e.move_to(MG_CONT)
    e.emit("]")


def gen_pawn_dir(e: BFEmitter, direction: int, start_rank: int, promo_rank: int) -> None:
    # One square forward.
    compare_eq(e, MG_RANK, promo_rank, MG_TMP0, MG_TMP1)
    def not_promo(e):
        e.copy_to(MG_SQ, MG_TARGET, MG_TMP0)
        if direction > 0:
            e.inc(MG_TARGET, 8 * direction)
        else:
            e.dec(MG_TARGET, 8 * -direction)
        read_board(e, MG_TARGET, MG_TPIECE)
        def empty(e):
            e.copy_to(MG_TARGET, MG_TO, MG_TMP1)
            e.copy_to(MG_TPIECE, MG_TP, MG_TMP1)
            record_candidate(e)
        e.copy_to(MG_TPIECE, MG_TMP1, MG_TMP2)
        if_zero(e, MG_TMP1, empty, MG_TMP2)
    if_zero(e, MG_TMP0, not_promo, MG_TMP1)

    # Two squares from the starting rank.
    compare_eq(e, MG_RANK, start_rank, MG_TMP0, MG_TMP1)
    def double_push(e):
        # first square empty
        e.copy_to(MG_SQ, MG_TMP2, MG_TMP3)
        if direction > 0:
            e.inc(MG_TMP2, 8)
        else:
            e.dec(MG_TMP2, 8)
        read_board(e, MG_TMP2, MG_TMP3)
        def first_empty(e):
            e.copy_to(MG_SQ, MG_TARGET, MG_TMP3)
            if direction > 0:
                e.inc(MG_TARGET, 16)
            else:
                e.dec(MG_TARGET, 16)
            read_board(e, MG_TARGET, MG_TPIECE)
            e.copy_to(MG_TPIECE, MG_TMP4, MG_TMP5)
            def second_empty(e):
                e.copy_to(MG_TARGET, MG_TO, MG_TMP5)
                e.copy_to(MG_TPIECE, MG_TP, MG_TMP5)
                record_candidate(e)
            if_zero(e, MG_TMP4, second_empty, MG_TMP5)
        e.copy_to(MG_TMP3, MG_TMP4, MG_TMP5)
        if_zero(e, MG_TMP4, first_empty, MG_TMP5)
    if_nonzero(e, MG_TMP0, double_push)

    # Captures.
    for df in (-1, 1):
        if df < 0:
            compare_eq(e, MG_FILE, 0, MG_TMP0, MG_TMP1)
        else:
            compare_eq(e, MG_FILE, 7, MG_TMP0, MG_TMP1)
        def capture(e, df=df):
            compare_eq(e, MG_RANK, promo_rank, MG_TMP1, MG_TMP2)
            def capture_move(e, df=df):
                e.copy_to(MG_SQ, MG_TARGET, MG_TMP2)
                if direction > 0:
                    e.inc(MG_TARGET, 8)
                else:
                    e.dec(MG_TARGET, 8)
                if df < 0:
                    e.dec(MG_TARGET, 1)
                else:
                    e.inc(MG_TARGET, 1)
                read_board(e, MG_TARGET, MG_TPIECE)
                e.copy_to(MG_TPIECE, MG_TMP3, MG_TMP4)
                def occupied(e):
                    handle_target(e, stop_on_block=False)
                def empty(e):
                    compare_cells(e, MG_TARGET, EP_SQ, MG_TMP4, MG_TMP5)
                    e.copy_to(MG_TMP4, MG_TMP5, MG_TMP6)
                    def ep_ok(e):
                        e.copy_to(EP_SQ, MG_TMP6, MG_TMP7)
                        def ep_move(e):
                            e.copy_to(MG_TARGET, MG_TO, MG_TMP7)
                            e.copy_to(MG_TPIECE, MG_TP, MG_TMP7)
                            record_candidate(e)
                        if_nonzero(e, MG_TMP6, ep_move)
                    if_nonzero(e, MG_TMP5, ep_ok)
                if_else(e, MG_TMP3, occupied, empty, MG_TMP4)
            if_zero(e, MG_TMP1, capture_move, MG_TMP2)
        if_zero(e, MG_TMP0, capture, MG_TMP1)


def gen_pawn(e: BFEmitter) -> None:
    e.copy_to(SIDE, MG_TMP0, MG_TMP1)
    if_else(e, MG_TMP0,
            lambda e: gen_pawn_dir(e, -1, 6, 0),
            lambda e: gen_pawn_dir(e, 1, 1, 7),
            MG_TMP1)


def gen_knight(e: BFEmitter) -> None:
    for dr, df in ((1, 2), (2, 1), (-1, 2), (-2, 1),
                   (1, -2), (2, -1), (-1, -2), (-2, -1)):
        single_step(e, dr, df)


def gen_castle(e: BFEmitter, rights: int, empty_squares: tuple[int, ...],
               rook_sq: int, rook_piece: int, target: int) -> None:
    e.copy_to(rights, MG_TMP0, MG_TMP1)
    def body(e):
        valid = MG_TMP1
        e.set_cell(valid, 1)
        for sq in empty_squares:
            e.copy_to(BOARD + sq, MG_TMP2, MG_TMP3)
            e.copy_to(MG_TMP2, MG_TMP3, MG_TMP4)
            if_nonzero(e, MG_TMP3, lambda e: e.clear(valid))
        e.copy_to(BOARD + rook_sq, MG_TMP2, MG_TMP3)
        compare_eq(e, MG_TMP2, rook_piece, MG_TMP4, MG_TMP5)
        if_zero(e, MG_TMP4, lambda e: e.clear(valid), MG_TMP5)
        e.copy_to(valid, MG_TMP4, MG_TMP5)
        def emit(e):
            e.set_cell(MG_TARGET, target)
            e.clear(MG_TPIECE)
            e.copy_to(MG_TARGET, MG_TO, MG_TMP5)
            e.copy_to(MG_TPIECE, MG_TP, MG_TMP5)
            record_candidate(e)
        if_nonzero(e, MG_TMP4, emit)
    if_nonzero(e, MG_TMP0, body)


def gen_king(e: BFEmitter) -> None:
    for dr, df in ((-1, -1), (-1, 0), (-1, 1), (0, -1),
                   (0, 1), (1, -1), (1, 0), (1, 1)):
        single_step(e, dr, df)

    compare_eq(e, SIDE, 0, MG_TMP0, MG_TMP1)
    def white_castle(e):
        compare_eq(e, MG_SQ, 4, MG_TMP1, MG_TMP2)
        def on_start(e):
            gen_castle(e, WK_CASTLE, (5, 6), 7, WHITE_ROOK, 6)
            gen_castle(e, WQ_CASTLE, (1, 2, 3), 0, WHITE_ROOK, 2)
        if_nonzero(e, MG_TMP1, on_start)
    if_nonzero(e, MG_TMP0, white_castle)

    compare_eq(e, SIDE, 1, MG_TMP0, MG_TMP1)
    def black_castle(e):
        compare_eq(e, MG_SQ, 60, MG_TMP1, MG_TMP2)
        def on_start(e):
            gen_castle(e, BK_CASTLE, (61, 62), 63, BLACK_ROOK, 62)
            gen_castle(e, BQ_CASTLE, (57, 58, 59), 56, BLACK_ROOK, 58)
        if_nonzero(e, MG_TMP1, on_start)
    if_nonzero(e, MG_TMP0, black_castle)


def gen_slider(e: BFEmitter, directions) -> None:
    for dr, df in directions:
        slide_ray(e, dr, df)


def generate_one(e: BFEmitter) -> None:
    """Scan the board once and store the next wanted pseudo-legal candidate."""
    e.clear(MG_FOUND)
    e.clear(MG_SQ)
    e.clear(MG_RANK)
    e.clear(MG_FILE)
    e.set_cell(MG_COUNTER, 64)

    e.move_to(MG_COUNTER)
    e.emit("[")
    read_board(e, MG_SQ, MG_PIECE)
    normalize_piece(e, MG_PIECE, SIDE, MG_NORM, MG_TMP0)
    is_in_1_6(e, MG_NORM, MG_MINE, MG_TMP0)

    def on_piece(e):
        e.copy_to(MG_SQ, MG_FROM, MG_TMP0)
        e.copy_to(MG_PIECE, MG_MP, MG_TMP0)
        def pawn(e):
            gen_pawn(e)
        def knight(e):
            gen_knight(e)
        def bishop(e):
            gen_slider(e, [(-1, -1), (-1, 1), (1, -1), (1, 1)])
        def rook(e):
            gen_slider(e, [(-1, 0), (1, 0), (0, -1), (0, 1)])
        def queen(e):
            gen_slider(e, [(-1, -1), (-1, 1), (1, -1), (1, 1),
                           (-1, 0), (1, 0), (0, -1), (0, 1)])
        def king(e):
            gen_king(e)
        for v, fn in ((1, pawn), (2, knight), (3, bishop),
                      (4, rook), (5, queen), (6, king)):
            compare_eq(e, MG_NORM, v, MG_TMP0, MG_TMP1)
            if_nonzero(e, MG_TMP0, fn)

    if_nonzero_fast(e, MG_MINE, on_piece)

    e.inc(MG_SQ)
    e.inc(MG_FILE)
    compare_eq(e, MG_FILE, 8, MG_TMP0, MG_TMP1)
    def next_rank(e):
        e.clear(MG_FILE)
        e.inc(MG_RANK)
    if_nonzero(e, MG_TMP0, next_rank)
    e.dec(MG_COUNTER)
    e.move_to(MG_COUNTER)
    e.emit("]")


def scan_moves(e: BFEmitter) -> None:
    """Find candidates one at a time, testing each with the shared legality code.

    MG_MODE == 1: validate the single move in MG_TARGET_FROM/MG_TARGET_TO.
    MG_MODE == 0: set MG_HAVE_LEGAL if any legal move exists.
    """
    e.clear(MG_SKIP)
    e.clear(MG_HAVE_LEGAL)
    e.set_cell(MG_SCAN_CONT, 1)
    e.move_to(MG_SCAN_CONT)
    e.emit("[")
    # generate_one consumes MG_SKIP; keep it as the persistent cursor.
    e.copy_to(MG_SKIP, MG_SAVED_SKIP, MG_TMP0)
    generate_one(e)
    e.copy_to(MG_SAVED_SKIP, MG_SKIP, MG_TMP0)

    e.copy_to(MG_FOUND, MG_TMP0, MG_TMP1)
    def process(e):
        # generate_one leaves the scanner on the last square; restore the
        # candidate that record_candidate actually stored.
        e.copy_to(MG_CHOSEN_FROM, MG_FROM, MG_TMP0)
        e.copy_to(MG_CHOSEN_TO, MG_TO, MG_TMP0)
        e.copy_to(MG_CHOSEN_MP, MG_MP, MG_TMP0)
        e.copy_to(MG_CHOSEN_TP, MG_TP, MG_TMP0)
        do_legality(e)
        e.inc(MG_SKIP)
        e.copy_to(MG_MODE, MG_TMP1, MG_TMP2)
        def validate_mode(e):
            e.clear(MG_SCAN_CONT)
        def search_mode(e):
            e.copy_to(MG_HAVE_LEGAL, MG_TMP2, MG_TMP3)
            if_nonzero(e, MG_TMP2, lambda e: e.clear(MG_SCAN_CONT))
        if_else(e, MG_TMP1, validate_mode, search_mode, MG_TMP2)
    if_nonzero(e, MG_TMP0, process)

    # No candidate this pass -> done.
    e.copy_to(MG_FOUND, MG_TMP0, MG_TMP1)
    if_zero(e, MG_TMP0, lambda e: e.clear(MG_SCAN_CONT), MG_TMP1)

    e.move_to(MG_SCAN_CONT)
    e.emit("]")


# ---------------------------------------------------------------------------
# Draw detection: fifty-move clock, threefold repetition, dead positions
# ---------------------------------------------------------------------------

def hash_step(e: BFEmitter, h: int, multiplier: int, add_cell: int) -> None:
    """h = (h * multiplier + add_cell) mod 256."""
    e.copy_to(h, EQ_A0, EQ_A1)
    e.clear(h)
    for _ in range(multiplier):
        e.copy_to(EQ_A0, EQ_A1, EQ_A2)
        e.move_cell(EQ_A1, h)
    e.copy_to(add_cell, EQ_A1, EQ_A2)
    e.move_cell(EQ_A1, h)


def compute_position_hash(e: BFEmitter) -> None:
    """Hash board + side + en passant + castling rights into HASH1/HASH2.

    Two polynomial hashes over the 64 squares (one forward, one reversed) give
    a 16-bit fingerprint.  A threefold draw needs the current fingerprint to
    match two earlier entries, so an accidental collision is negligible.
    """
    e.set_cell(HASH1, 1)
    e.set_cell(HASH2, 1)
    for i in range(64):
        hash_step(e, HASH1, 7, BOARD + i)
        hash_step(e, HASH2, 11, BOARD + (63 - i))
    hash_step(e, HASH1, 3, SIDE)
    hash_step(e, HASH2, 5, SIDE)
    hash_step(e, HASH1, 5, EP_SQ)
    hash_step(e, HASH2, 7, EP_SQ)
    for cell in (WK_CASTLE, WQ_CASTLE, BK_CASTLE, BQ_CASTLE):
        hash_step(e, HASH1, 7, cell)
        hash_step(e, HASH2, 11, cell)

    # Unused history slots are (0, 0); make sure a real position is never both
    # bytes zero so it cannot be counted against the empty tail.
    both = MAT_TMP
    e.set_cell(both, 1)
    e.copy_to(HASH1, EQ_A0, EQ_A1)
    if_nonzero(e, EQ_A0, lambda e: e.clear(both))
    e.copy_to(HASH2, EQ_A0, EQ_A1)
    if_nonzero(e, EQ_A0, lambda e: e.clear(both))
    if_nonzero(e, both, lambda e: e.set_cell(HASH1, 1))


def push_position_hash(e: BFEmitter) -> None:
    """Shift the 256-ply window left and append the current hash."""
    for k in range(HIST_LEN - 1):
        e.copy_to(HIST_A + k + 1, HIST_A + k, EQ_A2)
    e.copy_to(HASH1, HIST_A + HIST_LEN - 1, EQ_A2)
    for k in range(HIST_LEN - 1):
        e.copy_to(HIST_B + k + 1, HIST_B + k, EQ_B2)
    e.copy_to(HASH2, HIST_B + HIST_LEN - 1, EQ_B2)


def eq_near(e: BFEmitter, a: int, b: int, result: int,
            t0: int, t1: int, t2: int) -> None:
    """result = 1 if a == b, using scratch cells close to a."""
    e.copy_to(a, t0, t2)
    e.copy_to(b, t1, t2)
    e.move_to(t1)
    e.emit("[")
    e.dec(t0)
    e.dec(t1)
    e.move_to(t1)
    e.emit("]")
    e.set_cell(t2, 1)
    e.move_to(t0)
    e.emit("[")
    e.clear(t2)
    e.clear(t0)
    e.move_to(t0)
    e.emit("]")
    e.clear(result)
    e.move_cell(t2, result)


def count_repetitions(e: BFEmitter) -> None:
    """REP_COUNT = how many times the current position occurs in the window."""
    e.clear(REP_COUNT)
    e.copy_to(HASH2, NB2, EQ_B2)
    for k in range(HIST_LEN):
        eq_near(e, HIST_A + k, HASH1, EQ_A0, EQ_A1, EQ_A2, EQ_A3)
        def match_second(e, k=k):
            eq_near(e, HIST_B + k, NB2, EQ_B0, EQ_B1, EQ_B2, EQ_B3)
            if_nonzero(e, EQ_B0, lambda e: e.inc(REP_COUNT))
        if_nonzero(e, EQ_A0, match_second)


def evaluate_material(e: BFEmitter) -> None:
    """MAT_RESULT = 1 when the position is dead by insufficient material.

    Dead: no pawns, rooks or queens, and either a single minor piece total or
    any number of bishops all on the same colour complex.  This covers K vs K,
    K+minor vs K and K+B vs K+B with same-coloured bishops.
    """
    e.clear(MAT_MAJOR)
    e.clear(MAT_KNIGHT)
    e.clear(MAT_BL)
    e.clear(MAT_BD)
    for i in range(64):
        sq = BOARD + i
        dark = (i // 8 + i % 8) % 2 == 0
        for code in (WHITE_PAWN, BLACK_PAWN, WHITE_ROOK, BLACK_ROOK,
                     WHITE_QUEEN, BLACK_QUEEN):
            compare_eq(e, sq, code, MAT_TMP, MAT_TMP2)
            if_nonzero(e, MAT_TMP, lambda e: e.set_cell(MAT_MAJOR, 1))
        for code in (WHITE_KNIGHT, BLACK_KNIGHT):
            compare_eq(e, sq, code, MAT_TMP, MAT_TMP2)
            if_nonzero(e, MAT_TMP, lambda e: e.inc(MAT_KNIGHT))
        for code in (WHITE_BISHOP, BLACK_BISHOP):
            compare_eq(e, sq, code, MAT_TMP, MAT_TMP2)
            if_nonzero(e, MAT_TMP,
                       lambda e, dark=dark: e.inc(MAT_BD if dark else MAT_BL))

    e.clear(MAT_RESULT)

    def bishops_ok(e):
        compare_eq(e, MAT_BL, 0, MAT_TMP, MAT_TMP2)

        def same_colour(e):
            e.set_cell(MAT_RESULT, 1)

        def check_dark(e):
            compare_eq(e, MAT_BD, 0, MAT_TMP, MAT_TMP2)
            if_nonzero(e, MAT_TMP, same_colour)

        if_else(e, MAT_TMP, same_colour, check_dark, MAT_TMP2)

    def one_knight(e):
        compare_eq(e, MAT_BL, 0, MAT_TMP, MAT_TMP2)

        def no_light(e):
            compare_eq(e, MAT_BD, 0, MAT_TMP, MAT_TMP2)
            if_nonzero(e, MAT_TMP, lambda e: e.set_cell(MAT_RESULT, 1))

        if_nonzero(e, MAT_TMP, no_light)

    def minors_ok(e):
        # A lone knight (K+N vs K) is dead too.
        compare_eq(e, MAT_KNIGHT, 1, MAT_TMP, MAT_TMP2)
        if_nonzero(e, MAT_TMP, one_knight)
        # No knights: kings and any bishops all on one colour complex are dead.
        compare_eq(e, MAT_KNIGHT, 0, MAT_TMP, MAT_TMP2)
        if_nonzero(e, MAT_TMP, bishops_ok)

    compare_eq(e, MAT_MAJOR, 0, MAT_TMP, MAT_TMP2)
    if_nonzero(e, MAT_TMP, minors_ok)


# ---------------------------------------------------------------------------
# Applying a real move
# ---------------------------------------------------------------------------

def set_promo_piece(e: BFEmitter) -> None:
    e.copy_to(SIDE, MG_TMP0, MG_TMP1)
    if_else(e, MG_TMP0,
            lambda e: e.set_cell(MG_PROMO_PIECE, BLACK_QUEEN),
            lambda e: e.set_cell(MG_PROMO_PIECE, WHITE_QUEEN),
            MG_TMP1)
    for ch, white_piece, black_piece in (
        (ord("r"), WHITE_ROOK, BLACK_ROOK),
        (ord("b"), WHITE_BISHOP, BLACK_BISHOP),
        (ord("n"), WHITE_KNIGHT, BLACK_KNIGHT),
    ):
        compare_eq(e, MG_PROMO_CHAR, ch, MG_TMP0, MG_TMP1)
        def set_it(e, wp=white_piece, bp=black_piece):
            e.copy_to(SIDE, MG_TMP2, MG_TMP3)
            if_else(e, MG_TMP2,
                    lambda e: e.set_cell(MG_PROMO_PIECE, bp),
                    lambda e: e.set_cell(MG_PROMO_PIECE, wp),
                    MG_TMP3)
        if_nonzero(e, MG_TMP0, set_it)


def apply_move(e: BFEmitter) -> None:
    read_board(e, MG_FROM, MG_MP)
    read_board(e, MG_TO, MG_TP)

    # En passant capture.
    normalize_piece(e, MG_MP, SIDE, MG_TMP0, MG_TMP1)
    compare_eq(e, MG_TMP0, 1, MG_TMP1, MG_TMP2)
    e.copy_to(MG_TMP1, MG_TMP2, MG_TMP3)
    def ep_check(e):
        compare_eq(e, MG_TP, 0, MG_TMP3, MG_TMP4)
        e.copy_to(MG_TMP3, MG_TMP4, MG_TMP5)
        def ep_check2(e):
            compare_cells(e, MG_TO, EP_SQ, MG_TMP5, MG_TMP6)
            e.copy_to(MG_TMP5, MG_TMP6, MG_TMP7)
            def ep_do(e):
                e.copy_to(MG_TO, MG_TMP7, MG_TMP8)
                e.copy_to(SIDE, MG_TMP8, MG_TMP9)
                if_else(e, MG_TMP8,
                        lambda e: e.inc(MG_TMP7, 8),
                        lambda e: e.dec(MG_TMP7, 8),
                        MG_TMP9)
                write_board(e, MG_TMP7, ZERO)
            if_nonzero(e, MG_TMP6, ep_do)
        if_nonzero(e, MG_TMP5, ep_check2)
    if_nonzero(e, MG_TMP2, ep_check)

    # Castling rook move.
    normalize_piece(e, MG_MP, SIDE, MG_TMP0, MG_TMP1)
    compare_eq(e, MG_TMP0, 6, MG_TMP1, MG_TMP2)
    e.copy_to(MG_TMP1, MG_TMP2, MG_TMP3)
    def castle_check(e):
        for target, rf, rt in ((6, 7, 5), (2, 0, 3), (62, 63, 61), (58, 56, 59)):
            compare_eq(e, MG_TO, target, MG_TMP3, MG_TMP4)
            if_nonzero(e, MG_TMP3, lambda e, rf=rf, rt=rt: (
                e.copy_to(BOARD + rf, MG_TMP5, MG_TMP6),
                e.clear(BOARD + rf),
                e.copy_to(MG_TMP5, BOARD + rt, MG_TMP6),
            ))
    if_nonzero(e, MG_TMP2, castle_check)

    # Place the moving piece (promotion may overwrite it below).
    write_board(e, MG_TO, MG_MP)

    # Promotion?
    set_promo_piece(e)
    normalize_piece(e, MG_MP, SIDE, MG_TMP0, MG_TMP1)
    compare_eq(e, MG_TMP0, 1, MG_TMP1, MG_TMP2)
    e.copy_to(MG_TMP1, MG_TMP2, MG_TMP3)
    def promo_check(e):
        e.copy_to(SIDE, MG_TMP3, MG_TMP4)
        def black_promo(e):
            compare_eq(e, MG_TO_RANK, 0, MG_TMP4, MG_TMP5)
            e.copy_to(MG_TMP4, MG_TMP5, MG_TMP6)
            def do_promo(e):
                write_board(e, MG_TO, MG_PROMO_PIECE)
            if_nonzero(e, MG_TMP6, do_promo)
        def white_promo(e):
            compare_eq(e, MG_TO_RANK, 7, MG_TMP4, MG_TMP5)
            e.copy_to(MG_TMP4, MG_TMP5, MG_TMP6)
            def do_promo(e):
                write_board(e, MG_TO, MG_PROMO_PIECE)
            if_nonzero(e, MG_TMP5, do_promo)
        if_else(e, MG_TMP3, black_promo, white_promo, MG_TMP4)
    if_nonzero(e, MG_TMP2, promo_check)

    write_board(e, MG_FROM, ZERO)

    # Update king square.
    normalize_piece(e, MG_MP, SIDE, MG_TMP0, MG_TMP1)
    compare_eq(e, MG_TMP0, 6, MG_TMP1, MG_TMP2)
    e.copy_to(MG_TMP1, MG_TMP2, MG_TMP3)
    def king_moved(e):
        e.copy_to(SIDE, MG_TMP3, MG_TMP4)
        def black_king(e):
            e.copy_to(MG_TO, BK_SQ, MG_TMP4)
        def white_king(e):
            e.copy_to(MG_TO, WK_SQ, MG_TMP4)
        if_else(e, MG_TMP3, black_king, white_king, MG_TMP4)
    if_nonzero(e, MG_TMP2, king_moved)

    # En-passant target: clear, then set after a double pawn push.
    e.clear(EP_SQ)
    normalize_piece(e, MG_MP, SIDE, MG_TMP0, MG_TMP1)
    compare_eq(e, MG_TMP0, 1, MG_TMP1, MG_TMP2)
    e.copy_to(MG_TMP1, MG_TMP2, MG_TMP3)
    def double_push(e):
        e.copy_to(SIDE, MG_TMP3, MG_TMP4)
        def black_push(e):
            e.copy_to(MG_TO, MG_TMP4, MG_TMP5)
            e.inc(MG_TMP4, 16)
            compare_cells(e, MG_TMP4, MG_FROM, MG_TMP5, MG_TMP6)
            e.copy_to(MG_TMP5, MG_TMP6, MG_TMP7)
            def set_ep(e):
                e.copy_to(MG_FROM, EP_SQ, MG_TMP7)
                e.dec(EP_SQ, 8)
            if_nonzero(e, MG_TMP6, set_ep)
        def white_push(e):
            e.copy_to(MG_FROM, MG_TMP4, MG_TMP5)
            e.inc(MG_TMP4, 16)
            compare_cells(e, MG_TMP4, MG_TO, MG_TMP5, MG_TMP6)
            e.copy_to(MG_TMP5, MG_TMP6, MG_TMP7)
            def set_ep(e):
                e.copy_to(MG_FROM, EP_SQ, MG_TMP7)
                e.inc(EP_SQ, 8)
            if_nonzero(e, MG_TMP6, set_ep)
        if_else(e, MG_TMP3, black_push, white_push, MG_TMP4)
    if_nonzero(e, MG_TMP2, double_push)

    # Castling rights.
    normalize_piece(e, MG_MP, SIDE, MG_TMP0, MG_TMP1)
    compare_eq(e, MG_TMP0, 6, MG_TMP1, MG_TMP2)
    e.copy_to(MG_TMP1, MG_TMP2, MG_TMP3)
    def king_rights(e):
        e.copy_to(SIDE, MG_TMP3, MG_TMP4)
        def black_k(e):
            e.clear(BK_CASTLE)
            e.clear(BQ_CASTLE)
        def white_k(e):
            e.clear(WK_CASTLE)
            e.clear(WQ_CASTLE)
        if_else(e, MG_TMP3, black_k, white_k, MG_TMP4)
    if_nonzero(e, MG_TMP2, king_rights)

    for sq, cell in ((0, WQ_CASTLE), (7, WK_CASTLE), (56, BQ_CASTLE), (63, BK_CASTLE)):
        compare_eq(e, MG_FROM, sq, MG_TMP0, MG_TMP1)
        if_nonzero(e, MG_TMP0, lambda e, cell=cell: e.clear(cell))
        compare_eq(e, MG_TO, sq, MG_TMP0, MG_TMP1)
        if_nonzero(e, MG_TMP0, lambda e, cell=cell: e.clear(cell))

    # Fifty-move clock: a pawn move or any capture resets it.
    normalize_piece(e, MG_MP, SIDE, MG_TMP0, MG_TMP1)
    compare_eq(e, MG_TMP0, 1, MG_TMP1, MG_TMP2)
    reset = MAT_TMP
    e.move_cell(MG_TMP1, reset)
    e.copy_to(MG_TP, MG_TMP0, MG_TMP1)
    if_nonzero(e, MG_TMP0, lambda e: e.set_cell(reset, 1))
    def reset_clock(e):
        e.set_cell(HALFMOVE, 0)
    def tick_clock(e):
        e.inc(HALFMOVE)
    if_else(e, reset, reset_clock, tick_clock, MG_TMP1)

    # Record the resulting position for threefold-repetition detection.
    compute_position_hash(e)
    push_position_hash(e)

    # Toggle side.
    e.copy_to(SIDE, MG_TMP0, MG_TMP1)
    if_else(e, MG_TMP0,
            lambda e: e.set_cell(SIDE, 0),
            lambda e: e.set_cell(SIDE, 1),
            MG_TMP1)


# ---------------------------------------------------------------------------
# Status
# ---------------------------------------------------------------------------

def evaluate_status(e: BFEmitter) -> None:
    # by_white = SIDE: the side to move is checked by the other colour.
    e.copy_to(SIDE, MG_TMP0, MG_TMP1)

    # king square for side to move
    e.copy_to(SIDE, MG_TMP1, MG_TMP2)
    def black(e):
        e.copy_to(BK_SQ, MG_TMP3, MG_TMP2)
    def white(e):
        e.copy_to(WK_SQ, MG_TMP3, MG_TMP2)
    if_else(e, MG_TMP1, black, white, MG_TMP2)

    is_square_attacked(e, MG_TMP3, MG_TMP0, MG_IN_CHECK)

    e.set_cell(MG_MODE, 0)
    e.clear(MG_HAVE_LEGAL)
    scan_moves(e)

    e.clear(MG_STATUS)
    e.copy_to(MG_IN_CHECK, MG_TMP0, MG_TMP1)
    e.copy_to(MG_HAVE_LEGAL, MG_TMP2, MG_TMP3)
    def no_legal(e):
        def checkmate(e):
            e.set_cell(MG_STATUS, 1)
        def stalemate(e):
            e.set_cell(MG_STATUS, 2)
        if_else(e, MG_TMP0, checkmate, stalemate, MG_TMP1)
    if_zero(e, MG_TMP2, no_legal, MG_TMP3)

    # Draw rules, in FIDE order of no particular precedence, but only when the
    # game has not already ended in mate or stalemate.
    compare_eq(e, MG_STATUS, 0, MG_TMP0, MG_TMP1)
    def draw_rules(e):
        compare_eq(e, HALFMOVE, 100, MG_TMP0, MG_TMP1)
        if_nonzero(e, MG_TMP0, lambda e: e.set_cell(MG_STATUS, 3))

        compare_eq(e, MG_STATUS, 0, MG_TMP0, MG_TMP1)
        def after_fifty(e):
            count_repetitions(e)
            compare_eq(e, REP_COUNT, 3, MG_TMP0, MG_TMP1)
            if_nonzero(e, MG_TMP0, lambda e: e.set_cell(MG_STATUS, 4))

            compare_eq(e, MG_STATUS, 0, MG_TMP0, MG_TMP1)
            def after_repetition(e):
                evaluate_material(e)
                if_nonzero(e, MAT_RESULT, lambda e: e.set_cell(MG_STATUS, 5))
            if_nonzero(e, MG_TMP0, after_repetition)
        if_nonzero(e, MG_TMP0, after_fifty)
    if_nonzero(e, MG_TMP0, draw_rules)


# ---------------------------------------------------------------------------
# Game loop
# ---------------------------------------------------------------------------

def parse_move(e: BFEmitter) -> None:
    # MG_SPARE0 is the parse-ok flag.
    e.clear(MG_SPARE0)
    ff, fr, tf, tr = MG_TMP0, MG_TMP1, MG_TMP2, MG_TMP3
    e.copy_to(INPUT_BUF + 0, ff, MG_TMP4)
    e.dec(ff, 97)
    e.copy_to(INPUT_BUF + 1, fr, MG_TMP4)
    e.dec(fr, 49)
    e.copy_to(INPUT_BUF + 2, tf, MG_TMP4)
    e.dec(tf, 97)
    e.copy_to(INPUT_BUF + 3, tr, MG_TMP4)
    e.dec(tr, 49)

    ok = MG_SPARE1
    e.set_cell(ok, 1)
    for cell in (ff, fr, tf, tr):
        is_in_0_7(e, cell, MG_TMP4, MG_TMP5)
        e.copy_to(MG_TMP4, MG_TMP5, MG_TMP6)
        if_zero(e, MG_TMP5, lambda e: e.clear(ok), MG_TMP6)

    e.copy_to(ok, MG_TMP4, MG_TMP5)
    def good(e):
        mul8_add(e, fr, ff, MG_FROM, MG_TMP5, MG_TMP6)
        mul8_add(e, tr, tf, MG_TO, MG_TMP5, MG_TMP6)
        e.copy_to(tr, MG_TO_RANK, MG_TMP5)
        e.copy_to(INPUT_BUF + 4, MG_PROMO_CHAR, MG_TMP5)
        e.set_cell(MG_SPARE0, 1)
    if_nonzero(e, MG_TMP4, good)


def game_loop(e: BFEmitter) -> None:
    e.set_cell(RUNNING, 1)
    e.move_to(RUNNING)
    e.emit("[")

    # Prompt.
    e.copy_to(SIDE, MG_TMP0, MG_TMP1)
    if_else(e, MG_TMP0,
            lambda e: e.print_string("Black: "),
            lambda e: e.print_string("White: "),
            MG_TMP1)

    read_line(e)
    e.print_char("\n")

    input_ok = MG_SPARE2
    bad = MG_SPARE3
    e.set_cell(input_ok, 1)
    e.clear(bad)
    e.clear(MG_SPARE0)  # parse ok

    # EOF
    e.copy_to(READ_EOF, MG_TMP0, MG_TMP1)
    def on_eof(e):
        e.clear(input_ok)
        e.clear(RUNNING)
    if_nonzero(e, MG_TMP0, on_eof)

    # Empty line
    e.copy_to(INPUT_LEN, MG_TMP0, MG_TMP1)
    def empty_line(e):
        e.clear(input_ok)
    if_zero(e, MG_TMP0, empty_line, MG_TMP1)

    # q / Q
    for code in (ord("q"), ord("Q")):
        compare_eq(e, INPUT_BUF, code, MG_TMP0, MG_TMP1)
        def quit_cmd(e):
            e.clear(input_ok)
            e.clear(RUNNING)
        if_nonzero(e, MG_TMP0, quit_cmd)

    e.copy_to(input_ok, MG_TMP0, MG_TMP1)
    def process_input(e):
        parse_move(e)
        e.copy_to(MG_SPARE0, MG_TMP1, MG_TMP2)
        def parsed(e):
            # validate
            e.set_cell(MG_MODE, 1)
            e.copy_to(MG_FROM, MG_TARGET_FROM, MG_TMP2)
            e.copy_to(MG_TO, MG_TARGET_TO, MG_TMP2)
            e.clear(MG_MOVE_VALID)
            scan_moves(e)
            e.copy_to(MG_MOVE_VALID, MG_TMP2, MG_TMP3)
            def valid(e):
                # Apply the candidate that actually passed validation.
                e.copy_to(MG_CHOSEN_FROM, MG_FROM, MG_TMP3)
                e.copy_to(MG_CHOSEN_TO, MG_TO, MG_TMP3)
                apply_move(e)
                print_board(e)
                evaluate_status(e)
                e.copy_to(MG_STATUS, MG_TMP3, MG_TMP4)
                def checkmate(e):
                    e.copy_to(SIDE, MG_TMP4, MG_TMP5)
                    def black_mated(e):
                        e.print_string("Checkmate! White wins.\n")
                    def white_mated(e):
                        e.print_string("Checkmate! Black wins.\n")
                    if_else(e, MG_TMP4, black_mated, white_mated, MG_TMP5)
                    e.clear(RUNNING)
                def stalemate(e):
                    e.print_string("Stalemate. Draw.\n")
                    e.clear(RUNNING)
                def fifty_move(e):
                    e.print_string("Draw by fifty-move rule.\n")
                    e.clear(RUNNING)
                def repetition(e):
                    e.print_string("Draw by threefold repetition.\n")
                    e.clear(RUNNING)
                def material(e):
                    e.print_string("Draw by insufficient material.\n")
                    e.clear(RUNNING)
                def normal(e):
                    e.copy_to(MG_IN_CHECK, MG_TMP4, MG_TMP5)
                    if_nonzero(e, MG_TMP4, lambda e: e.print_string("Check!\n"))
                compare_eq(e, MG_STATUS, 1, MG_TMP4, MG_TMP5)
                if_nonzero(e, MG_TMP4, checkmate)
                compare_eq(e, MG_STATUS, 2, MG_TMP4, MG_TMP5)
                if_nonzero(e, MG_TMP4, stalemate)
                compare_eq(e, MG_STATUS, 3, MG_TMP4, MG_TMP5)
                if_nonzero(e, MG_TMP4, fifty_move)
                compare_eq(e, MG_STATUS, 4, MG_TMP4, MG_TMP5)
                if_nonzero(e, MG_TMP4, repetition)
                compare_eq(e, MG_STATUS, 5, MG_TMP4, MG_TMP5)
                if_nonzero(e, MG_TMP4, material)
                compare_eq(e, MG_STATUS, 0, MG_TMP4, MG_TMP5)
                if_nonzero(e, MG_TMP4, normal)
            def invalid(e):
                e.set_cell(bad, 1)
            if_else(e, MG_TMP2, valid, invalid, MG_TMP3)
        def parse_failed(e):
            e.set_cell(bad, 1)
        if_else(e, MG_TMP1, parsed, parse_failed, MG_TMP2)
    if_nonzero(e, MG_TMP0, process_input)

    e.copy_to(bad, MG_TMP0, MG_TMP1)
    if_nonzero(e, MG_TMP0, lambda e: e.print_string("Illegal move.\n"))

    e.move_to(RUNNING)
    e.emit("]")


def build_board_only() -> str:
    e = BFEmitter()
    init_board(e)
    print_board(e)
    return e.get_output()


def build_game() -> str:
    e = BFEmitter()
    init_board(e)
    e.print_string("BF Chess\n")
    e.print_string("Type e2e4, e7e5, ...  q quits.\n\n")
    print_board(e)
    game_loop(e)
    return e.get_output()


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("-o", "--output", default="examples/chess.bf")
    ap.add_argument("--board-only", action="store_true")
    args = ap.parse_args()
    code = build_board_only() if args.board_only else build_game()
    with open(args.output, "w") as fh:
        fh.write(code)
    print(f"{args.output}: {len(code)} bytes", file=sys.stderr)


if __name__ == "__main__":
    main()
