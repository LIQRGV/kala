# Archive a world and recover through a transaction

A base is an immutable copy of one world journal at a known committed transaction. Segments contain the exact commits that followed, including schema changes, retractions and corrections. The recovery target is a per-world transaction number. Story time and wall-clock time can each differ from that order.

Create a private archive directory. For example, if `kala info worlds/story.kala` reports tx 40, capture that base with the following commands. If another write lands before the base capture, check the new transaction number and retry.

```sh
install -d -m 0700 archives
kala recover worlds/story.kala --through 40 -o archives/base.kala
```

After further commits, run the first export. For subsequent exports, pass the preceding segment as the anchor. The output path must be new. A caught-up export reports that the archive is current and creates no file.

```sh
kala archive worlds/story.kala --after archives/base.kala -o archives/first.seg
kala archive worlds/story.kala --after archives/first.seg -o archives/second.seg
```

To recover through tx 57, supply the base and segments in order. Recovery checks their transaction IDs and chained checksums, replays the resulting world, and publishes the new file atomically. Supplying the same segment twice is safe. The target must be present in the supplied history and at least as recent as the base.

```sh
kala recover archives/base.kala archives/first.seg archives/second.seg \
  --through 57 -o restore/story.kala
kala doctor restore/story.kala
```

Create the destination directory first. The destination filesystem must support hard links. Recovery and export reserve their output names without replacing existing files. Keep the base and all required segments together in trusted storage. Each segment carries SHA-256 hashes of its predecessor history and its own header and contents. Individual transactions also carry Kala’s native chained checksums. Export and recovery write owner-only files on Unix. Recover an accounts database into a private directory under the name `system.kala`.

## Maintain a local archive directory

To start an archive, point Kala at a new private directory. The first pass captures the current committed journal as `base.kala`. Later passes add segments named by their first and last transaction. Use `--follow` for continuous coverage.

```sh
kala archive worlds/story.kala --directory history/story --follow
```

Create the parent directory first. Each archive directory belongs to one world and one archiver at a time. Kala writes a segment and syncs it before advancing `cursor.json`. Restarting the command verifies the base, the segment chain, and the cursor. A restart also adopts a complete, verified segment left by an interrupted cursor update. Copy the cursor as well as the base and segments when moving the archive. To restore, supply `base.kala` and the numbered segments in filename order to `kala recover`.

## Serve one asynchronous standby on Unix

Use a dedicated local service directory, a separately provisioned local accounts database, and a read-only mount of the primary's journal directory. The mount must support coherent reads and Kala's file locks. Give the standby service read access to the selected primary journal and write access to its local service directory. Keep application users outside that directory. The source journal must already exist; the selected file in a new standby directory must be absent.

```sh
kala config set standby replication async-standby
kala serve standby --read-only --default-db story --standby-from /mnt/primary-worlds
```

Check `kala config --help` for the settings interface. The server verifies and installs the first local journal before accepting connections. Every half second it checks for changes and, when needed, verifies the committed history and atomically publishes a fresh read-only image. Active readers can finish on the preceding snapshot. The private watermark and the local journal must stay together on restart. The Bolt write path and ordinary local Kala writers refuse writes to the replicated world. Manage accounts on the standby separately.

`event=standby_caught_up` records the sampled transaction and number applied. While the server is running, a missing mount, a failed read or diverging history emits `event=standby_refresh_failed` with the last applied transaction and unknown lag. The last good copy stays available. The next poll retries. Compare the transaction in `kala info` on the two hosts to measure lag. An asynchronous standby can lag behind primary commits. After the initial cold verification (or whenever the primary inode changes), steady-state polls read and hash only newly committed bytes past the watermark, validate them in memory against a cached standby world, and durably append them in place under the local journal's lock while keeping mode `0o400` and before advancing the watermark. If an in-place append fails after writing partial bytes, it truncates back to the verified offset; on restart or primary replacement, full-prefix verification resumes automatically. Operator-controlled archive recovery into a fresh world is available independently of the standby.

```sh
cargo run --release --locked -p kala-bolt --features test-hooks --example standby_refresh
```

Measured on Linux x86-64 (WSL2, ext4, Rust 1.100.0) over 21 single-commit updates on a 12,587,369-byte primary journal (`initial_tx=2236`, 1 warm-up commit outside timers):

| Local standby refresh | Median latency (µs) | p95 latency (µs) | `/proc/self/io` `wchar` per refresh (B) |
| --- | ---: | ---: | ---: |
| Before (full copy + replay) | 151,926 | 163,208 | 12,588,632 |
| After (incremental append + validate) | 8,504 | 10,296 | 229 |
