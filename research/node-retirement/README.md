# Node retirement beside group commit, December 10, 2026

Node retirement and Bolt group commit were developed on separate branches and first met on `master` at `52e0805`. Neither branch tested the other. On the merged tree a commit group treats a retirement the way serial commits do, and the read cost of retirement stays within 10% of the pre-feature baseline.

## Retirement inside one commit group

Each member of a group is validated against the members accepted before it. The outcomes below come from `crates/kala-core/tests/group_retirement.rs`, which also checks that each group used exactly one journal sync.

| Group, in request order | Outcome |
|---|---|
| Retire a node at tick 55, then a fact on it at tick 70 | Retirement accepted, fact refused with `RetirementConflict` |
| A fact on a node at tick 70, then retire it at tick 55 | Fact accepted, retirement refused with `RetirementConflict` |
| Retire a node at tick 55, then a fact on it at tick 40 | Both accepted, with consecutive canons |
| Retire a node at tick 55, then a reference to it at tick 70 | Retirement accepted, reference refused with `RetirementConflict` |
| Retire a node, then a write that read the node among a hub's neighbors | Retirement accepted, dependent write refused with `Conflict` |
| An unrelated write, then the same dependent write | Both accepted |
| The first two retirements a world has seen | First accepted, second refused with `Conflict` |

The last row is a one-time cost. The first retirement in a world declares the built-in `kala_retired` attribute, and a second member that also declared it loses the optimistic check on that declaration. The refused retirement succeeds when repeated, and later retirements share a group.

The journal a group writes replays to the same indexes a checkpoint carries, and the canon before a grouped retirement still shows the node.

The tests drive `OwnedTxn::commit_group`, which the Bolt commit queue calls. Retirement through a Bolt session with several simultaneous writers was not exercised.

## Read and write cost on merged `master`

Release builds, in memory, pinned to one CPU. Medians of nine rounds after a discarded round, rotating the order of the four variants. 2,048 people and a hub with 1,024 live neighbors each way. The retired nodes are separate control nodes. The baseline is `9c911d0`, the last commit without retirement or group commit. Times in µs, with the ratio to baseline in brackets. [Raw samples](master.csv)

| Operation | Baseline | `52e0805`, 0 retired | `52e0805`, 1 retired | `52e0805`, 512 retired |
|---|---:|---:|---:|---:|
| Cypher count of 2,048 live people | 339 | 355 (1.05×) | 364 (1.07×) | 360 (1.06×) |
| Cypher count of 1,024 outgoing neighbors | 191 | 201 (1.05×) | 198 (1.04×) | 200 (1.04×) |
| Native lookup, 1,024 outgoing neighbors | 29.7 | 31.9 (1.07×) | 32.2 (1.08×) | 31.2 (1.05×) |
| Native lookup, 1,024 incoming neighbors | 24.6 | 25.3 (1.03×) | 26.9 (1.09×) | 26.6 (1.08×) |
| In-memory commit of 100 scalar writes | 185 | 181 (0.98×) | 199 (1.08×) | 201 (1.09×) |

Every operation is within 10% of the baseline. The commit case is a single ungrouped transaction, so it measures lifetime validation and not group commit. Disk commit latency and SNB throughput were not measured. The host was shared, and differences of a few percent between rows are within run-to-run noise.

## Reproduce

```bash
cargo test --locked -p kala-core --test group_retirement
cargo test --locked -p kala-core --test node_lifetime --test group_commit
cargo test --locked -p kala-cypher --test node_retirement
cargo build --release --locked -p kala-cypher --example retirement_reads
for retired in 0 1 512; do
  taskset -c 3 target/release/examples/retirement_reads "$retired"
done
```

Each run prints the retired count and the median nanoseconds of the five operations, in the table's order. For the baseline, copy the example into a checkout of `9c911d0` and build it there. `retirement_reads 0` compiles on that commit because the retirement is Cypher text.
