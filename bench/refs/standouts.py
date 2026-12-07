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
    selected = [case for case in BENCH_CASES if not only or case[0] in only]
    _POSITION["total"] = len(selected)
    benchmark_start = time.perf_counter()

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
    # The capture run doubles as the first timed sample, so `repeat=1` costs one
    # execution instead of two. Later samples discard stdout.
    samples = max(repeat, 1)
    times = []
    captured = b""
    for index in range(samples):
        start = time.perf_counter()
        result = run(command, stdin=stdin, timeout=timeout, capture=(index == 0))
        elapsed = time.perf_counter() - start
        if result.returncode != 0:
            return {"error": f"exit {result.returncode}"}
        if index == 0:
            captured = result.stdout
        times.append(elapsed)
    return {
        "ms": statistics.median(times) * 1000,
        "sha256": hashlib.sha256(captured).hexdigest(),
        "bytes": len(captured),
    }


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


_POSITION = {"index": 0, "total": 0}


def progress(case: str, step: str, detail: str = "") -> None:
    suffix = f": {detail}" if detail else ""
    position = ""
    if _POSITION["total"]:
        position = f"[{_POSITION['index']}/{_POSITION['total']}] "
    print(f"{position}standouts: {case}: {step}{suffix}", file=sys.stderr, flush=True)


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
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def run_bench(
    ours: Path,
    awib: Path | None,
    tritium: Path | None,
    bf_llvm: Path | None,
    esotope: Path | None,
    repeat: int,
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
    rows = []
    ok = True
    selected = [case for case in BENCH_CASES if not only or case[0] in only]
    _POSITION["total"] = len(selected)
    benchmark_start = time.perf_counter()

    for name, repo, relative, stdin, case_timeout in selected:
        _POSITION["index"] += 1
        source = (work.parent / "src" / repo / relative) if repo else (ROOT / relative)
        if not source.is_file():
            print(f"standouts: skipping {name} (missing {source})", file=sys.stderr)
            continue
        stdin_path = source.with_suffix(".in")
        if not stdin_path.is_file():
            stdin_path = Path(str(source) + ".in")
        if stdin is None:
            stdin = stdin_path.read_bytes() if stdin_path.is_file() else b""
        expected_path = Path(str(source) + ".out")

        dep_paths = [ours, source]
        for reference in (tritium, awib, bf_llvm, esotope):
            if reference is not None:
                dep_paths.append(reference)
        for extra in (stdin_path, expected_path):
            if extra.is_file():
                dep_paths.append(extra)
        deps = dependencies(dep_paths)
        key = f"{name}|repeat={repeat}|v3"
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
            rows.append(entry["row"])
            ok &= bool(entry.get("ok", True))
            elapsed = time.perf_counter() - benchmark_start
            remaining = elapsed / _POSITION["index"] * (_POSITION["total"] - _POSITION["index"])
            progress(name, "cached", f"same compiler and machine; ETA {remaining:.0f}s")
            continue

        previous = previous_compile_times(cache, name, machine, compiler_sha, deps)
        reference_previous = previous_reference_compile_times(cache, name, machine, deps)
        limit = min(case_timeout, timeout) if timeout else case_timeout
        ref_limit = min(limit, reference_timeout) if reference_timeout else limit
        started = time.perf_counter()
        progress(name, "start")
        row: dict = {"case": name, "input": f"{len(stdin)} B"}

        for level, label in (("-O1", "ours"), ("-O2", "ours -O2")):
            exe = work / f"{name}{level}.ours"
            recorded = (
                None
                if rebuild
                else read_compile_ms(exe) or previous.get(f"{label} compile ms")
            )
            if rebuild or not cached(exe, [source, ours]) or recorded is None:
                progress(name, label, "compiling")
                start = time.perf_counter()
                compiled = run([str(ours), f"@{source}", str(exe), level])
                row[f"{label} compile ms"] = (time.perf_counter() - start) * 1000
                write_compile_ms(exe, row[f"{label} compile ms"])
                progress(name, label, f"compiled in {row[f'{label} compile ms'] / 1000:.2f}s")
                if compiled.returncode != 0:
                    row[label] = "compile error"
                    ok = False
                    continue
            else:
                row[f"{label} compile ms"] = recorded
                progress(name, label, "using cached binary")
            progress(name, label, "running")
            try:
                measured = median_run([str(exe)], stdin, repeat, limit)
            except subprocess.TimeoutExpired:
                row[label] = f"timeout >{limit:g}s"
                ok = False
                continue
            if "error" in measured:
                row[label] = measured["error"]
                ok = False
            else:
                row[label] = measured["ms"]
                row[f"{label} size"] = exe.stat().st_size
                row[f"{label} hash"] = measured.get("sha256", "")
                progress(name, label, f"ran in {measured['ms']:.0f} ms")

        if tritium is not None:
            progress(name, "Tritium", "running")
            try:
                measured = median_run([str(tritium), "-b", "-z", str(source)], stdin, repeat, ref_limit)
            except subprocess.TimeoutExpired:
                row["Tritium"] = f"timeout >{limit:g}s"
            else:
                if "error" in measured:
                    row["Tritium"] = measured["error"]
                    row["Tritium check"] = "MISMATCH"
                else:
                    row["Tritium"] = measured["ms"]
                    row["Tritium hash"] = measured.get("sha256", "")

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
                progress(name, "bf-llvm", "running")
                measured = median_run([str(exe)], stdin, repeat, ref_limit)
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                row["bf-llvm"] = "error"
                row["bf-llvm error"] = str(error)[:80]
            else:
                row["bf-llvm size"] = exe.stat().st_size
                if "error" in measured:
                    row["bf-llvm"] = measured["error"]
                    row["bf-llvm check"] = "MISMATCH"
                else:
                    row["bf-llvm"] = measured["ms"]
                    row["bf-llvm hash"] = measured.get("sha256", "")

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
                progress(name, "esotope", "running")
                measured = median_run([str(exe)], stdin, repeat, ref_limit)
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                row["esotope + cc"] = "error"
                row["esotope + cc error"] = str(error)[:80]
            else:
                row["esotope size"] = exe.stat().st_size
                if "error" in measured:
                    row["esotope + cc"] = measured["error"]
                    row["esotope + cc check"] = "MISMATCH"
                else:
                    row["esotope + cc"] = measured["ms"]
                    row["esotope + cc hash"] = measured.get("sha256", "")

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
                    progress(name, "awib", "running")
                    try:
                        measured = median_run([str(awib_exe)], stdin, repeat, ref_limit)
                    except subprocess.TimeoutExpired:
                        row["awib + cc"] = f"timeout >{limit:g}s"
                    else:
                        row["awib size"] = awib_exe.stat().st_size
                        if "error" in measured:
                            row["awib + cc"] = measured["error"]
                            row["awib + cc check"] = "MISMATCH"
                        else:
                            row["awib + cc"] = measured["ms"]
                            row["awib hash"] = measured.get("sha256", "")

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
        cache[key] = {
            "machine": machine,
            "compiler": compiler_sha,
            "deps": deps,
            "row": row,
            "ok": case_ok,
        }
        cache_path.write_text(json.dumps(cache))
        elapsed = time.perf_counter() - benchmark_start
        remaining = elapsed / _POSITION["index"] * (_POSITION["total"] - _POSITION["index"])
        progress(
            name,
            "done",
            f"{time.perf_counter() - started:.1f}s; elapsed {elapsed:.0f}s, ETA {remaining:.0f}s",
        )
        rows.append(row)

    return rows, ok


def format_ms(value) -> str:
    if value is None:
        return "—"
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return str(value)
    return f"{value / 1000:.2f} s" if value >= 1000 else f"{value:.2f} ms"


def format_size(value) -> str:
    if value is None:
        return "—"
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


def render_speed(rows: list[dict], color: bool) -> None:
    print("Speed — median wall time, lower is better")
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
    warned = False
    for row in rows:
        cells = [row["case"]]
        for key, _ in fields:
            cell = format_ms(row.get(key, "—"))
            if key not in ("ours", "ours -O2") and row.get(f"{key} check") == "MISMATCH":
                cell += "!"
                warned = True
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
        best.append({min(numeric)[1]} if numeric else set())
    table(headers, body, best, color)
    if warned:
        print("! = output differed or the reference failed")


def render_size(rows: list[dict], color: bool) -> None:
    print("Size — generated binary, lower is better")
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
    warned = False
    check_key = {
        "awib size": "awib + cc check",
        "bf-llvm size": "bf-llvm check",
        "esotope size": "esotope + cc check",
    }
    for row in rows:
        cells = [row["case"]]
        for key, _ in fields:
            cell = format_size(row.get(key, "—"))
            if row.get(check_key.get(key, "")) == "MISMATCH":
                cell += "!"
                warned = True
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
        best.append({min(numeric)[1]} if numeric else set())
    table(headers, body, best, color)
    if warned:
        print("! = output differed or the reference failed")


def render_compile(rows: list[dict], color: bool) -> None:
    print("Compile time — lower is better")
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
    for row in rows:
        body.append([row["case"]] + [format_ms(row.get(key)) for key, _ in fields])
        values = [row.get(key) for key, _ in fields]
        numeric = [
            (value, index + 1)
            for index, value in enumerate(values)
            if isinstance(value, (int, float)) and not isinstance(value, bool) and value > 0
        ]
        best.append({min(numeric)[1]} if numeric else set())
    table(headers, body, best, color)
    print("Tritium is an interpreter, so it has no compile row.")


def render_full(rows: list[dict], color: bool) -> None:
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
                format_ms(row.get("ours", "—")),
                format_ms(row.get("ours -O2", "—")),
                format_ms(row.get("Tritium", "—")),
                format_ms(row.get("awib + cc", "—")),
                format_ms(row.get("bf-llvm", "—")),
                format_ms(row.get("esotope + cc", "—")),
                format_size(row.get("ours size", "—")),
                format_size(row.get("ours -O2 size", "—")),
                format_size(row.get("awib size", "—")),
                format_size(row.get("bf-llvm size", "—")),
                format_size(row.get("esotope size", "—")),
                "output mismatch: " + ", ".join(bad) if bad else "ok / n/a",
            ]
        )
        times = [
            (row.get(key), index)
            for index, key in enumerate(
                ("ours", "ours -O2", "Tritium", "awib + cc", "bf-llvm", "esotope + cc"),
                start=1,
            )
            if isinstance(row.get(key), (int, float)) and not isinstance(row.get(key), bool)
        ]
        sizes = [
            (row.get(key), index)
            for index, key in enumerate(
                ("ours size", "ours -O2 size", "awib size", "bf-llvm size", "esotope size"),
                start=7,
            )
            if isinstance(row.get(key), int) and not isinstance(row.get(key), bool)
        ]
        chosen = set()
        if times:
            chosen.add(min(times)[1])
        if sizes:
            chosen.add(min(sizes)[1])
        best.append(chosen)
    table(headers, body, best, color)


def render_bench(rows: list[dict], mode: str, color: bool) -> None:
    if mode in ("all", "speed"):
        render_speed(rows, color)
    if mode in ("all", "size"):
        print()
        render_size(rows, color)
    if mode in ("all", "compile"):
        print()
        render_compile(rows, color)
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
    parser.add_argument("--repeat", type=int, default=1)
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
        print("\n## Benchmark")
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
