# Recovering the database between nightly copies

This adds PostgreSQL 18 physical backups and continuous write-ahead log (WAL) archiving. Keep the [nightly logical backup and photos](../../docs/deploy.md#backups), their independent 30-day immutable copy and the [synchronous standby](../../docs/standby.md). The standby covers server failure. WAL lets you recover even after losing both disks or stop before a mistake.

**Five minutes is the operating target while the archive is healthy.** PostgreSQL closes a segment after about 60 seconds of activity or when full. It retries failed uploads and retains unarchived segments locally. A slow store or prolonged outage can exceed five minutes and eventually fill the database disk. These files never turn down durability or stop sales. An owner who needs a hard bound would separately have to decide when to stop accepting writes or require another synchronous copy. Alert on a failed archive probe immediately, or 180 seconds without a verified probe, and check disk headroom. Never delete unarchived WAL to free space.

## Set up on a disposable server first

1. Install pgBackRest on both database hosts (tested with 2.60.2). Keep the same version and a working `pgbackrest` in the PostgreSQL service's path. Use one **separate** S3-compatible bucket or prefix for this cluster. The database account needs list, read, write and delete there. Do not grant access to the immutable nightly destination. Do not give the new prefix a blanket expiration or object lock. pgBackRest updates metadata and expires dependent backups and WAL together.
2. Copy `pgbackrest.conf.example` to `/etc/pgbackrest/pgbackrest.conf` on each database host, mode 0600, owned by postgres. Fill in the endpoint hostname without a scheme, region, bucket, access values, a long random passphrase and the actual data directory from `SHOW data_directory`. Keep a separate offline copy of the passphrase and recovery instructions. Anyone with the passphrase and repository read access can read the books. Compression and AES-256-CBC encryption occur before upload. Keep TLS verification on. Adjust the S3 URI style if required. Run the following database commands as postgres.
3. Create the stanza on the leader with `pgbackrest --stanza=embryo stanza-create`. Add the settings in `archive.conf` to the PostgreSQL configuration. With Patroni change the cluster parameters through `patronictl edit-config` rather than editing generated configuration. Restart the replica first, confirm synchronous streaming, then switch and restart the other. Both machines need the same repository and stanza. With archive_mode on only the leader pushes segments. Never run two independent writable copies against that repository.
4. On the current leader run `pgbackrest --stanza=embryo check`, `pgbackrest --stanza=embryo --type=full backup`, then `pgbackrest --stanza=embryo info`. Check the full backup, cipher, archive range and successful status. Do not rely on the archive until a restore and fresh sale reconciliation have succeeded.
5. Install from this directory as root on each host.

```sh
install -D -m 755 run /usr/local/lib/embryo-pitr/run
install -m 644 embryo-pitr@.service embryo-pitr-*.timer /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now embryo-pitr-backup.timer embryo-pitr-check.timer
systemctl start embryo-pitr@check.service
```

The local PostgreSQL socket and port used by psql must select the same cluster as pgBackRest. Set PGHOST and PGPORT in the unit and pg1-socket-path and pg1-port under the stanza if needed. The jobs skip a standby with status 75. Check again after promotion. A switch during backup may require a fresh run. A probe every 90 seconds creates a restore point and checks that the WAL arrived. Even a quiet database can incur storage requests. Jobs use one worker. The daily backup at 21:30 UTC avoids the default nightly timer. Sunday UTC is full, other days differential. Keep two full generations and their dependent WAL, usually 7 to 14 days of history after the first week. Inspect `pgbackrest --stanza=embryo info`, `pg_stat_archiver`, archive_status backlog and actual bucket size. Size for the full generations, changed blocks including photos, WAL at peak write volume and space for a new full before expiry. The 30-day dump policy does not provide 30 days of PITR.

## After a promotion

Treat archive coverage as **unknown** until checked. With archive_mode on, WAL received while in recovery may have been marked done on the former standby. A hard loss with uploads pending can leave an older gap even if a probe on the new timeline passes. Never enable two writers to fix this. Inspect the history and last WAL of the previous timeline against the repository, run `pgbackrest --stanza=embryo verify` and force a new full backup and probe on the leader. Restore that full and replay a known subsequent test transaction on an isolated host before declaring protection healthy. Retain the previous history separately if necessary before expiry. A new full cannot fill an old gap. Alert the owner and report exposure from the last proven boundary until then.

## Recover away from the live service

1. Isolate the replacement, keep normal clients and Patroni away and fence the lost primary before resuming service. Use a compatible PostgreSQL major version, platform and extensions, the saved configuration and key, and preferably read-only repository access. List backups with `pgbackrest --stanza=embryo info`. Check the system identifier and intended timeline. Use a backup completed **before** the target. These steps assume the latest timeline. For a forked history inspect timeline history and select the intended branch explicitly with a DBA.
2. Install `recover` or run it here as postgres. Supply a new absolute path on an empty recovery disk with room for the whole cluster, tablespaces and WAL. Select one of the following alternatives. Substitute your actual label and UTC time.

```sh
./recover /srv/recovery/latest "$LABEL" latest
./recover /srv/recovery/minute "$LABEL" '2026-01-01 12:34:00+00'
```

3. The helper only restores files. It disables archiving on the recovered copy. Supply the original postgresql.conf and access rules separately if they lived outside the data directory. Inspect included files, paths and replication settings. Remove any connections to former nodes. Start in a private socket directory, detached from the cluster. Adapt configuration paths for Debian.

```sh
install -d -m 700 /srv/recovery/socket
pg_ctl -D /srv/recovery/latest -l /srv/recovery/log -o "-c listen_addresses='' -k /srv/recovery/socket -p 5544 -c archive_mode=off" start
psql -h /srv/recovery/socket -p 5544 postgres -c 'SELECT pg_is_in_recovery()'
```

4. Wait for recovery to finish. Confirm the log shows the selected stop point or expected end of WAL. A latest restore can stop at the first gap. A chosen time needs WAL extending beyond that time. Never silently accept an earlier stop. Run `embryo-lite check` as the application account with EMBRYO_DB pointing at the isolated socket and matching program version. Compare the independent confirmed voucher journal by key, ID and number, payments, customer debt and stock. Record the oldest omitted confirmation. Queued retries and returns need human reconciliation before reuse of numbers or IDs.
5. Before reopening verify the actual health reign against the highest clients saw. Physical recovery keeps the cluster identifier, so a timeline change alone may be insufficient. Take a new protected full backup, re-establish continuous archiving, standby and alerts and test them before cutover. Do not attach a rehearsal to a live repository for writes.


## Local smoke test

Run `bash deploy/pitr/test.sh` as a non-root user with PostgreSQL 18 server and client tools, OpenSSL, Python 3 and pgBackRest on PATH. It uses a private socket, one disposable data directory and a separate encrypted local repository. It verifies a latest and UTC target restore and rejects an existing destination. It leaves the disposable directory for inspection and prints its location. Repeat against an isolated S3 stand-in before adopting a provider. After a real failover or storage change, rehearse loss using a separate independent journal of confirmations.
