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

## Several cached sides per handle

A handle now keeps up to eight sides (about 4 MiB of intervals; the side used last is kept whatever its size). A side leaves when a committed fact writes to it, so the others stay exact across commits that edit other sides. Every side is dropped when the schema changes, when the handle applies another handle's commits and when its indexes are rebuilt. `cargo test --locked -p kala-core --test warning_cache` pins each case and checks the warnings against the before/after overlap listing.

The benchmark's first-miss column now follows a schema commit, which empties the cache. The second subject pays its own miss before the alternating sample starts. Same host and pinning as above; raw observations are in cached-sides.csv.

| Visits per subject | First miss | Warm edit | Alternating edit, one | Alternating edit, many | Load per subject, one |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 256 | 112 µs | 3.62 µs | 3.89 µs | 2.91 µs | 1.22 ms |
| 1,024 | 451 µs | 3.67 µs | 4.05 µs | 3.69 µs | 5.29 ms |
| 4,096 | 2.98 ms | 4.05 µs | 5.21 µs | 3.27 µs | 22.71 ms |

Alternating edits at 4,096 cost **1.59×** the many write (limit 3×, was 615.55×). Warm edits cost 1.36× and bulk load grew 4.29× (limit 5×). First-miss growth is **26.54×** against the 2× limit: a miss still reads the side's whole history. The Ubuntu run has not been repeated for this change.

Limits that remain:

* A miss costs the same as before. It now happens once per side for a handle, then again after an overlap-relevant schema edit (renaming, relabeling, migrating), another handle's commit touching that side or changing overlap-relevant schema, a reopen, an eviction or an ordinary-path commit on that side.
* An explicit Bolt transaction commits on its own handle, which starts with nothing cached. Only statements committed on the long-lived writer handle reuse sides.
* Meeting the first-miss limit needs an interval index kept up to date as facts are applied, with a checkpoint field and doctor checks. That is an owner decision and is not part of this change.

## Selective invalidation on schema additions and catch-up

`WarningCaches` previously cleared every cached side on any schema transaction (`declare_node_type`, `declare_attribute`, `deprecate_attribute`, `world_setting`) and on any `World::catch_up()`. `Txn::overlap_schema_changed()` and `World::apply_tail()` now preserve untouched cached sides unless an entry modifies overlap-relevant schema (and `index_entry` still evicts individual sides whose facts or corrections changed via `warning_cache.touch`), pinned by `cargo test --locked -p kala-core --test warning_cache`.

Default `warning_edits` now triggers its miss with a `rename_attribute` round-trip so `first_miss` still measures a true cold rebuild, while `warning_edits -- --invalidation` isolates schema additions and cross-handle `catch_up()`. Five release trials pinned to CPU 2 on WSL2 (ext4, Rust 1.100.0); medians across trials:

| Visits per subject | Genuine miss (`first_miss`) | `after_node_type` | `after_new_attr` | `mem_warm` | `true_cold_miss` (reopen, ext4) | `after_catch_up_untouched` (ext4) | `file_warm` (ext4) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 256 | 113.1 µs | 7.42 µs | 5.39 µs | 3.70 µs | 3.10 ms | 2.84 ms | 3.01 ms |
| 1,024 | 500.2 µs | 7.65 µs | 5.72 µs | 3.86 µs | 3.62 ms | 3.52 ms | 3.06 ms |
| 4,096 | 2,792.9 µs | 9.86 µs | 7.61 µs | 5.69 µs | 6.44 ms | 6.30 ms | 3.02 ms |

At 4,096 visits in default `warning_edits`, genuine `first_miss` growth from 256 → 4,096 remains **24.70×** (`alt/many` **1.31×**, `warm/many` **1.25×**, bulk load growth 1,024 → 4,096 **4.21×**), so **#6 remains open**. On unrelated schema additions (`declare_node_type`, `declare_attribute`), cached edits drop from millisecond rebuilds to **5–10 µs** (~283–367× faster at 4,096 visits). File-backed trials 4–5 in `--invalidation` hit 4.7–10.0 ms host ext4 `fsync` jitter (masking `catch_up` CPU savings in the median on this run).
