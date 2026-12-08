# Signaled checkpoint workers and full rotation

Keep the signaled worker and the two thresholds. With 2,000 sparse commits the worker published 99% fewer bytes and spent 69% less time saving. Both worlds also finished publication sooner in the scheduler comparison. The tradeoffs are measurable. Opening a fresh worker and saving took 546 ms versus 512 ms on the 2,000-commit tail, rotation took 14% longer to save, and peak memory stayed nearly the same. The 25% default is a starting point for this workload.

## Measurements

Across five trials, the median time from the start of the first commit until both worlds had published went from **621.5 ms** on the polling scheduler to **189.2 ms** on the signaled scheduler. This includes the old polling delay and the different cost of publishing two full generations. [Paired-world samples](worker-signals.csv)

| Commits after base | Policy | Published bytes | Save | Worker open + save | Subsequent open |
| ---: | --- | ---: | ---: | ---: | ---: |
| 20 | Base + journal | 0 | — | — | 284.6 ms |
| 20 | Full | 61,084,439 | 315.1 ms | 582.0 ms | 291.2 ms |
| 20 | Incremental | 6,855 | 62.2 ms | 290.5 ms | 213.6 ms |
| 2,000 | Base + journal | 0 | — | — | 416.8 ms |
| 2,000 | Full | 61,668,732 | 257.3 ms | 512.2 ms | 208.7 ms |
| 2,000 | Incremental | 606,989 | 80.9 ms | 546.1 ms | 273.0 ms |
| 2,001 | Base + journal | 0 | — | — | 270.1 ms |
| 2,001 | Full | 78,446,199 | 312.1 ms | 691.1 ms | 340.9 ms |
| 2,001 | Incremental | 78,446,199 | 355.4 ms | 729.4 ms | 219.9 ms |

Each timing is a median of five fresh processes. The combined time is the median per-trial sum. The 2,001-commit case forced rotation under the 25% limit. [Storage samples](worker-storage.csv)

| World | Policy | Worker window | Peak RSS, writer alone → with worker | Commit p95, alone → with worker |
| --- | --- | ---: | ---: | ---: |
| Campaign | Full | 117.5 ms | 13.8 → 23.9 MiB | 3.75 → 49.79 ms |
| Campaign | Delta | 39.0 ms | 13.7 → 23.8 MiB | 3.24 → 3.88 ms |
| Large | Full | 1268.8 ms | 89.7 → 176.6 MiB | 2.99 → 5.67 ms |
| Large | Delta | 376.4 ms | 89.7 → 175.7 MiB | 3.22 → 4.45 ms |

All twenty worker publications succeeded in the paced runs. RSS is Linux process high-water memory. The campaign windows contain few commits, so p95 can be close to the maximum. [Writer samples](worker-contention.csv)

## Workloads

The storage comparison uses the large cold-open fixture with 2,000 entities, 120,000 events and a 61,078,373-byte base. For each tail, five pairs alternate the order of full and incremental publication on the same journal inode. Every child opens a fresh handle, verifies replay counts and reads both the original and current canon. The two sparse tails have 20 and 2,000 commits. The rotation workload adds an 8 MiB unindexed note in one more commit. The harness checks the magic of each incremental publication to distinguish a delta from a rotated full generation. File length measures published bytes. During rotation the worker may also write part of the attempted delta to its temporary file before reusing it for the full snapshot.

The scheduler comparison runs the previous scheduler at `24b7e10` and the signaled scheduler at `3f8d722`. It uses the actual Bolt registry write path on two distinct 40,000-event worlds. Each trial warms both writer handles, starts the scheduler, and commits 200 numeric events to each world. Each commit exceeds a 4,096-byte journal-growth threshold. The five trials start the first commit 100, 300, 500, 700 and 900 ms after starting the scheduler to sample different points in the old one-second scan interval. The timer starts just before the first commit and stops once both generations are published. The harness checks progress every millisecond.

The writer-contention harness uses the existing paced campaign and large worlds. Each checkpoint trial has a matched writer-only control of the same duration. A fresh child reports the worker window from launch through teardown, process peak RSS and within-trial commit p95. The independent reader's construction contributes to the worker window and peak memory.

## Reproduction

Run the storage and worker-contention comparisons in release mode on an otherwise idle host. The OS page cache remains enabled. The measurements here used Linux x86-64 under WSL2, an Intel i7-13650HX, ext4 and Rust 1.100.0.

```sh
cargo run --release --locked -p kala-core --example cold_open -- --checkpoint-comparison
cargo run --release --locked -p kala-core --example cold_open -- --under-writes
cargo run --release --locked -p kala-core --example cold_open -- --under-writes-delta
cargo test --release --locked -p kala-bolt --lib two_world_publication -- --ignored --nocapture
```

To run the same two-world harness on the original polling scheduler, copy just the benchmark module into a checkout of the baseline.

```sh
baseline_dir="$(mktemp -d)"
git worktree add --detach "$baseline_dir" 24b7e10
mkdir -p "$baseline_dir/crates/kala-bolt/src/checkpoints"
cp crates/kala-bolt/src/checkpoints/publication_benchmark.rs "$baseline_dir/crates/kala-bolt/src/checkpoints/"
printf '\n#[cfg(test)]\nmod publication_benchmark;\n' >> "$baseline_dir/crates/kala-bolt/src/checkpoints.rs"
(cd "$baseline_dir" && cargo test --release --locked -p kala-bolt --lib two_world_publication -- --ignored --nocapture)
```
