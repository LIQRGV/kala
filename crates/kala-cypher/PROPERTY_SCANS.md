# Historical property scan measurements

The example measures the whole native Cypher read, including parsing, planning,
execution, and result construction. It compares the implementation at
`78dd4f2`, direct typed enumeration at `59b1ed4`, and the scalar range
implementation at `161c7e5`. All three use the same example source. For an older checkout,
copy `crates/kala-cypher/examples/property_scan.rs` into that crate's examples
directory before building.

```sh
cargo build --release --locked -p kala-cypher --example property_scan
taskset -c 2 target/release/examples/property_scan
```

Each process builds five in-memory worlds. Each query runs once for warm-up
and 21 times for timing. The harness verifies row counts and prints workload,
canon, median and p95 microseconds, executor steps, rows, and mean nanoseconds
per fixture write. Older-canon probes use the transaction just before an
unrelated place was added. Tests separately move and retract facts and compare
optimized results with an ordinary scan at each canon.

* **Typed** has 20 people with dates and 50,000 unrelated places. Both optimized
  versions scan the people.
* **Sparse** has 100,000 people, 12 with dates, six in range. The final version
  seeks those dates and rechecks each candidate at the requested tick and canon.
* **Revisions** has 20 people and 1,000 corrections to one person's date. The
  planner retains the type scan when the number of historical pairs is large.
* **Narrow and broad** both have 2,000 people with 2,000 dates. Six and 1,999
  people qualify, respectively. The conservative pair-count heuristic chooses a
  type scan in both cases. Its statistics describe the whole attribute and do
  not estimate the distribution inside the requested bounds.

The comparisons below use Linux x86-64 on an Intel i7-13650HX with Rust 1.100.0. Each process
ran on the same logical CPU, with version order rotated across nine rounds.
Each cell reports the median across processes of their median / p95. Steps
include reads, index work, comparisons and rows. They are executor counters,
not a count of disk I/Os. The fixture-write control includes entity creation,
assertions and, in the revisions case, corrections. The unit is elapsed time
per commit in memory.

| Workload | Canon | Baseline µs | Type scan µs | Final µs | Steps, baseline / type / final | Rows |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| typed | latest | 6,946 / 7,453 | 36 / 53 | 38 / 51 | 50,382 / 380 / 380 | 20 |
| typed | older | 7,170 / 7,446 | 36 / 49 | 36 / 40 | 50,381 / 380 / 380 | 20 |
| sparse | latest | 67,195 / 71,857 | 68,283 / 72,867 | 17 / 25 | 700,115 / 700,113 / 141 | 6 |
| sparse | older | 66,807 / 73,687 | 70,383 / 82,953 | 17 / 22 | 700,114 / 700,113 / 141 | 6 |
| revisions | latest | 35 / 51 | 36 / 46 | 33 / 45 | 308 / 306 / 306 | 5 |
| revisions | older | 518 / 600 | 518 / 601 | 491 / 587 | 3,307 / 3,306 / 3,306 | 5 |
| narrow | latest | 2,996 / 3,353 | 3,020 / 3,353 | 3,106 / 3,359 | 28,031 / 28,029 / 28,029 | 6 |
| narrow | older | 3,196 / 3,585 | 3,139 / 3,458 | 3,163 / 3,460 | 28,030 / 28,029 / 28,029 | 6 |
| broad | latest | 3,698 / 3,967 | 3,822 / 4,094 | 3,678 / 3,937 | 43,111 / 43,109 / 43,109 | 1999 |
| broad | older | 3,830 / 4,102 | 3,785 / 4,215 | 3,793 / 4,102 | 43,110 / 43,109 / 43,109 | 1999 |

| Fixture write control, ns/operation | Baseline | Type scan | Final |
| --- | ---: | ---: | ---: |
| typed | 819 | 834 | 802 |
| sparse | 922 | 853 | 828 |
| revisions | 4522 | 4508 | 4161 |
| narrow | 2551 | 2629 | 2477 |
| broad | 2522 | 2657 | 2569 |

The type restriction took the mixed-world median from 6.95 ms to 36 µs. On
the sparse fixture, the value range reduced the typed median from 68.28 ms
to 17 µs and executor steps from 700,113 to 141. Both exceed the 20% target.
For the common attribute with a narrow cutoff, the historical pair count is
too high to select the range. That case still examines 28,029 executor steps.
The final version's control medians and p95s were within the 10% regression
threshold against the type-only version. The nine-round sparse older-canon
p95 increased 12.6% in the type-only version. Its work decreased by one step;
the earlier five-round comparison showed a 4.5% increase on the same control.
A separate six-pair baseline/type-only rerun alternated which version ran
first. Median p95 was 68.75 ms and 72.71 ms respectively (+5.8%). The
above-threshold increase did not repeat. Keep both stages.

All writes in these fixtures use the ordinary commit path. The changes reuse
the existing value indexes and add no journal or checkpoint fields. A range
with many matching values still pays for their histories and distinct result
IDs. These single-process timings exclude storage sync, network latency and
concurrent application load.

On the six-item performance branch, a literal range on a dense attribute gets
a bounded value-index probe at preparation time (at most 64 keys). The narrow
fixture now takes 141 executor steps at both canons. The broad fixture keeps
the type scan. Datalog's corresponding narrow query took 14,013 steps because
its comparison follows the attribute scan. Pass `--datalog` to the example to
compare both languages on the same world.

The executor now gives a Datalog attribute scan the bounds of the comparisons
that directly follow it, when the compared value is a constant or parameter of
the attribute's type and the same 64-key probe finds the range narrow. The
plan and its explain text are unchanged and the comparison still runs. The
narrow Datalog query takes 51 steps at both canons, and the `revisions`
fixture falls from 151 to 43 steps at the latest canon and from 3,151 to 46 at
the older one. The broad query keeps the scan (17,999 steps). A NaN or zero
bound, a reference attribute, an unindexed attribute and an inverse name keep
the scan. Verify with `cargo test --locked -p kala-datalog --test range_seek`,
which compares every range with an unindexed twin attribute. Native scans enumerate carriers and
reference targets from the existing per-attribute statistics.
