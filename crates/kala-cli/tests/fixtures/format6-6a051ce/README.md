# Format 6 compatibility fixtures

These two logs were written by Kala commit `6a051ce34a274b58a48606ff77101d8ec67253f3`. The writer was built with `cargo build --locked -p kala-cli` from a clean archive of that commit. Both logs contain public test data.

| File | Contents | SHA-256 |
| --- | --- | --- |
| `varrow.bin` | The baseline checkout’s `crates/kala-core/tests/fixtures/varrow.yaml`, through tx 12, including the correction to Greg’s alliance | `60306a37a4d336088945bdcbd7a08cfaf693d2fbec229ade678c8f2fac83831e` |
| `system.bin` | The baseline’s bootstrap accounts and a disposable reader with a single grant, through tx 3 | `9300b7ace9f75aeba7df9c86ff3d4dd53956a9ad01b63811ec3c5d0101bab975` |

The original commands ran against an empty temporary directory. The Argon2 salt is random, so recreating the synthetic account produces a different system-file digest. Keep the committed files for compatibility checks.

```sh
kala load crates/kala-core/tests/fixtures/varrow.yaml "$scratch/varrow.kala"
printf '%s\n' public-format-six-fixture | kala user add "$scratch" reader@127.0.0.1 --password-stdin
kala user grant "$scratch" reader@127.0.0.1 read varrow
```

The upgrade test opens copies, captures a backup, commits a new fact and revokes the reader’s grant. It restores the pre-upgrade backup to a new directory, checks both logs byte for byte, queries two historical canons and authenticates the restored reader. To run the rollback queries with the baseline executable as well, point `KALA_COMPAT_BASELINE` to a binary built from the commit above.

```sh
KALA_COMPAT_BASELINE=/path/to/baseline/kala \
  cargo test --locked -p kala-cli --test cli_backup pinned_format_six
```

`cargo test --locked -p kala-cli --test cli_compat` also runs `kala doctor` and every acceptance question on `varrow.bin`, and requires the current build to load `varrow.yaml` into exactly these bytes. At `b662887` it does. If a deliberate change to the journal encoding breaks that, add a fixture written by the new build beside this one, keep this one readable, and say so in the project README.

On 2026-12-05, the debug CLI restored these two worlds (23,089 journal bytes)
to a new directory in a median of **72.4 ms** over ten local warm-cache runs
(range 64.9–106.7 ms). The first run took 147.7 ms. Timing covered the entire
`kala restore` subprocess, including checksum verification, replay, integrity
checks and fsync. The measured interval excluded backup creation, server startup and login. This fixture exercises compatibility at a small scale.
