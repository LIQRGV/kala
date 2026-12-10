# Performance work based on master 52e0805

These six items share a baseline. The thresholds below are proposed acceptance criteria. The starting figures come from the repository research runs. Repeat timings in release mode on the same host, alternating baseline and candidate order. Check answers against ordinary reads at both current and older canons. Use deterministic work counters for regression tests.

| Item | Workload and proposed acceptance criterion |
| --- | --- |
| 1. Same-tick revisions | Run the kala-core older_canon example. At 4,096 revisions, reduce old and middle point reads from 4,097 and 2,049 examined keys to at most ten. Preserve one latest-canon probe and the short-history path. Distinct backdated ticks are a separate workload. |
| 2. Attribute scans | Run the kala-cypher property_scan example. Reduce the narrow six-row query from 28,029 steps to hundreds and retain the broad type scan. Keep control and write medians within 10%. Measure Datalog separately. For native attr_scan and history_scan, doubling unrelated IDs should add zero examined keys. |
| 6. Overlap warnings | Compare commit and commit_quiet for one edit on 256, 1,024 and 4,096 visits. Aim for a flat warning-cost difference and cardinality-one writes within 3× of cardinality-many. Compare warning values and order against the model. |
| 7. Checkpoints | Run cold_open with the large, writer-contention, delta and comparison workloads. Aim for peak RSS within 25% of the serving writer alone and a 30 ms large-world open. Preserve corruption detection, fallback and the measured delta commit p95. |
| 8. Neighbor snapshot model coverage | Compare prepared reads, patched commits and fallback reads against the naive model. Count exercised paths, check memory growth on repeated date corrections, and demonstrate a failing model comparison with patching temporarily disabled. |
| 9. Query-layer snapshots | Compare repeated historical neighbor enumeration through Cypher and Datalog before and after preparation, including setup and ongoing commit costs. Check single-partner controls, older canon behavior, a tested memory bound per handle and the Bolt driver suite. |

Before merge run formatting, workspace Clippy with warnings denied, and the locked workspace tests. Keep measured results and outstanding limitations in the pull request.
