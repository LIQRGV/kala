# Official Neo4j driver checks

Run `./e2e/run.sh` from the repository. It creates a Python virtual environment,
installs the pinned Python driver, builds Kala, and starts a temporary Varrow
world on a loopback port. It also runs the official Neo4j Go v5 driver pinned
in `go/go.mod` when the Go that file asks for (its `go` line: 1.18) or a newer
one is installed; the script checks `go version`. The first Go run downloads
the module and checks it against `go/go.sum`. The harness stops the server and
removes its worlds on exit. It requires Python 3 with venv and pip, Bash, and
Cargo. The Rust workspace tests run independently of both drivers.

For a Bolt review, require both Go and TLS:

```sh
KALA_E2E_REQUIRE_GO=1 KALA_E2E_REQUIRE_TLS=1 ./e2e/run.sh
```

Without Go the harness prints `SKIPPED: Go driver tests (go not found)`; with
an older one, `SKIPPED: Go driver tests (go 1.17.13 found, go/go.mod needs 1.18
or newer)`. Either way the Python tests still run. Setting
`KALA_E2E_REQUIRE_GO=1` makes both a failure.

`./e2e/test_run_sh.sh` checks the harness itself in about a second, without a
server: the Go version rule above (with a stand-in `go`), and that `run.sh`
expands no possibly empty array in a way bash older than 4.4 rejects under
`set -u`.

The TLS tests (`test_tls_driver.py`: `bolt+ssc://`, `bolt+s://` with a test CA,
`neo4j+ssc://` routing, certificate rotation with SIGUSR1) need certificates
that `run.sh` generates with `openssl` (1.1.1 or 3.x). Without `openssl`, or
when generation fails, the script prints why (with openssl's own output) and
**skips** those tests; the run still passes. Set `KALA_E2E_REQUIRE_TLS=1` to
make that skip a failure. The Go `bolt+s://` test uses a second listener on the
same Varrow server and verifies its certificate against the generated CA.

The Python tests cover connectivity, no-auth/basic tokens, native Node and Relationship
hydration, temporal properties, scalar/history/interval values, parameters and
error codes, default/unknown databases, session reuse after failure, explicit
transaction permissions, fetch-size pagination and discard, summaries, and an
external CLI commit becoming visible without a server restart.

The connectivity test uses a temporary byte-transparent proxy to print the exact
20-byte handshake sent by the pinned driver and the four-byte selected version.
It records no auth payloads. Protocol framing, malformed bytes, resource limits,
loopback rejection, output hygiene and SIGINT are covered by the Rust tests.

The Go tests run against the same server after Python finishes. They check trust
and password accounts, database grants, and Edwin's allies in Cypher and
Datalog against `kala query --json`, including a historical canon. They also
check native Node, Relationship and Path values, multi-statement commits,
rollback, managed transaction retry after a conflicting write, and discovery of
a world created while the server is running.

## Bolt driver compatibility matrix

Kala implements plain Bolt negotiation for versions 5.0–5.4. The matrix records
loopback coverage with the pins in `requirements.txt` and `go/go.mod`. A dash
indicates a gap in that driver's loopback coverage.

| Operation | Python `neo4j` 5.28.8 | Go `neo4j-go-driver/v5` 5.28.6 |
| --- | --- | --- |
| Connectivity and direct `bolt://` | Verified connectivity and captured Bolt 5.4 handshake | Verified connectivity and queries |
| Routed `neo4j://` | Default and named databases, advertised address | — |
| CA-verified direct TLS `bolt+s://` | Custom test CA and IP/DNS hostname verification | Custom test CA and verified query |
| Self-signed TLS and routed TLS | `bolt+ssc://` and `neo4j+ssc://`, certificate rotation on Unix | — |
| Authentication and database access | Trust and basic credentials, grants and revocation | Trust and basic credentials, database grants |
| Cypher and Datalog | Reads, writes, parameters, and historical canon | Reads, writes, parameters, and historical canon |
| Explicit and managed transactions | Commit, rollback, snapshot reads, conflict retry, and bookmarks | Multi-statement commit, rollback, and managed conflict retry |
| Graph value decoding | Node, Relationship, and Path | Node, Relationship, and Path |
| Result consumption | Fetch size, `DISCARD`, and summaries | Collection through the native driver |
| Database lifecycle | External CLI commits become visible | A newly created world becomes discoverable |

Use the strict command above to verify both columns. The separate systemd
harness covers service lifecycle and verified remote TLS. Each driver version
or client added to the support matrix needs its own test evidence.

### Python handshake evidence

The Python driver checks for a `Neo4j/` product prefix. Kala advertises
`Neo4j/5.0.0` as the compatibility identifier and sends its own version in
`kala_version`.

The observed handshake was:

```text
60 60 b0 17  00 00 01 ff  00 08 08 05  00 02 04 04  00 00 00 03
```

It offers manifest negotiation, then Bolt 5.8 through 5.0, 4.4 through 4.2, and
3.0. Kala selects the highest supported plain proposal, `00 00 04 05` (5.4),
which the driver accepts without manifest negotiation. `fields`, `t_first`,
`t_last`, `type: "r"`, and `db` support successful result consumption; no bookmark
is needed for these read-only auto-commit queries.

## Linux systemd service

On a **disposable Linux VM** with systemd as PID 1, Bash, iproute2, OpenSSL, Python 3, and the build tools installed, run the following from the repository. The harness needs root to install the service and create an isolated client network namespace. It leaves the service, test accounts, and network configuration on the VM.

```sh
cargo build --release --locked -p kala-cli
(cd e2e/go && go test -c -o ../../target/kala-driver.test)
sudo ./e2e/systemd.sh --disposable-vm target/release/kala target/kala-driver.test
```

The suite exercises first-time credential setup, the loopback listener and Unix socket, clean stops, crash recovery with an open transaction, remote TLS, campaign grants, certificate rotation, and reinstall. It also checks that the service is enabled for boot.
