# Bolt writer contention

## Decision

The December 8 experiment kept the existing optimistic commit path and archived the prototype and its probes as patches. Group commit helped concurrent Bolt authors substantially on this disk. The prototype missed the single-writer latency budget in those paired trials.

The December 9 retry passed the original criteria. Eight-writer throughput rose 69%, single-writer full-save p95 fell 2.6% in the paired trials, and a second test alternating paths on one connection found a 0.7% reduction. This qualified explicit optimistic Bolt writes for production implementation. [Retry measurements and reproduction](retry/README.md)

The integrated Bolt path groups up to eight ready optimistic commits per world. Its five-pair release check found 78.1% higher eight-writer throughput and a 9.9% reduction in single-writer full-save p95. [Production measurements and durability tests](production/README.md)

## Workload

All measurements used the format-6 journal from Kala commit `fd84f207f5c05a91f6bde28f1530308275c63693`, release optimization, local TCP sockets, and disposable Varrow worlds on ext4 in WSL2. The host had an i7-13650HX, 20 logical CPUs and Rust 1.100. Other processes shared the host and disk. Times include local Bolt protocol and server costs. An author working across a network would also pay network latency.

Each trial opens its connections and seeds 32 existing characters with eight integer attributes at tick 0. The clients then submit 256 single-edit transactions, all at story tick 45. Each edit changes one existing value from 0 to 1 via `:set`, which reads that character's attribute to determine what to retract. Each character belongs to one client throughout a trial. Both the edits and the resulting state are identical at 1, 2, 8 and 32 clients. Each trial verifies the transaction count and all 256 values on an independent reopen. Any unexpected conflict, timeout or lost edit fails the trial.

The explicit path sends BEGIN, RUN, PULL and COMMIT. The auto-commit control sends the same one-statement write using RUN and PULL. Connections are persistent and the timed workload uses TCP_NODELAY. The server allows 64 explicit write slots so one benchmark account can occupy 32. Each test finishes below the automatic checkpoint size and age thresholds. Client authentication, fixture creation, connection setup, reopen verification and shutdown are outside the timed interval.

## Metrics

The CSVs contain each trial. `save_p95_us` covers the full client transaction through its last response. `ack_p95_us` measures the explicit COMMIT round trip or the auto-commit RUN round trip. Both percentiles use nearest rank. Throughput is acknowledged transactions divided by elapsed wall time. Latencies in the results tables are medians of per-trial p95s.

The storage probe times actual journal `sync_data()` calls. `exclusive_lock_wait_ns` includes taking the in-process turn and the OS journal lock, including during open. `writer_open_ns` times the private writable open. `reader_open_ns` times read snapshot opens. `cached_writer_wait_ns` times the Bolt auto-commit writer mutex. Open times include any waits inside the opens. Durations from concurrent clients overlap, so adding the columns would overstate wall time.

## Correctness cases

The Greg case records a departure at 50 and an encounter based on reading Greg at the inn at 45. Moving the departure to 40 before the encounter commits causes an optimistic conflict. Retrying sees Greg has left. When the encounter commits first, the correction can commit next, and reopening the earlier canon still shows Greg at the inn.

A separate subprocess test prepares three transactions at the same starting canon. Two read and write Greg's alias, one reads and writes Mara's. The group accepts two, refuses the conflicting Greg edit and performs one real journal sync. The child reports the two commit IDs. The parent kills it, opens the journal and checks all three canons and the absence of the refused edit. This tests process death after acknowledgment. Power-loss behavior was outside this test.

## Reservation scope

The lock holder explicitly begins a pessimistic transaction, reads Greg's location, holds the transaction for 500 ms, then commits. On a second connection, the waiting writer edits either Greg or Mara, playing the role of Bea. The control runs the same save with no lock holder. Five repetitions produced the following median end-to-end save times.

| Waiting writer | No reservation | Greg reserved |
|---|---:|---:|
| Edits Greg | 16.1 ms | 513.7 ms |
| Edits Mara | 10.6 ms | 510.4 ms |

The reservation is world-wide. An entity-scoped reservation would address this wait for Mara. The ordinary optimistic trials below show whether Ada and Bea need a change for independent edits. The frequency of explicit reservations in real authoring sessions is unknown.

## Independent writes on the baseline

| Bolt clients | Explicit commits/s | Explicit save p95 | Time spent in journal sync as % of wall time | Auto-commits/s |
|---:|---:|---:|---:|---:|
| 1 | 44 | 54 ms | 30% | 134 |
| 2 | 58 | 58 ms | 47% | 88 |
| 8 | 53 | 346 ms | 68% | 105 |
| 32 | 66 | 791 ms | 73% | 100 |

All 10,240 baseline edits committed with zero conflicts. Each cost one sync. At eight clients the 256 explicit edits opened 256 private writable handles, while the warm auto-commit path used the cached writer. Actual time spent in journal sync justified trying group commit. The two Bolt paths also perform different amounts of replay and use different numbers of network round trips. [Baseline samples](baseline.csv)

## Group commit experiment

On explicit optimistic COMMIT, a session submits its ready transaction to the world's queue. The first session proceeds immediately. The next leader takes up to eight requests already waiting. Under one journal writer turn each transaction validates its reads against the durable prefix and any earlier accepted frames in that group. The leader buffers the format-6 frames in memory, appends them and waits for one successful sync before releasing the replies. Each accepted transaction keeps its own transaction ID, checksum and bookmark. Auto-commit and pessimistic writes used their ordinary paths.

Each baseline/prototype pair used the same executable and fresh copies of the same fixture. The prototype flag selected the grouped COMMIT path. The order alternated by repetition. The retention criteria were 20% more throughput with eight writers, single-writer p95 latency within 5% of baseline, and recovery of acknowledged transactions with distinct IDs. For the paired effects below, divide the prototype measurement by the baseline from the same repetition and take the median percentage change over five repetitions.

| Writers | Syncs for 256 edits, baseline → grouped (medians) | Paired commits/s change | Paired full-save p95 change | Paired COMMIT-ack p95 change |
|---:|---:|---:|---:|---:|
| 1 | 256 → 256 | 0% | +15.8% | −7.8% |
| 2 | 256 → 256 | +58% | −15% | −22% |
| 8 | 256 → 135 | +97% | −43% | −52% |
| 32 | 256 → 102 | +76% | −55% | −82% |

Eight writers shared a sync in every repetition. Across the five pairs, throughput changes were +107%, +53%, +266%, −20% and +97%. At two writers every measured group run still issued 256 syncs, so its timing gain cannot be attributed to sharing syncs. For one writer the end-to-end p95 changes were +16%, −9%, +128%, −76% and +61%. Taking the two modes' p95 medians separately gives 117.7 ms for baseline and 107.7 ms for the prototype. This disagreement and the variation in private-handle open times make the size and cause of any solo regression uncertain. The paired result failed to establish the agreed latency guardrail. [Paired samples](paired.csv)

Two additional eight-client attempts ended early at the five-second timeout, first in the grouped path (repetition 4), then in the ordinary path (repetition 5). The client helpers also have a five-second socket timeout. Both attempts ran while the host showed disk I/O pressure. The affected pairs were restarted from fresh fixtures with the same limits. The table uses complete pairs. These attempts are evidence that either path can miss its timeout on this host. The throughput figures apply to completed trials.

The prototype was evaluated for explicit Bolt writes on one WSL2 disk. Auto-commit grouping, power loss, failed storage flushes and production recovery of queued callers after a leader panic were outside the prototype verification.

## Reproduce

From a checkout with the baseline commit available, run the following commands. The archive keeps benchmark instrumentation out of normal builds. The tests create their own disposable worlds under the system temporary directory. Run the timing tests one at a time.

```bash
study="$(pwd)/research/author-contention"
work="$(mktemp -d)"
git worktree add --detach "$work/kala" fd84f207f5c05a91f6bde28f1530308275c63693
cd "$work/kala"
git apply "$study/baseline.patch"
cargo test --release --locked -p kala-bolt --test author_contention greg_correction
cargo test --release --locked -p kala-bolt --test author_contention measure -- --ignored --nocapture > baseline.log 2>&1
git apply "$study/group-commit.patch"
cargo test --release --locked -p kala-bolt --test author_contention acknowledged_group
cargo test --release --locked -p kala-bolt --test author_contention compare_groups -- --ignored --nocapture > paired.log 2>&1
rg '^(sample|reservation),' baseline.log paired.log
```
