# Publish a World App campaign on the local Kala service

As the World App operating-system user `liqrgv`, freeze and verify the candidate, then run

```sh
/usr/local/bin/worldapp-kala-publish "$campaign_uuid" "$staged_file"
```

The file must be a regular journal of up to 1 GiB. The client accepts hyphenated or compact UUIDs. Exit zero prints one JSON object with `world`, `journal`, and `sha256`. The world name is `wa_` followed by the UUID's 32 lowercase hex digits. Activate the route only after success and the application's verification. Keep the frozen candidate until then.

The socket at `/run/worldapp-kala-publish.sock` accepts the named OS user. The receiver also checks Linux peer credentials. The client reads the candidate under its own credentials. The systemd worker runs as `kala` and receives the UUID, bounded stream and digest. It runs doctor, checks the recovery tail and excludes account journals on a private staging inode. It publishes with exclusive hard links and syncs both directories. The journal ACL gives the owner read/write and the named user read access. The final hard link crosses two directories that systemd exposes to the validation worker through separate writable mounts. A second socket at /run/worldapp-kala-link.sock is accessible only to the Kala service identity. Its static helper receives both host directories as read-only directory descriptors from systemd on their original mount. It checks the caller UID, UUID-derived filename, owner, mode, device and inode, then uses linkat without overwrite and syncs the view directory. It runs with a read-only filesystem namespace, zero capabilities, and a syscall filter that excludes opening paths and unlinking files.

Only the ordinary database privileges `read` and `write` on the derived world are granted to `worldapp@localhost`.

On an error or lost response, rerun with the same UUID and exact original bytes. The worker checks its inode receipt and the original prefix, can recreate a missing view and missing grants, and preserves later appends. A different candidate, an unmanaged existing world, a changed ACL, or a conflicting view requires operator investigation. The receiver never chooses Casvann as a destination. The application still owns its campaign lock, route updates and content validation.

## Local installation and verification

Run `install.sh` as root on this Linux deployment with systemd 253 or newer (OpenFile support), a C compiler and static libc, the existing `kala` service, account, private data directory and named journal-directory ACL. The script installs root-owned executable files and systemd units and enables the socket at boot. Normal publication needs no sudo. Check it with `systemctl status worldapp-kala-publish.socket`. The socket worker is started per connection. Check worker failures with `journalctl -u 'worldapp-kala-publish@*.service' -u 'worldapp-kala-link@*.service'`.

Run `python3 -I packaging/worldapp-publisher/test_installation.py` as root from the checkout for a real-identity drill after installation. The drill uses disposable journals and accounts with separate temporary systemd sockets and units. It reproduces the cross-mount link failure and verifies that retrying with the original candidate preserves the pending inode. It also tests publication, conflicting files, damaged inputs, effective ACLs, and retries after a committed append. The test requires local accounts named kala, liqrgv, and www-data.

The receipt uses the extended attribute `user.worldapp.publish_v1` on the journal inode. Keep it with the ACL and hard link during filesystem migrations. A logical Kala restore creates a new inode without this receipt. Reconcile that world explicitly during recovery before retrying publication.
