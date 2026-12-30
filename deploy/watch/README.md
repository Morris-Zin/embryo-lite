# A watcher on a separate host

The watcher polls the service, reads a small status report over SSH and sends JSON to one configurable HTTP adapter. Nothing here stops sales or modifies PostgreSQL. Pick the messenger and adapter separately. Use this **beside** the existing standby alarm. Start with a disposable endpoint.

**Do not rely on it yet.** It was only tried on one machine, with made-up reports. Before you switch it on for real, stop the service, make a backup fail and fill the disk past its limit on a machine without real data, see each alarm and its recovery arrive, and have the owner agree.

## On the database host

1. Install Python 3.11 or newer. Make a system group and an account called `embryo-report`, with no password and no database rights. Give the account a usable shell for a restricted SSH command. As root from this directory run

```sh
install -m 755 watch.py /usr/local/lib/embryo-watch.py
install -d -m 755 /var/lib/embryo-report
install -d -o embryo -g embryo-report -m 2750 /var/lib/embryo-report/nightly
install -d -o postgres -g embryo-report -m 2750 /var/lib/embryo-report/pitr
install -D -m 644 nightly.conf /etc/systemd/system/embryo-backup.service.d/watch.conf
install -D -m 644 pitr.conf /etc/systemd/system/embryo-pitr@.service.d/watch.conf
install -m 644 collector.json.example /etc/embryo-report.json
systemctl daemon-reload
```

2. Set the disk path in `/etc/embryo-report.json` to the data volume. The setgid directories let the reporter read the group-readable records without access to the backup files. If the physical backup and WAL probe timers are absent, omit their drop-in and remove `backup` and `check` from **both** JSON settings. Nightly success requires a successful service exit and a nonempty `EMBRYO_COPY_TO`. A failed copy is a failed backup. The existing copy job must still be configured and checked independently. The `-` signs in the drop-ins keep a missing folder or a full disk from stopping the backup itself. The report then grows old, and that is the alarm.
3. Restrict a dedicated monitor key in the reporter's authorized_keys to the monitor address and a forced command, with no forwarding or terminal. For example, replace the placeholders in

```
restrict,from="MONITOR_ADDRESS",command="/usr/bin/python3 /usr/local/lib/embryo-watch.py collect /etc/embryo-report.json" PUBLIC_KEY
```

4. After each job runs, execute the collector as the reporter. Verify the jobs appear and the device size is right. A missing first success is an alarm. A standby skips the archive tasks and invalidates its previous status. A successful probe after promotion cannot establish continuity across the switch. Check the WAL history and restore a new full backup before trusting the boundary again. For a pair, monitor the **active** host and its health route together. Move both settings on promotion and check the new leader immediately. A second disk-only deployment needs separate settings. The sample is for one primary.

## On the independent monitor host

1. Install Python 3.11+, OpenSSH and the same script. Create a system user `embryo-watch` with a private home directory. Provision the dedicated key and verify the database host key independently. Test the exact SSH command from the example as that user. It must print just the report. Keep both clocks synchronized.
2. As root install the units and a private settings file

```sh
install -m 755 watch.py /usr/local/lib/embryo-watch.py
install -o root -g embryo-watch -m 640 monitor.json.example /etc/embryo-watch.json
install -m 644 embryo-watch.{service,timer} /etc/systemd/system/
```

3. Edit the settings before starting. Choose an address returning 200 only when the service is well. The adapter must accept HTTPS POSTs, return 2xx after durable receipt and deduplicate by `Idempotency-Key`. Only loopback testing allows HTTP. The command array in `collect` runs as the monitor user, so restrict settings writes to administrators. Each installation needs its own persistent state file. The sample polls 30 seconds after each run ends. Allow additional time for delivery. It warns after 26 hours without either backup or after 180 seconds without a verified WAL probe. Tune for the actual write rate, failover and available space.
4. Run `systemctl daemon-reload`, `systemctl start embryo-watch.service`, inspect its journal, then `systemctl enable --now embryo-watch.timer`. Verify the monitor itself independently. A dead monitor or broken notification channel cannot deliver its own alarm.

The payload contains `id`, `site`, Unix `time`, `check`, `state` (failure or recovery) and `reason`. A failure remains open until a successful observation. Missing reports do not clear disk or backup alarms. The watcher groups nightly and physical backups as one incident. Failures entirely between observations may be missed. The durable queue retries in order with the same ID. A recipient without deduplication can receive duplicates after a lost acknowledgement. A non-2xx delivery leaves the unit failed and the event queued for the next poll.

The sample warns immediately at 25% free or 10 GB remaining, whichever comes first. Reserve enough for peak WAL, checkpoints, other data growth and the time to respond. Even an explicitly approved archive queue limit cannot bound total disk consumption. Neither monitor nor archive jobs stop sales automatically.

## Archive exposure

Install this watcher together with WAL archiving. The archive job records a failure count per completed probe. Two consecutive failures open an alarm, even across watcher restarts. Repeated polling of one failure counts once. Unknown history, stale proof or a confirmed gap bypass the delay. Exit 76 of the check or of the backup, or a gap in the guard state, opens a separate urgent `archive_gap` incident, even during an existing archive outage. It remains open until the database guard accepts an operator-verified replacement full and the next probe succeeds. Read `archive_proof.system`, `archive_proof.through` and `archive_proof.safe_since` in the off-host state. Use the system identifier and WAL name joined by a slash as the restore boundary. A gap needs a new verified generation on the same cluster and an advancing WAL name. An intentional change of cluster identity requires independently verifying and provisioning a new monitor state while retaining the previous incident history. Preserve that evidence and any incident history separately. A stale boundary cannot prove coverage after a drop.

### Gap before the first trusted probe

If the watcher sees a gap before saving any trusted boundary, even a successful later check cannot establish which backup replaced the broken one. Keep the state file. A stale first report is not trusted. Leave the incident open until the replacement full has been restored, reconciled and confirmed on the intended cluster using the archive guide.

Independently verify the system identifier against the intended cluster. Obtain the **new** generation and archived WAL name from the confirmed replacement's continuity record, cross-check the WAL against the repository and preserve those values off host. Do not use a success report alone. Once the collector has stopped reporting a gap, run the following as the watcher account on the monitor host, with synchronized clocks.

```sh
python3 /usr/local/lib/embryo-watch.py reestablish /etc/embryo-watch.json "$SYSTEM" "$GENERATION" "$WAL" --restored-and-reconciled
```

This records an operator attestation without clearing the incident. It cannot override an established proof. Recovery requires a fresh successful probe started after the attestation, matching both the verified system and generation and advancing beyond the verified WAL. A further gap report invalidates the attestation. Never delete monitor state to clear an alarm. Recovery establishes new coverage only.

A failed or late probe reports minutes since the start of the last probe that was accepted as proof, or that this boundary is unknown. This is a conservative estimate under normal ordered archiving. The exact loss is known only after recovery and comparison. When an independent journal is available, use a CSV containing only distinct transaction keys and confirmation times with time zones (`key,confirmed_at`). Use a verified safe boundary at or before the last successful probe start and an end time. Include clock uncertainty. For example

```sh
python3 exposure.py confirmations.csv 2026-01-01T12:00:00+00:00 2026-01-01T12:05:00+00:00
```

The count includes both boundaries, deduplicates replays by key and depends on a complete journal. Without one report the count as unknown. A file without the header line is refused. An owner can decide separately whether to suspend writes. No automatic write fencing is enabled.

Run `python3 -B -m unittest -v test_watch test_cold_start` here for loopback tests. They simulate disk pressure by moving a threshold and never fill the disk. They do not contact a messenger.
