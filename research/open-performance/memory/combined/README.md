# Writer delta and shared base together

Merge of `perf/checkpoint-writer-delta` into `perf/checkpoint-shared-base`. Median peak PSS in KiB, five paired trials, large world, WSL2, ext4, `taskset -c 2,4,6,8`. Raw rows are harness.csv and rotation.csv. The limit is 1.25× the writer alone.

| Case | Alone | During checkpoint | Ratio |
| --- | ---: | ---: | ---: |
| 1 world, delta from the writer image | 89,059 | 89,739 | 1.008× |
| 2 worlds, delta from the writer image | 175,823 | 177,067 | 1.007× |
| 1 world, delta through a second handle | 89,067 | 94,267 | 1.058× |
| 2 worlds, delta through a second handle | 175,819 | 186,175 | 1.059× |
| 1 world, full rotation | 89,059 | 95,155 | 1.068× |
| 2 worlds, full rotation | 175,819 | 187,883 | 1.069× |
| 1 world, second-handle delta right after a rotation | 89,059 | 179,751 | 2.02× |
| 2 worlds, second-handle delta right after a rotation | 175,819 | 352,639 | 2.01× |

The last two rows are the benchmark's own arm, which keeps the old writer and opens a second handle. Bolt drops the cached writer after a rotation fallback (`release_writer()`), and explicit Bolt commits now adopt their writer (`adopt_writer()` in `kala-bolt`) so writer-only explicit workloads also take the writer-image delta path without opening a second handle (verified in `checkpoints::tests::explicit_commit_adopts_writer_for_zero_open_delta_checkpoint_and_releases_on_rotation`).

Repeat run of `memory/run.py` on WSL2 ext4 (`taskset -c 2,4,6,8`, five trials per case; raw rows in `recheck.csv`):

| Case | Alone peak PSS (KiB) | During checkpoint (KiB) | Ratio |
| --- | ---: | ---: | ---: |
| 1 world, delta from the writer image | 89,139 | 89,699 | 1.006× |
| 2 worlds, delta from the writer image | 175,145 | 176,406 | 1.007× |
| 1 world, delta through a second handle | 89,159 | 94,367 | 1.058× |
| 2 worlds, delta through a second handle | 175,151 | 185,651 | 1.060× |
| 1 world, existing reader | 93,951 | 94,739 | 1.008× |

All non-rotation scenarios remain well under the 1.25× limit on this host; a repeat on Ubuntu is still needed before marking 7.2 closed across hosts.
