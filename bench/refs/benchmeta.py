#!/usr/bin/env python3
"""Capture the host/toolchain environment for benchmark reproducibility.

A cached benchmark number is only meaningful alongside the machine and
toolchain that produced it.  This module records the stable parts of the
environment (CPU model, core count, kernel, clang version, CPU frequency
governor) and fingerprints that reproducibility-relevant subset so results can
be attributed to a machine and a noisy run can be spotted.

Load average changes run to run and is reported by :func:`environment` for
diagnostics, but deliberately excluded from :func:`environment_key`.

Pure stdlib; every file and subprocess access is failure-tolerant.
"""

from __future__ import annotations

import hashlib
import json
import os
import platform
import subprocess

# Keys that describe the toolchain/platform rather than the current moment.
# load1 (timing noise) and python (interpreter, not generated code) are absent.
_KEY_KEYS = ("machine", "system", "cores", "cpu", "kernel", "clang", "governor")

_REQUIRED_KEYS = (
    "machine",
    "system",
    "cores",
    "cpu",
    "kernel",
    "python",
    "clang",
    "governor",
    "load1",
)


def _read_text(path: str) -> str | None:
    """Return the stripped contents of *path*, or None on any failure."""
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as fh:
            return fh.read().strip()
    except (OSError, ValueError):
        return None


def _cpu_model() -> str:
    """First ``model name`` value from /proc/cpuinfo, or "unknown"."""
    try:
        with open("/proc/cpuinfo", "r", encoding="utf-8", errors="replace") as fh:
            for line in fh:
                if line.lower().startswith("model name"):
                    _, _, value = line.partition(":")
                    value = value.strip()
                    if value:
                        return value
    except (OSError, ValueError):
        pass
    return "unknown"


def _clang_version() -> str:
    """First line of ``clang --version``, or "missing"; never raises."""
    try:
        proc = subprocess.run(
            ["clang", "--version"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=2,
            check=False,
            text=True,
            errors="replace",
        )
    except (OSError, subprocess.SubprocessError, ValueError):
        return "missing"
    if proc.returncode != 0 or not proc.stdout:
        return "missing"
    first = proc.stdout.splitlines()[0].strip() if proc.stdout.splitlines() else ""
    return first or "missing"


def _governor() -> str:
    """CPU0 scaling governor, or "unknown"."""
    value = _read_text("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
    return value or "unknown"


def _load1() -> float | None:
    """First field of /proc/loadavg as a float, or None."""
    value = _read_text("/proc/loadavg")
    if not value:
        return None
    try:
        return float(value.split()[0])
    except (IndexError, ValueError):
        return None


def environment() -> dict:
    """Return a dict describing the host and toolchain. Never raises."""
    try:
        cores = os.cpu_count()
    except (OSError, ValueError):
        cores = None
    env = {
        "machine": platform.machine() or "unknown",
        "system": platform.system() or "unknown",
        "cores": cores,
        "cpu": _cpu_model(),
        "kernel": platform.release() or "unknown",
        "python": platform.python_version() or "unknown",
        "clang": _clang_version(),
        "governor": _governor(),
        "load1": _load1(),
    }
    return env


def environment_key() -> str:
    """Stable SHA-256 hex digest of the reproducibility-relevant subset."""
    env = environment()
    subset = {key: env.get(key) for key in _KEY_KEYS}
    canonical = json.dumps(subset, sort_keys=True, separators=(",", ":"), default=str)
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def _one_line(value: object) -> str:
    """Collapse whitespace so describe() stays on a single line."""
    return " ".join(str(value).split())


def _clang_display(value: object) -> str:
    """Shorten the ``clang --version`` first line for human display."""
    text = _one_line(value)
    if text.startswith("clang version "):
        text = text[len("clang version "):]
    return text


def describe() -> str:
    """One human-readable line summarising the environment. Never raises."""
    env = environment()
    load = env.get("load1")
    load_text = "n/a" if load is None else f"{load:.2f}"
    parts = [
        f"host: {_one_line(env['cpu'])}",
        f"{env['cores']} cores",
        f"{_one_line(env['system'])} {_one_line(env['kernel'])}",
        f"clang {_clang_display(env['clang'])}",
        f"governor {_one_line(env['governor'])}",
        f"load {load_text}",
    ]
    return " | ".join(parts)


def _self_test() -> None:
    env = environment()
    missing = [key for key in _REQUIRED_KEYS if key not in env]
    assert not missing, f"missing keys: {missing}"
    key = environment_key()
    assert len(key) == 64 and all(c in "0123456789abcdef" for c in key), key
    description = describe()
    assert description, "describe() returned empty"
    assert "\n" not in description and "\r" not in description, "describe() is multiline"
    print("benchmeta: ok")
    print(description)


if __name__ == "__main__":
    _self_test()
