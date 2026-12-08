# One full checkpoint and one cumulative delta

A cumulative delta paid off when publishing checkpoints of a large world with a small set of edits. The 2,000-commit delta took 50 ms to publish and wrote 0.61 MB. A replacement full checkpoint took 163 ms and wrote 61.67 MB. Opening either took about 143 ms. For just 20 commits, retaining the original base and replaying those commits gave the lowest median open time and required no publication.

Keep this as a candidate for frequent checkpoint publication. The production format still uses independent full generations. Introducing dependent generations would require a crash-safe base rotation policy and handling competing publishers. The experiment covers a single publisher with a fixed base.

## Baseline

Run the native baseline from the normal checkout.

```sh
cargo run --release --locked -p kala-core --example cold_open -- --checkpoint-baseline
```

The first run used the storage code at `90dfb7a`. The large fixture has 2,000 entities, 120,000 events, 24,004 transactions after genesis and a 20.83 MB journal. The first full snapshot occupied 61,078,373 bytes. Starting from a handle opened by journal replay, publishing it took 175 ms. Opening that full snapshot in a fresh process took 148 ms, compared with 541 ms to open the journal before saving. These are medians of five samples. The separate existing cold-open harness also ran before the experiment and measured 139 ms and 540 ms respectively. [Full checkpoint baseline](baseline.csv) · [Cold-open baseline](cold-open.csv)

## Matched comparison

All three paths see the same journal inode, base and tail. The short tail contains a retcon to the guide's original name and 19 new numeric events. The longer tail extends those same commits, including a second retcon. Every timed child checks the original name at canon 2 and the expected name at the tip. The harness verifies how many transactions each path replayed. It alternates the publication order of full and delta between trials. Samples are fresh processes with the OS page cache enabled. All measurements used release builds on Linux x86-64 under WSL2, an Intel i7-13650HX, ext4 and Rust 1.100.0.

| Tail commits | Path | New sidecar bytes | Save from open handle | Worker open + save | Subsequent open |
| ---: | --- | ---: | ---: | ---: | ---: |
| 20 | Base + journal | 0 | — | — | 131.1 ms |
| 20 | New full | 61,084,439 | 154.6 ms | 287.5 ms | 131.4 ms |
| 20 | Base + delta | 6,855 | 41.3 ms | 174.2 ms | 137.2 ms |
| 2,000 | Base + journal | 0 | — | — | 155.8 ms |
| 2,000 | New full | 61,668,732 | 163.4 ms | 327.5 ms | 143.6 ms |
| 2,000 | Base + delta | 606,989 | 50.4 ms | 196.5 ms | 142.8 ms |

Each column gives the median of five measurements. The combined worker time uses each trial's open and save times. Bytes are logical file lengths for the newly published generation. All three paths also retain the 61.08 MB base. A 2,000-commit delta cut the new generation's size by 99% and the worker's total time by 40%. It saved about 13 ms per open over replaying that tail. The open-time ranges for the two newly published formats overlap. A separate validation run reproduced the sidecar sizes and replay counts in all 60 comparison samples and all 40 native baseline samples. [Individual samples](comparison.csv)

## Checkpointing alongside a writer

Each worker opens a handle and saves while another handle attempts one commit every 5 ms. Each trial also runs a writer alone for the same window. The campaign starts with a 200-commit tail and the large world with a 1,000-commit tail. All twenty worker publications succeeded. The table gives medians of five trials per format and world. Commit p95 is measured within each trial.

| World | Worker | Worker window | Peak process RSS, writer alone → with worker | Commit p95, alone → with worker |
| --- | --- | ---: | ---: | ---: |
| Campaign | Full | 40.7 ms | 13.8 → 23.9 MiB | 2.08 → 3.13 ms |
| Campaign | Delta | 28.1 ms | 13.8 → 23.8 MiB | 2.38 → 2.85 ms |
| Large | Full | 351.7 ms | 89.8 → 176.8 MiB | 2.50 → 2.67 ms |
| Large | Delta | 230.2 ms | 89.7 → 175.8 MiB | 2.41 → 2.59 ms |

The large worker finished 35% sooner. Peak memory still nearly doubled while two handles held the world. The large writer's p95 increased by about 0.2 ms over its own control with either format. Campaign trials had only six to eight commits per worker window. These runs cover paced writers and sparse numeric tails. Saturated writers, large schema changes and long runs between base rotations would need separate measurements. [Full worker trials](writers-full.csv) · [Delta worker trials](writers-delta.csv)

## What the prototype saves

The worker opens the full base, replays the journal through its captured tip, and records the changes to the eleven ordered index tables, including deleted rows. It saves changes to supporting state such as correction chains and tick counts, along with the appended entries and latest-tick history. A catalog edit copies the catalog in full. The latest delta always starts at the same base. The second publication replaces the first delta and can be read independently of it.

Both publications compare the entire committed journal prefix with the worker's history and sync the temporary file and its directory. On open, the base verifies its journal prefix and payload. The delta binds to the base payload digest and verifies its own metadata, payload and journal suffix. Kala can then replay commits beyond the delta. Prefix verification and constructing the worker's in-memory world still cost time and memory.

The checkpoint test publishes two successive deltas and compares reconstruction with journal replay, including historical and current canon, retcons, unindexed strings, a new entity and relationship, and latest-tick decreases. It re-serializes the reconstructed state as a full checkpoint for doctor's independent semantic comparison. It exercises a journal tail after the delta, a damaged committed record in the journal suffix, a truncated delta, replacing the base with another valid snapshot of the same journal and losing the base entirely.

## Reproduction

The research patch includes the benchmark driver, the experimental reader and writer, and the checkpoint test. From the Kala repository root, use an isolated checkout at the measured revision.

```sh
patch_file="$PWD/research/checkpoint-delta/experiment.patch"
checkout="$(mktemp -d)"
git worktree add --detach "$checkout" 90dfb7a
git -C "$checkout" apply "$patch_file"
cd "$checkout"
cargo test --release --locked -p kala-core --test checkpoint
cargo run --release --locked -p kala-core --example cold_open -- --delta
cargo run --release --locked -p kala-core --example cold_open -- --under-writes
KALA_BENCH_WORKER_DELTA=1 cargo run --release --locked -p kala-core --example cold_open -- --under-writes
```
