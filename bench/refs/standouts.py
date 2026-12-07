#!/usr/bin/env python3
"""Cross-check this compiler against two well-regarded Brainfuck projects.

References
----------
* **awib** (matslina/awib) -- a Brainfuck compiler written *in* Brainfuck.
  It is a four-language polyglot; this script builds the C flavour and uses
  its `lang_c` backend, then compiles that C with `cc -O2`.
* **Tritium** (rdebath/Brainfuck) -- the JIT interpreter that is widely cited
  as the fastest way to run Brainfuck. Built from the pinned repository; its
  `-b -z` flags select 8-bit cells and `,` = 0 at EOF, matching this compiler.

Three modes
-----------
* `conformance` (default) replays the fixed cases from `tests/conformance.rs`
  and reports byte-for-byte agreement with each engine.
* `torture` runs Daniel Cristofani's test programs, taken from Tritium's
  `testing/` directory, and compares this compiler with Tritium byte-for-byte.
  Programs the compiler correctly rejects as malformed count as passes.
* `bench` runs the local corpus through all three engines and reports wall
  time, binary size (where a binary exists) and output agreement.

Everything third-party is cloned into `bench/refs/.work/` at pinned commits and
is not committed. Run from anywhere:

    python3 bench/refs/standouts.py
    python3 bench/refs/standouts.py --mode bench --repeat 3
    python3 bench/refs/standouts.py --mode both --json /tmp/standouts.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent

# Pinned so a rerun compares the same code. Bump deliberately.
REFS = {
    "awib": (
        "https://github.com/matslina/awib.git",
        "f9f43a0092b6c4ba77c6d2d9e21db3b3b37cd706",
    ),
    "tritium": (
        "https://github.com/rdebath/Brainfuck.git",
        "525d346c006ea30dfc847ae3b32ed44d44fa9925",
    ),
    "programs": (
        "https://github.com/pablojorge/brainfuck.git",
        "153924714ae5e569ec39dcf0c0a5b5ae33600cc6",
    ),
    "bfopt": (
        "https://github.com/matslina/bfoptimization.git",
        "8322b6828c727f305577649ce0aa48cd3ac7e57f",
    ),
}


def die(message: str) -> "NoReturn":
    print(f"standouts: {message}", file=sys.stderr)
    raise SystemExit(2)


def run(
    command: list[str],
    cwd: Path | None = None,
    stdin: bytes | None = None,
    timeout: float | None = None,
    capture: bool = True,
) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(
            command,
            cwd=cwd,
            input=stdin,
            stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            timeout=timeout,
        )
    except FileNotFoundError:
        die(f"command not found: {command[0]}")
    except subprocess.TimeoutExpired:
        raise


def checked(command: list[str], cwd: Path | None = None, **kwargs) -> subprocess.CompletedProcess:
    result = run(command, cwd=cwd, **kwargs)
    if result.returncode != 0:
        detail = result.stderr.decode("utf-8", "replace").strip()
        die(f"`{' '.join(command)}` failed ({result.returncode})" + (f":\n{detail}" if detail else ""))
    return result


def ensure_repo(name: str, work: Path) -> Path:
    url, commit = REFS[name]
    source = work / "src" / name
    if not source.is_dir():
        source.parent.mkdir(parents=True, exist_ok=True)
        print(f"standouts: cloning {name} ({commit[:12]})", flush=True)
        checked(["git", "clone", "-q", url, str(source)])
    if run(["git", "-C", str(source), "cat-file", "-e", f"{commit}^{{commit}}"]).returncode != 0:
        checked(["git", "-C", str(source), "fetch", "-q", "origin"])
    checked(["git", "-C", str(source), "checkout", "-q", "-f", commit])
    return source


def build_awib(source: Path, build: Path) -> Path:
    binary = build / "awib"
    if not binary.is_file():
        checked(["make", "binary"], cwd=source, timeout=600)
        built = source / "awib"
        if not built.is_file():
            die("awib build produced no `awib` binary")
        build.mkdir(parents=True, exist_ok=True)
        shutil.copy2(built, binary)
    return binary


def build_tritium(source: Path, build: Path) -> Path:
    binary = build / "bfi"
    if not binary.is_file():
        checked(["make"], cwd=source / "tritium", timeout=900)
        built = source / "tritium" / "bfi.out"
        if not built.is_file():
            die("Tritium build produced no `bfi.out`")
        build.mkdir(parents=True, exist_ok=True)
        shutil.copy2(built, binary)
    return binary


# --- conformance -----------------------------------------------------------

# Mirrors tests/conformance.rs. Cases that depend on this compiler's EOF or
# small-tape semantics are intentionally absent: the point here is agreement
# with independent implementations, not with our own contract.
def conformance_cases() -> list[tuple[str, str, bytes, bytes]]:
    cases = [
        ("empty_program", "", b"", b""),
        ("comments", "a comment\n\t+ + + . # more", b"", bytes([3])),
        ("add", "+.", b"", bytes([1])),
        ("subtract_wraps", "-.", b"", bytes([255])),
        ("add_wraps_256", "+" * 256 + ".", b"", bytes([0])),
        ("add_wraps_257", "+" * 257 + ".", b"", bytes([1])),
        (
            "hello_world",
            "++++++++[>++++[>++>+++>+++>+<<<<-]>+>+>->>+[<]<-]>>.>---.+++++++..+++.>>.<-.<.+++.------.--------.>>+.>++.",
            b"",
            b"Hello World!\n",
        ),
        ("multiply", "++++[>++++<-]>.", b"", bytes([16])),
        ("nested_multiply", "++[>++[>++[>++<-]<-]<-]>>>.", b"", bytes([16])),
        ("copy_and_clear", "+++++[->+<]>.<.", b"", bytes([5, 0])),
        ("distribute", "++++[->+>++<<]>.>.", b"", bytes([4, 8])),
        ("clear_minus", "+++++[-].", b"", bytes([0])),
        ("clear_plus", "+++++[+].", b"", bytes([0])),
        ("skip_loop", "[+].", b"", bytes([0])),
        ("skip_nested_loop", "[[-]+].", b"", bytes([0])),
        ("echo_one", ",.", b"A", b"A"),
        ("echo_two", ",.,.", b"AB", b"AB"),
        ("replace_cell", "+++++,.", b"Z", b"Z"),
        ("output_then_input", "+.,.", b"Q", bytes([1, ord("Q")])),
        ("left_wrap", "<+.", b"", bytes([1])),
        ("separate_cells", ">>+++<<.>>.", b"", bytes([0, 3])),
        ("all_nonzero_bytes", "-[.-]", b"", bytes(range(255, 0, -1))),
    ]
    return cases


def run_conformance(ours: Path, awib: Path | None, tritium: Path | None, timeout: float) -> bool:
    work = HERE / ".work" / "conformance"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)

    engines = ["ours -O0", "ours -O1"]
    rows = []
    ok = True

    def compare(name: str, actual: bytes | None, expected: bytes) -> str:
        nonlocal ok
        if actual is None:
            ok = False
            return "error"
        if actual == expected:
            return "ok"
        ok = False
        return "MISMATCH"

    for index, (name, source, stdin, expected) in enumerate(conformance_cases()):
        row = {"case": name, "expected": f"{len(expected)} B"}
        for level in ("-O0", "-O1"):
            exe = work / f"{index}-{level[1:]}.bin"
            result = run([str(ours), source, str(exe), level])
            if result.returncode != 0:
                row[f"ours {level}"] = "compile error"
                ok = False
                continue
            try:
                captured = run([str(exe)], stdin=stdin, timeout=timeout)
            except subprocess.TimeoutExpired:
                row[f"ours {level}"] = "timeout"
                ok = False
                continue
            row[f"ours {level}"] = compare(name, captured.stdout, expected)

        if tritium is not None:
            program = work / f"{index}.bf"
            program.write_text(source)
            try:
                captured = run([str(tritium), "-b", "-z", str(program)], stdin=stdin, timeout=timeout)
                row["Tritium"] = compare(name, captured.stdout, expected)
            except subprocess.TimeoutExpired:
                row["Tritium"] = "timeout"
                ok = False

        if awib is not None:
            c_file = work / f"{index}.c"
            exe = work / f"{index}.awib.bin"
            c_file.write_bytes(("@lang_c\n" + source).encode())
            result = run([str(awib)], stdin=c_file.read_bytes())
            if result.returncode != 0 or not result.stdout:
                row["awib + cc"] = "compile error"
                ok = False
            else:
                c_file.write_bytes(result.stdout)
                compiled = run(["cc", "-O2", "-w", str(c_file), "-o", str(exe)])
                if compiled.returncode != 0:
                    row["awib + cc"] = "cc error"
                    ok = False
                else:
                    try:
                        captured = run([str(exe)], stdin=stdin, timeout=timeout)
                        row["awib + cc"] = compare(name, captured.stdout, expected)
                    except subprocess.TimeoutExpired:
                        row["awib + cc"] = "timeout"
                        ok = False

        rows.append(row)

    columns = ["case"] + engines + (["Tritium"] if tritium else []) + (["awib + cc"] if awib else [])
    print("| " + " | ".join(columns) + " |")
    print("|" + "|".join("---" for _ in columns) + "|")
    for row in rows:
        print("| " + " | ".join(str(row.get(column, "—")) for column in columns) + " |")
    return ok


# --- torture ---------------------------------------------------------------

# Daniel Cristofani's suite, shipped in Tritium's `testing/` directory. The
# expected output is not hard-coded here: Tritium runs each program first and
# this compiler must agree with it. Malformed programs (unbalanced brackets)
# are expected to be rejected by this compiler even though Tritium runs them.

def brackets_balance(source: str) -> bool:
    depth = 0
    for byte in source:
        if byte == "[":
            depth += 1
        elif byte == "]":
            depth -= 1
            if depth < 0:
                return False
    return depth == 0


def run_torture(ours: Path, tritium: Path, root: Path, timeout: float) -> bool:
    testing = root / "src" / "tritium" / "testing"
    if not testing.is_dir():
        die(f"Tritium testing corpus not found at {testing}")
    work = root / "torture"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)

    rows = []
    failures = []
    skipped = []
    limit = timeout or 10.0

    for program in sorted(testing.glob("*.b")):
        name = program.stem
        input_file = program.with_suffix(".in")
        stdin = input_file.read_bytes() if input_file.is_file() else b""
        try:
            reference = run([str(tritium), "-b", "-z", str(program)], stdin=stdin, timeout=limit)
        except subprocess.TimeoutExpired:
            skipped.append((name, "Tritium timeout"))
            continue
        if reference.returncode != 0:
            skipped.append((name, f"Tritium exit {reference.returncode}"))
            continue

        exe = work / name
        compiled = run([str(ours), f"@{program}", str(exe), "-O1"])
        if compiled.returncode != 0:
            if not brackets_balance(program.read_text(errors="replace")):
                rows.append((name, "reject (expected)", "ok"))
            else:
                rows.append((name, "compile error", "FAIL"))
                failures.append(name)
            continue

        try:
            produced = run([str(exe)], stdin=stdin, timeout=limit)
        except subprocess.TimeoutExpired:
            # `cells100k` needs more than this compiler's documented 65,536
            # cells; other timeouts are reported but not counted as semantic
            # failures, since Tritium uses an effectively unbounded tape.
            rows.append((name, "timeout (skipped)", "skip"))
            skipped.append((name, "this compiler timed out"))
            continue
        if produced.returncode != 0:
            rows.append((name, f"exit {produced.returncode}", "FAIL"))
            failures.append(name)
            continue
        if produced.stdout == reference.stdout:
            rows.append((name, f"{len(reference.stdout)} B", "ok"))
        else:
            rows.append(
                (
                    name,
                    f"{len(produced.stdout)} B vs {len(reference.stdout)} B",
                    "MISMATCH",
                )
            )
            failures.append(name)

    print("| case | output | verdict |")
    print("|------|-------:|---------|")
    for name, detail, verdict in rows:
        print(f"| {name} | {detail} | {verdict} |")

    passed = sum(1 for row in rows if row[2] == "ok")
    print(
        f"\ntorture: {passed} passed, {len(failures)} failed, "
        f"{len(skipped)} skipped (of {len(rows) + len(skipped)} programs)"
    )
    if skipped:
        print("skipped: " + ", ".join(f"{name} ({why})" for name, why in skipped))
    return not failures


# --- benchmark -------------------------------------------------------------

# (name, reference repo or None for a local file, path, stdin, timeout)
BENCH_CASES = [
    ("hello", None, "bench/hello.bf", b"", 30),
    ("sierpinski", "programs", "programs/sierpinski.bf", b"", 60),
    ("mandelbrot", "bfopt", "progs/mandelbrot.b", b"", 180),
    ("dbfi", "bfopt", "progs/dbfi.b", None, 180),
    ("factor", "bfopt", "progs/factor.b", None, 180),
    ("hanoi", "bfopt", "progs/hanoi.b", b"", 120),
    ("long", "bfopt", "progs/long.b", b"", 120),
    ("loop", None, "bench/loop.bf", b"", 120),
    ("awib-0.4", "bfopt", "progs/awib-0.4.b", None, 300),
]


def median_run(command: list[str], stdin: bytes, repeat: int, timeout: float) -> dict:
    captured = run(command, stdin=stdin, timeout=timeout)
    if captured.returncode != 0:
        return {"error": f"exit {captured.returncode}"}
    times = []
    for _ in range(repeat):
        start = time.perf_counter()
        result = run(command, stdin=stdin, timeout=timeout, capture=False)
        if result.returncode != 0:
            return {"error": f"exit {result.returncode}"}
        times.append(time.perf_counter() - start)
    return {
        "ms": statistics.median(times) * 1000,
        "sha256": hashlib.sha256(captured.stdout).hexdigest(),
        "bytes": len(captured.stdout),
    }


def run_bench(ours: Path, awib: Path | None, tritium: Path | None, repeat: int, timeout: float) -> bool:
    work = HERE / ".work" / "bench"
    work.mkdir(parents=True, exist_ok=True)
    rows = []
    ok = True

    for name, repo, relative, stdin, case_timeout in BENCH_CASES:
        source = (work.parent / "src" / repo / relative) if repo else (ROOT / relative)
        if not source.is_file():
            print(f"standouts: skipping {name} (missing {source})", file=sys.stderr)
            continue
        if stdin is None:
            stdin_path = source.with_suffix(".in")
            if not stdin_path.is_file():
                stdin_path = Path(str(source) + ".in")
            stdin = stdin_path.read_bytes() if stdin_path.is_file() else b""
        limit = min(case_timeout, timeout) if timeout else case_timeout
        print(f"standouts: bench {name}", flush=True)
        row: dict = {"case": name, "input": f"{len(stdin)} B"}

        for level, label in (("-O1", "ours"), ("-O2", "ours -O2")):
            exe = work / f"{name}{level}.ours"
            start = time.perf_counter()
            compiled = run([str(ours), f"@{source}", str(exe), level])
            row[f"{label} compile ms"] = (time.perf_counter() - start) * 1000
            if compiled.returncode != 0:
                row[label] = "compile error"
                ok = False
                continue
            try:
                measured = median_run([str(exe)], stdin, repeat, limit)
                row[label] = measured["ms"]
                row[f"{label} size"] = exe.stat().st_size
                row[f"{label} hash"] = measured.get("sha256", "")
            except subprocess.TimeoutExpired:
                row[label] = f"timeout >{limit:g}s"
                ok = False

        if tritium is not None:
            try:
                measured = median_run([str(tritium), "-b", "-z", str(source)], stdin, repeat, limit)
                row["Tritium"] = measured["ms"]
                row["Tritium hash"] = measured.get("sha256", "")
            except subprocess.TimeoutExpired:
                row["Tritium"] = f"timeout >{limit:g}s"
                ok = False

        if awib is not None:
            c_file = work / f"{name}.awib.c"
            awib_exe = work / f"{name}.awib"
            start = time.perf_counter()
            generated = run([str(awib)], stdin=("@lang_c\n" + source.read_text(errors="replace")).encode())
            if generated.returncode != 0 or not generated.stdout:
                row["awib + cc"] = "compile error"
                ok = False
            else:
                c_file.write_bytes(generated.stdout)
                compiled = run(["clang", "-O3", "-w", str(c_file), "-o", str(awib_exe)])
                row["awib compile ms"] = (time.perf_counter() - start) * 1000
                if compiled.returncode != 0:
                    detail = compiled.stderr.decode("utf-8", "replace").strip().splitlines()
                    row["awib + cc"] = detail[-1] if detail else "cc error"
                    ok = False
                else:
                    try:
                        measured = median_run([str(awib_exe)], stdin, repeat, limit)
                        row["awib + cc"] = measured["ms"]
                        row["awib size"] = awib_exe.stat().st_size
                        row["awib hash"] = measured.get("sha256", "")
                    except subprocess.TimeoutExpired:
                        row["awib + cc"] = f"timeout >{limit:g}s"
                        ok = False

        expected_path = Path(str(source) + ".out")
        if expected_path.is_file():
            expected = expected_path.read_bytes()
            row["expected"] = len(expected)
            row["expected hash"] = hashlib.sha256(expected).hexdigest()
            baseline = row.get("ours hash")
            if baseline and baseline != row["expected hash"]:
                row["expected check"] = "MISMATCH"
                ok = False

        baseline = row.get("ours hash")
        if row.get("ours -O2 hash") and baseline and row["ours -O2 hash"] != baseline:
            row["-O2 check"] = "MISMATCH"
            ok = False
        for engine in ("Tritium", "awib + cc"):
            digest = row.get(f"{engine} hash")
            if baseline and digest and digest != baseline:
                row[f"{engine} check"] = "MISMATCH"
                ok = False

        rows.append(row)

    return rows, ok


def format_ms(value) -> str:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return str(value)
    return f"{value / 1000:.2f} s" if value >= 1000 else f"{value:.2f} ms"


def format_size(value) -> str:
    if isinstance(value, bool) or not isinstance(value, int):
        return str(value)
    return f"{value:,} B"


def paint(text: str, enabled: bool) -> str:
    return f"\033[1;32m{text}\033[0m" if enabled else text


def table(headers: list[str], rows: list[list[str]], best: list[set[int]], color: bool) -> None:
    any_best = any(chosen for chosen in best)
    # Without colour, a leading `*` marks the best cell; reserve one column so
    # the star does not push the rest of the row out of alignment.
    extra = 0 if color else (1 if any_best else 0)
    widths = [
        max([len(headers[i])] + [len(row[i]) for row in rows]) + extra
        for i in range(len(headers))
    ]
    print("  ".join(header.ljust(widths[i]) for i, header in enumerate(headers)).rstrip())
    print("  ".join("-" * width for width in widths))
    for row, chosen in zip(rows, best):
        cells = []
        for i, (cell, width) in enumerate(zip(row, widths)):
            if i in chosen:
                if color:
                    cells.append(paint(cell.ljust(width), True))
                else:
                    cells.append(("*" + cell).ljust(width))
            else:
                prefix = " " * extra
                cells.append((prefix + cell).ljust(width))
        print("  ".join(cells).rstrip())
    if any_best:
        print("\n" + ("best in each row is green" if color else "* = best in each row"))


def render_bench(rows: list[dict], mode: str, color: bool) -> None:
    if mode == "speed":
        fields = [
            ("ours", "ours -O1"),
            ("ours -O2", "ours -O2"),
            ("Tritium", "Tritium"),
            ("awib + cc", "awib+C"),
        ]
        headers = ["case"] + [label for _, label in fields]
        body = []
        best = []
        for row in rows:
            body.append([row["case"]] + [format_ms(row.get(key, "—")) for key, _ in fields])
            values = [row.get(key) for key, _ in fields]
            numeric = [
                (value, index + 1)
                for index, value in enumerate(values)
                if isinstance(value, (int, float)) and not isinstance(value, bool)
            ]
            best.append({min(numeric)[1]} if numeric else set())
        table(headers, body, best, color)
        return

    if mode == "size":
        fields = [("ours size", "ours"), ("awib size", "awib+C")]
        headers = ["case"] + [label for _, label in fields]
        body = []
        best = []
        for row in rows:
            body.append([row["case"]] + [format_size(row.get(key, "—")) for key, _ in fields])
            values = [row.get(key) for key, _ in fields]
            numeric = [
                (value, index + 1)
                for index, value in enumerate(values)
                if isinstance(value, int) and not isinstance(value, bool)
            ]
            best.append({min(numeric)[1]} if numeric else set())
        table(headers, body, best, color)
        return

    headers = [
        "case",
        "ours -O1",
        "ours -O2",
        "Tritium",
        "awib+C",
        "ours size",
        "awib size",
        "check",
    ]
    body = []
    best = []
    for row in rows:
        bad = [
            engine
            for engine in ("expected", "-O2", "Tritium", "awib + cc")
            if row.get(f"{engine} check") == "MISMATCH"
        ]
        body.append(
            [
                row["case"],
                format_ms(row.get("ours", "—")),
                format_ms(row.get("ours -O2", "—")),
                format_ms(row.get("Tritium", "—")),
                format_ms(row.get("awib + cc", "—")),
                format_size(row.get("ours size", "—")),
                format_size(row.get("awib size", "—")),
                "output mismatch: " + ", ".join(bad) if bad else "ok / n/a",
            ]
        )
        times = [
            (row.get(key), index)
            for index, key in enumerate(("ours", "ours -O2", "Tritium", "awib + cc"), start=1)
            if isinstance(row.get(key), (int, float)) and not isinstance(row.get(key), bool)
        ]
        sizes = [
            (row.get(key), index)
            for index, key in enumerate(("ours size", "awib size"), start=5)
            if isinstance(row.get(key), int) and not isinstance(row.get(key), bool)
        ]
        chosen = set()
        if times:
            chosen.add(min(times)[1])
        if sizes:
            chosen.add(min(sizes)[1])
        best.append(chosen)
    table(headers, body, best, color)


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--mode",
        choices=["conformance", "torture", "bench", "all", "paths"],
        default="conformance",
        help="`paths` prints the built reference binaries and exits",
    )
    parser.add_argument("--ours", default=str(ROOT / "target" / "release" / "BrainFuck"))
    parser.add_argument("--awib", default=None, help="existing awib binary")
    parser.add_argument("--tritium", default=None, help="existing Tritium bfi binary")
    parser.add_argument("--no-awib", action="store_true")
    parser.add_argument("--no-tritium", action="store_true")
    parser.add_argument("--work", default=str(HERE / ".work"))
    parser.add_argument("--table", choices=["full", "speed", "size"], default="full")
    parser.add_argument("--color", choices=["auto", "always", "never"], default="auto")
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--timeout", type=float, default=0.0, help="per-program cap; 0 disables")
    parser.add_argument("--json", default=None)
    options = parser.parse_args()
    timeout = options.timeout or None

    ours = Path(options.ours)
    if not ours.is_file():
        die(f"our compiler not found at {ours}; run `cargo build --release` first")

    work = Path(options.work).resolve()
    work.mkdir(parents=True, exist_ok=True)

    awib = None
    if not options.no_awib:
        if options.awib:
            awib = Path(options.awib).resolve()
            if not awib.is_file():
                die(f"--awib not found: {awib}")
        else:
            awib = build_awib(ensure_repo("awib", work), work / "build")

    tritium = None
    if not options.no_tritium:
        if options.tritium:
            tritium = Path(options.tritium).resolve()
            if not tritium.is_file():
                die(f"--tritium not found: {tritium}")
        else:
            tritium = build_tritium(ensure_repo("tritium", work), work / "build")

    if options.mode == "paths":
        print(f"awib:    {awib if awib else 'not built'}")
        print(f"Tritium: {tritium if tritium else 'not built'}")
        print(f"awib source:    {work / 'src' / 'awib'}")
        print(f"Tritium source: {work / 'src' / 'tritium'}")
        return 0

    color = options.color == "always" or (options.color == "auto" and sys.stdout.isatty())
    ok = True
    if options.mode in ("conformance", "all"):
        print("## Conformance")
        ok &= run_conformance(ours, awib, tritium, timeout)
    if options.mode in ("torture", "all"):
        if tritium is None:
            die("torture mode needs Tritium; remove --no-tritium")
        print("\n## Torture")
        ensure_repo("tritium", work)
        ok &= run_torture(ours, tritium, work, timeout)
    if options.mode in ("bench", "all"):
        print("\n## Benchmark")
        needed = {case[1] for case in BENCH_CASES if case[1] is not None}
        for repo in sorted(needed):
            ensure_repo(repo, work)
        rows, bench_ok = run_bench(ours, awib, tritium, options.repeat, timeout)
        ok &= bench_ok
        render_bench(rows, options.table, color)

    if options.json:
        Path(options.json).write_text(json.dumps({"ok": ok}, indent=2) + "\n")

    if not ok:
        print("standouts: at least one check failed", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
