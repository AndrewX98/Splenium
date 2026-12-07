#!/usr/bin/env python3
"""Compare this compiler with two public reference implementations.

References
----------
* bf-llvm (mrjameshamilton/bf-llvm) -- a real LLVM IR back end with the basic
  Brainfuck optimizations (clear loops, run merging).
* esotope-bfc -> C -> Clang -- the classic "most optimizing" Brainfuck compiler,
  using LLVM as the C back end.

The reference sources are cloned at pinned commits under `bench/refs/.work/`
and built once. Nothing from them is committed; the script only stores its own
report. Programs are fetched from their pinned repositories too, so the corpus
is reproducible without vendoring third-party code.

Semantics matter when reading the numbers:

* This compiler uses `,` = 0 at EOF. bf-llvm and esotope use libc `getchar()`,
  which returns -1 at EOF. Programs whose loop termination depends on EOF
  (`rot13`, `hanoi`, ...) are therefore not comparable and are excluded.
* bf-llvm uses a 30,000-cell tape; this compiler defaults to 65,536. The cases
  here fit both.
* `loop.bf` has no output, so its result is not observable. It is included only
  to show that LLVM can constant-fold an input-independent program entirely.

Examples
--------
    python3 bench/refs/compare.py
    python3 bench/refs/compare.py --quick --only mandelbrot,long
    python3 bench/refs/compare.py --bf-llvm /path/to/bf --no-esotope
    python3 bench/refs/compare.py --markdown bench/refs/RESULTS.md

Run from the repository root; paths in the report are relative to it.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent

# Pinned so the comparison does not silently change when upstream moves.
REFS = {
    "bf-llvm": (
        "https://github.com/mrjameshamilton/bf-llvm.git",
        "a5eac469f3c267c9e18ad42a9c7592f81417a15f",
    ),
    "esotope": (
        "https://github.com/lifthrasiir/esotope-bfc.git",
        "94d21e577adf0a546949a707d82eb902a104f527",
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


def cat_input() -> bytes:
    """1 MiB of nonzero bytes plus a NUL terminator.

    `cat.bf` is `+[,.]`: it copies until it reads 0. A NUL terminator makes both
    this compiler and a libc `getchar()` implementation stop at the same place.
    """
    data = bytes(range(1, 256)) * (1024 * 1024 // 255 + 1)
    return data[: 1024 * 1024] + b"\0"


@dataclass(frozen=True)
class Case:
    name: str
    repo: str | None  # None = local file in this repository
    path: str
    stdin: bytes
    observable: bool
    note: str


CASES = [
    Case("mandelbrot", "programs", "programs/mandelbrot.bf", b"", True,
         "compute-heavy, no input"),
    Case("sierpinski", "programs", "programs/sierpinski.bf", b"", True,
         "small compute, no input"),
    Case("long", "bfopt", "progs/long.b", b"", True,
         "input-independent; LLVM can fold the whole program"),
    Case("cat", "programs", "programs/cat.bf", cat_input(), True,
         "1 MiB nonzero + NUL; buffered I/O vs libc getchar/putchar"),
    Case("loop", None, "bench/loop.bf", b"", False,
         "10^8 non-foldable iterations; no output, so correctness unobservable"),
]


def die(message: str) -> "NoReturn":
    print(f"compare: {message}", file=sys.stderr)
    raise SystemExit(2)


def run(
    command: list[str],
    cwd: Path | None = None,
    timeout: float | None = None,
    stdin: bytes | None = None,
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


def checked(command: list[str], cwd: Path | None = None) -> subprocess.CompletedProcess:
    result = run(command, cwd=cwd)
    if result.returncode != 0:
        detail = result.stderr.decode("utf-8", "replace").strip()
        die(
            f"`{' '.join(command)}` failed ({result.returncode})"
            + (f":\n{detail}" if detail else "")
        )
    return result


def first_line(command: list[str]) -> str:
    try:
        result = subprocess.run(command, capture_output=True, text=True)
    except FileNotFoundError:
        return "missing"
    if result.returncode != 0:
        return "missing"
    lines = (result.stdout or result.stderr).splitlines()
    return lines[0].strip() if lines else ""


def cpu_model() -> str:
    try:
        with open("/proc/cpuinfo", encoding="utf-8", errors="replace") as handle:
            for line in handle:
                if line.lower().startswith("model name"):
                    return line.split(":", 1)[1].strip()
    except OSError:
        pass
    return platform.processor() or "unknown"


def machine_info() -> dict:
    return {
        "system": platform.system(),
        "release": platform.release(),
        "machine": platform.machine(),
        "cpu": cpu_model(),
        "nproc": os.cpu_count(),
        "rustc": first_line(["rustc", "--version"]),
        "clang": first_line(["clang", "--version"]),
        "llvm": first_line(["llvm-config", "--version"]),
        "cmake": first_line(["cmake", "--version"]),
        "ninja": first_line(["ninja", "--version"]),
    }


def ensure_repo(name: str, work: Path) -> Path:
    url, commit = REFS[name]
    source = work / "src" / name
    if not source.is_dir():
        source.parent.mkdir(parents=True, exist_ok=True)
        print(f"compare: cloning {name} ({commit[:12]})", flush=True)
        checked(["git", "clone", "-q", url, str(source)])
    if run(["git", "-C", str(source), "cat-file", "-e", f"{commit}^{{commit}}"]).returncode != 0:
        checked(["git", "-C", str(source), "fetch", "-q", "origin"])
    checked(["git", "-C", str(source), "checkout", "-q", "-f", commit])
    return source


def build_bf_llvm(source: Path, build: Path, rebuild: bool) -> Path:
    cmake = source / "CMakeLists.txt"
    text = cmake.read_text()
    old = (
        "llvm_map_components_to_libnames(llvm_libs support core irreader passes)\n"
        "target_link_libraries(bf ${llvm_libs})"
    )
    # Distributions that ship one shared libLLVM instead of the component
    # archives need the aggregate target. Patching the checkout keeps the
    # upstream commit unchanged otherwise.
    if old in text:
        cmake.write_text(text.replace(old, "target_link_libraries(bf LLVM)"))
    elif "target_link_libraries(bf LLVM)" not in text:
        print(
            "compare: warning: unrecognised bf-llvm CMakeLists; trying unpatched",
            file=sys.stderr,
        )

    if rebuild and build.exists():
        shutil.rmtree(build)
    if not (build / "bf").is_file():
        if shutil.which("ninja") is None:
            die("ninja is required to build bf-llvm")
        llvm_dir = first_line(["llvm-config", "--cmakedir"])
        if llvm_dir == "missing":
            die("llvm-config is required to build bf-llvm")
        checked(
            [
                "cmake",
                "-G",
                "Ninja",
                "-S",
                str(source),
                "-B",
                str(build),
                f"-DLLVM_DIR={llvm_dir}",
                "-DCMAKE_CXX_COMPILER=clang++",
                "-DCMAKE_EXE_LINKER_FLAGS=-fuse-ld=lld",
            ]
        )
        checked(["cmake", "--build", str(build)])
    binary = build / "bf"
    if not binary.is_file():
        die(f"bf-llvm build produced no compiler at {binary}")
    return binary


def build_esotope(source: Path) -> Path:
    checked(["cargo", "build", "--release"], cwd=source)
    binary = source / "target" / "release" / "esotope-bfc"
    if not binary.is_file():
        die(f"esotope build produced no compiler at {binary}")
    return binary


def compile_ours(ours: Path, source: Path, out: Path) -> None:
    result = run([str(ours), f"@{source}", str(out), "-O1"])
    if result.returncode != 0:
        raise RuntimeError(result.stderr.decode("utf-8", "replace").strip())


def compile_bf_llvm(bf: Path, source: Path, out_dir: Path, name: str) -> Path:
    ll = out_dir / f"{name}.ll"
    exe = out_dir / f"{name}.bfllvm"
    result = run([str(bf), str(source), "-o", str(ll)])
    if result.returncode != 0:
        raise RuntimeError(result.stderr.decode("utf-8", "replace").strip())
    result = run(["clang", "-O3", "-w", str(ll), "-o", str(exe)])
    if result.returncode != 0:
        raise RuntimeError(result.stderr.decode("utf-8", "replace").strip())
    return exe


def compile_esotope(eso: Path, source: Path, out_dir: Path, name: str) -> Path:
    c_file = out_dir / f"{name}.esotope.c"
    exe = out_dir / f"{name}.esotope"
    result = run([str(eso), str(source)])
    if result.returncode != 0:
        raise RuntimeError(result.stderr.decode("utf-8", "replace").strip())
    c_file.write_bytes(result.stdout)
    result = run(["clang", "-O3", "-w", str(c_file), "-o", str(exe)])
    if result.returncode != 0:
        raise RuntimeError(result.stderr.decode("utf-8", "replace").strip())
    return exe


def measure(exe: Path, stdin: bytes, repeat: int, timeout: float) -> dict:
    """One capture run for output/exit, then timing runs with output discarded."""
    try:
        captured = run([str(exe)], stdin=stdin, timeout=timeout)
    except subprocess.TimeoutExpired:
        return {"error": f"timeout >{timeout:g}s"}
    if captured.returncode != 0:
        return {"error": f"exit {captured.returncode}"}

    digest = hashlib.sha256(captured.stdout).hexdigest()
    output_len = len(captured.stdout)

    times = []
    for _ in range(repeat):
        start = time.perf_counter()
        try:
            result = run([str(exe)], stdin=stdin, timeout=timeout, capture=False)
        except subprocess.TimeoutExpired:
            return {"error": f"timeout >{timeout:g}s"}
        if result.returncode != 0:
            return {"error": f"exit {result.returncode}"}
        times.append(time.perf_counter() - start)

    return {
        "ms": statistics.median(times) * 1000,
        "size": exe.stat().st_size,
        "sha256": digest,
        "stdout_bytes": output_len,
    }


def source_for(case: Case, work: Path) -> Path:
    if case.repo is None:
        return ROOT / case.path
    return work / "src" / case.repo / case.path


def format_ms(row: dict) -> str:
    if "error" in row:
        return row["error"]
    value = row["ms"]
    if value >= 1000:
        return f"{value / 1000:.2f} s"
    if value >= 1:
        return f"{value:.2f} ms"
    return f"{value * 1000:.1f} us"


def format_size(row: dict) -> str:
    if "error" in row:
        return "—"
    return f"{row['size']:,} B"


def render(payload: dict) -> str:
    lines = [
        "# Reference compiler comparison",
        "",
        f"- Machine: {payload['machine']['cpu']} · {payload['machine']['system']} "
        f"{payload['machine']['release']} · {payload['machine']['nproc']} cores",
        f"- Our compiler: `{payload['ours']}` (`-O1`)",
        f"- bf-llvm: `{payload['refs'].get('bf-llvm', {}).get('binary', 'not run')}` "
        f"at `{payload['refs'].get('bf-llvm', {}).get('commit', '?')[:12]}`",
        f"- esotope: `{payload['refs'].get('esotope', {}).get('binary', 'not run')}` "
        f"at `{payload['refs'].get('esotope', {}).get('commit', '?')[:12]}` "
        "then `clang -O3`",
        f"- Repetitions: {payload['repeat']} (median wall time)",
        "",
        "| case | ours | bf-llvm | esotope + Clang | output |",
        "|------|-----:|---------:|----------------:|--------|",
    ]
    for case in payload["cases"]:
        engines = case["engines"]
        ours = engines.get("ours", {"error": "not run"})
        bf = engines.get("bf-llvm", {"error": "not run"})
        eso = engines.get("esotope", {"error": "not run"})
        check = case.get("check", "—")
        lines.append(
            f"| {case['name']} | {format_ms(ours)} / {format_size(ours)} | "
            f"{format_ms(bf)} / {format_size(bf)} | "
            f"{format_ms(eso)} / {format_size(eso)} | {check} |"
        )

    lines += [
        "",
        "`output` compares stdout with this compiler. `n/a` means the program "
        "produces no output, so correctness is unobservable.",
        "",
        "## Notes",
        "",
        "- `cat.bf` is `+[,.]`: the 1 MiB input ends with NUL so all three stop "
        "at the same byte. A libc `getchar()` implementation treats EOF as -1, "
        "this compiler treats it as 0; programs such as `rot13` and `hanoi` "
        "therefore cannot be compared fairly and are excluded.",
        "- `long.b` is input-independent. LLVM can evaluate it completely at "
        "compile time, which is why bf-llvm's binary has no loop left.",
        "- `loop.bf` is also input-independent and writes nothing. Its result is "
        "not observable; the row only shows the constant-folding effect.",
        "- bf-llvm uses a 30,000-cell tape; this compiler uses 65,536 by default. "
        "All selected programs fit in both.",
        "- Reference compilers link libc and start from a larger runtime; this "
        "compiler is freestanding and its size is not directly comparable to a "
        "dynamic executable, but the numbers show the practical difference.",
        "",
    ]
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--ours",
        default=str(ROOT / "target" / "release" / "BrainFuck"),
        help="our compiler binary (default: target/release/BrainFuck)",
    )
    parser.add_argument("--bf-llvm", default=None, help="existing bf-llvm binary")
    parser.add_argument("--esotope", default=None, help="existing esotope-bfc binary")
    parser.add_argument("--no-bf-llvm", action="store_true")
    parser.add_argument("--no-esotope", action="store_true")
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--quick", action="store_true", help="one repetition")
    parser.add_argument("--timeout", type=float, default=120.0)
    parser.add_argument("--only", default=None, help="comma-separated case names")
    parser.add_argument("--work", default=str(HERE / ".work"))
    parser.add_argument("--rebuild", action="store_true")
    parser.add_argument("--json", default=None)
    parser.add_argument("--markdown", default=None)
    parser.add_argument("--strict", action="store_true",
                        help="exit nonzero if a reference crashes or mismatches")
    options = parser.parse_args()

    if options.quick:
        options.repeat = 1
    if options.repeat < 1:
        die("--repeat must be at least 1")

    ours = Path(options.ours)
    if not ours.is_file():
        die(f"our compiler not found at {ours}; run `cargo build --release` first")

    cases = CASES
    if options.only:
        wanted = {name.strip() for name in options.only.split(",") if name.strip()}
        unknown = wanted - {case.name for case in CASES}
        if unknown:
            die(f"unknown cases: {', '.join(sorted(unknown))}")
        cases = [case for case in CASES if case.name in wanted]

    work = Path(options.work).resolve()
    work.mkdir(parents=True, exist_ok=True)

    refs: dict[str, dict] = {}
    bf_binary: Path | None = None
    eso_binary: Path | None = None

    if not options.no_bf_llvm:
        if options.bf_llvm:
            bf_binary = Path(options.bf_llvm).resolve()
            if not bf_binary.is_file():
                die(f"--bf-llvm not found: {bf_binary}")
            refs["bf-llvm"] = {"binary": str(bf_binary), "commit": "provided"}
        else:
            source = ensure_repo("bf-llvm", work)
            bf_binary = build_bf_llvm(source, work / "build" / "bf-llvm", options.rebuild)
            refs["bf-llvm"] = {
                "binary": str(bf_binary),
                "commit": REFS["bf-llvm"][1],
                "source": str(source),
            }

    if not options.no_esotope:
        if options.esotope:
            eso_binary = Path(options.esotope).resolve()
            if not eso_binary.is_file():
                die(f"--esotope not found: {eso_binary}")
            refs["esotope"] = {"binary": str(eso_binary), "commit": "provided"}
        else:
            source = ensure_repo("esotope", work)
            eso_binary = build_esotope(source)
            refs["esotope"] = {
                "binary": str(eso_binary),
                "commit": REFS["esotope"][1],
                "source": str(source),
            }

    needed_programs = {case.repo for case in cases if case.repo is not None}
    for repo in sorted(needed_programs):
        ensure_repo(repo, work)

    out_dir = work / "run"
    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True)

    rows = []
    failed = False
    for case in cases:
        source = source_for(case, work)
        if not source.is_file():
            die(f"missing program: {source}")
        print(f"compare: {case.name}", flush=True)
        engines: dict[str, dict] = {}

        ours_exe = out_dir / f"{case.name}.ours"
        try:
            compile_ours(ours, source, ours_exe)
            engines["ours"] = measure(ours_exe, case.stdin, options.repeat, options.timeout)
        except (RuntimeError, subprocess.TimeoutExpired) as error:
            engines["ours"] = {"error": str(error)}
            failed = True

        if bf_binary is not None:
            try:
                exe = compile_bf_llvm(bf_binary, source, out_dir, case.name)
                engines["bf-llvm"] = measure(exe, case.stdin, options.repeat, options.timeout)
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                engines["bf-llvm"] = {"error": str(error)}

        if eso_binary is not None:
            try:
                exe = compile_esotope(eso_binary, source, out_dir, case.name)
                engines["esotope"] = measure(exe, case.stdin, options.repeat, options.timeout)
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                engines["esotope"] = {"error": str(error)}

        check = "n/a"
        if case.observable:
            baseline = engines.get("ours", {}).get("sha256")
            check = "ok" if baseline else "ours failed"
            for engine in ("bf-llvm", "esotope"):
                row = engines.get(engine)
                if row is None:
                    continue
                if "error" in row:
                    check = "reference failed"
                    if options.strict:
                        failed = True
                elif row.get("sha256") != baseline:
                    check = "MISMATCH"
                    failed = True
        rows.append(
            {
                "name": case.name,
                "note": case.note,
                "observable": case.observable,
                "stdin_bytes": len(case.stdin),
                "check": check,
                "engines": engines,
            }
        )

    payload = {
        "schema": 1,
        "measured_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "machine": machine_info(),
        "ours": str(ours),
        "refs": refs,
        "repeat": options.repeat,
        "cases": rows,
    }

    table = render(payload)
    print("\n" + table)

    if options.json:
        Path(options.json).write_text(json.dumps(payload, indent=2) + "\n")
    if options.markdown:
        Path(options.markdown).write_text(table + "\n")

    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
