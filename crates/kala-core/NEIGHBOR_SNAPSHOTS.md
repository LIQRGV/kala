# Incrementally maintained neighbor snapshots

Keep this optimization opt-in for native callers who repeatedly enumerate a
busy endpoint at historical ticks. A four-tick departure correction in a
1,024-visitor world cost 4.49 µs with incremental maintenance, 218 µs with a
full rebuild, and 3.40 µs with ordinary indexes. A historical occupant lookup
went from 196 µs to 1.33 µs. Preparing this scope cost 218 µs, equivalent to
about two such reads.

## Use

Pass the story ticks where a snapshot is useful. The ticks may be irregular
or negative. This example prepares the visitors to Varrow and reads the
occupants at tick 46 from a pinned canon.

```rust
let canon = world.latest_tx();
world.prepare_neighbor_snapshots(
    varrow, "located_in", Direction::In, &[Tick(40), Tick(45), Tick(50)],
)?;
let occupants = world.at_canon(canon)
    .neighbors(varrow, "located_in", Direction::In, Tick(46))?;
```

One preparation covers one entity, relationship and direction on a world handle.
Use `Direction::Out` for the places a traveller visited. Matching enumeration
calls, including ref `lookup` and `as_of`, use the prepared data. Another
preparation replaces it, and `world.clear_neighbor_snapshots()` releases it.
The journal and checkpoint formats are unchanged. Reopened handles and detached
transaction-private views use the native indexes.

## What changes on a retcon

If Greg arrives at 40 and his departure moves from 48 to 43, his membership
changes at ticks 43 through 47. At commit Kala groups edits by partner. It
binary-searches for the first potentially affected snapshot, then checks that
partner against the final transaction state. At 45 it removes Greg. At 50 it
finds that both histories agree. All edits for Greg are now behind the search,
so every later snapshot can be reused. A test with 10,000 snapshots checks
that these are the only two probes. If a move crosses another visit, the
search continues as far as necessary to find agreement.

Between snapshots, Kala walks a date-ordered index of candidate partners.
It includes both the old and new dates of a correction. Each distinct
candidate in the intervening range gets one pair lookup at the requested
tick and canon. A snapshot retains its current membership and the changes
needed to recover its preceding membership. Reads at earlier canons than
that snapshot covers fall back to the ordinary indexes. This also handles
queries before preparation or outside the selected tick range.

## Measurement

```sh
cargo run --release --locked -p kala-core --example neighbor_snapshots
cargo test --locked -p kala-core --test neighbor_snapshots
cargo test --locked -p kala-core --lib moving_a_departure_probes
```

Measurements used Linux x86-64, Intel i7-13650HX, Rust 1.100.0, pinned to one
CPU. Each mode ran against an equivalent in-memory world. The harness rotated
mode order, discarded one warm-up round and reports medians of seven rounds.
Each round timed 24 commits alternating the departure dates, followed by a
separate read phase sampling eight story ticks. The rebuild timing includes
releasing the snapshots before each correction and preparing them again afterward. Ordinary and incremental
commits use the same validation and warning paths. The harness verifies sorted
neighbor and edge IDs against the ordinary engine at the initial, previous
and final canons.

All times below are microseconds per commit or per historical read. Most
fixtures have 1,024 distinct past partners. The busy place has about 30 visitors
at once. Snapshots are 50 ticks apart. The short move crosses one snapshot,
the one-tick move crosses none, and the long move spans 3,414 ticks. The batch
moves 16 departures in a single commit. The last workload revisits one partner
1,024 times.

| Workload | Ordinary write | Rebuild write | Patch write | Ordinary read | Patched read | Patched read at previous canon |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Busy place, four-tick move | 3.395 | 217.782 | 4.491 | 195.813 | 1.327 | 1.369 |
| Busy place, one-tick move | 3.353 | 227.172 | 4.015 | 196.187 | 1.461 | 1.432 |
| Four-tick move, 1,000 extra later snapshots | 3.619 | 266.594 | 4.434 | 190.965 | 1.292 | 1.388 |
| Busy place, long move | 3.547 | 235.385 | 9.587 | 185.178 | 1.381 | 1.479 |
| Busy place, batch of 16 | 52.432 | 327.264 | 58.399 | 189.164 | 1.369 | 1.621 |
| Traveller, distinct places | 3.622 | 188.388 | 3.938 | 195.251 | 0.281 | 0.319 |
| Traveller, cardinality one | 843.069 | 1,057.045 | 832.155 | 208.143 | 0.319 | 0.354 |
| Dense place, about 512 present | 4.007 | 1,125.431 | 4.907 | 222.737 | 27.33 | 28.704 |
| Repeated visits to one place | 3.037 | 177.51 | 3.447 | 0.348 | 0.209 | 0.233 |

The busy-place grid contained 213 snapshots with 6,144 member IDs in total.
Adding 1,000 empty snapshots beyond the final departure increased preparation
and storage. The correction still stops at the first agreement after the last
edit. The dense fixture needed more memory. It contained 104,857 member
IDs across 309 snapshots (about 819 KiB of ID payload before tree and allocator
overhead). Also budget for one event key per distinct in-range tick and partner,
and the most recent membership changes at each snapshot. Repeated corrections
to new dates add one event key each and remove none, so each prepared side may
add at most 4,096 keys after it is built (about 64 KiB of key payload). The
commit that exceeds this drops the preparation; reads then use the ordinary
indexes until the caller prepares again.

The reference model (`cargo test --locked -p kala-core --test model`) keeps a
preparation across its random commits and requires every prepared path to be
reached: each fallback reason, the exact, undo and event-walk reads, a patched
snapshot and an early stop. Disabling the patch step makes three model tests
fail. `cargo test --locked -p kala-core --test neighbor_snapshots` covers the
event allowance.

For the one-partner control, preparation took 150 µs.
It needed roughly 1,080 reads to recover that setup cost before accounting
for any writes. Cardinality-one travel also illustrates a limit on write gains.
The existing interval-overlap warning checks still run. These measurements
exclude filesystem sync, network latency and server contention.
