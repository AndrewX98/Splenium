#!/usr/bin/env python3
"""Benchmark all available Brainfuck compilers/interpreters on random programs.

Programs come from the same generator as `tools/fuzz.py`.  By default this
compares this compiler at `-O1`/`-O2` with the pinned reference engines used by
`bench/refs/standouts.py`: Tritium, awib+C, bf-llvm and esotope+C.  A baseline
compiler can also be added with `--baseline PATH`.

Unlike the fixed corpus, there is no `.out` sidecar oracle.  The harness uses
Tritium's output (or this compiler's `-O1` output if Tritium is unavailable) as
the reference and excludes mismatch/timeout/error rows from best-cell selection,
matching the methodology of the fixed benchmark as closely as practical.  Input
is excluded by default because reference compilers disagree on what `,` returns
at EOF; pass `--allow-input` only for engines that share this compiler's EOF=0
semantics.

Random programs are not a complete workload: many are short and startup
dominated, and non-terminating samples are skipped.  Use a fixed `--seed` for
repeatable comparisons.
"""

from __future__ import annotations

import argparse
import math
import os
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(ROOT / "bench" / "refs"))

import fuzz  # noqa: E402
import elfsize  # noqa: E402


# ---------------------------------------------------------------------------
# engine discovery and compilation


@dataclass
class Engine:
    key: str
    label: str
    kind: str  # ours | baseline | tritium | awib | bfllvm | esotope
    path: Path
    opt: str = "-O1"
    compile_capable: bool = True
    run_command: list[str] = field(default_factory=list)


def compiler_path(text: str) -> Path:
    path = Path(text).expanduser()
    if not path.is_absolute():
        path = (Path.cwd() / path).resolve()
    if not path.is_file():
        raise SystemExit(f"compiler not found: {path}")
    return path


def _first_file(candidates: list[Path]) -> Path | None:
    for path in candidates:
        if path.is_file():
            return path
    return None


def discover_references(work: Path) -> dict[str, Path]:
    return {
        "awib": _first_file([work / "build" / "awib", work / "src" / "awib" / "awib"]),
        "tritium": _first_file([work / "build" / "bfi", work / "src" / "tritium" / "bfi.out"]),
        "bf-llvm": _first_file([work / "build" / "bf-llvm" / "bf"]),
        "esotope": _first_file(
            [
                work / "build" / "esotope-bfc",
                work / "src" / "esotope" / "target" / "release" / "esotope-bfc",
            ]
        ),
    }


def make_engines(args: argparse.Namespace) -> list[Engine]:
    ours = compiler_path(args.compiler)
    refs = discover_references(Path(args.work).expanduser().resolve())
    specs: dict[str, Engine] = {
        "ours-o1": Engine("ours-o1", "ours -O1", "ours", ours, args.opt),
        "ours-o2": Engine("ours-o2", "ours -O2", "ours", ours, "-O2"),
    }
    if args.baseline:
        baseline = compiler_path(args.baseline)
        specs["baseline"] = Engine("baseline", "baseline -O1", "baseline", baseline, args.opt)
    if refs["tritium"] is not None:
        specs["tritium"] = Engine(
            "tritium", "Tritium", "tritium", refs["tritium"], compile_capable=False
        )
    if refs["awib"] is not None:
        specs["awib"] = Engine("awib", "awib + cc", "awib", refs["awib"])
    if refs["bf-llvm"] is not None:
        specs["bf-llvm"] = Engine("bf-llvm", "bf-llvm", "bfllvm", refs["bf-llvm"])
    if refs["esotope"] is not None:
        specs["esotope"] = Engine("esotope", "esotope + cc", "esotope", refs["esotope"])

    if args.engines:
        wanted = [item.strip() for item in args.engines.split(",") if item.strip()]
        selected = []
        for key in wanted:
            if key not in specs:
                raise SystemExit(
                    f"engine not available: {key} (available: {', '.join(specs)})"
                )
            selected.append(specs[key])
        return selected

    order = ["ours-o1", "ours-o2", "baseline", "tritium", "awib", "bf-llvm", "esotope"]
    return [specs[key] for key in order if key in specs]


class CompileFailure(Exception):
    pass


def _run_compile(command: list[str], timeout: float, stdin: bytes | None = None) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(
            command,
            input=stdin,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as error:
        raise CompileFailure("compile timeout") from error
    except OSError as error:
        raise CompileFailure(f"compile spawn: {error}") from error


def compile_engine(
    engine: Engine, source_path: Path, case_dir: Path, timeout: float
) -> dict:
    """Compile/interpreter-prep *source_path*.  Returns timing, sizes, command."""
    if engine.kind == "tritium":
        return {
            "command": [str(engine.path), "-b", "-z", str(source_path)],
            "compile_ms": None,
            "size": None,
            "code": None,
        }

    start = time.perf_counter()
    if engine.kind in ("ours", "baseline"):
        exe = case_dir / engine.key.replace(" ", "_")
        result = _run_compile(
            [str(engine.path), f"@{source_path}", str(exe), engine.opt], timeout
        )
        if result.returncode != 0 or not exe.is_file():
            detail = result.stderr.decode("utf-8", "replace").strip()
            raise CompileFailure(detail or f"compiler exit {result.returncode}")
    elif engine.kind == "awib":
        c_file = case_dir / "awib.c"
        exe = case_dir / "awib"
        source_text = source_path.read_bytes()
        generated = _run_compile(
            [str(engine.path)], timeout, stdin=b"@lang_c\n" + source_text
        )
        if generated.returncode != 0 or not generated.stdout:
            raise CompileFailure("awib generation failed")
        c_file.write_bytes(generated.stdout)
        result = _run_compile(["clang", "-O3", "-w", str(c_file), "-o", str(exe)], timeout)
        if result.returncode != 0:
            detail = result.stderr.decode("utf-8", "replace").strip().splitlines()
            raise CompileFailure(detail[-1] if detail else "cc error")
    elif engine.kind == "bfllvm":
        ll_file = case_dir / "program.ll"
        exe = case_dir / "bfllvm"
        generated = _run_compile(
            [str(engine.path), str(source_path), "-o", str(ll_file)], timeout
        )
        if generated.returncode != 0:
            detail = generated.stderr.decode("utf-8", "replace").strip()
            raise CompileFailure(detail or "bf-llvm generation failed")
        result = _run_compile(["clang", "-O3", "-w", str(ll_file), "-o", str(exe)], timeout)
        if result.returncode != 0:
            detail = result.stderr.decode("utf-8", "replace").strip().splitlines()
            raise CompileFailure(detail[-1] if detail else "cc error")
    elif engine.kind == "esotope":
        c_file = case_dir / "esotope.c"
        exe = case_dir / "esotope"
        generated = _run_compile([str(engine.path), str(source_path)], timeout)
        if generated.returncode != 0 or not generated.stdout:
            raise CompileFailure("esotope generation failed")
        c_file.write_bytes(generated.stdout)
        result = _run_compile(["clang", "-O3", "-w", str(c_file), "-o", str(exe)], timeout)
        if result.returncode != 0:
            detail = result.stderr.decode("utf-8", "replace").strip().splitlines()
            raise CompileFailure(detail[-1] if detail else "cc error")
    else:
        raise AssertionError(engine.kind)

    compiled_ms = (time.perf_counter() - start) * 1000.0
    report = elfsize.size_report(exe)
    return {
        "command": [str(exe)],
        "compile_ms": compiled_ms,
        "size": report["file"],
        "code": report["code"] if report["code"] is not None else report["file"],
    }


class RunFailure(Exception):
    pass


def run_engine(command: list[str], stdin: bytes, repeat: int, timeout: float) -> dict:
    times: list[float] = []
    first: bytes | None = None
    exit_code = 0
    for index in range(max(1, repeat)):
        start = time.perf_counter()
        try:
            result = subprocess.run(
                command,
                input=stdin,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=timeout,
            )
        except subprocess.TimeoutExpired as error:
            raise RunFailure("timeout") from error
        except OSError as error:
            raise RunFailure(f"run spawn: {error}") from error
        times.append((time.perf_counter() - start) * 1000.0)
        if first is None:
            first = result.stdout
            exit_code = result.returncode
        elif result.stdout != first or result.returncode != exit_code:
            raise RunFailure("nondeterministic output")
    if exit_code != 0:
        raise RunFailure(f"exit {exit_code}")
    return {"ms": statistics.median(times), "stdout": first or b""}


# ---------------------------------------------------------------------------
# reporting


def geomean(values: list[float]) -> float | None:
    if not values:
        return None
    return math.exp(sum(math.log(value) for value in values) / len(values))


def fmt_ratio(value: float | None) -> str:
    return "-" if value is None else f"{value:.3f}x"


def summarize(
    engines: list[Engine],
    rows: list[dict],
    seed: int,
    attempts: int,
    skipped_timeout: int,
    skipped_compile: int,
) -> None:
    valid_speed: list[dict[str, float]] = []
    valid_compile: list[dict[str, float]] = []
    valid_size: list[dict[str, float]] = []
    valid_code: list[dict[str, float]] = []
    for row in rows:
        speed_values = {
            key: result["ms"]
            for key, result in row["results"].items()
            if result.get("status") == "ok"
        }
        if speed_values:
            best = min(speed_values.values())
            valid_speed.append(
                {key: (value / best if best else 1.0) for key, value in speed_values.items()}
            )
        for metric, bucket in (("compile_ms", valid_compile), ("size", valid_size), ("code", valid_code)):
            values = {}
            for key, result in row["results"].items():
                if result.get("status") not in ("ok",) or not result.get(metric):
                    continue
                values[key] = result[metric]
            if values:
                best = min(values.values())
                bucket.append(
                    {key: (value / best if best else 1.0) for key, value in values.items()}
                )

    print(
        f"random bench: seed {seed}, {len(rows)} benchmarked, "
        f"{attempts} generated, {skipped_timeout} non-terminating/timeout, "
        f"{skipped_compile} compile failures"
    )
    print(
        f"{'engine':<13} {'ok':>3} {'mism':>4} {'tout':>4} {'cerr':>4} {'rerr':>4} "
        f"{'speed':>8} {'wins':>4} {'size':>8} {'code':>8} {'compile':>8}"
    )
    for engine in engines:
        results = [row["results"].get(engine.key) for row in rows]
        ok = sum(1 for r in results if r and r.get("status") == "ok")
        mismatch = sum(1 for r in results if r and r.get("status") == "mismatch")
        timeout = sum(1 for r in results if r and r.get("status") == "timeout")
        compile_err = sum(1 for r in results if r and r.get("status") == "compile-error")
        run_err = sum(1 for r in results if r and r.get("status") == "run-error")

        speed_ratios = [bucket[engine.key] for bucket in valid_speed if engine.key in bucket]
        wins = sum(1 for ratio in speed_ratios if ratio <= 1.02)
        size_ratios = [bucket[engine.key] for bucket in valid_size if engine.key in bucket]
        code_ratios = [bucket[engine.key] for bucket in valid_code if engine.key in bucket]
        compile_ratios = [
            bucket[engine.key] for bucket in valid_compile if engine.key in bucket
        ]
        print(
            f"{engine.label:<13} {ok:3d} {mismatch:4d} {timeout:4d} {compile_err:4d} {run_err:4d} "
            f"{fmt_ratio(geomean(speed_ratios)):>8} {wins:4d} "
            f"{fmt_ratio(geomean(size_ratios)):>8} "
            f"{fmt_ratio(geomean(code_ratios)):>8} "
            f"{fmt_ratio(geomean(compile_ratios)):>8}"
        )


def row_best(row: dict) -> tuple[float | None, list[str]]:
    """Return (fastest_ms, engine_keys within 2% of it) for one case."""
    times = {
        key: result["ms"]
        for key, result in row["results"].items()
        if result.get("status") == "ok"
    }
    if not times:
        return None, []
    best = min(times.values())
    winners = [key for key, value in times.items() if value <= best * 1.02]
    return best, winners


def print_verbose(engines: list[Engine], rows: list[dict]) -> None:
    labels = {engine.key: engine.label for engine in engines}
    for index, row in enumerate(rows, 1):
        best, winners = row_best(row)
        winner_text = ", ".join(labels[key] for key in winners if key in labels) or "-"
        cells = []
        for engine in engines:
            result = row["results"].get(engine.key)
            if result is None:
                cells.append(f"{engine.label}=skipped")
            elif result["status"] == "ok":
                cells.append(f"{engine.label}={result['ms']:.3f}ms")
            else:
                cells.append(f"{engine.label}={result['status']}")
        best_text = "-" if best is None else f"{best:.3f}ms"
        print(
            f"case {index:3d} len {row['length']:4d} best={winner_text} ({best_text}): "
            + "  ".join(cells)
        )


def print_non_wins(
    engines: list[Engine], rows: list[dict], show_programs: bool
) -> None:
    labels = {engine.key: engine.label for engine in engines}
    ours_keys = [engine.key for engine in engines if engine.kind == "ours"]
    if not ours_keys:
        return
    losses: list[tuple[int, dict, float, float, str]] = []
    for index, row in enumerate(rows, 1):
        best, winners = row_best(row)
        if best is None:
            continue
        ours_times = [
            row["results"][key]["ms"]
            for key in ours_keys
            if key in row["results"] and row["results"][key].get("status") == "ok"
        ]
        if not ours_times:
            continue
        ours_best = min(ours_times)
        if ours_best > best * 1.02:
            best_label = ", ".join(labels[key] for key in winners if key in labels)
            losses.append((index, row, best, ours_best, best_label))

    total = sum(1 for row in rows if row_best(row)[0] is not None)
    print(
        f"individual cases: ours within 2% of per-case best on "
        f"{total - len(losses)}/{total}; slower by >2% on {len(losses)}"
    )
    for index, row, best, ours_best, best_label in losses:
        parts = []
        for engine in engines:
            result = row["results"].get(engine.key)
            if result is None:
                continue
            if result.get("status") == "ok":
                parts.append(f"{engine.label}={result['ms']:.3f}ms")
            else:
                parts.append(f"{engine.label}={result['status']}")
        print(
            f"  case {index:3d} attempt {row['attempt']:4d}: best {best_label} "
            f"{best:.3f}ms vs ours {ours_best:.3f}ms ({ours_best / best:.2f}x) | "
            + " ".join(parts)
        )
        if show_programs:
            print(f"    program: {row['program']!r}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", default="./BrainFuck")
    parser.add_argument("--baseline", help="optional baseline compiler, measured as -O1")
    parser.add_argument("--opt", default="-O1", help="optimization flag for ours -O1 and baseline")
    parser.add_argument(
        "--work",
        default=str(ROOT / "bench" / "refs" / ".work"),
        help="reference checkout/build directory (default: bench/refs/.work)",
    )
    parser.add_argument(
        "--engines",
        help="comma-separated subset: ours-o1,ours-o2,baseline,tritium,awib,bf-llvm,esotope",
    )
    parser.add_argument("--cases", type=int, default=20)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--max-length", type=int, default=120)
    parser.add_argument("--max-stdin", type=int, default=8)
    parser.add_argument("--max-attempts", type=int, default=0)
    parser.add_argument("--compile-repeat", type=int, default=1)
    parser.add_argument("--compile-timeout", type=float, default=5.0)
    parser.add_argument("--run-repeat", type=int, default=3)
    parser.add_argument("--run-timeout", type=float, default=0.5)
    parser.add_argument(
        "--allow-input",
        action="store_true",
        help="allow ',' in generated programs (reference EOF semantics differ)",
    )
    parser.add_argument("--verbose", action="store_true")
    parser.add_argument(
        "--list-non-wins",
        action="store_true",
        help="list cases where ours is more than 2%% slower than the per-case best",
    )
    parser.add_argument(
        "--show-programs",
        action="store_true",
        help="with --list-non-wins, print the losing program source",
    )
    parser.add_argument("--save-dir", help="keep generated sources and binaries here")
    args = parser.parse_args()

    engines = make_engines(args)
    if not engines:
        raise SystemExit("no engines selected/available")
    missing_refs = []
    if not args.engines:
        refs = discover_references(Path(args.work).expanduser().resolve())
        missing_refs = [name for name, path in refs.items() if path is None]
    if missing_refs:
        print(
            "random bench: missing references (build with `make refs`): "
            + ", ".join(missing_refs),
            file=sys.stderr,
        )
    for engine in engines:
        if engine.kind == "baseline" and engine.key == "baseline":
            pass

    rng = random.Random(args.seed)
    max_attempts = args.max_attempts or args.cases * 50
    rows: list[dict] = []
    attempts_total = 0
    skipped_timeout = 0
    skipped_compile = 0
    rejection_counts = {"input": 0, "skipped-timeout": 0, "skipped-compile": 0}

    tmp = None
    if args.save_dir:
        workdir = Path(args.save_dir)
        workdir.mkdir(parents=True, exist_ok=True)
    else:
        tmp = tempfile.TemporaryDirectory()
        workdir = Path(tmp.name)

    try:
        while len(rows) < args.cases and attempts_total < max_attempts:
            attempts_total += 1
            program = fuzz.random_program(rng, max_length=args.max_length)
            if not args.allow_input and "," in program:
                rejection_counts["input"] += 1
                continue
            stdin = bytes(rng.randrange(1, 256) for _ in range(rng.randint(0, args.max_stdin)))
            case_dir = workdir / f"case_{attempts_total:04d}"
            case_dir.mkdir(parents=True, exist_ok=True)
            source_path = case_dir / "program.bf"
            source_path.write_text(program)

            # Compile and run our -O1 first: it both filters non-terminating
            # random programs cheaply and provides the fallback oracle.
            row_results: dict[str, dict] = {}
            ours = next((e for e in engines if e.key == "ours-o1"), engines[0])
            try:
                compiled = compile_engine(ours, source_path, case_dir, args.compile_timeout)
            except CompileFailure as error:
                skipped_compile += 1
                rejection_counts["skipped-compile"] += 1
                if not args.save_dir:
                    shutil.rmtree(case_dir, ignore_errors=True)
                continue
            try:
                run = run_engine(compiled["command"], stdin, args.run_repeat, args.run_timeout)
            except RunFailure:
                skipped_timeout += 1
                rejection_counts["skipped-timeout"] += 1
                if not args.save_dir:
                    shutil.rmtree(case_dir, ignore_errors=True)
                continue

            # All engines including the probe one.
            oracle_stdout: bytes | None = None
            for engine in engines:
                if engine.key == ours.key:
                    compiled_row = compiled
                    run_row = run
                else:
                    try:
                        compiled_row = compile_engine(
                            engine, source_path, case_dir, args.compile_timeout
                        )
                    except CompileFailure as error:
                        row_results[engine.key] = {
                            "status": "compile-error",
                            "detail": str(error),
                        }
                        continue
                    try:
                        run_row = run_engine(
                            compiled_row["command"], stdin, args.run_repeat, args.run_timeout
                        )
                    except RunFailure as error:
                        status = "timeout" if str(error) == "timeout" else "run-error"
                        row_results[engine.key] = {
                            "status": status,
                            "detail": str(error),
                            "compile_ms": compiled_row.get("compile_ms"),
                            "size": compiled_row.get("size"),
                            "code": compiled_row.get("code"),
                        }
                        continue

                entry = {
                    "status": "ok",
                    "ms": run_row["ms"],
                    "stdout": run_row["stdout"],
                    "compile_ms": compiled_row.get("compile_ms"),
                    "size": compiled_row.get("size"),
                    "code": compiled_row.get("code"),
                }
                row_results[engine.key] = entry
                if oracle_stdout is None and engine.kind == "tritium":
                    oracle_stdout = run_row["stdout"]

            if oracle_stdout is None:
                ours_entry = row_results.get(ours.key)
                if ours_entry and ours_entry.get("status") == "ok":
                    oracle_stdout = ours_entry["stdout"]
                else:
                    first_ok = next(
                        (entry for entry in row_results.values() if entry.get("status") == "ok"),
                        None,
                    )
                    if first_ok is not None:
                        oracle_stdout = first_ok["stdout"]

            # Verify our own run against Tritium when available; if our probe
            # failed to compile/run we already skipped this program.
            ours_ok = row_results.get(ours.key)
            if (
                oracle_stdout is not None
                and ours_ok is not None
                and ours_ok.get("status") == "ok"
                and ours_ok["stdout"] != oracle_stdout
            ):
                # Mismatch on our own output means this sampled program is
                # semantically incompatible or a real bug.  Keep the row so it
                # is visible in the summary rather than hiding it.
                pass

            for entry in row_results.values():
                if entry.get("status") != "ok":
                    continue
                if oracle_stdout is not None and entry["stdout"] != oracle_stdout:
                    entry["status"] = "mismatch"

            rows.append(
                {
                    "attempt": attempts_total,
                    "length": len(program),
                    "program": program,
                    "stdin": stdin,
                    "results": row_results,
                }
            )

    finally:
        if tmp is not None:
            tmp.cleanup()

    if args.verbose:
        print_verbose(engines, rows)
    summarize(engines, rows, args.seed, attempts_total, skipped_timeout, skipped_compile)
    if args.list_non_wins or args.verbose:
        print_non_wins(engines, rows, args.show_programs)
    return 0


if __name__ == "__main__":
    sys.exit(main())
