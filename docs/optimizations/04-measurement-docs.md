# Lane 04 — versioned measurement and documentation

**Run this lane last**, after merging 01–03 (and 05 if used). It records the
final, combined numbers and is the only lane that edits the user-facing docs.

**Owned files:** `tools/bench.py`, `tools/bench_history.py`, `bench/**`,
`BENCHMARKS.md`, `Makefile`, `README.md`,
`docs/optimizations/results/04-final.md`.

**Do not edit:** anything under `src/` or `tests/`. If a benchmark reveals a
codegen bug, open a separate fix; do not silently change source in this lane.

## What already exists

- `tools/bench.py` — deterministic corpus runner (compile time, binary size,
  run time, output hash; `--baseline`, `--candidate`, `--json`, `--markdown`).
- `tools/bench_history.py` — version ledger:
  - `record --label NAME [--ref REF] [--allow-dirty]` builds a commit (using a
    detached worktree for a non-HEAD ref) and writes one JSON record under
    `bench/results/`;
  - `list`, `compare A B`, `report [--markdown BENCHMARKS.md]`.
- `bench/` corpus and `bench/results/README.md`.
- `Makefile` targets `bench`, `bench-record`, `bench-list`, `bench-report`.

## Tasks

1. **Verify the ledger end to end.** From a clean tree with the merged code:

   ```sh
   cargo build --release
   python3 tools/bench_history.py record --label merged
   python3 tools/bench_history.py list
   python3 tools/bench_history.py compare \
     bench/results/<baseline>.json bench/results/<merged>.json
   python3 tools/bench_history.py report --markdown BENCHMARKS.md
   ```

   The baseline record is
   `bench/results/*-6e53c6dd1de4-baseline.json` (full corpus, `-O1`).

   Check that `report` groups by `machine_id`, that `compare` warns on a
   different machine/optimization level, and that totals are computed over the
   **common** cases only when the two records used different `--only` sets.
   Fix any remaining rough edges in the two tools if the run exposes them.

2. **Use the ledger for the merge story.** Record one version per merged
   milestone if that is cheap:
   `--label after-01`, `--label after-02`, `--label after-03`, `--label merged`.
   The individual lane branches already have their own records; the merged
   record is the one users should look at.

3. **Write `BENCHMARKS.md`.** Start with the generated `report` output, then add
   a short prose section:
   - what each corpus case measures;
   - how to reproduce (`make bench`, `make bench-record`, `make bench-list`);
   - the machine caveat (`machine_id`, wall-clock only comparable on one host);
   - the baseline and merged total generated size and the two large examples;
   - a note that `loop.bf` is 10^8 iterations, which is why it is not in CI.

4. **Update `README.md`.** Add a "Performance and size" section after the usage
   material:
   - the same baseline/merged table (or a pointer to `BENCHMARKS.md`);
   - `make bench` / `make bench-record` / `make bench-list`;
   - one paragraph on the ledger: Git names the version, `bench/results/*.json`
     stores the measurement, binaries are rebuilt from the commit and never
     committed;
   - keep the existing semantics, coverage and CI sections intact.

5. **Do not add the heavy benchmark to CI.** `loop.bf` is 10^8 iterations and
   wall-clock numbers are noisy. If you want a CI guard, limit it to generated
   sizes (deterministic) and the existing fuzz smoke tests; document any such
   check.

6. **Commit the records you want to keep.** `bench/results/*.json` is text,
   small and reviewable. Do not commit `target/`, generated executables, or
   `tools/__pycache__`.

## Validation

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --tests
cargo test --release --tests
cargo build --release
make bench
make bench-list
make bench-report
git status --short   # no generated binaries or JSON temp files
```

## Acceptance criteria

- `BENCHMARKS.md` contains at least the baseline and merged records, with the
  machine caveat.
- `README.md` explains the ledger and the make targets without duplicating the
  whole table.
- `make bench` works from a clean checkout with no Python packages installed.
- `bench/results/` contains only intentional records and the README.
- No source or test file changes in this lane.
