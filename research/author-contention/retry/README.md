# Group commit retry, December 9, 2026

The archived prototype met all three original criteria on this retry. Eight-writer throughput rose 69%, the single-writer full-save p95 stayed within the 5% budget, and acknowledged edits recovered with distinct transaction IDs. This supports taking group commit forward for engineering review. Production at the time of this retry used one sync per commit. The subsequent implementation has its own [measurements and durability tests](../production/README.md).

## Paired replication

The engine revision, prototype, disk, Varrow fixture, transaction count and timeouts match the December 8 experiment. Each row below summarizes five pairs of release trials. Within each pair, the same executable ran 256 independent explicit Bolt transactions per mode on fresh copies of the world. The order alternated. Percentage changes are the medians of the five within-pair changes. Sync counts are medians per 256 commits. [Paired trials](paired.csv)

| Writers | Throughput change | Full-save p95 change | Journal syncs, ordinary → grouped |
|---:|---:|---:|---:|
| 1 | −2.4% | −2.6% | 256 → 256 |
| 2 | −3.2% | +3.9% | 256 → 256 |
| 8 | +69.2% | −36.9% | 256 → 131 |
| 32 | +72.4% | −39.0% | 256 → 122 |

All five eight-writer pairs gained throughput (64–77%). At one writer the full-save p95 changes were +1.7%, −17.4%, +5.2%, −2.6% and −3.6%. The median passed the 5% latency budget. Four of the five individual runs passed it. At two writers, throughput fell slightly and the number of syncs stayed at 256. The comparison used loopback TCP and real journal syncs on ext4 in WSL2.

## Within-session diagnostic

One client alternated ordinary and grouped dispatch in four-edit blocks (ABBA, reversed to BAAB on alternate repetitions). Each of ten fresh worlds received the same 256 edits at tick 45. Each path handled 128 edits per world on the same connection. The test captured the four client round trips (BEGIN, RUN, PULL and COMMIT), server snapshot-open time, private writer-open time, lock acquisition and journal sync time for each save. It checked one real journal sync per edit, the distinct transaction count, and all final values after reopen.

The outer server timer covers the COMMIT dispatch through its return. An inner timer covers the native owned transaction's commit. Their difference includes the registry lookup, queue bookkeeping and reply on the grouped path, plus timer overhead and any thread descheduling between the two measurements. The two timers also cover ordinary dispatch as a control. The per-edit instrumentation ran only in the diagnostic. The paired replication used the archived code without these extra timers.

| Single-writer timing | Ordinary p95 | Grouped p95 |
|---|---:|---:|
| Full save | 10.376 ms | 10.110 ms |
| BEGIN round trip | 2.661 ms | 2.667 ms |
| RUN round trip | 2.455 ms | 2.586 ms |
| PULL round trip | 0.182 ms | 0.182 ms |
| COMMIT round trip | 5.552 ms | 5.531 ms |
| Journal sync inside COMMIT | 5.032 ms | 4.985 ms |
| Server dispatch outside native commit | 2.80 µs | 16.63 µs |

Each column is the median of ten per-world nearest-rank p95s. Comparing the paths within each world first gives a median full-save change of −0.7%, with eight of ten worlds inside the 5% slowdown budget. Each phase has its own p95, so the phase rows need not add up to the full-save row. [Per-edit timings in nanoseconds, gzipped CSV](solo.csv.gz)

Among the seven slowest saves per mode in each world, COMMIT took the longest in 63 of 70 ordinary saves and 59 of 70 grouped saves. Within those COMMIT-dominated saves, the median share of the COMMIT round trip spent in journal sync was 93% for both paths. Every single-writer edit incurred one sync and one private writer open. The extra dispatch time at p95 was about 14 µs, against roughly 10 ms for a slow full save. The December 8 increase of 15.8% did not recur in either retry measurement. Variation in I/O on the shared host is a plausible explanation. The December 8 data lacks per-edit timings to establish its cause.

## Controls and recovery

All forty paired trials and all forty ordinary explicit/auto-commit control trials completed on their first attempt. Each trial verified the 256 commits and their final values on reopen. Holding Greg's pessimistic reservation for 500 ms raised median save time from 6.2 to 507.4 ms for Greg and from 6.6 to 505.7 ms for Mara. Both Greg correction orderings passed. The separate process-death test recovered two acknowledged transactions with distinct IDs after one sync and excluded the conflicting edit. Failed syncs, power loss and waking queued clients after a leader panic still need coverage before rollout. [Control trials](baseline.csv) · [Reservation timings](reservation.csv)

## Reproduce

Run from the repository root. Each command runs a separate test process. Run timing tests sequentially on the same disk. The first two patches reproduce the original paired workload. The third adds the within-session timers.

```bash
study="$(pwd)/research/author-contention"
work="$(mktemp -d)"
git worktree add --detach "$work/kala" fd84f207f5c05a91f6bde28f1530308275c63693
cd "$work/kala"
git apply "$study/baseline.patch"
git apply "$study/group-commit.patch"
cargo test --release --locked -p kala-bolt --test author_contention greg_correction
cargo test --release --locked -p kala-bolt --test author_contention acknowledged_group
cargo test --release --locked -p kala-bolt --test author_contention compare_groups -- --ignored --exact --nocapture > paired.log 2>&1
cargo test --release --locked -p kala-bolt --test author_contention measure -- --ignored --exact --nocapture > baseline.log 2>&1
git apply "$study/retry/solo.patch"
cargo test --release --locked -p kala-bolt --test author_contention interleaved_solo -- --ignored --exact --nocapture > solo.log 2>&1
rg '^(sample|reservation),' paired.log baseline.log
rg '^solo,' solo.log
```
