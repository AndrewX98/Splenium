#!/usr/bin/env python3
"""Versioned benchmark ledger for the Brainfuck compiler.

`git` already identifies *what* was built. This tool records *how it performed*
as one small JSON file per version under `bench/results/`, so the history is
reviewable and mergeable like any other source file. Binaries never enter the
repository: a past version is rebuilt from its commit in a throwaway worktree.

Commands
--------
    record   build a ref (default: the current tree) and save a measurement
    list     show every recorded version
    compare  per-case comparison of two records
    report   Markdown summary of the whole ledger, grouped by machine

Examples
--------
    python3 tools/bench_history.py record --label baseline
    python3 tools/bench_history.py record --ref 6e53c6d --label initial --quick
    python3 tools/bench_history.py list
    python3 tools/bench_history.py compare bench/results/A.json bench/results/B.json
    python3 tools/bench_history.py report --markdown BENCHMARKS.md

The record includes the compiler SHA-256, the Git ref and dirty flag, the
rustc/binutils versions and a `machine_id`. Comparisons warn when the machine
or optimization level differs, because wall-clock numbers are only comparable
within one host.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RESULTS = ROOT / "bench" / "results"
SCHEMA = 1
SANITIZE = re.compile(r"[^A-Za-z0-9._-]+")
# Everything from this marker onward is hand-written prose in a Markdown report;
# regenerating the report keeps it instead of clobbering the explanation.
PROSE_MARKER = "<!-- bench_history:prose -->"


def die(message: str) -> "NoReturn":
    print(f"bench_history: {message}", file=sys.stderr)
    raise SystemExit(2)


def run(
    command: list[str], cwd: Path | None = None, capture: bool = True
) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(
            command,
            cwd=cwd,
            check=True,
            text=True,
            capture_output=capture,
        )
    except FileNotFoundError:
        die(f"command not found: {command[0]}")
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or "").strip()
        die(
            f"`{' '.join(command)}` failed ({error.returncode})"
            + (f":\n{detail}" if detail else "")
        )


def git(*args: str, cwd: Path = ROOT) -> str:
    return run(["git", *args], cwd=cwd).stdout.strip()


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
    info = {
        "system": platform.system(),
        "release": platform.release(),
        "machine": platform.machine(),
        "cpu": cpu_model(),
        "nproc": os.cpu_count(),
        "rustc": first_line(["rustc", "--version"]),
        "cargo": first_line(["cargo", "--version"]),
        "as": first_line(["as", "--version"]),
        "ld": first_line(["ld", "--version"]),
    }
    # The hostname is deliberately not part of the record or the fingerprint:
    # two identical CI containers should compare as the same machine.
    fingerprint = "|".join(
        str(info[key])
        for key in ("system", "release", "machine", "cpu", "nproc", "rustc", "as", "ld")
    )
    info["machine_id"] = hashlib.sha256(fingerprint.encode()).hexdigest()[:16]
    return info


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def resolve_ref(ref: str) -> tuple[str, str]:
    sha = git("rev-parse", "--verify", f"{ref}^{{commit}}")
    try:
        # `--dirty` cannot be combined with a commit-ish; dirtiness is recorded
        # separately from the worktree state.
        describe = git("describe", "--always", sha)
    except SystemExit:
        describe = sha[:12]
    return sha, describe


COMPILER_PATHS = ("src/", "tests/", "Cargo.toml", "Cargo.lock")


def _porcelain_path(line: str) -> str:
    path = line[3:] if len(line) > 3 else ""
    if " -> " in path:
        path = path.split(" -> ", 1)[1]
    return path.strip('"')


def tree_dirty() -> bool:
    """Whether anything that can change the compiler has uncommitted edits."""
    for line in git("status", "--porcelain", "--untracked-files=all").splitlines():
        if _porcelain_path(line).startswith(COMPILER_PATHS):
            return True
    return False


HARNESS_PATHS = ("tools/", "bench/", "docs/optimizations/", "Makefile")


def working_tree_dirty() -> bool:
    """Whether the harness or corpus differs from HEAD (records excluded)."""
    for line in git("status", "--porcelain", "--untracked-files=all").splitlines():
        path = _porcelain_path(line)
        if path.startswith("bench/results/"):
            continue
        if path.startswith(HARNESS_PATHS):
            return True
    return False


def build_current(allow_dirty: bool) -> tuple[Path, str, bool]:
    dirty = tree_dirty()
    if dirty and not allow_dirty:
        die(
            "compiler sources are modified (src/, tests/, Cargo.toml or "
            "Cargo.lock); commit them or pass --allow-dirty (the record will "
            "be marked dirty)"
        )
    run(["cargo", "build", "--release", "--locked"])
    binary = ROOT / "target" / "release" / "BrainFuck"
    if not binary.is_file():
        die(f"build produced no compiler at {binary}")
    return binary, git("rev-parse", "HEAD"), dirty


def build_ref(
    ref: str, allow_dirty: bool, keep: Path | None, scratch: Path
) -> tuple[Path, str, bool]:
    """Build an arbitrary ref in a detached worktree and copy the binary out."""
    sha, _ = resolve_ref(ref)
    if sha == git("rev-parse", "HEAD"):
        # `build_current` refuses dirty tracked files unless --allow-dirty was
        # passed; do not silently benchmark the committed HEAD instead.
        return build_current(allow_dirty)

    build_base = Path(os.environ.get("BF_BUILD_DIR", "/tmp/opencode"))
    if not build_base.is_dir():
        build_base = None
    temp = Path(tempfile.mkdtemp(prefix=f"bf-build-{sha[:8]}-", dir=build_base))
    worktree = temp / "src"
    try:
        git("worktree", "add", "--detach", str(worktree), sha)
        run(["cargo", "build", "--release", "--locked"], cwd=worktree)
        built = worktree / "target" / "release" / "BrainFuck"
        if not built.is_file():
            die(f"build of {sha[:12]} produced no compiler")
        destination = keep or (scratch / "BrainFuck")
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(built, destination)
        return destination, sha, False
    finally:
        try:
            git("worktree", "remove", "--force", str(worktree))
        except SystemExit:
            subprocess.run(
                ["git", "worktree", "prune"],
                cwd=ROOT,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        shutil.rmtree(temp, ignore_errors=True)


def record_filename(sha: str, label: str | None) -> str:
    # Microseconds keep two quick records in the same second from colliding.
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    slug = SANITIZE.sub("-", label).strip("-_") if label else ""
    parts = [stamp, sha[:12]]
    if slug:
        parts.append(slug)
    return "-".join(parts) + ".json"


def totals(payload: dict) -> dict:
    cases = payload.get("cases", [])
    sizes = [case["size"] for case in cases if "size" in case]
    compile_times = [case["compile_s"] for case in cases if "compile_s" in case]
    run_times = [
        case["run_s"]
        for case in cases
        if case.get("run_s", 0) > 0 and case.get("run_s") == case.get("run_s")
    ]
    geomean = None
    if run_times:
        import math

        geomean = math.exp(sum(math.log(t) for t in run_times) / len(run_times))
    return {
        "case_count": len(cases),
        "generated_size_bytes": sum(sizes),
        "compile_ms_median_of_cases": (
            round(sorted(compile_times)[len(compile_times) // 2] * 1000, 3)
            if compile_times
            else None
        ),
        "run_geomean_ms": round(geomean * 1000, 3) if geomean else None,
    }


def command_record(options: argparse.Namespace) -> int:
    build_base = Path(os.environ.get("BF_BUILD_DIR", "/tmp/opencode"))
    if not build_base.is_dir():
        build_base = None
    with tempfile.TemporaryDirectory(prefix="bf-record-", dir=build_base) as scratch_text:
        scratch = Path(scratch_text)
        binary, sha, dirty = build_ref(
            options.ref, options.allow_dirty, options.keep_binary, scratch
        )
        return _record_binary(options, binary, sha, dirty)


def _record_binary(
    options: argparse.Namespace, binary: Path, sha: str, dirty: bool
) -> int:
    machine = machine_info()
    harness_sha, _ = resolve_ref("HEAD")
    harness_dirty = working_tree_dirty()

    RESULTS.mkdir(parents=True, exist_ok=True)
    raw_path = RESULTS / (".raw-" + record_filename(sha, options.label))
    command = [
        sys.executable,
        str(ROOT / "tools" / "bench.py"),
        "--candidate",
        str(binary),
        f"--opt={options.opt}",
        "--json",
        str(raw_path),
        "--compile-repeat",
        str(options.compile_repeat),
        "--run-repeat",
        str(options.run_repeat),
        "--quiet",
    ]
    if options.quick:
        command.append("--quick")
    if options.only:
        command.extend(["--only", options.only])

    print(
        f"bench_history: measuring {sha[:12]}{' (dirty)' if dirty else ''}",
        flush=True,
    )
    result = subprocess.run(command, text=True)
    if result.returncode != 0:
        raw_path.unlink(missing_ok=True)
        die("benchmark run failed (see the table above)")

    payload = json.loads(raw_path.read_text())
    raw_path.unlink(missing_ok=True)
    # The compiler is identified by commit + SHA-256; a transient build path
    # would be misleading (and would leak the temporary directory).
    payload.pop("candidate", None)
    payload.pop("baseline", None)

    record = {
        "schema": SCHEMA,
        "recorded_at": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
        "label": options.label,
        "notes": options.notes,
        "git": {
            "ref": options.ref,
            "sha": sha,
            "describe": resolve_ref(sha)[1],
            "dirty": dirty,
        },
        "harness": {"sha": harness_sha, "dirty": harness_dirty},
        "machine": machine,
        "machine_id": machine["machine_id"],
        "compiler": {
            "built_from": sha,
            "dirty": dirty,
            "size": binary.stat().st_size,
            "sha256": sha256_file(binary),
        },
        **payload,
    }
    record["totals"] = totals(payload)

    destination = RESULTS / record_filename(sha, options.label)
    if destination.exists():
        die(f"record already exists: {destination}")
    destination.write_text(json.dumps(record, indent=2) + "\n")
    print(f"bench_history: wrote {destination.relative_to(ROOT)}")
    _print_totals(record)
    return 0


def _print_totals(record: dict) -> None:
    totals_ = record["totals"]
    print(
        "  generated size: {} B | compiler: {} B | run geomean: {} ms".format(
            f"{totals_['generated_size_bytes']:,}",
            f"{record['compiler']['size']:,}",
            totals_["run_geomean_ms"] if totals_["run_geomean_ms"] is not None else "-",
        )
    )


def load_records(directory: Path) -> list[dict]:
    records = []
    if not directory.is_dir():
        return records
    for path in sorted(directory.glob("*.json")):
        if path.name.startswith(".raw-"):
            continue
        try:
            records.append(json.loads(path.read_text()))
        except json.JSONDecodeError as error:
            die(f"invalid record {path}: {error}")
    records.sort(key=lambda record: record.get("recorded_at", ""))
    return records


def command_list(options: argparse.Namespace) -> int:
    records = load_records(Path(options.results))
    if not records:
        print(f"no records in {options.results}")
        return 0
    print("| recorded | label | commit | dirty | opt | compiler B | cases | generated B | run geomean ms |")
    print("|----------|-------|--------|-------|-----|-----------:|------:|------------:|---------------:|")
    for record in records:
        totals_ = record.get("totals", {})
        print(
            "| {date} | {label} | {sha} | {dirty} | {opt} | {compiler} | {cases} | {generated} | {run} |".format(
                date=record.get("recorded_at", "?")[:19].replace("T", " "),
                label=record.get("label") or "-",
                sha=record.get("git", {}).get("sha", "?")[:12],
                dirty="yes" if record.get("git", {}).get("dirty") else "no",
                opt=record.get("opt", "?"),
                compiler=f"{record.get('compiler', {}).get('size', 0):,}",
                cases=totals_.get("case_count", "?"),
                generated=f"{totals_.get('generated_size_bytes', 0):,}",
                run=totals_.get("run_geomean_ms", "-"),
            )
        )
    return 0


def _case_map(record: dict) -> dict[str, dict]:
    return {case["name"]: case for case in record.get("cases", [])}


def _percent(new: float, old: float) -> str:
    if old in (0, None) or old != old:
        return "-"
    return f"{(new - old) / old * 100:+.1f}%"


def command_compare(options: argparse.Namespace) -> int:
    first = json.loads(Path(options.first).read_text())
    second = json.loads(Path(options.second).read_text())

    warnings = []
    if first.get("machine_id") != second.get("machine_id"):
        warnings.append("different machines: wall-clock times are not comparable")
    if first.get("opt") != second.get("opt"):
        warnings.append(
            f"different optimization levels: {first.get('opt')} vs {second.get('opt')}"
        )

    a_cases, b_cases = _case_map(first), _case_map(second)
    names = list(a_cases)
    names += [name for name in b_cases if name not in a_cases]
    common = set(a_cases) & set(b_cases)
    if set(a_cases) != set(b_cases):
        warnings.append("records cover different case sets; totals use the common cases")

    print(f"A: {first.get('label') or '-'} {first.get('git', {}).get('sha', '?')[:12]}")
    print(f"B: {second.get('label') or '-'} {second.get('git', {}).get('sha', '?')[:12]}")
    if warnings:
        print("\n".join(f"WARNING: {warning}" for warning in warnings))
    print()
    print("| case | size A→B (B) | Δsize | ops A→B | run A→B (ms) | B/A | check |")
    print("|------|-------------:|------:|--------:|-------------:|----:|-------|")

    matched = True
    for name in names:
        a, b = a_cases.get(name), b_cases.get(name)
        if not a or not b:
            print(f"| {name} | - | - | - | - | - | missing |")
            continue
        size = f"{a.get('size', 0)}→{b.get('size', 0)}"
        delta = _percent(b.get("size", 0), a.get("size", 0))
        ops = f"{a.get('ops', '?')}→{b.get('ops', '?')}"
        if "run_s" in a and "run_s" in b:
            run = f"{a['run_s'] * 1000:.2f}→{b['run_s'] * 1000:.2f}"
            ratio = f"{b['run_s'] / a['run_s']:.2f}x" if a["run_s"] > 0 else "-"
        else:
            run, ratio = "-", "-"
        check = "-"
        if a.get("stdout_sha256") and b.get("stdout_sha256"):
            if a["stdout_sha256"] != b["stdout_sha256"]:
                check = "MISMATCH"
                matched = False
            else:
                check = "ok"
        print(f"| {name} | {size} | {delta} | {ops} | {run} | {ratio} | {check} |")

    total_a = sum(a_cases[name].get("size", 0) for name in common)
    total_b = sum(b_cases[name].get("size", 0) for name in common)
    print(
        f"\nTotal generated size over {len(common)} common case(s): "
        f"{total_a:,} → {total_b:,} B ({_percent(total_b, total_a)})"
    )
    direction = "B/A (lower is faster for B)" if not warnings else "B/A"
    print(f"Run ratio column: {direction}.")
    return 0 if matched else 1


def command_report(options: argparse.Namespace) -> int:
    records = load_records(Path(options.results))
    if not records:
        print(f"no records in {options.results}")
        return 0

    lines = ["# Benchmark history", ""]
    lines.append(
        "Generated by `tools/bench_history.py report`. Times are wall-clock and "
        "are only comparable within one `machine_id`."
    )
    lines.append("")

    groups: dict[str, list[dict]] = {}
    for record in records:
        groups.setdefault(record.get("machine_id", "unknown"), []).append(record)

    for machine_id, group in groups.items():
        sample = group[0].get("machine", {})
        lines.append(f"## Machine `{machine_id}`")
        lines.append("")
        lines.append(
            f"{sample.get('cpu', 'unknown')} · {sample.get('system', '')} "
            f"{sample.get('release', '')} · {sample.get('nproc', '?')} cores · "
            f"{sample.get('rustc', '')}"
        )
        lines.append("")
        lines.append(
            "| recorded | label | commit | dirty | compiler B | cases | generated B | run geomean ms |"
        )
        lines.append(
            "|----------|-------|--------|-------|-----------:|------:|------------:|---------------:|"
        )
        for record in group:
            totals_ = record.get("totals", {})
            lines.append(
                "| {date} | {label} | {sha} | {dirty} | {compiler} | {cases} | {generated} | {run} |".format(
                    date=record.get("recorded_at", "?")[:19].replace("T", " "),
                    label=record.get("label") or "-",
                    sha=record.get("git", {}).get("sha", "?")[:12],
                    dirty="yes" if record.get("git", {}).get("dirty") else "no",
                    compiler=f"{record.get('compiler', {}).get('size', 0):,}",
                    cases=totals_.get("case_count", "?"),
                    generated=f"{totals_.get('generated_size_bytes', 0):,}",
                    run=totals_.get("run_geomean_ms", "-"),
                )
            )
        lines.append("")

    text = "\n".join(lines)
    if options.markdown:
        destination = Path(options.markdown)
        prose = ""
        if destination.is_file():
            previous = destination.read_text()
            marker = previous.find(PROSE_MARKER)
            if marker != -1:
                prose = previous[marker:].lstrip("\n")
        body = text + "\n"
        if prose:
            body += "\n" + prose
        destination.write_text(body.rstrip("\n") + "\n")
        print(f"wrote {options.markdown} ({len(records)} records)")
    else:
        print(text)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = parser.add_subparsers(dest="command", required=True)

    record = sub.add_parser("record", help="build a ref and save a benchmark record")
    record.add_argument("--ref", default="HEAD")
    record.add_argument("--label", default=None)
    record.add_argument("--notes", default=None)
    record.add_argument("--opt", default="-O1", choices=["-O0", "-O1"])
    record.add_argument("--allow-dirty", action="store_true")
    record.add_argument(
        "--keep-binary",
        type=Path,
        default=None,
        help="copy the built compiler here (outside the repository is recommended)",
    )
    record.add_argument("--compile-repeat", type=int, default=5)
    record.add_argument("--run-repeat", type=int, default=3)
    record.add_argument("--only", default=None)
    record.add_argument("--quick", action="store_true")
    record.set_defaults(func=command_record)

    listing = sub.add_parser("list", help="show recorded versions")
    listing.add_argument("--results", default=str(RESULTS))
    listing.set_defaults(func=command_list)

    compare = sub.add_parser("compare", help="compare two records")
    compare.add_argument("first")
    compare.add_argument("second")
    compare.set_defaults(func=command_compare)

    report = sub.add_parser("report", help="Markdown summary of all records")
    report.add_argument("--results", default=str(RESULTS))
    report.add_argument("--markdown", default=None)
    report.set_defaults(func=command_report)

    options = parser.parse_args()
    return options.func(options)


if __name__ == "__main__":
    raise SystemExit(main())
