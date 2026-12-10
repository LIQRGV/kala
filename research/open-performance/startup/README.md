# 7.1. Verified startup

Use a host- and fixture-specific regression limit. On this i7-13650HX the previous release measurements gave 120.4 ms for the baseline open and 34.5 ms for the payload digest. Their difference, rounded to 86 ms, plus a 10% repeat-run margin gives a provisional **95 ms overhead allowance**. For each cache condition compare the ordinary median open with the measured verification wall time plus this allowance. Also check paired baseline times. This is a benchmark bound for the 2,000-entity, 120,000-event full checkpoint. A deployment SLO needs a minimum supported machine and a world-size limit.

| Median of 9 fresh processes per cell, ms | Linux file pages warm | Linux file pages evicted |
| --- | ---: | ---: |
| Baseline ordinary open | 107.45 | 185.10 |
| Candidate ordinary open | 97.21 | 168.39 |
| Candidate ordinary range | 95.93–101.91 | 132.24–207.48 |
| Parallel verification wall time | 31.72 | 97.52 |
| Ordinary open minus verification | **65.49** | **70.87** |
| Profiled catalog decode | 2.82 | 2.85 |
| Profiled index decode and construction | 46.94 | 47.17 |
| Profiled correction chains and journal entries decode | 14.95 | 15.05 |

Both cache cases pass. Full verification, zero replay and the answers at the historical and current canon were checked. The 95 ms budget is provisional and fixed for future runs on this machine. The 30 ms universal startup target is retired.

The journal is 20,834,428 bytes and the checkpoint is 61,078,373 bytes. Verification reads each input and hashes them concurrently. The warm journal read / hash-loop medians were 1.75 / 9.30 ms, and the payload took 4.87 / 26.71 ms. With pages evicted the corresponding figures were 37.44 / 9.39 ms and 69.93 / 27.16 ms. These parallel durations overlap. The native index is deserialized directly; the index column includes its buffered reads and allocations. The component medians come from the instrumented binary. The main comparison uses ordinary binaries.

## Reproduce

Build the cold_open example in release mode on baseline 52e0805 and the PR. In a third disposable checkout at b7b78ee apply phases.patch and build the same example. Generate a private large journal with the PR example's `--large-journal PATH`, then run `--checkpoint-sample save-base PATH 0` on disk. Run `taskset -c 2,4 python3 research/open-performance/startup/run.py BASELINE ORDINARY PROFILED PATH`. The harness rotates binary order, alternates cache order and verifies page residency with mincore before every sample. Eviction targets only the two fixture files. The host is WSL2 on ext4; the Windows host and disk caches are uncontrolled. Run the same protocol on the target hardware before setting an absolute startup SLO.

On the independent Ubuntu 24.04 runner (4 vCPUs, Xeon 6975P-C), paired baseline / candidate ordinary medians were 138.80 / 128.84 ms warm and 155.49 / 142.67 ms after eviction. Verification took 39.46 and 52.79 ms, leaving 89.38 and 89.88 ms of overhead. Both observed overheads also fit the review host's 95 ms reference. The two hosts have different storage and CPU performance. Raw Ubuntu trials are in ubuntu.csv. [Ubuntu benchmark run](https://github.com/LIQRGV/kala/actions/runs/48538934532)
