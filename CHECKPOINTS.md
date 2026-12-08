# Checkpoints and startup

Run `kala checkpoint WORLD.kala` to save a checkpoint at the committed tip. Run `kala doctor WORLD.kala` to verify each existing generation against a fresh replay of that journal prefix. Doctor reports an unusable generation as a `checkpoint_mismatch` warning and checks the journal independently. Backing up the journal preserves the entire history. Restoring the journal to another inode starts it with a full replay.

## Files and verification

Checkpoint format `KALACK04` accompanies journal format 6. The two generation slots are `WORLD.kala.checkpoint.0` and `WORLD.kala.checkpoint.1` alongside the journal. On Unix the writer creates owner-only files, and a reader accepts regular private files owned by its own effective user. Each generation contains these fields.

| Section | Contents |
| --- | --- |
| Header | Checkpoint and journal versions, Unicode folding and normalization versions, device and inode on Unix, covered transaction, entry count, byte range of its commit, chained CRC, SHA-256 digests for the covered bytes and checkpoint payload with metadata |
| Catalog | Node types and origins, versioned attribute definitions, world settings, entity handles, interned triples and the transactions that defined them |
| Indexes | Sorted forward, reverse, value, folded-value, latest-revision and active adjacency rows, precision, unindexed string table, tick counts, committed changes of the latest tick, and planner statistics |
| History | Original entries in author order and the current revision of each corrected fact |

Saving reads the journal prefix and compares its committed entries with the handle's history. The writer creates a private temporary file in the same directory, writes and syncs the complete snapshot, chooses a generation slot under the journal writer lock, atomically renames the file and syncs the directory on Unix. An interrupted publication can leave an unused temporary file. Opening considers only the two named generations.

On open, Kala tries the newest compatible generation, verifies the SHA-256 of the actual prefix and the covered metadata and payload, and decodes the stored history. It applies subsequent committed journal transactions using the ordinary replay and recovery rules. If neither generation verifies, Kala rebuilds the world from the journal. Readers still incur I/O proportional to the verified prefix and the size of the checkpoint. The reduction is in transaction decoding and index reconstruction.

Each immutable index segment has a row count followed by length-prefixed keys and typed values in byte order. The process keeps a contiguous key buffer and a row-offset table in memory. Point reads and lower bounds binary-search that table. Writes, replacements and deletions go into an in-memory B-tree. Scans merge both sources in key order and suppress deleted or superseded base rows. The next snapshot writes the merged stream. Historical reads, corrections and transaction-local reads use these same index operations.

## Reproducing the cold-open measurement

```sh
cargo run --release --locked -p kala-core --example cold_open
cargo run --release --locked -p kala-core --example cold_open -- --large
```

The harness generates private disposable journals. The small world has 24 entities and 150 events. The campaign-sized world has 416 entities and 13,420 events. `--large` adds a 2,000-entity world with 120,000 events. The fixtures use numeric values, unindexed prose and references in five-event transactions. Each includes a retcon. For each journal the harness launches five fresh processes for full replay and five for checkpoint open. The first historical query must recover the original pre-retcon name or the run fails.

The CSV records log size, committed transactions after genesis, transactions semantically replayed, open time, first historical query time, and peak resident memory. Timers exclude world generation and process launch. Linux reports peak RSS in KiB from `/proc/self/status`. The OS page cache remains enabled across samples.

A local release run on Linux x86-64 (Intel i7-13650HX, ext4, Rust 1.100.0) produced these medians. Re-run on the deployment host for capacity planning.

| World and open path | Journal bytes | Replayed transactions | Open | First historical query | Peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: |
| Small, journal | 27,196 | 34 | 0.390 ms | 2 µs | 3,780 KiB |
| Small, checkpoint | 27,196 | 0 | 0.245 ms | 2 µs | 3,700 KiB |
| Campaign, journal | 2,333,179 | 2,688 | 34.695 ms | 5 µs | 18,916 KiB |
| Campaign, checkpoint | 2,333,179 | 0 | 12.721 ms | 6 µs | 13,600 KiB |
| Large, journal | 20,834,428 | 24,004 | 455.613 ms | 9 µs | 142,148 KiB |
| Large, checkpoint | 20,834,428 | 0 | 110.637 ms | 7 µs | 90,224 KiB |

## Checkpointing during commits

```sh
cargo run --release --locked -p kala-core --example cold_open -- --under-writes
cargo run --release --locked -p kala-core --example cold_open -- --under-writes-unpaced
```

Each of five pairs starts from independent copies of the same campaign or large world. The harness creates a checkpoint and then appends a fixed tail of 200 or 1,000 commits respectively. A fresh child opens the writer and measures its resident memory. A worker opens the same journal read-only and calls `World::checkpoint` while the writer commits one numeric event per transaction. The paired writer-only child runs for the same measured window. The paced workload allows one commit attempt every 5 ms at most. The unpaced workload starts the next commit as soon as the last one finishes.

The CSV reports the worker's total window, the portion spent opening the world, checkpoint status, commit count and latency, and process RSS on Linux. The window includes worker teardown. `world_locked` records a worker lock timeout. Each commit latency includes the full native auto-commit call. Percentiles are computed within a sample, so interpret them alongside the commit counts. The benchmark models one native writer and one checkpoint worker sharing a process and journal.

In the paced run on the same host, all ten checkpoints succeeded. These are medians of the five samples per case.

| World | Worker window | Worker open | Peak RSS, writer only → with worker | Commit p95, writer only → with worker | Commits per checkpoint sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| Campaign | 31.5 ms | 13.7 ms | 13.5 → 23.6 MiB | 2.87 → 3.12 ms | 7 |
| Large | 279.5 ms | 137.4 ms | 89.0 → 175.4 MiB | 2.78 → 4.47 ms | 52 |

The campaign windows contain few writes, so their p95 values are effectively sample maxima. The large-world comparison shows nearly twice the peak process memory with the worker active.

With unpaced writes, all ten recorded checkpoint samples completed. The median worker window was 4.17 s for the campaign and 3.14 s for the large world. The large-world windows ranged from 1.90 to 7.39 s. An initial unpaced pilot stopped with `WorldLocked`, which prompted adding the status column. These runs associate writer saturation with slow checkpoint completion. The current timings group shared-lock and publication-lock waits together with the work done by `World::checkpoint`.

## Full checkpoint and cumulative delta experiment

The native baseline measures the first full snapshot, then compares publishing a new full generation with keeping the base and replaying 20 or 2,000 commits.

```sh
cargo run --release --locked -p kala-core --example cold_open -- --checkpoint-baseline
```

A research build persisted the derived index changes since a fixed base. On the 2,000-commit tail it wrote 0.61 MB in 50 ms, compared with 61.67 MB in 163 ms for a new full generation. Both opened in about 143 ms. The report includes the base-only control, writer measurements and the reproducible prototype. [Cumulative delta experiment](research/checkpoint-delta/README.md)
