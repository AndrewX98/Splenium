#!/usr/bin/env bash
# Launch the optimization lanes in parallel, each in its own Git worktree.
#
# The plan must be committed first: worktrees branch from a commit, not from
# the current dirty tree.
#
#   git add docs tools/bench.py tools/bench_history.py bench Makefile BENCHMARKS.md
#   git commit -m "Add optimization plan and versioned benchmark harness"
#   ./docs/optimizations/run-lanes.sh --dry-run
#   ./docs/optimizations/run-lanes.sh
#
# Then review the logs and merge 01, 02, 03, 05 in that order. Run lane 04 last,
# on the merged tree, because it records the final numbers and edits README.md.
set -euo pipefail

REPO=$(git rev-parse --show-toplevel)
cd "$REPO"

DRY_RUN=0
if [[ ${1:-} == "--dry-run" ]]; then
  DRY_RUN=1
elif [[ $# -gt 0 ]]; then
  echo "usage: $0 [--dry-run]" >&2
  exit 2
fi

BASE=${BASE:-HEAD}
BASE_SHA=$(git rev-parse "$BASE")
WT_ROOT=${WT_ROOT:-$(dirname "$REPO")}
LOG_DIR=${LOG_DIR:-/tmp/opencode/lane-logs}
TIMEOUT=${TIMEOUT:-7200}   # seconds per lane
WITH_PROFILE=${WITH_PROFILE:-0}

# The worktrees only see committed files. Refuse early instead of launching
# agents that cannot read their brief or the benchmark harness.
for required in \
  docs/optimizations/README.md \
  tools/bench.py \
  tools/bench_history.py \
  bench/README.md
do
  if ! git cat-file -e "$BASE_SHA:$required" 2>/dev/null; then
    cat >&2 <<EOF
error: $required is not committed.

Commit the plan and harness first, so every worktree starts with them:

  git add docs tools/bench.py tools/bench_history.py bench Makefile BENCHMARKS.md
  git commit -m "Add optimization plan and versioned benchmark harness"
EOF
    exit 1
  fi
done

LANES=(
  "01|01-codegen-size-speed.md|lane/01-codegen|bf-01-codegen"
  "02|02-ir-fusion-peephole.md|lane/02-ir|bf-02-ir"
  "03|03-robustness-cli.md|lane/03-robustness|bf-03-robustness"
)
if [[ $WITH_PROFILE == 1 ]]; then
  LANES+=("05|05-compiler-profile.md|lane/05-profile|bf-05-profile")
fi

mkdir -p "$LOG_DIR"

prompt_for() {
  local brief=$1 lane=$2
  cat <<EOF
You are implementing one optimization lane in this Git worktree.

Read docs/optimizations/$brief and follow it exactly.

Rules:
- Work only in this worktree and only in the files the brief marks as Owned.
- Do not edit files owned by another lane, do not create extra worktrees, and
  do not merge anything.
- Before editing, save the baseline record with tools/bench_history.py as the
  brief describes. After editing, build the release binary, run every validation
  command in the brief, and write the required result file.
- Commit all changes on this branch ($lane) with a clear message. Do not delete
  benchmark records. If a check fails, fix it before committing.
- Finish by reporting the before/after table, the exact commands you ran, and
  anything you could not satisfy.
EOF
}

PIDS=()
BRANCHES=()
LOGS=()

for entry in "${LANES[@]}"; do
  IFS='|' read -r id brief branch dir <<<"$entry"
  worktree="$WT_ROOT/$dir"
  log="$LOG_DIR/${branch//\//-}.log"

  if [[ -e $worktree ]]; then
    echo "error: worktree path already exists: $worktree" >&2
    echo "remove it with: git worktree remove --force '$worktree'" >&2
    exit 1
  fi
  if git show-ref --verify --quiet "refs/heads/$branch"; then
    echo "error: branch already exists: $branch" >&2
    exit 1
  fi

  if [[ $DRY_RUN == 1 ]]; then
    echo "would create: git worktree add '$worktree' -b '$branch' $BASE_SHA"
    echo "would run in $worktree:"
    prompt_for "$brief" "$branch" | sed 's/^/  /'
    echo
    continue
  fi

  git worktree add "$worktree" -b "$branch" "$BASE_SHA"
  prompt=$(prompt_for "$brief" "$branch")

  (
    cd "$worktree"
    exec timeout "$TIMEOUT" opencode run \
      --auto \
      --agent build \
      --title "optimization lane $id ($branch)" \
      "$prompt"
  ) >"$log" 2>&1 &
  PIDS+=("$!")
  BRANCHES+=("$branch")
  LOGS+=("$log")
  echo "launched $branch -> $worktree (log: $log)"
done

if [[ $DRY_RUN == 1 ]]; then
  echo "dry run only; nothing was created"
  exit 0
fi

status=0
for i in "${!PIDS[@]}"; do
  branch=${BRANCHES[$i]}
  log=${LOGS[$i]}
  if wait "${PIDS[$i]}"; then
    echo "finished OK: $branch"
  else
    echo "FAILED: $branch (exit $?, log $log)" >&2
    status=1
  fi
done

echo
echo "worktrees:"
git worktree list
echo
echo "review each log, then merge in this order (after reviewing each diff):"
echo "  git merge --no-ff lane/01-codegen"
echo "  git merge --no-ff lane/02-ir"
echo "  git merge --no-ff lane/03-robustness"
if [[ $WITH_PROFILE == 1 ]]; then
  echo "  git merge --no-ff lane/05-profile"
fi
echo
echo "after merging, run lane 04 on the merged tree:"
echo "  opencode run --auto --agent build \\"
echo "    \"Read docs/optimizations/04-measurement-docs.md and follow it exactly in this merged tree.\""
exit "$status"
