# 7.2. Checkpoint memory

Five paired trials per scenario, private large worlds on ext4, Linux under WSL2, i7-13650HX. Each world has one live writer, a full checkpoint and 1,000 committed tail edits. Both worlds in the two-world case are served in **one process**. Its two writers start together, and each launches an independent delta checkpoint. The shared-reader control preopens a current reader for the same writer. Every publication succeeded and the harness checked the delta file magic.

| Serving scenario | Alone median peak PSS | During delta median peak PSS | Paired peak ratio, min–max | Limit |
| --- | ---: | ---: | ---: | ---: |
| One writer-only world | 90,506 KiB | 178,710 KiB | 1.973–1.976× | 1.25× |
| Two writer-only worlds | 178,994 KiB | 355,078 KiB | 1.983–1.987× | 1.25× |
| One writer plus existing reader | 178,078 KiB | 178,610 KiB | 1.002–1.003× | Control |

**Keep 7.2 open.** Each fresh checkpoint reader holds another copy of the world's decoded state. Reusing a current reader keeps the additional footprint small. Serializing workers across worlds could limit simultaneous allocations, but a single writer-only world already exceeds the threshold.

The sampler reads process PSS from /proc/self/smaps_rollup about every 2 ms throughout the work. PSS gives shared pages proportional weight. These are sampled peaks and omit filesystem cache charged outside the process. A paced author commits every 5 ms per world; each worker arm runs through publication, and each control samples 400 ms of writes. The harness alternates order and restores each private journal's original tail before each run.

Build the cold_open example in release mode. Generate a private large journal with `--large-journal PATH`. Run `taskset -c 2,4,6,8 python3 research/open-performance/memory/run.py target/release/examples/cold_open PATH --scratch EXT4_DIRECTORY`. The input journal is copied, and journal truncation is confined to temporary copies. Raw observations are in samples.csv.

The independent Ubuntu 24.04 run measured one writer at 90,751 → 178,987 KiB and two concurrent writers at 179,307 → 355,707 KiB (median peak PSS). The existing-reader control measured 178,399 → 178,815 KiB. All deltas published. Both writer-only scenarios again exceeded 1.25×. [Ubuntu benchmark run](https://github.com/LIQRGV/kala/actions/runs/48538934532)
