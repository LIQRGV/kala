# Writing a story world with Kala

Kala keeps both story time (ticks) and the history of your edits (canon
transactions). States last until you explicitly retract them. A correction changes
what canon says about an earlier entry, while keeping the older canon readable.

Use a built `kala` binary on your PATH. Start from the repository root with the
sample schema and world:

```sh
kala load crates/kala-core/tests/fixtures/varrow.yaml varrow.kala
```

The sample has 50 entities, 309 fact entries, latest canon tx#12 and latest tick
700. To start your own world, load a fixture containing just `schema` (node types
and attributes), optionally `entities`. Terminal writes can infer new attributes
and node types, or change the schema explicitly.

## Find neighbors and non-neighbors

```sh
kala neighbors varrow.kala edwin ally_of
kala neighbors varrow.kala edwin ally_of --non-neighbors CHARACTER
kala neighbors varrow.kala edwin ally_of --non-neighbors CHARACTER @-195 --canon 11
```

The second command lists every other character in the selected canon who has
no active alliance with Edwin. That includes former allies and characters who
have never had a recorded alliance. For a directed relationship, choose
`--out` (the default), `--in`, or `--both`. A bidirectional friendship counts
from either endpoint. Latest reads use indexed active edges in both directions.
Listing non-neighbors also visits the members of the chosen type. A past tick
or canon uses the relationship history visible at that point.

## Write a scene

Save this as `scene.edn`:

```clojure
[:at 800
 [:create :CHARACTER :nerys]
 [:assert :nerys :name "Nerys"]
 [:assert :nerys :located_in :varrow]]
```

```sh
kala transact varrow.kala scene.edn --json
kala repl varrow.kala --write
```

The three ops commit together at tx#13: Nerys is created, and two facts land at
800. JSON reports `changed: 2` and `declared: 0`, the new entity and edge IDs, and each fact's
`entries`. Save these entry IDs when you want to correct an edit later. Creating
an entity adds no fact entries, so its op reports `changed: 0` and its entity ID.

In the REPL, ask:

```clojure
[:find ?n ?p :at 800 :where [:nerys :name ?n] [:nerys :located_in ?p]]
```

The row is `"Nerys"  varrow`. The session takes the writer lock only while one
of its transactions commits, so other writers (a `kala transact` in a second
terminal) can commit while it is open, and its next command sees their commits.
Queries see commits immediately. A failed op
aborts its whole transaction; the error names the op, and the REPL stays open.

You can enter that same transaction vector directly in the write REPL. Use
`.json on` for JSON responses. Ticks default from the op's `:at`, then the form's
`:at`, then session `.at`, then the highest of the starting tick and the ticks already staged.
Always check the reported tick, especially when writing a prequel. Repeating an
already active fact is `0 changed`; asserting and retracting the same value at
the same tick is an error. Use finer ticks or `correct` to revise that moment.

For a move, retract the previous place and assert the next in one transaction.
If you only add the new place, both remain true: Kala accepts the draft and
reports an overlap warning. Ending the overlap later reports a resolved warning.
An optional `:precision :year` annotates a tick without changing its ordering.

### Record a state whose start is unknown

A was a zombie warrior at tick 70. The narrator later reveals A was dead
until a resurrection at tick 50. Record the two sides of that change together:

```clojure
[:at 50
 [:retract :a :life "dead" :unknown-start]
 [:assert :a :life "undead"]]
```

In the revised canon, `"dead"` holds before 50 and `"undead"` holds from 50.
The modifier applies to each individual state value, including relationships.
For example, if A and E became friends at 58 and an earlier friendship ended
at 55, write:

```clojure
[:retract :a :friend :e :at 55 :unknown-start]
```

When that value has no change at or before the end, Kala commits an inferred
assertion and the retraction together. A `during` query for the friendship
returns `{(-∞, 55), [58, ∞)}`. If the value already held, Kala uses the
recorded start. If it was already retracted, repeating the end changes
nothing. Ordinary `:retract` changes nothing for an unheld value. Events
keep their existing rule that they cannot be retracted in story time.

When the author learns they first became friends at 10, use the inferred
assertion's entry ID (the first of the two IDs in the write report).
For example, if that ID was 42:

```clojure
[:correct 42 :replace :at 10]
```

The revised canon gives `{[10, 55), [58, ∞)}`. Earlier canon still gives its
original answer at tick 9. The index places an unknown start at the first
representable tick and the journal tags its precision, so a real start at
that tick remains distinguishable. An inferred interval needs at least one
representable tick before its end. Use a build that understands
`:unknown-start` to open a journal that contains this precision tag.

## Ask questions about the sample world

Open a read-only session and pin the original fixture canon so your new scene
does not change the following reference answers:

```sh
kala repl varrow.kala
```

```text
.canon 12
```

Paste these ten queries into that session. An explicit `:canon` overrides the
session default. The complete text responses below are checked by
`crates/kala-cli/tests/guide.rs`. The queries also work with `kala query` on a
freshly loaded fixture.

1. Where was Edwin, and what was his name?

```clojure
[:find ?p ?n :at -260 :where [:edwin :located_in ?p] [:edwin :name ?n]]
```

```text
query at tick -260, canon tx#12: 1 row
  ?p  ?n
  varrow  "Edwin"
```

2. Who were Edwin's allies?

```clojure
[:find ?a :at -210 :where [:edwin :ally_of ?a]]
```

```text
query at tick -210, canon tx#12: 2 rows
  ?a
  greg
  tomas
```

3. Follow chains of alliances with a recursive rule.

```clojure
[:find ?b :at 600
 :rules [[(allied ?a ?b) [?a :ally_of ?b]]
         [(allied ?a ?b) [?a :ally_of ?x] (allied ?x ?b)]]
 :where (allied :edwin ?b)]
```

```text
query at tick 600, canon tx#12: 4 rows
  ?b
  edwin
  mara
  lisa
  tomas
```

4. Read Greg's location change points.

```clojure
[:find ?t ?p ?op :where [:greg :located_in ?p ?t ?op]]
```

```text
query at tick 700, canon tx#12: 5 rows
  ?t  ?p  ?op
  -100  carnath  :assert
  150  carnath  :retract
  200  varrow  :assert
  250  varrow  :retract
  601  ashford  :assert
```

5. Read the draft where Greg was in two places.

```clojure
[:find ?p :at 601 :canon 8 :where [:greg :located_in ?p]]
```

```text
query at tick 601, canon tx#8: 2 rows
  ?p
  varrow
  ashford
```

6. Read alliances before the retcon.

```clojure
[:find ?a :at -195 :canon 11 :where [:edwin :ally_of ?a]]
```

```text
query at tick -195, canon tx#11: 3 rows
  ?a
  greg
  mara
  tomas
```

7. Read the corrected canon.

```clojure
[:find ?a :at -195 :canon 12 :where [:edwin :ally_of ?a]]
```

```text
query at tick -195, canon tx#12: 2 rows
  ?a
  mara
  tomas
```

8. Find an alliance that ended between two ticks.

```clojure
[:find ?a :at -210 :where [:edwin :ally_of ?a] (not (at -200 [:edwin :ally_of ?a]))]
```

```text
query at tick -210, canon tx#12: 1 row
  ?a
  greg
```

9. Count distinct visitors to Varrow.

```clojure
[:find (count-distinct ?c) :where [?c :located_in :varrow ?t :assert]]
```

```text
query at tick 700, canon tx#12: 1 row
  (count-distinct ?c)
  10
```

10. Find overlapping intervals, not just matching change ticks.

```clojure
[:find ?c ?both
 :where (during [:edwin :located_in :varrow] ?ie)
        (during [?c :located_in :varrow] ?ic)
        [(!= ?c :edwin)]
        [(intersect ?ie ?ic) ?both]
        [(not-empty ?both)]]
```

```text
query at tick 700, canon tx#12: 5 rows
  ?c  ?both
  tomas  {[-300, -250)}
  hild  {[-270, -250)}
  osric  {[-300, -250)}
  v01  {[-300, -250)}
  v15  {[-300, -250)}
```

`.quit` ends the session. A history tick variable sees only change points;
for "at the same time", use `during` and `intersect` as in the last example.
`or` combines branches with the same variable set; `(and ...)` groups multiple
clauses inside a branch. A sixth history position binds precision as a keyword:
`[?e :name ?v ?t ?op ?prec]`. `:exact` is the default precision.

## Replace a value and rerun a script

Start on a fresh copy of the sample world. Greg is in Varrow from tick 200
until tick 250, so moving him at 225 replaces one held location with another.
Put this in `move.edn`:

```clojure
[:set :greg :located_in :ashford :at 225]
```

```sh
kala transact varrow.kala move.edn
kala history varrow.kala greg located_in
```

The write reports `2 changed` with no overlap warning: one explicit Varrow
retraction and one Ashford assertion, both at 225. History keeps the existing
change points too, including the later Varrow retraction at 250. Running the
same set again reports `0 changed`. Reads at 224 still put Greg in Varrow.

For a script you can rerun, put this in `rerunnable.edn`:

```clojure
[:at 800 [:create :CHARACTER :kael2 :if-missing] [:assert :kael2 :name "Kael"] [:assert :kael2 :located_in :varrow]]
```

```sh
kala transact varrow.kala rerunnable.edn
kala transact varrow.kala rerunnable.edn
```

The first run creates Kael. The second reports `exists`, `0 changed` and
`nothing committed`; it appends no log entries. A handle belonging to another
node type is an error. For several aliases, use a vector with `:set`; `[]`
clears the set. Use `:assert` when you only want to add one member.

## Two terminals, one world

You don't have to close a write session to write from somewhere else. Kala
takes the world's writer lock only while one transaction commits, so two
terminals (or a session and a script) can work on the same file. Start on a
fresh copy of the sample world and open a write session in the first terminal:

```sh
kala repl varrow.kala --write
```

Leave it open. In the second terminal, put a new arrival in `arrival.edn`:

```clojure
[:at 900 [:create :CHARACTER :ilse] [:assert :ilse :located_in :varrow]]
```

```sh
kala transact varrow.kala arrival.edn
```

It commits as tx#13 (`form 1: committed tx#13: 1 changed`) although the session
is open. Back in the first terminal, the session catches up before every
command, so it already knows Ilse:

```clojure
[:find ?p :at 900 :where [:ilse :located_in ?p]]
```

The row is `varrow`. Now move her from the session:

```clojure
[:set :ilse :located_in :ashford :at 910]
```

It reports `2 changed` at tx#14. Read the committed move in the second terminal:

```sh
kala asof varrow.kala ilse located_in @910
```

**What each terminal sees.** A write session sees every commit, its own and
others', from its next command on. A read-only `kala repl varrow.kala` is a
snapshot until you type `.reload`. One-shot reads such as `kala asof` and
`kala query` open a fresh snapshot. If a writer holds the lock for more than
100 ms, a fresh reader can start up to eight transactions behind. Run the
command again or use `.reload` after the writer finishes to see later commits.

**When both write at once.** Two writers only wait for each other during the
instant of a commit (up to 5 seconds by default; `--busy-timeout 30s` waits
longer, `--busy-timeout 0` not at all). Facts you simply add never clash. What
can clash is a form that *looks before it writes*: `:set` reads what the
attribute holds to know what to retract, and `:if-missing` reads whether the
handle is free. If the other terminal changes exactly that between your form's
start and its commit, Kala refuses your form rather than write a move that was
decided from stale information:

```text
error: conflict: op 1 (:set) read :ilse :located_in, which another transaction changed; nothing was written; run it again
```

Nothing of the form was written, so do what it says: run the same form again.
It now reads the other terminal's result and retracts that. (`kala transact`
prints the same message with the form's number and exits with code 4, so a
script can retry; with several forms in a file it also says which form to
start again from, because the ones before it are already committed.)

If the other writer moved the story's latest tick while your form ran, a write
with no tick stays where it was when the form started, and the report says so:
`warning: latest tick moved 900 → 910 while this transaction ran`. Give the
write an `:at` if you meant the new end of history.

If you would rather have the last write win than be asked to run a form again,
say so for one transaction, for a session (`.concurrency weak`) or for a
script (`kala transact varrow.kala script.edn --concurrency weak`):

```clojure
[[:concurrency :weak] [:set :ilse :located_in :carnath :at 920]]
```

Kala's own rules still hold in weak mode, but two overlapping `:set`s can then
leave Ilse in two places; the write reports that as an overlap warning, and
`kala doctor` lists it.

## Correct a mistake and read the older draft

Save `leave.edn`:

```clojure
[:retract :nerys :located_in :varrow :at 850]
```

```sh
kala transact varrow.kala leave.edn --json
```

Save the returned op's entry ID as **N** and transaction number as **C** (C is 14
if you followed the steps exactly). Suppose Nerys really left at 830. Put this in
`correct.edn`, replacing N with that numeric entry ID:

```clojure
[:correct N :replace :at 830]
```

```sh
kala transact varrow.kala correct.edn --json
```

This reports tick 830 and `changed: 2`: one marker at the old key and one revised
fact at the new key. The original log entry is preserved. `entry#N` is also
accepted wherever the numeric entry ID goes. `:delete` corrects away an entry;
`:replace` may also change `:value`, `:op`, or `:precision`.

Read before the correction (replace C with the saved number):

```sh
kala query varrow.kala '[:find ?p :at 840 :canon C :where [:nerys :located_in ?p]]'
```

The row is `varrow`. Read the latest canon:

```sh
kala query varrow.kala '[:find ?p :at 840 :where [:nerys :located_in ?p]]'
```

There are no rows: the corrected departure is already in effect at 840.
A write always targets the latest canon. In write mode `.canon` and `.reload`
are refused; an explicit `:canon` in a query can still inspect an older draft.

## Check the world

```sh
kala doctor varrow.kala
```

The guide's world has no integrity errors. Doctor reports any remaining schema
warnings; it never repairs facts or decides whether your story makes sense.

For scripts, a file can contain several transaction vectors. Each commits in
order, and the first failure stops the run while preserving earlier commits.
Output identifies each successful form. `--dry-run` previews every form against
the original world independently, reports warnings, and leaves the log unchanged;
preview IDs are provisional and later previews cannot use earlier previews' new
entities. `--json` produces one document per form. Input is UTF-8, limited to
65,536 bytes, 256 forms, 256 ops per form, and 32 nested brackets. Strings,
escapes, commas and `;` comments follow the same syntax as queries.


## Changing the schema

Start this example with a fresh fixture world from the opening `kala load` command.
Save `age.edn`:

```clojure
[:assert :edwin :age 42 :at 0]
```

```sh
kala transact varrow.kala age.edn
```

The report includes `declared :age as i64 (inferred)`. The first value determines
its type; later values must have that type. Save `rename-age.edn`:

```clojure
[:rename :age :years]
```

```sh
kala transact varrow.kala rename-age.edn
```

Only `years` now resolves, at every canon; the old name `age` is free to reuse.
To change its value type, save `migrate-age.edn`:

```clojure
[:migrate :years :string]
```

Preview the migration, then commit it:

```sh
kala transact varrow.kala migrate-age.edn --dry-run
kala transact varrow.kala migrate-age.edn
kala schema varrow.kala
kala schema varrow.kala --canon tx#12
kala asof varrow.kala edwin years --at 0
kala asof varrow.kala edwin years@old --at 0
```

Both migration reports say `1 change points copied`. The preview leaves the file
unchanged. `years` now holds the string `"42"`; deprecated `years@old` still holds
the integer `42`. Its original correction trail remains readable and can still be
corrected with `[:correct]`; those corrections do not alter the migrated `years`.
New assertions and retractions on `years@old` are refused. The schema at
tx#12 lists neither attribute, because neither existed then. To read a canon
before migration but after the original write, use `years@old`; the replacement
`years` is not defined at that canon.

For explicit declarations use `[:attribute :age :i64]` or
`[:node-type :FACTION]`. `[:world-setting :schema :strict]` requires declarations
before writes; `[:world-setting :schema :infer]` restores inference. Schema forms
also work in `kala repl --write` and inside an atomic vector of operations.

## Backing up and moving a world

Keep a replayable copy of the whole history before moving a world or upgrading
Kala. The dump includes the schema, original transaction boundaries, and retcons:

```sh
kala dump world.kala -o world.dump.edn
kala transact --create moved.kala world.dump.edn
kala doctor moved.kala
```

`moved.kala` must not exist. A successful replay preserves the original log bytes
in the same format; a failed replay leaves no destination. Dumps are read-only
and can run while a writer has the world open. Dumps and exports wait up to
five seconds to confirm the journal under its shared lock. A partial tail is
omitted from a dump with a warning. For one scene's state in another tool, export a JSON snapshot instead:

```sh
kala export world.kala --at -208 -o snapshot.json
```

The snapshot contains entities, active edges and their typed values at that tick;
it does not contain the full history. To back up a server's accounts too, use
`kala dump --all worlds -o private-backup`. That directory must be new or empty.
Its `system.dump.edn` contains password hashes: keep the private permissions and
protect it like the original server directory. Restore each file with
`kala transact --create`, including `system.kala`, into a new server directory.

For a format-compatible server upgrade, freeze application and administrative
writes, keep the old binary, and build a verified copy in a separate directory.

```sh
kala upgrade worlds -o worlds-upgraded
kala doctor worlds-upgraded/varrow.kala
kala user list worlds-upgraded
```

The command exports the committed history and accounts into a private temporary
backup, replays each world, and checks its checksum, final transaction and
integrity before publishing the new server directory. Run your application's
historical reads and account checks on the copy before changing the service
directory. To roll back before accepting new writes, point the service at the
original directory with the previous binary. Once the new server accepts writes,
those transactions belong to the new directory and need a separate recovery
plan. For a source format the new binary cannot open, use the binary that wrote
it to run `kala dump --all`, then replay its scripts into a fresh directory with
`kala transact --create`.

Write counts separate facts from schema actions: inferring an attribute while
asserting one fact reports `1 changed, 1 declared`. A pure schema declaration
reports `0 changed, 1 declared`; fact-only writes retain `N changed`. JSON
always includes both `changed` and `declared`, per transaction and per op.

To find an entity by its permanent handle text, use
`[:find ?e :where [?e :kala_handle "edwin"]]`. A user attribute named `handle`
is separate and has ordinary fact history. Schema names beginning with `kala_`
are reserved, as are new `_KALA_` names. `edge` is reserved only for node types,
so attributes and inverse names may use `edge`.

Attribute names, inverse names, node types and handles in a user world cannot
contain a period. Use a handle such as `npc_durn` if your source IDs need a
type prefix. A handle also cannot have the form of an ID: anything ending in
`#` and a number (`NPC#12`, `edge#3`, `room#7`) is refused, so a handle and
an ID can never be confused; `room_7` and `room#07` are fine. To record an inventory, create an `ITEM` entity for the rope,
assert a `carries` edge from its owner to the rope, and set `qty` on that edge.
This lets you query everyone who carries rope and how much each carried at a
given tick. A single attribute named `items.rope.qty` cannot represent that
relationship.

## Ask with Cypher

The terminal also accepts a Cypher read subset. The REPL remains Datalog;
select Cypher with `--lang cypher` for `query` or `explain`:

```sh
kala query varrow.kala --lang cypher "MATCH (e {kala_handle: 'edwin'})-[:ally_of]->(a) AT TICK -210 RETURN DISTINCT a"
kala query varrow.kala --lang cypher 'MATCH (c:CHARACTER) RETURN c.name ORDER BY c.name LIMIT 3'
```

The first query returns Greg and Tomas (`greg`, `tomas`), just like Datalog.
The second returns "Edwin", "Greg", "Hild" in that order; here "Edwin" is Kael's
latest name. `AT TICK $t CANON $c` accepts `--param t=-210 --param c=10`.
Missing properties return NULL; WHERE keeps only true, and duplicates remain
unless RETURN DISTINCT is specified. Neo4j drivers use Cypher by default over
Bolt; prefix Datalog text with `// kala:datalog` and a newline. See the
[subset and known differences](crates/kala-cypher/README.md).

### Count allies and follow bounded paths

Cypher aggregates count matched rows, including duplicates. Edwin has three
allies at tick -208:

```sh
kala query varrow.kala --lang cypher "MATCH (e {kala_handle: 'edwin'})-[:ally_of]->(a) AT TICK -208 RETURN count(*) AS allies"
```

A bounded path carries its traversal history. This returns greg, mara and tomas,
each at length 1; a two-hop return to Edwin would reuse an edge and is excluded:

```sh
kala query varrow.kala --lang cypher "MATCH p = (e {kala_handle: 'edwin'})-[:ally_of*1..2]-(a) AT TICK -208 RETURN a.kala_handle, length(p) ORDER BY a.kala_handle"
```

Variable-length patterns require an upper bound of at most 10 hops. Exceeding a
query resource limit reports an error rather than a partial result.

## Move Greg and import a character with Cypher

Save this statement in `move.cypher` and run it on the Varrow fixture.

```cypher
MATCH (g {kala_handle:'greg'}), (a {kala_handle:'ashford'})
SET g.located_in = a AT TICK 225;
```

```sh
kala transact --lang cypher varrow.kala move.cypher
```

At tick 225 Greg leaves Varrow and enters Ashford. The two changes produce
no overlap warning. Running it again reports zero changes.

Save the following import in `import.cypher`. The permanent handle makes
it safe to run the file again.

```cypher
UNWIND $rows AS row
MERGE (n:CHARACTER {kala_handle:row.handle})
ON CREATE SET n.name = row.name AT TICK row.tick;
```

```sh
kala transact --lang cypher varrow.kala import.cypher \
  --param 'rows=[{"handle":"kael2","name":"Kael","tick":700}]'
```

The first run creates the character and asserts the name. The second finds
the character and appends nothing.

One statement writes at most 10,000 things, counted over all rows: here
each row is a character and a name, so one statement takes 5,000 rows.
With more properties per row it takes fewer (16 properties: 588 rows).
Split a larger import over several statements. A row without a `tick` key
is an error; write `"tick": null` for a row that should use the default
tick.

## End a node’s lifetime

To remove a character starting at tick 701, use a temporal deletion.

```cypher
MATCH (n {kala_handle:'kael2'})
DETACH DELETE n AT TICK 701;
```

Use `DELETE n` when the node has no active mutable state relationships.
`DETACH DELETE n` also ends those relationships and leaves the other nodes
visible. The character remains queryable at tick 700 and in canons recorded
before the deletion. Its handle stays reserved. If a surviving event or
modification involves the character after tick 701, Kala reports the two
ticks and rolls back the write. Correct the later fact first, or choose a
deletion tick after it.

Older Kala versions recorded only the individual fact retractions for a
node deletion. To retire one of those nodes, issue a deletion at its
intended story tick in the current canon.

## Write through a Neo4j driver

With `kala serve worlds --default-db varrow`, a local bootstrap root account can
use `auth=None`; other accounts need a `write` grant (and `read` for `:set`).
For a Datalog file containing `[:assert ?who :alias ?alias :at ?tick]`, run
`kala transact varrow.kala alias.edn --param who=greg --param alias=Ned --param tick=300`.
In a write REPL, set the same names with `.param who greg`, `.param alias Ned`
and `.param tick 300`. A string parameter needs an attribute that is already
declared (`alias` is, in this world): for a new one, write
`[:attribute :motto :string]` or `[:attribute :friend_of :ref]` first, because
a string alone cannot say whether it is text or a handle. Over Bolt, pass the values in the driver's parameter map:

```python
from neo4j import GraphDatabase

with GraphDatabase.driver("bolt://localhost:7687", auth=None) as driver:
    with driver.session(database="varrow") as session:
        result = session.run(
            "// kala:datalog\n[:assert ?who :alias ?alias :at ?tick]",
            who="greg", alias="Ned", tick=300,
        )
        print(result.data())
        print(result.consume().metadata["kala"])
```

Use `session.execute_write(callback)` for an optimistic transaction that the
driver can retry, or `begin_transaction()` followed by `commit()`/`rollback()`.
Cypher and Datalog queries see earlier writes in the same transaction.
You can create a character, find it by handle and update it before commit.
Other sessions see the character once the transaction commits. See the [driver tests](e2e/test_python_driver.py) for
executable write, retry, bookmark and rollback examples, and the
[Bolt README](crates/kala-bolt/README.md#writing-and-transactions) for permissions
and result fields. This Python example is covered by the driver suite rather
than the Rust `guide.rs` CLI tests.

A running server finds new worlds in its directory by itself. Create them
there with `kala create` or `kala load`, or move (`mv`) a finished file in;
never `cp` a world into a served directory. A half-copied file looks like a
world with an incomplete last transaction, and the server refuses it until the
copy is done.
