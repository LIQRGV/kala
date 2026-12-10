# 7.2. Two designs for checkpoint memory

Both designs were merged together in pull request #38; the combined measurements are in `combined/README.md`. This page records the comparison that preceded that choice.

Both branch from master `b662887`. Median peak PSS in KiB, five paired trials, large world, WSL2, ext4, `taskset -c 2,4,6,8`, measured by each branch's own harness with nothing else building. The limit is 1.25× the writer alone.

| | Writer delta (`perf/checkpoint-writer-delta`, `e09af2b`) | Shared base (`perf/checkpoint-shared-base`, `2837d1d`) |
| --- | --- | --- |
| Idea | The writer hands out an image of its tail; no second handle for a delta | The second handle reuses the base the writer already decoded |
| 1 world, delta (was 1.98×) | 89,121 → 89,892, **1.01×** | 89,075 → 94,083, **1.06×** |
| 2 worlds, delta (was 1.99×) | 176,089 → 177,709, **1.01×** | 175,811 → 185,855, **1.06×** |
| 1 world, full rotation (was 1.98×) | not fixed, about 1.98× (falls back to a fresh reader) | 89,075 → 95,171, **1.07×** |
| Delta right after a rotation | writer is reopened on the new base after the fallback | **2.0×** until the writer reopens (was 2.8×); nothing reopens it |
| 20,000-commit tail, delta | not measured | 1.22×, no baseline |
| Writer plus an existing reader, steady | unchanged (about 175 MiB) | about 94 MiB: the reader no longer costs a second copy |
| Safety check on publish | Changed: prefix hashed against the base digest, only the tail compared entry by entry, base payload rehashed. No longer catches an in-memory prefix that drifted after open | Unchanged: every entry compared, file verified on every open |
| File formats | unchanged | unchanged |
| Reader open during a checkpoint | removed for deltas | kept |
| Size | 13 files, +1,108 −156 | 29 files, +2,317 −109 (four new store modules) |
| Core structures touched | checkpoint and delta encoders, Bolt scheduler | `SnapshotMap`, journal entries, attribute counts, value table |
| Full gate, as reported by its agent | 4,511 passed, 0 failed | all 332 result lines ok, 0 failed |
| Known limits | explicit Bolt transactions leave the cached writer stale, so the old path runs until an auto-commit catches up; one metadata call and a blocking lock under the writer mutex; hold time and commit latency not measured | each handle's own overlay still grows with the tail; doctor decodes its own copy on purpose |

Neither closes 7.2 alone. Writer delta misses full rotations. Shared base misses the first delta after a rotation.

They are independent and can be combined: shared base covers rotations and readers, writer delta covers the common delta and removes the reader open that the latency report (`../writer/README.md`) links to most slow commits. With both, the remaining case is a long-lived writer after a rotation, which writer delta already handles by reopening it.

If only one: shared base. It keeps the every-entry check, covers both checkpoint kinds, and halves the steady memory of a served world with a reader. Its cost is a larger change to core containers, which the randomized model and a new property test cover. Writer delta is smaller and reaches 1.01×, but it needs the security review for the digest rule before merge.

Not done for either: Ubuntu runs, the Bolt driver suite, a review of the other design's code by a second reader. The per-branch raw data is `writer-delta.csv` on the first branch and `shared-base/` on the second.
