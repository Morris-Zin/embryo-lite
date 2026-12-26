# Recovering the database between nightly copies

This adds PostgreSQL 18 physical backups and continuous write-ahead log (WAL) archiving. Keep the [nightly logical backup and photos](../../docs/deploy.md#backups), their independent 30-day immutable copy and the [synchronous standby](../../docs/standby.md). The standby covers server failure. WAL lets you recover even after losing both disks or stop before a mistake.

**Five minutes is the operating target while the archive is healthy.** PostgreSQL closes a segment after about 60 seconds of activity or when full. It retries failed uploads and retains unarchived segments locally. A slow store or prolonged outage can exceed five minutes and eventually fill the database disk. These files never turn down durability or stop sales. An owner who needs a hard bound would separately have to decide when to stop accepting writes or require another synchronous copy. **Never enable archiving before the off-host monitor is active and verified.** Alert on the second consecutive failed probe, or immediately on a known gap, low disk space, unknown history or 180 seconds without fresh proof. Polling the same failed result twice counts once. Never delete unarchived WAL to free space.

On a single server there is no synchronous standby to take over. A disk loss stops service until a replacement is provisioned, restored, reconciled and reconnected. Even a healthy archive can omit the most recent confirmed sales. Follow only the leader steps on that server.

## Choose the outage policy before production

The owner must choose how much recovery history to risk if storage goes away. The supplied configuration retains unsent WAL. This preserves the chance to catch up and **does not bound disk use**. Reserve space for PostgreSQL, checkpoints, replication slots and normal data growth. Alert early enough to repair storage or add disk. Manually suspending writes is a separate owner decision.

A finite pgBackRest `archive-push-queue-max` would deliberately discard WAL to preserve space for sales. **It is unset here.** Even with synchronous archive push PostgreSQL can receive a success response for a discarded file. A cap limits queued segments, not total disk use. At one 16 MiB segment per active minute the queue grows 22.5 GiB per day. A hypothetical 8 GiB queue holds 512 such segments, about 8 h 32 min at that rate, or 27 min at 5 MiB/s. A disk with 20 GiB truly spare has about 21 h at the first rate. Measure actual peak WAL and free space before considering a cap. A drop breaks continuous recovery until a new full backup is restored and verified. Never configure a cap without explicit approval of the lost-history risk.

The wrapper reads `/etc/pgbackrest/embryo-wal-policy` on each push. Use an atomic replacement of a root-owned file readable by postgres. Both hosts must use the same choice.

- A missing file or the single word `keep` explicitly resets any inherited queue limit. Leave this default while the owner decides.
- Only after approval, the exact line `discard-above <N>MiB ACCEPT-RECOVERY-GAPS` enables the limit. Substitute a positive multiple of 16 for `<N>`. This option trades away recovery history for disk headroom. Returning to `keep` cannot recover lost segments. An invalid or unreadable policy fails the push so PostgreSQL retains WAL.

Set a disk warning before reaching either limit. The separate monitor example warns at 25% free or 10 GB remaining, whichever comes first. Increase the reserve if the peak rate times the team's response time exceeds it. A rapid surge can pass a discard threshold between polls.

## Set up on a disposable server first

1. Install Python 3.11+, psql and pgBackRest on both database hosts (tested with 2.60.2, one repository, 16 MiB WAL segments). Keep the same version and a working `pgbackrest` in the PostgreSQL service's path. Use one **separate** S3-compatible bucket or prefix for this cluster. The database account needs list, read, write and delete there. Restrict the storage token to the approved server egress addresses. A replacement elsewhere needs a separate token authorized for its own address, preferably read-only. Do not grant access to the immutable nightly destination. Do not give the new prefix a blanket expiration or object lock. pgBackRest updates metadata and expires dependent backups and WAL together.
2. Copy `pgbackrest.conf.example` to `/etc/pgbackrest/pgbackrest.conf` on each database host, mode 0600, owned by postgres. Fill in the endpoint hostname without a scheme, region, bucket, access values, a long random passphrase and the actual data directory from `SHOW data_directory`. Keep a separate offline copy of the passphrase and recovery instructions. Anyone with the passphrase and repository read access can read the books. Compression and AES-256-CBC encryption occur before upload. Keep TLS verification on. Adjust the S3 URI style if required. Run the following database commands as postgres.
3. Before changing PostgreSQL, install the archive command and its persistent state directory on each database host as root. Keep this directory separate from PGDATA. Never copy one leader's state onto another. Start the off-host monitor first. On a disposable setup simulate loss of telemetry and its return. Confirm both failure and recovery reach the recipient. Verify the independent disk and backup alarms. Leave the archive alarm active during commissioning until the first restored full and successful probe establish coverage.

```sh
install -d -o postgres -g postgres -m 700 /var/lib/embryo-pitr
install -D -m 755 run /usr/local/lib/embryo-pitr/run
install -m 644 embryo-pitr@.service embryo-pitr-*.timer /etc/systemd/system/
systemctl daemon-reload
```

4. Create the stanza on the leader with `pgbackrest --stanza=embryo stanza-create`. Add the settings in `archive.conf` to the PostgreSQL configuration. With Patroni change the cluster parameters through `patronictl edit-config` rather than editing generated configuration. Restart the replica first, confirm synchronous streaming, then switch and restart the other. Both machines need the same repository and stanza. With archive_mode on only the leader pushes segments. Never run two independent writable copies against that repository.
5. On the current leader run `pgbackrest --stanza=embryo check`, `pgbackrest --stanza=embryo --type=full backup`, then `pgbackrest --stanza=embryo info`. Check the full backup, cipher, archive range and successful status. Do not rely on the archive until a restore and fresh sale reconciliation have succeeded.
6. Record the full label and highest archived segment independently. Restore to a clean destination, replay a known subsequent test voucher and reconcile as described below. Only then, as postgres on the same leader, run `/usr/local/lib/embryo-pitr/run confirm "$LABEL" --restored-and-reconciled`. This is an explicit operator attestation. The command also verifies the backup and segment sequence. Retain the printed boundary off host. Enable timers as root on each host and confirm the archive alarm recovers after the first successful probe.

```sh
systemctl enable --now embryo-pitr-backup.timer embryo-pitr-check.timer embryo-pitr-repair.timer
systemctl start embryo-pitr@check.service
```

The local PostgreSQL socket and port used by psql must select the same cluster as pgBackRest. Set PGHOST and PGPORT in the unit and pg1-socket-path and pg1-port under the stanza if needed. The jobs skip a standby with status 75. Check again after promotion. A switch during backup may require a fresh run. A probe every 90 seconds checks pg_stat_archiver and the repository before requesting another switch. A failed push leaves retries to PostgreSQL. Successful probes require an advancing WAL boundary on the same leader and check newly covered WAL names. The daily backup also checks earlier retained history back to the oldest available full after the last verified reset. Older file loss may go unnoticed between those scans. Even a quiet database can incur storage requests. Jobs use one worker. The daily backup at 21:30 UTC avoids the default nightly timer. Sunday UTC is full, other days differential. Keep two full generations and their dependent WAL, usually 7 to 14 days of history after the first week. Inspect `pgbackrest --stanza=embryo info`, `pg_stat_archiver`, archive_status backlog and actual bucket size. Size for the full generations, changed blocks including photos, WAL at peak write volume and space for a new full before expiry. The 30-day dump policy does not provide 30 days of PITR.

## When the archive fails

A failed probe exits 1. Check storage access and `pg_stat_archiver`, pending `pg_wal/archive_status/*.ready` files and bytes free. A short outage can catch up automatically. The archive wrapper records pgBackRest's drop warning durably before returning success. A known drop, new timeline or missing segment causes exit 76. A successful raw `check`, `info` or `verify` alone cannot clear it. The additional scan checks names, not contents. Test restore and reconciliation are still necessary. Use this exact synchronous archive command and re-test warnings after upgrading pgBackRest.

1. Keep the gap alarm active. Record the last proven segment, affected time window and outstanding receipts independently. A missing state file is unverified history. Never delete the state to clear an alarm.
2. After storage returns the repair timer tries every five minutes to create one replacement full without expiring old history. To run it now use `/usr/local/lib/embryo-pitr/run repair` as postgres. The job records the candidate label in `/var/lib/embryo-pitr/continuity.json`. Regular backups and successful probes remain blocked. A further drop invalidates the candidate. If a candidate is damaged, use `run repair --replace "$LABEL"` with that exact candidate label. The gap stays latched.
3. Record a fresh segment after that backup, restore the candidate on an isolated host and verify a subsequent transaction. Only after reconciliation run the same `confirm` command with the candidate label. Wait for the next healthy probe and confirm the monitor recorded its new boundary. This begins new coverage. The earlier gap remains unrecoverable from this archive. Retain independent incident records and reconcile any gaps against durable receipts.

## After a promotion

Treat archive coverage as **unknown** until checked. With archive_mode on, WAL received while in recovery may have been marked done on the former standby. A hard loss with uploads pending can leave an older gap even if a probe on the new timeline passes. Never enable two writers to fix this. Inspect the history and last WAL of the previous timeline against the repository, run `pgbackrest --stanza=embryo verify` and force a new full backup and probe on the leader. Restore that full and replay a known subsequent test transaction on an isolated host before declaring protection healthy. Retain the previous history separately if necessary before expiry. A new full cannot fill an old gap. Alert the owner and report exposure from the last proven boundary until then.

## Recover away from the live service

1. Isolate the replacement, keep normal clients and Patroni away and fence the lost primary before resuming service. Use a compatible PostgreSQL major version, platform and extensions, the saved configuration and key, and preferably read-only repository access. List backups with `pgbackrest --stanza=embryo info`. Check the system identifier and intended timeline. Use a backup completed **before** the target. These steps assume the latest timeline. For a forked history inspect timeline history and select the intended branch explicitly with a DBA.
2. Keep `recover` and `run` together and run as postgres. Set `THROUGH` to the decimal cluster system identifier, a slash and the 24-character archived WAL name from the independent healthy probe record, at or beyond the selected backup stop. Use the exact `SYSTEM_ID/WAL` value printed by a successful probe. For a first restore or a repair trial record the identifier from `SELECT (pg_control_system()).system_identifier` and capture a known later segment on the source after a successful archive probe. Never guess the boundary from a surviving repository alone. If the monitor recorded a gap, use only the new repair candidate. The helper refuses a gap from the backup through the latest visible segment, a changed timeline or a missing required tail. A cold host cannot detect an unrecorded loss beyond the last visible file. Supply a new absolute path on an empty recovery disk with room for the whole cluster, tablespaces and WAL. Select one of the following alternatives. Substitute your actual label and UTC time.

```sh
./recover /srv/recovery/latest "$LABEL" latest --through "$THROUGH"
./recover /srv/recovery/minute "$LABEL" '2026-01-01 12:34:00+00' --through "$THROUGH"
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

Run `bash deploy/pitr/test.sh --outage` for the additional bounded loss rehearsal. It redirects a disposable encrypted repository to an unavailable path. It tests retention and then induces a drop with a test-only 32 MiB queue. Raw tools can report success afterwards. The test requires the alarm and restore refusal to persist until a replacement full is restored and reconciled.

Run `python3 deploy/pitr/test_guard.py` for policy, concurrent drop, timeline and stale-proof checks.
