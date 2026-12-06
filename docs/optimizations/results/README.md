# Lane results

Each optimization lane writes exactly one file here:

| lane | file |
|------|------|
| 01 | `01-codegen.md` |
| 02 | `02-ir.md` |
| 03 | `03-robustness.md` |
| 04 | `04-final.md` |
| 05 | `05-profile.md` |

Each file must contain the before/after table, the correctness checks run, the
machine identifier and the exact commands. Lane 04 records the final merged
numbers and regenerates `BENCHMARKS.md`.
