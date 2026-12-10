# 6. Overlap warning workload

Five release trials pinned to CPU 2 on the i7-13650HX, WSL2. Every visit is one warning-enabled transaction that asserts and then retracts a distinct partner. Two subjects share the same world and each has the indicated number of visits. Partner and subject creation is outside the load timer. Alternating updates change the middle departure on each subject for 100 commits. Trial order for cardinality one and many alternates. The table gives medians across trials.

| Visits per subject | First miss | Warm edit | Alternating edit, one | Alternating edit, many | Load per subject, one |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 256 | 103 µs | 3.41 µs | 86.6 µs | 2.70 µs | 1.21 ms |
| 1,024 | 408 µs | 3.70 µs | 397 µs | 3.39 µs | 5.19 ms |
| 4,096 | 2.33 ms | 4.01 µs | 1.92 ms | 3.12 µs | 21.94 ms |

Miss growth is **22.56×** against a 2× limit. Alternating edits at 4,096 cost **615.55×** the equivalent many write against a 3× limit. Bulk load grew **4.23×** against a 5× limit. Warm edits at 4,096 cost 1.35× the many control. Keep #6 open. Consecutive same-subject edits remain a useful optimization.

The Varrow authoring fixture contains 11 author transactions after entity setup. A disposable trace build retained transaction boundaries and replayed them with warnings enabled. Two transactions entered the single-side cache path, both misses (canons 8 and 10). The other nine used the ordinary comparison. This short fixture measures the example story's locality. Production hit rates are unknown.

Reproduce timings with `cargo build --locked --release -p kala-core --example warning_edits` and `taskset -c 2 target/release/examples/warning_edits`. For the trace, apply `varrow.patch` in a disposable checkout and run `cargo run --release --locked -p kala-core --example cold_open -- --varrow-warnings`. The patch applies to b7b78ee. The fixture loader normally commits quietly. Raw observations are in edits.csv and varrow.csv.

The independent Ubuntu 24.04 release run (4 vCPUs, Xeon 6975P-C) measured 20.50× first-miss growth, alternating writes at 670.32× many, warm writes at 1.47× many, and bulk growth of 4.19×. The same two thresholds failed on both hosts. [Ubuntu benchmark run](https://github.com/LIQRGV/kala/actions/runs/48538934532)
