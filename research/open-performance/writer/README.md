# 7.3. Writer latency during delta checkpoints

Seven alternating-order pairs on ext4 / WSL2, pinned to CPUs 2,4,6,8. Each arm makes 400 real, individually synced commits with a minimum overall interval of 5 ms. The worker repeatedly opens an independent reader and publishes incremental checkpoints throughout the arm. The harness validates the delta magic after every publication. Both arms start on the same journal inode restored to the same tail. This exercises a busy worker more often than the default Bolt growth trigger.

| World | Commits per arm across 7 trials | Successful delta publications | Worker p95 / alone p95, median paired ratio (range) | Trials within 1.5× |
| --- | ---: | ---: | ---: | ---: |
| Campaign | 2,800 | 685 | 1.18× (1.07–1.33×) | 7 / 7 |
| Large | 2,800 | 108 | 1.01× (0.90–3.62×) | 6 / 7 |

No operational trial returned world_locked. Large trial 6 took 8.438 ms worker-on p95 versus 2.331 ms alone. Trial 7 saw 9.594 ms with the worker and 6.920 ms without. The source of the latency spike was not captured. **Keep 7.3 open** because one matched pair exceeded the threshold. The median alone hides this case. Raw trial p50/p95/max and worker counts are in samples.csv.

The earlier failed run spent 5,222,818 µs in the worker including 222,732 µs opening the reader, leaving 5,000,086 µs in checkpoint creation. Its timing matches the default five-second lock budget. Preflight polls for a shared OS lock while an author commit holds the exclusive lock through fsync. The later publication lock is reached only after the temporary checkpoint is synced. A separate controlled diagnostic held the journal's exclusive lock: the real save returned world_locked after 5,000,223 µs **before** the synced hook fired. Retrying on the same reader after releasing the lock succeeded. This identifies a mechanism consistent with the old sample; the old run did not identify the holder or record the stage. The injected failure is recorded separately in lock.csv.

Generate the private large journal as in the startup report. Run `taskset -c 2,4,6,8 python3 research/open-performance/writer/run.py target/release/examples/cold_open PATH --scratch EXT4_DIRECTORY`. The campaign journal is created internally. Standard output contains the matched trials and standard error contains the lock diagnostic.

The independent Ubuntu 24.04 run passed in all 14 pairs. Campaign ratios were 0.26–0.80× (median 0.36×), and large-world ratios were 0.64–0.83× (median 0.74×). The runner completed 888 publications and 11,200 writes including controls. The deliberate timeout reproduced before sync at 5,000,083 µs, and retry succeeded. A ratio below one describes the paired timings on this storage. The benchmark does not establish a causal benefit to writer latency. Across both hosts, 27 of 28 p95 pairs passed, with zero operational lock failures. The WSL2 miss remains in the checklist. [Ubuntu benchmark run](https://github.com/LIQRGV/kala/actions/runs/48538934532)

## Where the slow commits spend their time

`perf/checkpoint-phases` times each phase of a commit and of a checkpoint under `test-hooks`. Seven paired trials on the large world, WSL2, ext4, `taskset -c 2,4,6,8`, 400 commits per arm, the worker looping reader open plus delta publication. Raw rows are in phases.csv.

| Arm | Measure | p50 µs | p95 µs | max µs |
| --- | --- | ---: | ---: | ---: |
| alone | commit | 1,639 | 2,480 | 24,773 |
| alone | turn wait | 0 | 0 | 32 |
| alone | OS lock poll | 1 | 3 | 67 |
| alone | append | 4 | 8 | 60 |
| alone | sync | 1,568 | 2,414 | 24,677 |
| worker | commit | 1,708 | 2,843 | 42,395 |
| worker | turn wait | 0 | 1 | 4,236 |
| worker | OS lock poll | 1 | 4 | 1,105 |
| worker | append | 6 | 12 | 144 |
| worker | sync | 1,623 | 2,620 | 42,304 |

Paired p95 ratios were 0.37, 1.09, 1.03, **2.94**, 1.06, 1.06 and 1.09. One pair of seven exceeded the 1.5× limit, as in the earlier report, so **7.3 stays open**. In the first pair the writer-alone arm had the spike (6,098 µs p95).

Of 2,800 worker-arm commits, 91 took more than 1.5× the pooled alone p95. The journal `fsync` was the longest phase in 90 of them: 65 while the worker was opening its reader, 24 during a publication and one with the worker idle. One was a 4.2 ms wait for the publication turn. Lock waits do not explain the spike: the p95 turn wait is 1 µs and the p95 lock poll 4 µs. The reader open (median 107 ms, three times a publication) is where most slow syncs fall, and the alone arm shows the same sync tail without any worker (24.7 ms maximum).

What this does and does not establish: the delay is inside `sync_data`, and it coincides mostly with the worker reading and decoding the world. It does not show whether the cause is disk contention, CPU contention on the pinned cores or the host. A change that removes or shortens the reader open is the first thing to try; the lock handoff does not need changing for this. Ubuntu was not re-run.

Reproduce with `cargo build --release --locked -p kala-core --example cold_open --features test-hooks` and `taskset -c 2,4,6,8 python3 research/open-performance/writer/phases.py target/release/examples/cold_open LARGE.kala --scratch EXT4_DIR --raw phases.csv`.

### After the shared base and writer delta were merged

Same harness, host and pinning, on master `4b3f5e4` with these timers. Raw rows are in phases-shared-base.csv.

Paired p95 ratios were 1.24, 1.08, 0.90, 0.87, 0.88, 1.06 and 1.31: all seven pairs within the 1.5× limit, where one of seven exceeded it before. The worker's reader open fell from a median of 107 ms to 43 ms because it reuses the writer's decoded base, and it completed 186 cycles in the time it previously completed 98.

This is one host and one run, and the run was noisy: the writer-alone arm had a 66.8 ms commit and a 6.2 ms p95 in the last pair. Pooled worker p95 was 4,055 µs against 2,987 µs alone. Of 2,800 worker-arm commits, 116 took more than 1.5× the pooled alone p95, 114 of them with the journal `fsync` as the longest phase. The slow syncs are still there; the pairs pass because they are spread more thinly. **7.3 is not closed** until the 7-pair criterion also holds on Ubuntu and on a repeat here. The harness's worker arm still opens a reader each cycle, so the writer-image path, which opens none, is not what this measures.

### Measuring the writer-delta path (`--worker-mode writer-delta`)

Added `--writer-review writer-delta-phases` in `cold_open` and `--worker-mode writer-delta` in `phases.py`, and updated Bolt's `Registry::committed` (`Database::adopt_writer`) so explicit Bolt commits keep the cached writer available for `writer_delta_image` instead of reopening a second handle. Seven alternated pairs on WSL2, ext4, `taskset -c 2,4,6,8`, 400 commits per arm, `writer-delta` looping `checkpoint_delta_image(25)` + `publish()` (raw rows in `phases-writer-delta.csv`):

| Arm | Measure | p50 µs | p95 µs | max µs |
| --- | --- | ---: | ---: | ---: |
| alone | total_us | 2,855 | 4,733 | 38,152 |
| alone | TurnWait | 0 | 0 | 4 |
| alone | LockPoll | 1 | 4 | 37 |
| alone | Append | 4 | 8 | 429 |
| alone | Sync | 2,771 | 4,664 | 38,073 |
| worker | total_us | 3,040 | 5,857 | 84,213 |
| worker | TurnWait | 0 | 1,453 | 10,005 |
| worker | LockPoll | 1 | 3 | 1,105 |
| worker | Append | 5 | 12 | 1,210 |
| worker | Sync | 2,900 | 5,107 | 84,129 |

Paired p95 ratios were 1.33, 1.04, 1.32, 1.32, 1.46, 1.05 and **2.08** (6 of 7 within 1.5×; trial 7 was 3,438 µs alone vs 7,140 µs with worker). All 201 `delta_image` + `ok` cycles succeeded with zero lock failures (`delta_image` median 5,640 µs, `ok` median 58,736 µs). Of 2,800 worker-arm commits, 57 exceeded 1.5× pooled alone p95 (7,100 µs): 43 had `Sync` longest (`fsync` contention during publication) and 14 had `TurnWait` longest (handoff queueing as back-to-back publications ran 201 cycles without an intermediate reader open). Because one pair still reached 2.08×, **7.3 remains open**.

Reproduce with `cargo build --release --locked -p kala-core --example cold_open --features test-hooks` and `taskset -c 2,4,6,8 python3 research/open-performance/writer/phases.py target/release/examples/cold_open LARGE.kala --scratch EXT4_DIR --worker-mode writer-delta --raw research/open-performance/writer/phases-writer-delta.csv`.
