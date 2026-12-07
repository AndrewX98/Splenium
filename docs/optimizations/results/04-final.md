# Lane 04 — versioned measurement and documentation

Final merged commit: `54b703de31d3` (lanes 01–03 plus the lane 05 compiler
profile). Harness commit: `c7df27a` (the lane 04 tool/Makefile changes).
Compiler: `target/release/BrainFuck`  Flags: `-O1`
Machine: `3da7a6cd912ec08f` — AMD Ryzen 5 PRO 4650U with Radeon Graphics,
Linux 7.0.10-2-cachyos, 12 cores, `rustc 1.99.0-nightly (0e29c21d9 2026-07-21)`,
GNU binutils 2.46.0.

Records kept in `bench/results/`:

- baseline re-measurement:
  `20261207T001503088839Z-6e53c6dd1de4-baseline-rerun.json`
- final merged:
  `20261207T001311959498Z-54b703de31d3-merged.json`
- merge milestones: `...-c15039a2a8bb-after-01.json`,
  `...-c425f336f660-after-02.json`, `...-ad90d82e2f3c-after-03.json`

The earlier `merged` record at `ad90d82e2f3c` remains in the ledger as the
lane 01–03 merge; the newer `merged` record at `54b703de31d3` is the final tree
that includes the lane 05 profile.

## Before / after

From `python3 tools/bench_history.py compare` of the fresh baseline record and
the final merged record. Every output hash matches (`check = ok`):

| case | size baseline→merged (B) | Δsize | ops baseline→merged | run baseline→merged (ms) | merged/baseline |
|------|-------------------------:|------:|--------------------:|--------------------------:|----------------:|
| empty | 864→728 | -15.7% | 0→0 | 0.60→0.50 | 0.83x |
| noio | 888→736 | -17.1% | 3→3 | 0.43→0.58 | 1.37x |
| out | 896→824 | -8.0% | 2→2 | 0.51→0.37 | 0.73x |
| in | 912→832 | -8.8% | 2→2 | 0.55→0.43 | 0.78x |
| hello | 1512→1288 | -14.8% | 46→46 | 0.42→0.42 | 1.00x |
| cat | 984→968 | -1.6% | 4→4 | 0.62→0.55 | 0.89x |
| fold | 1040→832 | -20.0% | 17→17 | 4.48→4.45 | 0.99x |
| loop | 1056→840 | -20.5% | 21→21 | 383.66→365.75 | 0.95x |
| move | 920→760 | -17.4% | 6→6 | 43.27→28.01 | 0.65x |
| tictactoe | 26,848→17,088 | -36.4% | 2769→2769 | — | — |
| a134393 | 23,488→14,864 | -36.7% | 1955→1955 | — | — |

- Total generated size over the 11 common cases:
  **59,408 → 39,760 B (-33.1%)**.
- Host compiler: **632,072 → 432,200 B (-31.6%)**, `sha256
  a9878f7819c37fee18a8d2079d8ebbb176ff7f3c397f4c81d8d5941d43c9f345`.
- The two large examples shrink by 36.4% and 36.7%.
- `loop.bf` (10^8 non-foldable iterations) is 4.7% faster
  (383.66 → 365.75 ms); `move.bf` is 35% faster.
- The sub-millisecond cases are process-startup dominated, so their ratios move
  with host noise (for example `noio` appears slower) and are not meaningful.

## Ledger verification

- `record` builds the requested commit. Non-HEAD refs are built in a detached
  worktree under `/tmp/opencode`; binaries are never written into the repository.
- `list` shows every record including the new milestone and final rows.
- `compare` was exercised with synthetic records to confirm it warns on a
  different `machine_id`, a different optimization level and different case
  sets; the total in that case was computed over the common cases only.
- `report` groups by `machine_id` and regenerates the same table committed in
  `BENCHMARKS.md`.
- Two rough edges found by the run were fixed:
  - `make bench` now depends on the release binary, so it works from a clean
    checkout instead of failing on a missing `./BrainFuck`.
  - `report --markdown` preserves hand-written prose below the
    `<!-- bench_history:prose -->` marker, so `make bench-report` no longer
    erases the explanatory half of `BENCHMARKS.md`.

## Documentation

- `BENCHMARKS.md` starts with the generated ledger report, then explains what
  each corpus case measures, how to reproduce it, the `machine_id` caveat, the
  baseline/final totals and why `loop.bf` is not in CI.
- `README.md` gained a "Performance and size" section after the usage material:
  a compact baseline/merged table, the `make bench` / `make bench-record` /
  `make bench-list` commands, and the Git-plus-JSON ledger model. The existing
  semantics, coverage and CI sections are unchanged.
- No heavy benchmark was added to CI. The deterministic build/test/fuzz checks
  remain the gate; `loop.bf` stays a manual timing case.

## Validation

All commands were run from the worktree root.

```sh
cargo fmt --check                    # pass
cargo clippy --all-targets -- -D warnings   # pass
cargo test --tests                   # 91 lib + 35 CLI + 2 differential, pass
cargo test --release --tests         # same 128 tests, pass
cargo build --release                # pass, 432,200 B compiler
make clean && make bench             # rebuilt from empty target/, printed 39,760 B total
make bench-list                      # pass
make bench-report                    # regenerated BENCHMARKS.md, prose preserved
python3 tools/fuzz.py --cases 100 --seed 11 --compiler target/release/BrainFuck
# ok: 89 programs matched (11 skipped as non-terminating)
python3 tools/fuzz.py --cases 50 --seed 12 --tape-cells 32 \
  --compiler target/release/BrainFuck
# ok: 41 programs matched (14 skipped as non-terminating)
git status --short                   # only the intended records and docs
```

## Notes / limitations

- Measurement records were re-run with the final harness: the baseline is
  `baseline-rerun`, not a copy of the older baseline row, and the merged record
  was written after lanes 01–03 and 05 were merged.
- `bench/results/` contains only intentional JSON records and its README; no
  `target/`, generated executables, `.raw-*.json` or `tools/__pycache__` files
  are tracked.
- No source or test file was changed in this lane.
- Nothing in the brief could not be satisfied.
