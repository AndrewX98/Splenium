"""Pure-stdlib statistical and formatting helpers for the benchmark harness."""

from __future__ import annotations

import math


def percentile(values: list[float], fraction: float) -> float:
    """Return the linearly interpolated percentile of ``values`` at ``fraction``."""
    if not values:
        raise ValueError("percentile() requires at least one value")
    fraction = min(1.0, max(0.0, fraction))
    ordered = sorted(values)
    index = (len(ordered) - 1) * fraction
    lower = math.floor(index)
    upper = math.ceil(index)
    if lower == upper:
        return ordered[lower]
    weight = index - lower
    return ordered[lower] * (1.0 - weight) + ordered[upper] * weight


def summarize(times_seconds: list[float]) -> dict:
    """Summarize wall-clock samples (seconds) into a millisecond report dict."""
    if not times_seconds:
        raise ValueError("summarize() requires at least one value")
    times_ms = [value * 1000.0 for value in times_seconds]
    total = sum(times_ms)
    return {
        "median_ms": percentile(times_ms, 0.5),
        "mean_ms": total / len(times_ms),
        "p10_ms": percentile(times_ms, 0.1),
        "p90_ms": percentile(times_ms, 0.9),
        "min_ms": min(times_ms),
        "max_ms": max(times_ms),
        "samples": len(times_ms),
        "times_ms": times_ms,
    }


def geomean(values: list[float]) -> float:
    """Return the geometric mean of strictly positive ``values``."""
    if not values:
        raise ValueError("geomean() requires at least one value")
    if any(value <= 0 for value in values):
        raise ValueError("geomean() requires strictly positive values")
    return math.exp(sum(math.log(value) for value in values) / len(values))


def is_tie(a: float, b: float, relative: float = 0.02) -> bool:
    """Return True when ``a`` and ``b`` differ by at most ``relative`` of the smaller."""
    difference = abs(a - b)
    smallest = min(abs(a), abs(b))
    if smallest == 0:
        return difference == 0
    return difference <= relative * smallest


def format_duration(seconds: float) -> str:
    """Format a duration compactly: ``12s``, ``1m 05s``, or ``1h 02m``."""
    seconds = max(0.0, seconds)
    if seconds < 60:
        return f"{int(seconds)}s"
    if seconds < 3600:
        minutes = int(seconds // 60)
        remainder = int(seconds % 60)
        return f"{minutes}m {remainder:02d}s"
    hours = int(seconds // 3600)
    minutes = int((seconds % 3600) // 60)
    return f"{hours}h {minutes:02d}m"


if __name__ == "__main__":
    summary = summarize([1, 2, 3, 4])
    assert summary["median_ms"] == 2500
    assert summary["mean_ms"] == 2500
    assert math.isclose(summary["p10_ms"], 1300)
    assert math.isclose(summary["p90_ms"], 3700)
    assert summary["min_ms"] == 1000
    assert summary["max_ms"] == 4000
    assert summary["samples"] == 4
    assert summary["times_ms"] == [1000, 2000, 3000, 4000]

    assert percentile([5], 0.0) == 5
    assert percentile([5], 1.0) == 5
    assert percentile([0, 10], 0.25) == 2.5
    assert percentile([0, 10], -1.0) == 0
    assert percentile([0, 10], 5.0) == 10
    try:
        percentile([], 0.5)
    except ValueError:
        pass
    else:
        raise AssertionError("percentile([]) should raise ValueError")

    try:
        summarize([])
    except ValueError:
        pass
    else:
        raise AssertionError("summarize([]) should raise ValueError")

    assert geomean([1, 4]) == 2
    assert abs(geomean([2, 8]) - 4) < 1e-12
    for bad in ([], [0], [-1, 2]):
        try:
            geomean(bad)
        except ValueError:
            pass
        else:
            raise AssertionError(f"geomean({bad!r}) should raise ValueError")

    assert is_tie(100.0, 102.0)
    assert is_tie(100.0, 101.9)
    assert not is_tie(100.0, 103.0)
    assert not is_tie(100.0, 98.0)
    assert is_tie(0.0, 0.0)
    assert not is_tie(0.0, 0.5)
    assert is_tie(-100.0, -101.0)

    assert format_duration(0) == "0s"
    assert format_duration(12.4) == "12s"
    assert format_duration(-5) == "0s"
    assert format_duration(59.9) == "59s"
    assert format_duration(60) == "1m 00s"
    assert format_duration(65.5) == "1m 05s"
    assert format_duration(3600) == "1h 00m"
    assert format_duration(3720) == "1h 02m"

    print("benchstats: ok")
