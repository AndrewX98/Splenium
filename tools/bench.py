#!/usr/bin/env python3
"""Measure compile time, binary size and run time for the benchmark corpus.

The harness is intentionally dependency-free and deterministic: every run
compiles the same checked-in `.bf` files with the same flags, feeds the same
bytes on stdin, and reports medians. Point `--baseline` at a compiler built
before a change to get a before/after table.

Examples:
    python3 tools/bench.py
    python3 tools/bench.py --baseline /tmp/before/BrainFuck --candidate ./BrainFuck
    python3 tools/bench.py --opt -O0 --quick

Run it from anywhere; corpus paths are resolved relative to the repository.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OPS_RE = re.compile(r"(\d+)\s+ops")

# 8 MiB of every byte value, repeated. Deterministic and page-cache friendly.
CAT_INPUT = bytes(range(256)) * (8 * 1024 * 1024 // 256)


@dataclass(frozen=True)
class Case:
    name: str
    source: str
    run: bool = True
    stdin: bytes = b""
    run_timeout: float = 60.0


CASES = [
    Case("empty", "bench/empty.bf"),
    Case("noio", "bench/noio.bf"),
    Case("out", "bench/out.bf"),
    Case("in", "bench/in.bf"),
    Case("hello", "bench/hello.bf"),
    Case("cat", "bench/cat.bf", stdin=CAT_INPUT),
    Case("fold", "bench/fold.bf"),
    Case("loop", "bench/loop.bf", run_timeout=120.0),
    Case("move", "bench/move.bf"),
    Case("scan", "bench/scan.bf", run_timeout=10.0),
    # Compile-only: they are real programs but need a terminal or take long.
    Case("tictactoe", "examples/tictactoe.bf", run=False),
    Case("a134393", "examples/a134393.bf", run=False),
]


def die(message: str) -> "NoReturn":
    print(f"bench: {message}", file=sys.stderr)
    raise SystemExit(2)


def compiler_path(text: str) -> Path:
    path = Path(text)
    if not path.is_absolute():
        path = (Path.cwd() / path).resolve()
    if not path.is_file():
        die(f"compiler not found: {path}")
    return path


def compile_once(
    compiler: Path, source: Path, out: Path, opt: str, timeout: float
) -> tuple[float, int, int, str]:
    """Compile once. Returns (seconds, ops, size, stderr)."""
    command = [str(compiler), f"@{source}", str(out), opt]
    start = time.perf_counter()
    result = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
    elapsed = time.perf_counter() - start
    if result.returncode != 0:
        raise RuntimeError(
            f"compilation failed ({result.returncode}): {result.stderr.strip()}"
        )
    if not out.is_file():
        raise RuntimeError("compiler reported success but produced no file")
    match = OPS_RE.search(result.stdout)
    ops = int(match.group(1)) if match else -1
    return elapsed, ops, out.stat().st_size, result.stderr


def run_once(
    exe: Path, stdin: bytes, timeout: float, capture: bool
) -> tuple[float, bytes, int]:
    """Run once. Returns (seconds, stdout, exit code)."""
    start = time.perf_counter()
    result = subprocess.run(
        [str(exe)],
        input=stdin,
        stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )
    elapsed = time.perf_counter() - start
    return elapsed, result.stdout or b"", result.returncode


def median_compile(
    compiler: Path, source: Path, out: Path, opt: str, repeat: int, timeout: float
) -> tuple[float, int, int]:
    times = []
    ops = size = -1
    for _ in range(repeat):
        elapsed, ops, size, _ = compile_once(compiler, source, out, opt, timeout)
        times.append(elapsed)
    return statistics.median(times), ops, size


def median_run(
    exe: Path, stdin: bytes, repeat: int, timeout: float
) -> tuple[float, str]:
    times = []
    try:
        for _ in range(repeat):
            elapsed, _, code = run_once(exe, stdin, timeout, capture=False)
            if code != 0:
                return float("nan"), f"exit {code}"
            times.append(elapsed)
    except subprocess.TimeoutExpired:
        return float("nan"), f"timeout >{timeout:g}s"
    return statistics.median(times), ""


def measure(
    compiler: Path,
    options: argparse.Namespace,
    workdir: Path,
    cases: list[Case],
    fallback_opt: str | None = None,
) -> dict[str, dict]:
    rows: dict[str, dict] = {}
    for case in cases:
        source = ROOT / case.source
        if not source.is_file():
            die(f"missing corpus file: {source}")
        exe = workdir / case.name
        opt = options.opt
        try:
            try:
                compile_s, ops, size = median_compile(
                    compiler,
                    source,
                    exe,
                    opt,
                    options.compile_repeat,
                    options.compile_timeout,
                )
            except RuntimeError as error:
                # Older baselines do not know newer levels (e.g. -O2). Fall back
                # to the highest level they do support so the comparison still
                # says something useful; the per-case `opt` records the truth.
                if fallback_opt is None or "unknown optimization level" not in str(error):
                    raise
                opt = fallback_opt
                compile_s, ops, size = median_compile(
                    compiler,
                    source,
                    exe,
                    opt,
                    options.compile_repeat,
                    options.compile_timeout,
                )
        except subprocess.TimeoutExpired:
            rows[case.name] = {"error": f"compile timeout >{options.compile_timeout:g}s"}
            continue
        except RuntimeError as error:
            rows[case.name] = {"error": str(error)}
            continue

        row = {"compile_s": compile_s, "ops": ops, "size": size, "opt": opt}
        if case.run:
            run_s, note = median_run(
                exe, case.stdin, options.run_repeat, case.run_timeout
            )
            row["run_s"] = run_s
            if note:
                row["run_note"] = note
            try:
                _, output, code = run_once(
                    exe, case.stdin, case.run_timeout, capture=True
                )
                row["exit"] = code
                row["stdout_sha256"] = hashlib.sha256(output).hexdigest()
            except subprocess.TimeoutExpired:
                row["run_note"] = f"timeout >{case.run_timeout:g}s"
        rows[case.name] = row
    return rows


def percent(new: float, old: float) -> str:
    if old == 0:
        return "-"
    return f"{(new - old) / old * 100:+.1f}%"


def cell(value: float, digits: int = 2) -> str:
    if value != value:  # NaN
        return "-"
    if value >= 1000:
        return f"{value:,.0f}"
    return f"{value:.{digits}f}"


def render(
    base: dict[str, dict] | None,
    cand: dict[str, dict],
    options: argparse.Namespace,
    cases: list[Case],
) -> tuple[str, bool]:
    lines: list[str] = []
    matched = True

    if base is None:
        lines.append("| case | ops | size (B) | compile (ms) | run (ms) |")
        lines.append("|------|----:|---------:|-------------:|---------:|")
        for case in cases:
            row = cand.get(case.name, {})
            if "error" in row:
                lines.append(f"| {case.name} | - | - | - | - |")
                continue
            run = (
                f"{row['run_s'] * 1000:.2f}"
                if case.run and "run_s" in row
                else "-"
            )
            lines.append(
                f"| {case.name} | {row['ops']} | {row['size']} | "
                f"{row['compile_s'] * 1000:.2f} | {run} |"
            )
    else:
        lines.append(
            "| case | ops base→cand | size base→cand (B) | Δsize | "
            "compile base→cand (ms) | run base→cand (ms) | speedup |"
        )
        lines.append(
            "|------|---------------:|-------------------:|------:|"
            "-----------------------:|----------------------:|--------:|"
        )
        for case in cases:
            b = base.get(case.name, {})
            c = cand.get(case.name, {})
            if "error" in b or "error" in c:
                lines.append(f"| {case.name} | error | error | - | - | - | - |")
                continue
            ops = f"{b['ops']}→{c['ops']}"
            size = f"{b['size']}→{c['size']}"
            dsize = percent(c["size"], b["size"])
            compile_ms = (
                f"{b['compile_s'] * 1000:.2f}→{c['compile_s'] * 1000:.2f}"
            )
            if case.run and "run_s" in b and "run_s" in c:
                run = f"{b['run_s'] * 1000:.2f}→{c['run_s'] * 1000:.2f}"
                if b["run_s"] > 0 and c["run_s"] == c["run_s"]:
                    speedup = f"{b['run_s'] / c['run_s']:.2f}x"
                else:
                    speedup = "-"
                if b.get("stdout_sha256") != c.get("stdout_sha256"):
                    matched = False
                    speedup += " MISMATCH"
            else:
                run = "-"
                speedup = "-"
            lines.append(
                f"| {case.name} | {ops} | {size} | {dsize} | {compile_ms} | "
                f"{run} | {speedup} |"
            )

    # Totals.
    base_size = sum(r.get("size", 0) for r in (base or {}).values())
    cand_size = sum(r.get("size", 0) for r in cand.values())
    if base is not None:
        lines.append(
            f"| **total** | - | {base_size}→{cand_size} | "
            f"{percent(cand_size, base_size)} | - | - | - |"
        )
        speeds = []
        for case in cases:
            b, c = base.get(case.name), cand.get(case.name)
            if (
                case.run
                and b
                and c
                and b.get("run_s", 0) > 0
                and c.get("run_s", 0) > 0
            ):
                speeds.append(b["run_s"] / c["run_s"])
        if speeds:
            geomean = statistics.geometric_mean(speeds)
            lines.append(
                f"\nRun-time geomean (base/cand): **{geomean:.3f}x** "
                f"across {len(speeds)} cases."
            )
    else:
        lines.append(
            f"\nTotal generated size: **{cand_size:,} B** across "
            f"{len([r for r in cand.values() if 'size' in r])} programs."
        )

    if base is not None:
        lines.append(
            f"\nOutput check: {'all compared outputs match' if matched else 'MISMATCH'}"
        )
        baseline_levels = sorted(
            {
                row.get("opt")
                for row in base.values()
                if row.get("opt") not in (None, options.opt)
            }
        )
        if baseline_levels:
            lines.append(
                f"Note: the baseline does not support `{options.opt}`; "
                f"it ran at {', '.join(baseline_levels)}."
            )
    lines.append(f"\nCompiler: `{options.candidate}`  Flags: `{options.opt}`")

    return "\n".join(lines), matched


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", default="./BrainFuck")
    parser.add_argument("--baseline", default=None)
    parser.add_argument("--opt", default="-O1", choices=["-O0", "-O1", "-O2"])
    parser.add_argument("--compile-repeat", type=int, default=5)
    parser.add_argument("--run-repeat", type=int, default=3)
    parser.add_argument("--compile-timeout", type=float, default=120.0)
    parser.add_argument("--json", default=None, help="write raw results here")
    parser.add_argument("--markdown", default=None, help="write the table here")
    parser.add_argument("--only", default=None, help="comma-separated case names")
    parser.add_argument("--quick", action="store_true", help="one repetition each")
    parser.add_argument(
        "--quiet",
        action="store_true",
        help="do not print the markdown table (used by the history recorder)",
    )

    # `--opt -O2` reads to argparse as an option with no value, because `-O2`
    # itself starts with a dash. Join the pair before parsing.
    argv = sys.argv[1:]
    for index in range(len(argv) - 1):
        if argv[index] == "--opt" and argv[index + 1].startswith("-O"):
            argv[index : index + 2] = [f"--opt={argv[index + 1]}"]
            break
    options = parser.parse_args(argv)

    if options.compile_repeat < 1 or options.run_repeat < 1:
        die("repeat counts must be at least 1")
    if options.quick:
        options.compile_repeat = 1
        options.run_repeat = 1

    cases = CASES
    if options.only:
        wanted = {name.strip() for name in options.only.split(",") if name.strip()}
        unknown = wanted - {case.name for case in CASES}
        if unknown:
            die(f"unknown cases: {', '.join(sorted(unknown))}")
        cases = [case for case in CASES if case.name in wanted]

    options.candidate = str(compiler_path(options.candidate))
    candidate = Path(options.candidate)

    baseline = None
    if options.baseline:
        options.baseline = str(compiler_path(options.baseline))
        baseline = Path(options.baseline)

    with tempfile.TemporaryDirectory(prefix="brainfuck-bench-") as temp:
        tempdir = Path(temp)
        cand_dir = tempdir / "cand"
        cand_dir.mkdir()
        cand = measure(candidate, options, cand_dir, cases)

        base = None
        if baseline is not None:
            base_dir = tempdir / "base"
            base_dir.mkdir()
            fallback = "-O1" if options.opt != "-O1" else None
            base = measure(baseline, options, base_dir, cases, fallback_opt=fallback)

    table, matched = render(base, cand, options, cases)
    if not options.quiet:
        print(table)

    payload = {
        "candidate": options.candidate,
        "baseline": options.baseline,
        "opt": options.opt,
        "cases": [
            {"name": case.name, **(cand.get(case.name, {}))} for case in cases
        ],
    }
    if base is not None:
        payload["baseline_cases"] = [
            {"name": case.name, **(base.get(case.name, {}))} for case in cases
        ]

    if options.json:
        Path(options.json).write_text(json.dumps(payload, indent=2) + "\n")
    if options.markdown:
        Path(options.markdown).write_text(table + "\n")

    return 0 if matched else 1


if __name__ == "__main__":
    raise SystemExit(main())
