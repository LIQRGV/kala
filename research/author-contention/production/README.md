# Production group commit, December 9, 2026

The explicit optimistic Bolt path met the original performance criteria on the development host. Five paired trials compared the integrated queue with a direct native commit. Each trial acknowledged 256 independent edits and verified the transaction count and every value after reopening the Varrow fixture. All twenty trials completed on their first attempt. [Raw samples](paired.csv)

| Simultaneous writers | Median paired throughput change | Median paired full-save p95 change | Journal syncs per 256 saves, ordinary → grouped |
|---:|---:|---:|---:|
| 1 | +4.0% | −9.9% | 256 → 256 |
| 8 | +78.1% | −33.8% | 256 → 133 |

The test alternated which path ran first. Throughput improved in all five eight-writer pairs (29–104%). One-writer latency varied across pairs (−42.0% to +2.0%). Each percentage in the table is the median of changes within pairs. Sync counts are separate medians for each mode. These measurements cover loopback TCP on one WSL2 ext4 disk.

The idle queue uses the ordinary commit immediately. With pending writers, the oldest caller takes up to eight ready requests. The group waits for the journal's writer turn, respecting checkpoint publication priority and the shortest member lock budget. An earlier implementation tried the journal lock once and fell back to individual commits when another writer was opening its private handle. It used a median of 155 syncs at eight writers. Waiting for the lock brought this to 133 in the next five-pair run. The final run, after carrying the caller’s remaining wait budget into native lock acquisition and checking journal identity before grouping, also used 133. The host was shared across these runs. [Immediate-lock trials](immediate-lock.csv) · [Wait-for-lock trials](wait-for-lock.csv)

Each accepted transaction retains a separate format-6 frame. The core tests compare grouped and serial journal bytes, reopen each acknowledged canon after killing the writer process, and simulate truncation inside and between frames. Failed writes, failed syncs and a panic just before sync exercise rollback. The Bolt queue test forces a leader panic with another caller waiting, checks deadline cancellation, and verifies the next writer can commit. Sudden physical power loss was not exercised.

## Reproduce

From the implementation checkout, use a disposable worktree for the release benchmark. The measurement patch adds a dispatch switch and counts successful journal syncs in both paths. The shipped server has neither probe.

```bash
study="$(pwd)/research/author-contention/production"
work="$(mktemp -d)"
git worktree add --detach "$work/kala" HEAD
cd "$work/kala"
git apply "$study/measure.patch"
cargo test --release --locked -p kala-bolt --test author_contention compare -- --ignored --exact --nocapture > paired.log 2>&1
rg '^sample,' paired.log
```

Run the regression tests from the implementation checkout.

```bash
cargo test --locked -p kala-core --test group_commit
cargo test --locked -p kala-bolt --lib registry::commit_queue
cargo test --locked -p kala-bolt --test transactions
```
