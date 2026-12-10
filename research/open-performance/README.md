# Performance work based on master 52e0805

These six items share a baseline. The thresholds below are proposed acceptance criteria. The starting figures come from the repository research runs. Repeat timings in release mode on the same host, alternating baseline and candidate order. Check answers against ordinary reads at both current and older canons. Use deterministic work counters for regression tests.

## Known performance limits

Three items remain open after the WSL2 and Ubuntu runs on ext4. The reports linked below include the raw trials and commands for evaluating a future fix.

| Open item | When it affects a user | Measured failure and criterion for closure |
| --- | --- | --- |
| **6. Overlap warnings** | A handle keeps the histories of up to eight subject sides. The first warning-enabled edit of a side on a handle reads that side's whole history, and so does the first edit after a schema commit, another handle's commit, a reopen or an eviction. Explicit Bolt transactions commit on their own handle and never reuse a side. | Increasing the history from 256 to 4,096 visits increased the first cache-miss cost **26.5×** on WSL2 (limit **2×**; 20.5–22.6× before). Alternating between two characters now costs **1.59×** the equivalent cardinality-many write (limit **3×**, was 616–670×). Consecutive edits to one character and bulk loading still meet their targets. Ubuntu not repeated. [Warning workload and authoring trace](warnings/README.md) |
| **7.2. Checkpoint memory** | When a world has only a writer, the checkpoint worker opens another handle with its own decoded state. Two worlds can incur that cost at the same time. | Peak process memory during checkpointing reached **1.97×** the writer-alone baseline for one world and **1.98×** for two concurrent worlds. Both must fit **1.25×** their respective baselines. When a current reader already existed, reusing it kept the increase below 0.4% on both hosts. [Peak proportional set size measurements](memory/README.md) |
| **7.3. Writer latency** | A writer committing while a delta checkpoint runs can experience a latency spike. The cause of the observed spike is still unknown. | In one large-world WSL2 pair, commit p95 rose from **2.331 ms** alone to **8.438 ms** with the worker (**3.62×**, limit **1.5×**). The other 27 pairs passed, including all 14 on Ubuntu. All 1,681 operational delta publications succeeded. A separate forced-lock test reproduced a five-second preflight timeout. [Paired writer trials and lock diagnostic](writer/README.md) |

**7.1. Verified startup passed** for the 120,000-event fixture with warm and evicted file pages. The 95 ms allowance covers work beyond digest verification on the benchmark host. [Startup measurements and scope](startup/README.md)

## Acceptance criteria

| Item | Workload and proposed acceptance criterion |
| --- | --- |
| 1. Same-tick revisions | Run the kala-core older_canon example. At 4,096 revisions, reduce old and middle point reads from 4,097 and 2,049 examined keys to at most ten. Preserve one latest-canon probe and the short-history path. Distinct backdated ticks are a separate workload. |
| 2. Attribute scans | Run the kala-cypher property_scan example. Reduce the narrow six-row query from 28,029 steps to hundreds and retain the broad type scan. Keep control and write medians within 10%. Measure Datalog separately. For native attr_scan and history_scan, doubling unrelated IDs should add zero examined keys. |
| [6. Overlap warnings](warnings/README.md) | Warm and alternating edits within 3× many; first miss grows ≤2× from 256 to 4,096; load grows ≤5× from 1,024 to 4,096. |
| [7.1. Verified startup](startup/README.md) | On the review host, large full checkpoint opens within measured verification time plus 95 ms. Exercise warm and evicted fixture pages and compare the prior release. |
| [7.2. Checkpoint memory](memory/README.md) | On disk, one and two concurrent writer-only worlds remain within 1.25× the matched baseline peak PSS. |
| [7.3. Writer latency](writer/README.md) | On disk, paired delta-worker p95 ≤1.5× writer-alone p95, with ≥400 commits per arm in this harness and zero lock failures. |
| 8. Neighbor snapshot model coverage | Compare prepared reads, patched commits and fallback reads against the naive model. Count exercised paths, check memory growth on repeated date corrections, and demonstrate a failing model comparison with patching temporarily disabled. |
| 9. Query-layer snapshots | Compare repeated historical neighbor enumeration through Cypher and Datalog before and after preparation, including setup and ongoing commit costs. Check single-partner controls, older canon behavior, a tested memory bound per handle and the Bolt driver suite. |

Before merge run formatting, workspace Clippy with warnings denied, and the locked workspace tests. Keep measured results and outstanding limitations in the pull request.

## Measurements and limits

* The same-tick seek examines three keys at both old and middle canons with 4,096 revisions and one at latest canon. Distinct backdated ticks still require walking older ticks.
* For narrow property ranges the six-row Cypher query takes 141 executor steps. Datalog's comparison after its carrier scan took 14,013; the executor now bounds that scan by the comparison and the query takes 51 (broad ranges keep the scan at 17,999). Run the property_scan example with `--datalog` for both. The native scans reuse the existing attribute statistics, including historical subjects and inverse endpoints.
* Run the neighbor_snapshots example with `--warning-scaling` to separate the first correction from 101 repeated corrections and compare ordinary and quiet commits. At 4,096 visits the warm directed, single-partner correction fell from 5.46–6.46 ms to 3.82–6.46 µs. Building the one-side interval cache still costs milliseconds. Editing another side, a bulk edit or a schema change can require the ordinary warning comparison.
* Run the kala-cypher query_snapshots example for 16 ticks at one endpoint. Columns after language, partner count and historical flag are cold ordinary/prepared microseconds, warm ordinary/prepared microseconds, then ordinary/prepared steps. On 1,024 partners, preparation included, the first optimized query took 0.79–0.85 ms. Reusing the pinned scope took 17–27 µs against 2.72–3.05 ms ordinary. A correction cost 3.41 µs ordinary and 3.90 µs with a prepared scope. A handle retains at most one automatic scope, capped at 4 MiB. The executor borrows it without waiting. A commit invalidates it in constant time and the next preparation reclaims its storage. Transaction-private reads use their ordinary indexes.
* Run cold_open with `--under-writes-shared` to measure a process already serving a current reader and writer. On tmpfs the large-world median peak increased from 179,780 KiB to 180,328 KiB during checkpointing. A writer-only process still opens another handle. Five alternated large cold opens on identical files took 120.4 ms baseline and 114.0 ms candidate. Independently hashing the checkpoint file alone took 34.5 ms. The separate startup, memory and writer-latency reports above supersede the original 30 ms proposal and tmpfs measurements.
