# Examples

## `a134393.bf`

OEIS [A134393](https://oeis.org/A134393), the row sums of triangle A134392,
`a(n) = n(n+1)(n^2 - 3n + 8) / 12`, first hundred terms:

```console
$ ./BrainFuck @examples/a134393.bf seq
seq   1955 ops   23472 B
$ ./seq
1, 3, 8, 20, 45, 91, 168, 288, 465, 715, 1056, 1508, 2093, ...
```

The program computes those terms rather than storing them. It carries the
finite difference table of the sequence and advances it once per printed term:

```text
a = a + b      b = b + c      c = c + d      d = d + 2
a = 1          b = 2          c = 3          d = 4
```

Only the four starting values are literals. A cell holds one byte but the
hundredth term is 8170900, so `a`, `b`, `c` and `d` are arrays of decimal digit
cells. Each digit has a companion cell holding `10 - digit`, which reaches zero
exactly when that digit rolls over, so carries are handled without comparison.
Addition visits one digit at a time, which is why the program needs no
multiplication and only a few thousand operations.

`tools/gen_sequence.py` regenerates the file; change `count` in its `main` to
print a different number of terms. The comments in the `.bf` itself describe the
tape layout and the routine boundaries.

## `lostkingdom.bf`

Jon Ripley's *Lost Kingdom* v011, a text adventure written in Brainfuck
(2.1 MB of source). It is interactive, so it is not part of the batch
benchmark corpus.

```console
$ ./BrainFuck @examples/lostkingdom.bf lostkingdom
$ ./lostkingdom
Lost Kingdom
(C) Jon Ripley 2004, 2005
Brainfuck Edition v0.11

To read the back-story enter '!'.
For a list of commands enter '?'.

Enable long room descriptions (Y/N) ? N
You are in a small hut by a dirt road.

You can see:
  some matches (2)

>
```

Answer `N` (or `Y`) and type `?` for the command list. The program does not
exit on its own; quit with `Ctrl-C`. The header credits Jon Ripley; treat this
copy as local experimentation material and check the licence before
redistributing it.

## `tictactoe.bf`

mitxela's tic-tac-toe AI, from <https://github.com/mitxela/bf-tic-tac-toe>.
The upstream repository states no licence, so treat this copy as local
experimentation material and check before redistributing it.

```console
$ ./BrainFuck @examples/tictactoe.bf ttt
$ ./ttt
```

Type a number `1`–`9` and press Enter to place an `X`. The program plays `O`,
prints the board, and starts a new game after every result — it never exits, so
quit with `Ctrl-C`.

The AI is deliberately not unbeatable (the author left losing lines in on
purpose). Of the 553 possible games, `X` wins 31, draws 129 and loses 393. One
winning line is `5936`, i.e. play 5, then 9, then 3, then 6:

```text
O O X
- X X
O - X
You Win!
```
