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
