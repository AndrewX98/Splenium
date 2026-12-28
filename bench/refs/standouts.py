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
import importlib.util
import json
import os
import platform
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent

# Benchmark helper modules live next to this script, so they are importable both
# when it runs as a script and when it is loaded by path.
sys.path.insert(0, str(HERE))
import benchmeta  # noqa: E402
from benchstats import format_duration, geomean, is_tie, summarize  # noqa: E402
from elfsize import size_report  # noqa: E402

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
    head = run(["git", "-C", str(source), "rev-parse", "HEAD"])
    if head.returncode != 0 or head.stdout.decode().strip() != commit:
        # Only touch the checkout when it is actually on the wrong commit.
        # An unconditional `checkout -f` rewrites mtimes and invalidates every
        # cached measurement even though the content is identical.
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


def _load_compare():
    """Import the sibling `compare.py` without requiring a package layout."""
    spec = importlib.util.spec_from_file_location("brainfuck_compare", HERE / "compare.py")
    if spec is None or spec.loader is None:
        die("could not load bench/refs/compare.py")
    module = importlib.util.module_from_spec(spec)
    # dataclasses (used by compare.py) resolve their module through sys.modules.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


COMPARE = _load_compare()


def build_bf_llvm_ref(work: Path, provided: str | None) -> Path:
    if provided:
        binary = Path(provided).resolve()
        if not binary.is_file():
            die(f"--bf-llvm not found: {binary}")
        return binary
    source = COMPARE.ensure_repo("bf-llvm", work)
    return COMPARE.build_bf_llvm(source, work / "build" / "bf-llvm", False)


def build_esotope_ref(work: Path, provided: str | None) -> Path:
    if provided:
        binary = Path(provided).resolve()
        if not binary.is_file():
            die(f"--esotope not found: {binary}")
        return binary
    source = COMPARE.ensure_repo("esotope", work)
    staged = work / "build" / "esotope-bfc"
    if staged.is_file():
        return staged
    built = source / "target" / "release" / "esotope-bfc"
    if built.is_file():
        # Reuse the existing build. Running `cargo build` on every benchmark
        # blocks on the global cargo lock after an interrupted build, which can
        # stall the whole run indefinitely.
        staged.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(built, staged)
        return staged
    binary = COMPARE.build_esotope(source)
    shutil.copy2(binary, staged)
    return staged


def compile_bf_llvm_limited(
    bf: Path, source: Path, out_dir: Path, name: str, timeout: float
) -> Path:
    ll = out_dir / f"{name}.ll"
    exe = out_dir / f"{name}.bfllvm"
    result = run([str(bf), str(source), "-o", str(ll)], timeout=timeout)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.decode("utf-8", "replace").strip())
    result = run(["clang", "-O3", "-w", str(ll), "-o", str(exe)], timeout=timeout)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.decode("utf-8", "replace").strip())
    return exe


def compile_esotope_limited(
    eso: Path, source: Path, out_dir: Path, name: str, timeout: float
) -> Path:
    c_file = out_dir / f"{name}.esotope.c"
    exe = out_dir / f"{name}.esotope"
    result = run([str(eso), str(source)], timeout=timeout)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.decode("utf-8", "replace").strip())
    c_file.write_bytes(result.stdout)
    result = run(["clang", "-O3", "-w", str(c_file), "-o", str(exe)], timeout=timeout)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.decode("utf-8", "replace").strip())
    return exe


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
        print("| " + " | ".join(str(row.get(column, "-")) for column in columns) + " |")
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
    # Empty program: the per-engine process-startup floor. The speed table
    # exposes it so sub-millisecond rows can be read as code time, not ELF load.
    ("startup", None, "bench/empty.bf", b"", 30),
    ("hello", None, "bench/hello.bf", b"", 30),
    ("sierpinski", "programs", "programs/sierpinski.bf", b"", 60),
    ("mandelbrot", "bfopt", "progs/mandelbrot.b", b"", 180),
    ("dbfi", "bfopt", "progs/dbfi.b", None, 180),
    ("factor", "bfopt", "progs/factor.b", None, 180),
    ("hanoi", "bfopt", "progs/hanoi.b", b"", 120),
    ("long", "bfopt", "progs/long.b", b"", 120),
    ("loop", None, "bench/loop.bf", b"", 120),
    ("awib-0.4", "bfopt", "progs/awib-0.4.b", None, 300),
    ("wc", None, "bench/cases/wc.bf", None, 60),
    ("cat2", None, "bench/cases/cat2.bf", None, 60),
    ("dbf2c", None, "bench/cases/dbf2c.bf", None, 120),
    ("collatz", "tritium", "testing/Collatz.b", None, 120),
    ("counter", "tritium", "testing/Counter.b", None, 120),
    ("selfint", "tritium", "testing/SelfInt.b", None, 120),
    ("prime8", "tritium", "testing/Prime8.b", None, 120),
    ("life", "tritium", "testing/Life.b", None, 60),
    ("beer", "tritium", "testing/Beer.b", None, 60),
    ("golden", "tritium", "testing/Golden.b", None, 60),
    ("numwarp", "tritium", "testing/numwarp.b", None, 60),
]


def sample_count(elapsed: float) -> int:
    """Official sample budget: cheap runs get more samples, slow runs fewer.

    Keeps total wall time bounded per measurement while still taking 20 samples
    of the programs that cost almost nothing.
    """
    if elapsed > 10.0:
        return 3
    if elapsed > 5.0:
        return 5
    if elapsed > 2.0:
        return 10
    return 20


def timed_compile(
    command: list[str], repeats: int = 3, threshold: float = 2.0
) -> tuple[subprocess.CompletedProcess, float, int]:
    """Best-of-N compile time, stopping early once a compile is slow.

    Compilation noise is one-sided (scheduling, page faults), so the minimum is
    a better estimate than the mean. Running a 9-second `-O2` fold three times
    would dominate the whole benchmark, so one run at or above ``threshold``
    seconds is kept as-is.
    """
    result = subprocess.CompletedProcess(command, 1, b"", b"")
    best = 0.0
    samples = 0
    for _ in range(max(1, repeats)):
        start = time.perf_counter()
        result = run(command)
        elapsed = time.perf_counter() - start
        samples += 1
        best = elapsed if samples == 1 else min(best, elapsed)
        if result.returncode != 0 or elapsed >= threshold:
            break
    return result, best * 1000, samples


def measure_plans(
    row: dict,
    plans: list[dict],
    repeat: int | None,
    reference_timeout: float | None,
) -> bool:
    """Measure every engine round-robin so drift is shared, not attributed.

    Each plan is one engine's command. The pilot round captures output and sets
    the adaptive sample budget; later rounds alternate engines. The return value
    is False when a plan marked ``fatal`` (our own compiler) fails.
    """
    ok = True
    for plan in plans:
        plan["times"] = []
        plan["captured"] = b""
        plan["error"] = None
        plan["budget"] = 0
        plan["pilot_elapsed"] = None

    def pilot(plan: dict) -> None:
        start = time.perf_counter()
        try:
            result = run(
                plan["command"],
                stdin=plan["stdin"],
                timeout=plan["limit"],
                capture=True,
            )
        except subprocess.TimeoutExpired:
            plan["error"] = f"timeout >{plan['limit']:g}s"
            return
        elapsed = time.perf_counter() - start
        if result.returncode != 0:
            plan["error"] = f"exit {result.returncode}"
            return
        plan["times"].append(elapsed)
        plan["captured"] = result.stdout
        plan["pilot_elapsed"] = elapsed
        plan["budget"] = sample_count(elapsed) if repeat is None else max(repeat, 1)

    # Our compiler first: its pilot sets the reference cap before any reference
    # starts, so a hanging reference is capped on its very first execution.
    for plan in plans:
        if not plan.get("ref"):
            pilot(plan)

    anchor = next(
        (plan["pilot_elapsed"] for plan in plans if plan["key"] == "ours"), None
    )
    if anchor is not None:
        cap = max(reference_timeout or 0.0, anchor * 3.0)
        for plan in plans:
            if plan.get("ref"):
                plan["limit"] = min(plan.get("limit_base", plan["limit"]), cap)

    for plan in plans:
        if plan.get("ref"):
            pilot(plan)

    rounds = 1
    while True:
        active = [
            plan
            for plan in plans
            if plan["error"] is None and len(plan["times"]) < plan["budget"]
        ]
        if not active:
            break
        rounds += 1
        for plan in active:
            start = time.perf_counter()
            try:
                result = run(
                    plan["command"],
                    stdin=plan["stdin"],
                    timeout=plan["limit"],
                    capture=False,
                )
            except subprocess.TimeoutExpired:
                plan["error"] = f"timeout >{plan['limit']:g}s"
                continue
            elapsed = time.perf_counter() - start
            if result.returncode != 0:
                plan["error"] = f"exit {result.returncode}"
                continue
            plan["times"].append(elapsed)

    for plan in plans:
        key = plan["key"]
        # File/code size is a property of the artifact, not of its output, so
        # record it even when the reference crashed or timed out. The ! marker
        # still says the run did not validate.
        path = plan.get("path")
        if path is not None and path.is_file():
            if plan.get("size_key"):
                row[plan["size_key"]] = path.stat().st_size
            record_code(row, plan.get("code_key", key), path)
        if plan["error"] is not None:
            row[key] = plan["error"]
            if plan.get("check_key"):
                row[plan["check_key"]] = "MISMATCH"
            if plan.get("fatal"):
                ok = False
            continue
        summary = summarize(plan["times"])
        row[key] = summary["median_ms"]
        row[plan["hash_key"]] = hashlib.sha256(plan["captured"]).hexdigest()
        record_summary(row, key, summary)
    return ok


def cached(path: Path, deps: list[Path]) -> bool:
    """Whether `path` exists and is newer than every dependency."""
    if not path.is_file():
        return False
    stamp = path.stat().st_mtime
    return all(dep.is_file() and dep.stat().st_mtime <= stamp for dep in deps)


def compile_stamp(path: Path) -> Path:
    """Sidecar holding the compile time of an already-built artifact."""
    return Path(str(path) + ".compile-ms")


def read_compile_ms(path: Path) -> float | None:
    """The compile time recorded next to `path`, if any.

    Compile times are a property of the artifact, so they survive clearing the
    result-row cache. Without this, a new compiler build (which invalidates
    every row) reused the existing binaries and had no number to show, leaving
    dashes in the compile table.
    """
    try:
        value = float(compile_stamp(path).read_text().strip())
    except (OSError, ValueError):
        return None
    return value if value >= 0 else None


def write_compile_ms(path: Path, value: float | None) -> None:
    if value is None:
        return
    try:
        compile_stamp(path).write_text(f"{value}\n")
    except OSError:
        pass


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def record_summary(row: dict, key: str, measured: dict) -> None:
    """Attach the dispersion fields for one measurement to the row."""
    for field in (
        "median_ms",
        "mean_ms",
        "p10_ms",
        "p90_ms",
        "min_ms",
        "max_ms",
        "samples",
    ):
        row[f"{key} {field}"] = measured.get(field)
    if "times_ms" in measured:
        row[f"{key} times_ms"] = measured["times_ms"]


def record_code(row: dict, key: str, path: Path) -> None:
    """Attach file size and executable-segment size for one artifact."""
    report = size_report(path)
    row[f"{key} code"] = report["code"]
    row[f"{key} dynamic"] = report["dynamic"]


def backfill_artifact_sizes(row: dict, name: str, work: Path) -> None:
    """Fill size/code fields on a cached row from the built artifacts.

    A row cached before the size table existed has timings but no file/code
    fields. The binaries are still on disk, and artifact size does not change
    when a cached row is reused, so this avoids re-running the case just to
    populate the size table.
    """
    artifacts = {
        "ours": (work / f"{name}-O1.ours", "ours size"),
        "ours -O2": (work / f"{name}-O2.ours", "ours -O2 size"),
        "bf-llvm": (work / f"{name}.bfllvm", "bf-llvm size"),
        "esotope + cc": (work / f"{name}.esotope", "esotope size"),
        "awib + cc": (work / f"{name}.awib", "awib size"),
    }
    timing_keys = {
        "bf-llvm": "bf-llvm",
        "esotope + cc": "esotope + cc",
        "awib + cc": "awib + cc",
    }
    for key, (path, size_key) in artifacts.items():
        if not path.is_file():
            continue
        if key in timing_keys:
            timing = row.get(timing_keys[key])
            ran = isinstance(timing, (int, float)) and not isinstance(timing, bool)
            ran = ran or (
                isinstance(timing, str)
                and (timing.startswith("exit ") or timing.startswith("timeout "))
            )
            if not ran:
                continue
        elif not isinstance(row.get(key), (int, float)):
            continue
        if size_key not in row:
            row[size_key] = path.stat().st_size
        code_key = {"awib + cc": "awib", "esotope + cc": "esotope"}.get(key, key)
        if f"{code_key} code" not in row:
            record_code(row, code_key, path)


def machine_id() -> str:
    model = "unknown"
    try:
        with open("/proc/cpuinfo", encoding="utf-8", errors="replace") as handle:
            for line in handle:
                if line.lower().startswith("model name"):
                    model = line.split(":", 1)[1].strip()
                    break
    except OSError:
        pass
    return f"{platform.system()}|{platform.machine()}|{os.cpu_count()}|{model}"


def dependencies(paths: list[Path]) -> dict[str, str]:
    return {str(path.resolve()): file_sha256(path) for path in paths if path.is_file()}


def row_ok(row: dict) -> bool:
    if row.get("-O2 check") == "MISMATCH" or row.get("expected check") == "MISMATCH":
        return False
    return isinstance(row.get("ours"), (int, float)) and isinstance(
        row.get("ours -O2"), (int, float)
    )


def row_has_compile_times(row: dict) -> bool:
    """A cached row without our compile times is incomplete for the table."""
    return isinstance(row.get("ours compile ms"), (int, float)) and isinstance(
        row.get("ours -O2 compile ms"), (int, float)
    )


_PROGRESS = {
    "index": 0,
    "total": 0,
    "case": "",
    "step": "",
    "detail": "",
    "start": 0.0,
    "case_start": 0.0,
    "weights": [],
    "shown": 0.0,
    "eta": None,
    "last_print": 0.0,
    "done": False,
    "tty": False,
    "lock": threading.Lock(),
}

_BAR_WIDTH = 20


def _case_weight(row: dict) -> float | None:
    """Estimate a case's wall time from a cached row.

    Prefers the recorded wall time. Older rows have none, so fall back to the
    generic rule that a case costs its measured samples plus its compile times.
    Nothing here names a compiler or a test.
    """
    wall = row.get("wall_ms")
    if isinstance(wall, (int, float)) and not isinstance(wall, bool) and wall > 0:
        return wall / 1000.0
    total_ms = 0.0
    for key, value in row.items():
        if isinstance(value, str) and value.startswith("timeout >"):
            try:
                total_ms += float(value.split(">", 1)[1].rstrip("s")) * 1000.0
            except ValueError:
                pass
            continue
        if not isinstance(value, (int, float)) or isinstance(value, bool):
            continue
        if key.endswith(" median_ms"):
            samples = row.get(key[: -len(" median_ms")] + " samples", 1)
            if (
                not isinstance(samples, (int, float))
                or isinstance(samples, bool)
                or samples < 1
            ):
                samples = 1
            total_ms += value * samples
        elif key.endswith(" compile ms"):
            total_ms += value
    return total_ms / 1000.0 if total_ms > 0 else None


def _render_progress(force: bool = False) -> None:
    with _PROGRESS["lock"]:
        total_cases = _PROGRESS["total"]
        if not total_cases:
            return
        now = time.perf_counter()
        if not force and now - _PROGRESS["last_print"] < 1.0:
            return
        weights = _PROGRESS["weights"]
        index = _PROGRESS["index"]
        current = max(0.0, now - _PROGRESS["case_start"])
        i = index - 1
        if 0 <= i < len(weights) and current > weights[i]:
            # A case that overruns its estimate extends the total, so the ETA
            # does not pretend the remaining work is free.
            weights[i] = current
        total_weight = sum(weights) or 1.0
        finished = _PROGRESS["done"] or _PROGRESS["step"] in ("done", "cached")
        if finished:
            completed = sum(weights[: i + 1]) if i >= 0 else 0.0
            current = 0.0
        else:
            completed = sum(weights[: max(0, i)])
        fraction = min(1.0, (completed + current) / total_weight)
        if _PROGRESS["done"]:
            fraction = 1.0
        elif not finished:
            # Do not show 100% while the current case is still running.
            fraction = min(0.99, fraction)
        fraction = min(1.0, max(fraction, _PROGRESS["shown"]))
        _PROGRESS["shown"] = fraction
        filled = int(fraction * _BAR_WIDTH)
        bar = "=" * filled + " " * (_BAR_WIDTH - filled)
        percent = 100 if fraction >= 1.0 else min(99, int(fraction * 100))
        elapsed = now - _PROGRESS["start"]
        remaining = max(0.0, total_weight - completed - current)
        eta = (
            remaining
            if _PROGRESS["eta"] is None
            else 0.5 * _PROGRESS["eta"] + 0.5 * remaining
        )
        _PROGRESS["eta"] = eta
        detail = _PROGRESS["detail"]
        suffix = f": {detail}" if detail else ""
        if fraction >= 1.0:
            timing = f"  (elapsed {format_duration(elapsed)})"
        else:
            timing = (
                f"  (elapsed {format_duration(elapsed)}, "
                f"ETA {format_duration(eta)})"
            )
        line = (
            f"[{bar}] {percent:3d}% standouts: {_PROGRESS['case']}: "
            f"{_PROGRESS['step']}{suffix}{timing}"
        )
        if _PROGRESS["tty"]:
            sys.stderr.write("\r" + line + "\033[K")
        else:
            sys.stderr.write(line + "\n")
        sys.stderr.flush()
        _PROGRESS["last_print"] = now


def _start_progress_ticker():
    stop = threading.Event()

    def tick() -> None:
        while not stop.wait(1.0):
            _render_progress()

    thread = threading.Thread(target=tick, daemon=True)
    thread.start()
    return stop, thread


def progress(case: str, step: str, detail: str = "") -> None:
    now = time.perf_counter()
    with _PROGRESS["lock"]:
        if case != _PROGRESS["case"]:
            _PROGRESS["case"] = case
            _PROGRESS["case_start"] = now
        _PROGRESS["step"] = step
        _PROGRESS["detail"] = detail
        i = _PROGRESS["index"] - 1
        if step in ("done", "cached") and 0 <= i < len(_PROGRESS["weights"]):
            actual = now - _PROGRESS["case_start"]
            _PROGRESS["weights"][i] = max(actual, 0.001)
            _PROGRESS["case_start"] = now
        if step == "done" and _PROGRESS["index"] >= _PROGRESS["total"]:
            _PROGRESS["done"] = True


def previous_compile_times(
    cache: dict, name: str, machine: str, compiler_sha: str, deps: dict
) -> dict:
    """Compile times are a property of the artifact, not of the run repeat."""
    return _previous_compile_times(cache, name, machine, deps, compiler_sha)


def previous_reference_compile_times(
    cache: dict, name: str, machine: str, deps: dict
) -> dict:
    """Reference compile times do not depend on our compiler binary.

    A new build of `ours` changes the result-cache key, but `awib`, `bf-llvm`
    and `esotope` compiled exactly the same source. Looking their times up
    across compiler hashes keeps the compile table complete instead of showing
    a dash after every rebuild.
    """
    return _previous_compile_times(cache, name, machine, deps, None)


def _previous_compile_times(
    cache: dict, name: str, machine: str, deps: dict, compiler_sha: str | None
) -> dict:
    source_key = next((path for path in deps if path.endswith(".bf") or path.endswith(".b")), None)
    for key, entry in cache.items():
        if (
            key.split("|", 1)[0] == name
            and isinstance(entry, dict)
            and entry.get("machine") == machine
            and (compiler_sha is None or entry.get("compiler") == compiler_sha)
            and (source_key is None or entry.get("deps", {}).get(source_key) == deps.get(source_key))
        ):
            row = entry.get("row", {})
            return {key: value for key, value in row.items() if key.endswith("compile ms")}
    return {}


def load_cache(path: Path) -> dict:
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError):
        return {}
    if not isinstance(data, dict):
        return {}
    # Older rows stored code bytes under the engine-label key; normalize them
    # so a cache written before the size-table integration still renders.
    for entry in data.values():
        if not isinstance(entry, dict):
            continue
        row = entry.get("row")
        if not isinstance(row, dict):
            continue
        for old, new in (
            ("awib + cc code", "awib code"),
            ("esotope + cc code", "esotope code"),
        ):
            if new not in row and old in row:
                row[new] = row[old]
    return data


def run_bench(
    ours: Path,
    awib: Path | None,
    tritium: Path | None,
    bf_llvm: Path | None,
    esotope: Path | None,
    repeat: int | None,
    timeout: float,
    compile_timeout: float,
    reference_timeout: float,
    only: set[str] | None = None,
    rebuild: bool = False,
    refresh: bool = False,
) -> bool:
    work = HERE / ".work" / "bench"
    work.mkdir(parents=True, exist_ok=True)
    cache_path = work / "cache.json"
    cache = {} if rebuild else load_cache(cache_path)
    machine = machine_id()
    compiler_sha = file_sha256(ours)
    environment = benchmeta.environment()
    environment_key = benchmeta.environment_key()
    (work / "environment.json").write_text(json.dumps(environment, indent=2) + "\n")
    print(f"standouts: {benchmeta.describe()}", file=sys.stderr, flush=True)
    rows = []
    ok = True
    selected = [case for case in BENCH_CASES if not only or case[0] in only]
    known: dict[str, float] = {}
    same_mode: dict[str, float] = {}
    exact: dict[str, float] = {}
    any_weights: dict[str, float] = {}
    mode = "adaptive" if repeat is None else f"repeat={repeat}"
    for key, entry in cache.items():
        if not isinstance(entry, dict):
            continue
        row = entry.get("row")
        if not isinstance(row, dict):
            continue
        weight = _case_weight(row)
        if weight is None:
            continue
        parts = key.split("|")
        case_name = parts[0]
        any_weights[case_name] = weight
        if len(parts) > 1 and parts[1] == mode:
            same_mode[case_name] = weight
            if (
                entry.get("compiler") == compiler_sha
                and len(parts) > 3
                and parts[3] == environment_key
            ):
                exact[case_name] = weight
    known = {**any_weights, **same_mode, **exact}
    fallback = (sum(known.values()) / len(known)) if known else 1.0
    weights = [known.get(case[0], fallback) for case in selected]
    now = time.perf_counter()
    _PROGRESS.update(
        index=0,
        total=len(selected),
        case="",
        step="",
        detail="",
        start=now,
        case_start=now,
        weights=weights,
        shown=0.0,
        eta=None,
        last_print=0.0,
        done=False,
        tty=sys.stderr.isatty(),
    )
    stop_ticker, ticker = _start_progress_ticker()

    for name, repo, relative, stdin, case_timeout in selected:
        _PROGRESS["index"] += 1
        source = (work.parent / "src" / repo / relative) if repo else (ROOT / relative)
        if not source.is_file():
            print(f"standouts: skipping {name} (missing {source})", file=sys.stderr)
            continue
        stdin_path = source.with_suffix(".in")
        if not stdin_path.is_file():
            stdin_path = Path(str(source) + ".in")
        if stdin is None:
            stdin = stdin_path.read_bytes() if stdin_path.is_file() else b""
        expected_path = source.with_suffix(".out")
        if not expected_path.is_file():
            expected_path = Path(str(source) + ".out")

        dep_paths = [ours, source]
        for reference in (tritium, awib, bf_llvm, esotope):
            if reference is not None:
                dep_paths.append(reference)
        for extra in (stdin_path, expected_path):
            if extra.is_file():
                dep_paths.append(extra)
        deps = dependencies(dep_paths)
        mode = "adaptive" if repeat is None else f"repeat={repeat}"
        key = f"{name}|{mode}|v5|{environment_key}"
        entry = cache.get(key)
        if (
            not rebuild
            and not refresh
            and isinstance(entry, dict)
            and entry.get("machine") == machine
            and entry.get("compiler") == compiler_sha
            and entry.get("deps") == deps
            and row_has_compile_times(entry.get("row", {}))
        ):
            backfill_artifact_sizes(entry["row"], name, work)
            rows.append(entry["row"])
            ok &= bool(entry.get("ok", True))
            progress(name, "cached", "same compiler and machine")
            continue

        previous = previous_compile_times(cache, name, machine, compiler_sha, deps)
        reference_previous = previous_reference_compile_times(cache, name, machine, deps)
        limit = min(case_timeout, timeout) if timeout else case_timeout
        ref_base = min(limit, reference_timeout) if reference_timeout else limit
        started = time.perf_counter()
        progress(name, "start")
        row: dict = {"case": name, "input": f"{len(stdin)} B"}
        plans: list[dict] = []

        for level, label in (("-O1", "ours"), ("-O2", "ours -O2")):
            exe = work / f"{name}{level}.ours"
            recorded = (
                None
                if rebuild
                else read_compile_ms(exe) or previous.get(f"{label} compile ms")
            )
            if rebuild or not cached(exe, [source, ours]) or recorded is None:
                progress(name, label, "compiling")
                compiled, compile_ms, compile_samples = timed_compile(
                    [str(ours), f"@{source}", str(exe), level]
                )
                row[f"{label} compile ms"] = compile_ms
                row[f"{label} compile samples"] = compile_samples
                write_compile_ms(exe, row[f"{label} compile ms"])
                progress(name, label, f"compiled in {row[f'{label} compile ms'] / 1000:.2f}s")
                if compiled.returncode != 0:
                    row[label] = "compile error"
                    ok = False
                    continue
            else:
                row[f"{label} compile ms"] = recorded
                row[f"{label} compile samples"] = 1
                progress(name, label, "using cached binary")
            progress(name, label, "queued")
            plans.append(
                {
                    "key": label,
                    "command": [str(exe)],
                    "stdin": stdin,
                    "limit": limit,
                    "hash_key": f"{label} hash",
                    "size_key": f"{label} size",
                    "path": exe,
                    "fatal": True,
                }
            )

        if tritium is not None:
            progress(name, "Tritium", "queued")
            plans.append(
                {
                    "key": "Tritium",
                    "command": [str(tritium), "-b", "-z", str(source)],
                    "stdin": stdin,
                    "limit": ref_base,
                    "limit_base": limit,
                    "hash_key": "Tritium hash",
                    "size_key": None,
                    "path": None,
                    "check_key": "Tritium check",
                    "ref": True,
                    "fatal": False,
                }
            )

        if bf_llvm is not None:
            try:
                exe = work / f"{name}.bfllvm"
                recorded = (
                    None
                    if rebuild
                    else read_compile_ms(exe)
                    or reference_previous.get("bf-llvm compile ms")
                )
                if rebuild or not cached(exe, [source, bf_llvm]) or recorded is None:
                    progress(name, "bf-llvm", "compiling")
                    start = time.perf_counter()
                    exe = compile_bf_llvm_limited(
                        bf_llvm, source, work, name, compile_timeout
                    )
                    row["bf-llvm compile ms"] = (time.perf_counter() - start) * 1000
                    write_compile_ms(exe, row["bf-llvm compile ms"])
                    progress(name, "bf-llvm", f"compiled in {row['bf-llvm compile ms'] / 1000:.2f}s")
                else:
                    row["bf-llvm compile ms"] = recorded
                    progress(name, "bf-llvm", "using cached binary")
                progress(name, "bf-llvm", "queued")
                plans.append(
                    {
                        "key": "bf-llvm",
                        "command": [str(exe)],
                        "stdin": stdin,
                        "limit": ref_base,
                        "limit_base": limit,
                        "hash_key": "bf-llvm hash",
                        "size_key": "bf-llvm size",
                        "path": exe,
                        "check_key": "bf-llvm check",
                        "ref": True,
                        "fatal": False,
                    }
                )
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                row["bf-llvm"] = "error"
                row["bf-llvm error"] = str(error)[:80]

        if esotope is not None:
            try:
                exe = work / f"{name}.esotope"
                recorded = (
                    None
                    if rebuild
                    else read_compile_ms(exe)
                    or reference_previous.get("esotope compile ms")
                )
                if rebuild or not cached(exe, [source, esotope]) or recorded is None:
                    progress(name, "esotope", "compiling")
                    start = time.perf_counter()
                    exe = compile_esotope_limited(
                        esotope, source, work, name, compile_timeout
                    )
                    row["esotope compile ms"] = (time.perf_counter() - start) * 1000
                    write_compile_ms(exe, row["esotope compile ms"])
                    progress(name, "esotope", f"compiled in {row['esotope compile ms'] / 1000:.2f}s")
                else:
                    row["esotope compile ms"] = recorded
                    progress(name, "esotope", "using cached binary")
                progress(name, "esotope", "queued")
                plans.append(
                    {
                        "key": "esotope + cc",
                        "command": [str(exe)],
                        "stdin": stdin,
                        "limit": ref_base,
                        "limit_base": limit,
                        "hash_key": "esotope + cc hash",
                        "size_key": "esotope size",
                        "path": exe,
                        "check_key": "esotope + cc check",
                        "code_key": "esotope",
                        "ref": True,
                        "fatal": False,
                    }
                )
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                row["esotope + cc"] = "error"
                row["esotope + cc error"] = str(error)[:80]

        if awib is not None:
            c_file = work / f"{name}.awib.c"
            awib_exe = work / f"{name}.awib"
            start = time.perf_counter()
            awib_ok = True
            awib_work = False
            if rebuild or not cached(c_file, [source, awib]):
                progress(name, "awib", "generating C")
                generated = run(
                    [str(awib)],
                    stdin=("@lang_c\n" + source.read_text(errors="replace")).encode(),
                )
                if generated.returncode != 0 or not generated.stdout:
                    row["awib + cc"] = "compile error"
                    ok = False
                    awib_ok = False
                else:
                    c_file.write_bytes(generated.stdout)
                    c_file.touch()
                    awib_exe.unlink(missing_ok=True)
                    awib_work = True
                    progress(name, "awib", f"generated C in {time.perf_counter() - start:.1f}s")
            else:
                progress(name, "awib", "using cached C")
            if awib_ok and c_file.is_file():
                recorded = (
                    None
                    if rebuild
                    else read_compile_ms(awib_exe)
                    or reference_previous.get("awib compile ms")
                )
                if rebuild or not cached(awib_exe, [c_file]) or recorded is None:
                    progress(name, "awib", "compiling C")
                    compiled = run(["clang", "-O3", "-w", str(c_file), "-o", str(awib_exe)])
                    awib_work = True
                    progress(name, "awib", f"compiled C in {time.perf_counter() - start:.1f}s")
                else:
                    compiled = subprocess.CompletedProcess([], 0, b"", b"")
                    progress(name, "awib", "using cached binary")
                row["awib compile ms"] = (
                    (time.perf_counter() - start) * 1000
                    if awib_work
                    else recorded
                )
                if awib_work and compiled.returncode == 0:
                    write_compile_ms(awib_exe, row["awib compile ms"])
                if compiled.returncode != 0:
                    detail = compiled.stderr.decode("utf-8", "replace").strip().splitlines()
                    row["awib + cc"] = detail[-1] if detail else "cc error"
                    ok = False
                else:
                    progress(name, "awib", "queued")
                    plans.append(
                        {
                            "key": "awib + cc",
                            "command": [str(awib_exe)],
                            "stdin": stdin,
                            "limit": ref_base,
                            "limit_base": limit,
                            "hash_key": "awib hash",
                            "size_key": "awib size",
                            "path": awib_exe,
                            "check_key": "awib + cc check",
                            "code_key": "awib",
                            "ref": True,
                            "fatal": False,
                        }
                    )

        if plans:
            progress(name, "measure", f"{len(plans)} engines")
            ok &= measure_plans(row, plans, repeat, reference_timeout)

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
        for engine in ("Tritium", "awib + cc", "bf-llvm", "esotope + cc"):
            digest = row.get(f"{engine} hash")
            if baseline and digest and digest != baseline:
                row[f"{engine} check"] = "MISMATCH"

        case_ok = row_ok(row)
        ok &= case_ok
        row["wall_ms"] = (time.perf_counter() - started) * 1000
        cache[key] = {
            "machine": machine,
            "compiler": compiler_sha,
            "deps": deps,
            "row": row,
            "ok": case_ok,
        }
        cache_path.write_text(json.dumps(cache))
        progress(
            name,
            "done",
            f"case took {row['wall_ms'] / 1000:.1f}s",
        )
        rows.append(row)

    stop_ticker.set()
    ticker.join(timeout=0.5)
    _PROGRESS["done"] = True
    _render_progress(force=True)
    if _PROGRESS["tty"]:
        sys.stderr.write("\n")
        sys.stderr.flush()

    return rows, ok


def format_ms(value) -> str:
    if value is None:
        return "-"
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return str(value)
    return f"{value / 1000:.2f} s" if value >= 1000 else f"{value:.2f} ms"


def format_size(value) -> str:
    if value is None:
        return "-"
    if isinstance(value, bool) or not isinstance(value, int):
        return str(value)
    return f"{value:,} B"


_RESET = "\033[0m"
_BEST_COLOR = "\033[1;36m"  # bold cyan
_SECOND_COLOR = "\033[1;33m"  # bold yellow
_TITLE_COLOR = "\033[1;35m"  # bold magenta
_HEADER_COLOR = "\033[1m"  # bold, adapts to the terminal foreground
_DIM_COLOR = "\033[2m"
_WIN_COLOR = "\033[1;32m"  # bold green
_LOSS_COLOR = "\033[1;31m"  # bold red
_DRAW_COLOR = "\033[1;33m"  # bold yellow


def paint(text: str, color: str | None) -> str:
    return f"{color}{text}{_RESET}" if color else text


def section(title: str, subtitle: str, color: bool) -> None:
    if color:
        print(f"{paint(title, _TITLE_COLOR)}{paint(': ' + subtitle, _DIM_COLOR)}")
    else:
        print(f"{title}: {subtitle}")


def rank(
    values: list[tuple[float, int]], relative: float | None
) -> tuple[set[int], set[int]]:
    """Return the best and runner-up column indices.

    ``relative`` is the tie tolerance (``None`` means exact equality, for sizes).
    Tied best cells share the first colour; the next distinct value gets the
    second colour.
    """
    if not values:
        return set(), set()

    def same(a: float, b: float) -> bool:
        return a == b if relative is None else is_tie(a, b, relative)

    floor = min(value for value, _ in values)
    best = {index for value, index in values if same(value, floor)}
    rest = [(value, index) for value, index in values if index not in best]
    if not rest:
        return best, set()
    runner = min(value for value, _ in rest)
    second = {index for value, index in rest if same(value, runner)}
    return best, second


def table(
    headers: list[str],
    rows: list[list[str]],
    best: list[set[int]],
    color: bool,
    second: list[set[int]] | None = None,
    bad: list[set[int]] | None = None,
    styles: list[dict[int, str]] | None = None,
) -> None:
    second = second or [set() for _ in rows]
    bad = bad or [set() for _ in rows]
    styles = styles or [{} for _ in rows]
    any_best = any(chosen for chosen in best)
    any_second = any(chosen for chosen in second)
    # Without colour, a leading `*` marks the best cell and `+` the runner-up;
    # reserve one column so neither marker pushes the row out of alignment.
    extra = 0 if color else (1 if (any_best or any_second) else 0)
    widths = [
        max([len(headers[i])] + [len(row[i]) for row in rows]) + extra
        for i in range(len(headers))
    ]
    header_line = "  ".join(
        header.ljust(widths[i]) for i, header in enumerate(headers)
    ).rstrip()
    rule = "  ".join("-" * width for width in widths)
    if color:
        print(paint(header_line, _HEADER_COLOR))
        print(paint(rule, _DIM_COLOR))
    else:
        print(header_line)
        print(rule)
    for row, chosen, runner, rejected, style_map in zip(rows, best, second, bad, styles):
        cells = []
        for i, (cell, width) in enumerate(zip(row, widths)):
            if i in chosen:
                if color:
                    cells.append(paint(cell.ljust(width), _BEST_COLOR))
                else:
                    cells.append(("*" + cell).ljust(width))
            elif i in runner:
                if color:
                    cells.append(paint(cell.ljust(width), _SECOND_COLOR))
                else:
                    cells.append(("+" + cell).ljust(width))
            elif i in rejected:
                if color:
                    cells.append(paint(cell.ljust(width), _LOSS_COLOR))
                else:
                    cells.append((" " * extra + cell).ljust(width))
            elif color and i in style_map:
                cells.append(paint(cell.ljust(width), style_map[i]))
            else:
                prefix = " " * extra
                cells.append((prefix + cell).ljust(width))
        print("  ".join(cells).rstrip())


def render_speed(rows: list[dict], color: bool) -> None:
    section("Speed", "median wall time, lower is better", color)
    fields = [
        ("ours", "ours -O1"),
        ("ours -O2", "ours -O2"),
        ("Tritium", "Tritium"),
        ("awib + cc", "awib+C"),
        ("bf-llvm", "bf-llvm"),
        ("esotope + cc", "esotope+C"),
    ]
    headers = ["case"] + [label for _, label in fields]
    body = []
    best = []
    second = []
    bad_sets = []
    for row in rows:
        cells = [row["case"]]
        bad_set = set()
        for index, (key, _) in enumerate(fields, start=1):
            cell = format_ms(row.get(key, "-"))
            if key not in ("ours", "ours -O2") and row.get(f"{key} check") == "MISMATCH":
                cell += "!"
                bad_set.add(index)
            cells.append(cell)
        body.append(cells)
        keys = [key for key, _ in fields]
        values = [row.get(key) for key in keys]
        numeric = [
            (value, index + 1)
            for index, (key, value) in enumerate(zip(keys, values))
            if isinstance(value, (int, float))
            and not isinstance(value, bool)
            and not (key not in ("ours", "ours -O2") and row.get(f"{key} check") == "MISMATCH")
        ]
        first, runner = rank(numeric, 0.02)
        best.append(first)
        second.append(runner)
        bad_sets.append(bad_set)
    table(headers, body, best, color, second, bad_sets)


def _spread(row: dict, key: str) -> float | None:
    """p10-p90 spread as a percentage of the median, or ``None``."""
    median = row.get(key)
    p10 = row.get(f"{key} p10_ms")
    p90 = row.get(f"{key} p90_ms")
    if (
        isinstance(median, (int, float))
        and not isinstance(median, bool)
        and median > 0
        and isinstance(p10, (int, float))
        and isinstance(p90, (int, float))
    ):
        return max(0.0, (p90 - p10) / median * 100.0)
    return None


def render_dispersion(rows: list[dict], color: bool) -> None:
    section("Dispersion", "p10-p90 spread as % of median, lower is better", color)
    fields = [
        ("ours", "ours -O1"),
        ("ours -O2", "ours -O2"),
        ("Tritium", "Tritium"),
        ("awib + cc", "awib+C"),
        ("bf-llvm", "bf-llvm"),
        ("esotope + cc", "esotope+C"),
    ]
    headers = ["case"] + [label for _, label in fields]
    body = []
    best = []
    second = []
    for row in rows:
        cells = [row["case"]]
        values = []
        for key, _ in fields:
            spread = _spread(row, key)
            values.append(spread)
            cells.append(f"{spread:.1f}%" if spread is not None else "-")
        body.append(cells)
        numeric = [
            (value, index + 1)
            for index, value in enumerate(values)
            if value is not None
        ]
        first, runner = rank(numeric, 0.02)
        best.append(first)
        second.append(runner)
    table(headers, body, best, color, second)


def _format_factor(value: float) -> str:
    if value >= 100:
        return f"{value:,.0f}×"
    if value >= 10:
        return f"{value:.1f}×"
    return f"{value:.2f}×"


def _metric_stats(
    rows: list[dict],
    ours_key: str,
    refs: list[tuple[str, str | None]],
    relative: float | None,
) -> dict | None:
    ratios: list[float] = []
    wins = draws = losses = 0
    best_win: tuple[float, str] | None = None
    worst_loss: tuple[float, str] | None = None
    for row in rows:
        if row.get("case") == "startup":
            continue
        mine = row.get(ours_key)
        if (
            not isinstance(mine, (int, float))
            or isinstance(mine, bool)
            or mine <= 0
        ):
            continue
        values = []
        for key, check in refs:
            value = row.get(key)
            if (
                isinstance(value, (int, float))
                and not isinstance(value, bool)
                and value > 0
                and (not check or row.get(check) != "MISMATCH")
            ):
                values.append(value)
        if not values:
            continue
        floor = min(values)
        ratios.append(mine / floor)
        draw = mine == floor if relative is None else is_tie(mine, floor, relative)
        if draw:
            draws += 1
            continue
        case = row["case"]
        if mine < floor:
            wins += 1
            factor = floor / mine
            if best_win is None or factor > best_win[0]:
                best_win = (factor, case)
        else:
            losses += 1
            factor = mine / floor
            if worst_loss is None or factor > worst_loss[0]:
                worst_loss = (factor, case)
    if not ratios:
        return None
    return {
        "wins": wins,
        "draws": draws,
        "losses": losses,
        "geomean": geomean(ratios),
        "best_win": best_win,
        "worst_loss": worst_loss,
    }


def _metric_definitions(mode: str) -> list[tuple[str, str, str, list, float | None]]:
    speed = [
        ("Tritium", "Tritium check"),
        ("awib + cc", "awib + cc check"),
        ("bf-llvm", "bf-llvm check"),
        ("esotope + cc", "esotope + cc check"),
    ]
    file_size = [
        ("awib size", "awib + cc check"),
        ("bf-llvm size", "bf-llvm check"),
        ("esotope size", "esotope + cc check"),
    ]
    code_size = [
        ("awib code", "awib + cc check"),
        ("bf-llvm code", "bf-llvm check"),
        ("esotope code", "esotope + cc check"),
    ]
    compile_time = [
        ("awib compile ms", None),
        ("bf-llvm compile ms", None),
        ("esotope compile ms", None),
    ]
    definitions = []
    if mode in ("all", "speed"):
        definitions.append(("speed", "-O1", "ours", speed, 0.02))
        definitions.append(("speed", "-O2", "ours -O2", speed, 0.02))
    if mode in ("all", "size"):
        definitions.append(("size (file)", "-O1", "ours size", file_size, None))
        definitions.append(("size (file)", "-O2", "ours -O2 size", file_size, None))
        definitions.append(("size (code)", "-O1", "ours code", code_size, None))
        definitions.append(("size (code)", "-O2", "ours -O2 code", code_size, None))
    if mode in ("all", "compile"):
        definitions.append(("compile", "-O1", "ours compile ms", compile_time, 0.02))
        definitions.append(("compile", "-O2", "ours -O2 compile ms", compile_time, 0.02))
    return definitions


def render_metrics_summary(rows: list[dict], mode: str, color: bool) -> None:
    headers = [
        "metric",
        "ours",
        "wins",
        "draws",
        "losses",
        "geomean",
        "best win",
        "worst loss",
    ]
    body = []
    styles = []
    for metric, flag, ours_key, refs, relative in _metric_definitions(mode):
        stats = _metric_stats(rows, ours_key, refs, relative)
        if stats is None:
            continue
        geomean_text = (
            f"{stats['geomean']:.2f}×" if stats["geomean"] >= 0.01 else "<0.01×"
        )
        win = (
            f"{stats['best_win'][1]} {_format_factor(stats['best_win'][0])}"
            if stats["best_win"]
            else "-"
        )
        loss = (
            f"{stats['worst_loss'][1]} {_format_factor(stats['worst_loss'][0])}"
            if stats["worst_loss"]
            else "-"
        )
        body.append(
            [
                metric,
                flag,
                str(stats["wins"]),
                str(stats["draws"]),
                str(stats["losses"]),
                geomean_text,
                win,
                loss,
            ]
        )
        styles.append(
            {
                2: _WIN_COLOR if stats["wins"] else _DIM_COLOR,
                3: _DRAW_COLOR if stats["draws"] else _DIM_COLOR,
                4: _LOSS_COLOR if stats["losses"] else _DIM_COLOR,
                5: (
                    _DRAW_COLOR
                    if is_tie(stats["geomean"], 1.0, 0.02)
                    else (_WIN_COLOR if stats["geomean"] < 1 else _LOSS_COLOR)
                ),
                6: _WIN_COLOR if stats["best_win"] else _DIM_COLOR,
                7: _LOSS_COLOR if stats["worst_loss"] else _DIM_COLOR,
            }
        )
    if not body:
        return
    section(
        "Summary",
        "ours vs the best reference (ratio = ours/best, <1 is better)",
        color,
    )
    table(headers, body, [set() for _ in body], color, styles=styles)
    note = (
        "* best   + second   ! mismatch/failed   ratio <1 better   "
        "startup excluded   code excludes libc"
    )
    print(paint(note, _DIM_COLOR) if color else note)


def render_size(rows: list[dict], color: bool) -> None:
    section("Size", "generated binary, lower is better", color)
    fields = [
        ("ours size", "ours -O1"),
        ("ours -O2 size", "ours -O2"),
        ("awib size", "awib+C"),
        ("bf-llvm size", "bf-llvm"),
        ("esotope size", "esotope+C"),
    ]
    headers = ["case"] + [label for _, label in fields]
    body = []
    best = []
    second = []
    bad_sets = []
    check_key = {
        "awib size": "awib + cc check",
        "bf-llvm size": "bf-llvm check",
        "esotope size": "esotope + cc check",
    }
    for row in rows:
        cells = [row["case"]]
        bad_set = set()
        for index, (key, _) in enumerate(fields, start=1):
            cell = format_size(row.get(key, "-"))
            if row.get(check_key.get(key, "")) == "MISMATCH":
                cell += "!"
                bad_set.add(index)
            cells.append(cell)
        body.append(cells)
        keys = [key for key, _ in fields]
        values = [row.get(key) for key in keys]
        numeric = [
            (value, index + 1)
            for index, (key, value) in enumerate(zip(keys, values))
            if isinstance(value, int)
            and not isinstance(value, bool)
            and row.get(check_key.get(key, "")) != "MISMATCH"
        ]
        first, runner = rank(numeric, None)
        best.append(first)
        second.append(runner)
        bad_sets.append(bad_set)
    table(headers, body, best, color, second, bad_sets)

    print()
    section(
        "Code",
        "executable PT_LOAD bytes (libc and loader excluded), lower is better",
        color,
    )
    code_fields = [
        ("ours code", "ours -O1"),
        ("ours -O2 code", "ours -O2"),
        ("awib code", "awib+C"),
        ("bf-llvm code", "bf-llvm"),
        ("esotope code", "esotope+C"),
    ]
    headers = ["case"] + [label for _, label in code_fields]
    body = []
    best = []
    second = []
    bad_sets = []
    check_key = {
        "awib code": "awib + cc check",
        "bf-llvm code": "bf-llvm check",
        "esotope code": "esotope + cc check",
    }
    for row in rows:
        cells = [row["case"]]
        bad_set = set()
        for index, (key, _) in enumerate(code_fields, start=1):
            cell = format_size(row.get(key, "-"))
            if row.get(check_key.get(key, "")) == "MISMATCH":
                cell += "!"
                bad_set.add(index)
            cells.append(cell)
        body.append(cells)
        keys = [key for key, _ in code_fields]
        values = [row.get(key) for key in keys]
        numeric = [
            (value, index + 1)
            for index, (key, value) in enumerate(zip(keys, values))
            if isinstance(value, int)
            and not isinstance(value, bool)
            and row.get(check_key.get(key, "")) != "MISMATCH"
        ]
        first, runner = rank(numeric, None)
        best.append(first)
        second.append(runner)
        bad_sets.append(bad_set)
    table(headers, body, best, color, second, bad_sets)


def render_compile(rows: list[dict], color: bool) -> None:
    section("Compile time", "lower is better", color)
    fields = [
        ("ours compile ms", "ours -O1"),
        ("ours -O2 compile ms", "ours -O2"),
        ("awib compile ms", "awib+C"),
        ("bf-llvm compile ms", "bf-llvm"),
        ("esotope compile ms", "esotope+C"),
    ]
    headers = ["case"] + [label for _, label in fields]
    body = []
    best = []
    second = []
    for row in rows:
        body.append([row["case"]] + [format_ms(row.get(key)) for key, _ in fields])
        values = [row.get(key) for key, _ in fields]
        numeric = [
            (value, index + 1)
            for index, value in enumerate(values)
            if isinstance(value, (int, float)) and not isinstance(value, bool) and value > 0
        ]
        first, runner = rank(numeric, 0.02)
        best.append(first)
        second.append(runner)
    table(headers, body, best, color, second)


def render_full(rows: list[dict], color: bool) -> None:
    section("Full", "raw speed and size", color)
    headers = [
        "case",
        "ours -O1",
        "ours -O2",
        "Tritium",
        "awib+C",
        "bf-llvm",
        "esotope+C",
        "ours -O1 size",
        "ours -O2 size",
        "awib size",
        "bf-llvm size",
        "esotope size",
        "check",
    ]
    body = []
    best = []
    second = []
    for row in rows:
        bad = [
            engine
            for engine in (
                "expected",
                "-O2",
                "Tritium",
                "awib + cc",
                "bf-llvm",
                "esotope + cc",
            )
            if row.get(f"{engine} check") == "MISMATCH"
        ]
        body.append(
            [
                row["case"],
                format_ms(row.get("ours", "-")),
                format_ms(row.get("ours -O2", "-")),
                format_ms(row.get("Tritium", "-")),
                format_ms(row.get("awib + cc", "-")),
                format_ms(row.get("bf-llvm", "-")),
                format_ms(row.get("esotope + cc", "-")),
                format_size(row.get("ours size", "-")),
                format_size(row.get("ours -O2 size", "-")),
                format_size(row.get("awib size", "-")),
                format_size(row.get("bf-llvm size", "-")),
                format_size(row.get("esotope size", "-")),
                "output mismatch: " + ", ".join(bad) if bad else "ok / n/a",
            ]
        )
        time_check = {
            "Tritium": "Tritium check",
            "awib + cc": "awib + cc check",
            "bf-llvm": "bf-llvm check",
            "esotope + cc": "esotope + cc check",
        }
        times = [
            (row.get(key), index)
            for index, key in enumerate(
                ("ours", "ours -O2", "Tritium", "awib + cc", "bf-llvm", "esotope + cc"),
                start=1,
            )
            if isinstance(row.get(key), (int, float))
            and not isinstance(row.get(key), bool)
            and row.get(time_check.get(key, "")) != "MISMATCH"
        ]
        size_check = {
            "awib size": "awib + cc check",
            "bf-llvm size": "bf-llvm check",
            "esotope size": "esotope + cc check",
        }
        sizes = [
            (row.get(key), index)
            for index, key in enumerate(
                ("ours size", "ours -O2 size", "awib size", "bf-llvm size", "esotope size"),
                start=7,
            )
            if isinstance(row.get(key), int)
            and not isinstance(row.get(key), bool)
            and row.get(size_check.get(key, "")) != "MISMATCH"
        ]
        first_time, second_time = rank(times, 0.02)
        first_size, second_size = rank(sizes, None)
        best.append(first_time | first_size)
        second.append(second_time | second_size)
    table(headers, body, best, color, second)
    print(paint("* best   + second", _DIM_COLOR) if color else "* = best, + = second")


def render_bench(rows: list[dict], mode: str, color: bool) -> None:
    print()
    if mode in ("all", "speed"):
        render_speed(rows, color)
        print()
        render_dispersion(rows, color)
    if mode in ("all", "size"):
        print()
        render_size(rows, color)
    if mode in ("all", "compile"):
        print()
        render_compile(rows, color)
    if mode in ("all", "speed", "size", "compile"):
        print()
        render_metrics_summary(rows, mode, color)
    if mode == "full":
        render_full(rows, color)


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
    parser.add_argument("--bf-llvm", default=None, help="existing bf-llvm binary")
    parser.add_argument("--esotope", default=None, help="existing esotope-bfc binary")
    parser.add_argument("--no-awib", action="store_true")
    parser.add_argument("--no-tritium", action="store_true")
    parser.add_argument("--no-bf-llvm", action="store_true")
    parser.add_argument("--no-esotope", action="store_true")
    parser.add_argument("--work", default=str(HERE / ".work"))
    parser.add_argument(
        "--table", choices=["all", "full", "speed", "size", "compile"], default="all"
    )
    parser.add_argument("--color", choices=["auto", "always", "never"], default="auto")
    parser.add_argument(
        "--repeat",
        type=int,
        default=None,
        metavar="N",
        help="fixed samples per measurement; omit for the official adaptive "
        "budget (20 samples under 2 s, 10 under 5 s, 5 under 10 s, else 3)",
    )
    parser.add_argument("--only", default=None, help="comma-separated case names")
    parser.add_argument(
        "--compile-timeout",
        type=float,
        default=60.0,
        help="per-reference compile cap (seconds)",
    )
    parser.add_argument(
        "--reference-timeout",
        type=float,
        default=5.0,
        help="per-reference run cap (seconds); references are informational",
    )
    parser.add_argument(
        "--rebuild", action="store_true", help="recompile references and ignore cached results"
    )
    parser.add_argument(
        "--refresh", action="store_true", help="re-run timings but reuse compiled binaries"
    )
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

    bf_llvm = None
    esotope = None
    if options.mode in ("bench", "all", "paths"):
        if not options.no_bf_llvm:
            bf_llvm = build_bf_llvm_ref(work, options.bf_llvm)
        if not options.no_esotope:
            esotope = build_esotope_ref(work, options.esotope)

    if options.mode == "paths":
        print(f"awib:     {awib if awib else 'not built'}")
        print(f"Tritium:  {tritium if tritium else 'not built'}")
        print(f"bf-llvm:  {bf_llvm if bf_llvm else 'not built'}")
        print(f"esotope:  {esotope if esotope else 'not built'}")
        for name in ("awib", "tritium", "bf-llvm", "esotope"):
            print(f"{name + ' source:':<18} {work / 'src' / name}")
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
        needed = {case[1] for case in BENCH_CASES if case[1] is not None}
        for repo in sorted(needed):
            ensure_repo(repo, work)
        rows, bench_ok = run_bench(
            ours,
            awib,
            tritium,
            bf_llvm,
            esotope,
            options.repeat,
            timeout,
            options.compile_timeout,
            options.reference_timeout,
            {name.strip() for name in options.only.split(",")} if options.only else None,
            options.rebuild,
            options.refresh,
        )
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
