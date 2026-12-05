# Checkpoints and startup

Run `kala checkpoint WORLD.kala` to save a checkpoint at the committed tip. Run `kala doctor WORLD.kala` to verify each existing generation against a fresh replay of that journal prefix. Doctor reports an unusable generation as a `checkpoint_mismatch` warning and checks the journal independently. Backing up the journal preserves the entire history. Restoring the journal to another inode starts it with a full replay.

## Files and verification

Checkpoint format `KALACK02` accompanies journal format 6. The two generation slots are `WORLD.kala.checkpoint.0` and `WORLD.kala.checkpoint.1` alongside the journal. On Unix the writer creates owner-only files, and a reader accepts regular private files owned by its own effective user. Each generation contains these fields.

| Section | Contents |
| --- | --- |
| Header | Checkpoint and journal versions, Unicode folding and normalization versions, device and inode on Unix, covered transaction, entry count, byte range of its commit, chained CRC, SHA-256 digests for the covered bytes and checkpoint payload with metadata |
| Catalog | Node types and origins, versioned attribute definitions, world settings, entity handles, interned triples and the transactions that defined them |
| Indexes | Sorted forward, reverse, value, folded-value and latest-revision rows, precision, unindexed string table, tick counts and planner statistics |
| History | Original entries in author order and the current revision of each corrected fact |

Saving reads the journal prefix and compares its committed entries with the handle's history. The writer creates a private temporary file in the same directory, writes and syncs the complete snapshot, chooses a generation slot under the journal writer lock, atomically renames the file and syncs the directory on Unix. An interrupted publication can leave an unused temporary file. Opening considers only the two named generations.

On open, Kala tries the newest compatible generation, verifies the SHA-256 of the actual prefix and the covered metadata and payload, and decodes the stored history. It applies subsequent committed journal transactions using the ordinary replay and recovery rules. If neither generation verifies, Kala rebuilds the world from the journal. Readers still incur I/O proportional to the verified prefix and the size of the checkpoint. The reduction is in transaction decoding and index reconstruction.

Each immutable index segment has a row count followed by length-prefixed keys and typed values in byte order. The process keeps a contiguous key buffer and a row-offset table in memory. Point reads and lower bounds binary-search that table. Writes, replacements and deletions go into an in-memory B-tree. Scans merge both sources in key order and suppress deleted or superseded base rows. The next snapshot writes the merged stream. Historical reads, corrections and transaction-local reads use these same index operations.

## Reproducing the cold-open measurement

```sh
cargo run --release --locked -p kala-core --example cold_open
```

The harness generates two private disposable journals. The small world has 24 entities and 150 events. The campaign-sized world has 416 entities and 13,420 events across five-event transactions, using numeric values, unindexed prose and references. Each includes a retcon. For each journal it launches five fresh processes for full replay and five for checkpoint open. The first historical query must recover the original pre-retcon name or the run fails.

The CSV records log size, committed transactions after genesis, transactions semantically replayed, open time, first historical query time, and peak resident memory. Timers exclude world generation and process launch. Linux reports peak RSS in KiB from `/proc/self/status`. The OS page cache remains enabled across samples.

A local release run on Linux x86-64 (Intel i7-13650HX, ext4, Rust 1.100.0) produced these medians. Other workspace checks were running on the machine. Re-run on the deployment host for capacity planning.

| World and open path | Journal bytes | Replayed transactions | Open | First historical query | Peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: |
| Small, journal | 27,196 | 34 | 0.780 ms | 4 µs | 3,688 KiB |
| Small, checkpoint | 27,196 | 0 | 0.390 ms | 4 µs | 3,540 KiB |
| Campaign, journal | 2,333,179 | 2,688 | 52.673 ms | 9 µs | 18,140 KiB |
| Campaign, checkpoint | 2,333,179 | 0 | 18.877 ms | 10 µs | 13,124 KiB |
