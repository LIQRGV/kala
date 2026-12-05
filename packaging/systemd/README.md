# Run Kala as a Linux service

One `kala.service` serves all the worlds in `/var/lib/kala`. A fresh installation accepts Bolt on `127.0.0.1:7687` and on the private Unix socket `/run/kala/bolt.sock`. The official Neo4j Go and Python drivers use TCP. Clients that implement Bolt over Unix sockets can use the socket as the `kala` OS user.

## Install and start at boot

From the Kala repository on a Linux host running systemd, build the release binary with Rust and a C compiler. The root installer uses Bash, GNU coreutils, `useradd`, `runuser`, and `flock`.

```sh
cargo build --release --locked -p kala-cli
sudo ./packaging/systemd/install.sh --binary target/release/kala
systemctl status kala
journalctl -u kala -b
```

On first install, enter a password for the **database** administrator `root@localhost` at the hidden prompt. For automation, add `--password-stdin` and supply one line via a protected input file. The installer publishes the password-protected account database before enabling the listeners. If setup is interrupted, run the installer again.

The service runs as the dedicated Linux user and group `kala`. Its state directory is mode `0700` and the socket is mode `0600`. The installer enables startup at boot and starts the service immediately. To manage it later:

```sh
sudo systemctl stop kala
sudo systemctl start kala
sudo systemctl restart kala
journalctl -fu kala
```

## Create a campaign and its accounts

Create one world file per campaign. New worlds are discovered at runtime. Use the database name without the `.kala` suffix in driver sessions. The following commands create an empty campaign and password accounts for applications on this machine. Each `user add` prompts for a password.

```sh
sudo -u kala /usr/local/bin/kala create /var/lib/kala/casvann.kala
sudo -u kala /usr/local/bin/kala user add /var/lib/kala projector@localhost
sudo -u kala /usr/local/bin/kala user grant /var/lib/kala projector@localhost read casvann
sudo -u kala /usr/local/bin/kala user grant /var/lib/kala projector@localhost write casvann
sudo -u kala /usr/local/bin/kala user add /var/lib/kala narrator@localhost
sudo -u kala /usr/local/bin/kala user grant /var/lib/kala narrator@localhost read casvann
```

World App on this host can now connect to `bolt://127.0.0.1:7687`, authenticate as `projector` or `narrator`, and select `casvann`.

## Connect from another machine

In this example the database host has LAN address `192.0.2.10` and DNS name `db.example.com`. World App connects from `192.0.2.20`. Substitute the actual addresses and DNS name in all steps. The database host must have its LAN address available when the service starts.

1. Install a PEM certificate chain for the database hostname and its matching unencrypted private key. The certificate must include the hostname in its subject alternative names, and the World App machine must trust the issuing CA.

   ```sh
   sudo install -d -m 0755 /etc/kala/tls
   sudo install -m 0644 fullchain.pem /etc/kala/tls/server.pem
   sudo install -o kala -g kala -m 0600 privkey.pem /etc/kala/tls/server.key
   ```

2. Create a password account matching the **source IP Kala sees**. For a remote projector, repeat these commands with user `projector` and grant both `read` and `write` on its campaign.

   ```sh
   sudo -u kala /usr/local/bin/kala user add /var/lib/kala narrator@192.0.2.20
   sudo -u kala /usr/local/bin/kala user grant /var/lib/kala narrator@192.0.2.20 read casvann
   ```

3. Run `sudo systemctl edit kala`, paste the contents of the [TLS drop-in](remote-tls.conf), and replace the example LAN address and DNS name. The empty `ExecStart=` clears the original command. The replacement keeps the private Unix socket and serves TCP over TLS at the advertised hostname. Restart the service with `sudo systemctl restart kala`. Local Go clients using TCP should now use the TLS hostname too.

4. Allow inbound TCP port 7687 from the World App host in the server firewall and any network firewall. For example, on a host using UFW:

   ```sh
   sudo ufw allow from 192.0.2.20 to 192.0.2.10 port 7687 proto tcp
   ```

5. From the **World App machine**, use `bolt+s://db.example.com:7687` with the Go driver and select `casvann`. For a quick independent check, run this with the Neo4j Python 5 driver installed. It prompts for the narrator password and prints the entity count (zero for a new world).

   ```sh
   python3 - <<'PY'
   from getpass import getpass
   from neo4j import GraphDatabase

   with GraphDatabase.driver("bolt+s://db.example.com:7687",
                             auth=("narrator", getpass("Narrator password: "))) as driver:
       with driver.session(database="casvann") as session:
           print(session.run("MATCH (n) RETURN count(n)").single(strict=True)[0])
   PY
   ```

## Upgrade and rotate certificates

Rerun the installer with the new release binary. It restarts the service and preserves the existing account database, campaign files, TLS files, and systemd overrides. Check the release's log-format compatibility and back up the worlds before an upgrade. An intentional service stop leaves Kala stopped. A crash triggers a restart after two seconds.

For certificate rotation, install the new matching pair at the same paths and permissions, then run `sudo systemctl reload kala`. Check `journalctl -u kala` for `event=bolt_tls_reloaded` and verify a fresh connection. The reload is asynchronous. If validation fails, the journal reports the failure and the server continues serving the previous pair.
