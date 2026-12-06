# Benchmark records

One JSON file per measured version, written by `tools/bench_history.py record`.
Commit these files: they are small, diffable, and give every future change a
reviewable performance history. Binaries are **not** stored here.

```sh
python3 tools/bench_history.py record --label before
# ... edit, build ...
python3 tools/bench_history.py record --label after --allow-dirty
python3 tools/bench_history.py list
python3 tools/bench_history.py compare bench/results/<before>.json bench/results/<after>.json
python3 tools/bench_history.py report --markdown BENCHMARKS.md
```

A record contains:

- the Git commit, ref and dirty flag of the compiler that was built;
- the compiler's SHA-256 and size;
- the Git state of the harness that produced the record;
- machine, kernel, CPU, rustc and binutils versions, plus a `machine_id`;
- every per-case compile time, binary size, run time and output hash;
- totals used by `list` and `report`.

Wall-clock run times are only comparable within one `machine_id`. Binary sizes
are stable across hosts but can move with the assembler/linker version, which is
part of the fingerprint too.

To benchmark a version that is not checked out, let the tool build it for you:

```sh
python3 tools/bench_history.py record --ref 6e53c6d --label initial
```

It creates a detached worktree under `/tmp/opencode` (override with
`BF_BUILD_DIR`), builds with `--locked`, copies the compiler out, removes the
worktree, and measures that binary against the corpus in the current tree.
