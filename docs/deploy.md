# Running it on a server

These steps are for Ubuntu or Debian. A small rented server (2 cores, 4 GB) is enough.

To try the apps on made-up shops, `deploy/test-server/setup.sh` does all of this on a fresh Ubuntu 24.04 with 1 GB of memory. Then set the passwords with `set-passwords.sh` beside it. `renew.sh` moves it to a newer version with fresh made-up shops and the same passwords.

The same script does the steps below for the shops' own server: `deploy/test-server/setup.sh HOST real`, on a fresh Ubuntu 24.04 with 4 GB. It also serves the web app, opens only ports 22, 80 and 443, and has the machine install security updates by itself. Go on with `create-owner`, start the server as below, and set up [a second place](#a-second-place) for the backups. `deploy/rehearsal/run.sh` tries such a server with three years of made-up sales first, and says how.

## Install

Install PostgreSQL 18 from [its own packages](https://www.postgresql.org/download/linux/ubuntu/), because the ones of Ubuntu and Debian can be older. It should only listen on the machine itself, which is how it comes.

Build on a machine with Rust and the same or an older Linux version, then copy `target/release/embryo-lite` and the `deploy` folder to the server. On the server, as root:

```bash
useradd --system --home-dir /var/lib/embryo --shell /usr/sbin/nologin embryo
install -m 755 embryo-lite deploy/embryo-backup deploy/embryo-restore /usr/local/bin/
install -m 644 deploy/*.service deploy/*.timer /etc/systemd/system/
install -d -o embryo -g embryo -m 700 /var/lib/embryo
install -m 644 deploy/embryo.conf /etc/postgresql/18/main/conf.d/
systemctl restart postgresql@18-main
cd / && runuser -u postgres -- createuser embryo
runuser -u postgres -- createdb --owner embryo --template template0 --encoding UTF8 --locale-provider builtin --locale C.UTF-8 embryo
systemctl daemon-reload
```

There is no database password. PostgreSQL lets the system account `embryo` in as the user of the same name, and nobody else.

Create the owner account. Run this line by itself, then type the password. It shows as you type.

```bash
sudo -u embryo env EMBRYO_DB='postgresql:///embryo?host=/var/run/postgresql' embryo-lite create-owner owner
```

Start the server. The last command should print `ok`.

```bash
systemctl enable --now embryo-lite.service embryo-backup.timer
curl --retry 5 --retry-connrefused http://127.0.0.1:8088/health
```

## Put HTTPS in front

Never open port 8088 to the internet. Install [Caddy](https://caddyserver.com/docs/install), point your domain at the server, put the domain in `deploy/Caddyfile`, and copy it to `/etc/caddy/Caddyfile`. Then run `systemctl reload caddy`.

Allow only SSH, port 80 and port 443 in the firewall. Keep Caddy on the same machine: the server trusts the visitor address it reports only from there.

## Backups

A backup is made every night in `/var/lib/embryo/backups`, and the newest 14 are kept. To make one at any time, as root:

```bash
systemctl start embryo-backup.service
```

Photos are not in these files. They never change, so the backup writes each one once to `/var/lib/embryo/backups/photos` and leaves it there. Copy that folder together with the backup when you move either. The database holds the photos too, so a [second server](standby.md) has them.

A nightly backup can lose a day of vouchers if the disk fails. To lose only minutes, add [pgBackRest](https://pgbackrest.org), which also copies every change as it happens.

### A second place

A lost server takes its own backups with it. To go on selling when a server is lost, add [a second server that takes over](standby.md). It does not replace this second place. [rclone](https://rclone.org) can copy each new backup to cloud storage such as Backblaze B2, Cloudflare R2 or Google Drive.

1. Install it with `apt install rclone`.
2. Run `sudo -u embryo rclone --config /var/lib/embryo/rclone.conf config`. Add your storage, then add a second remote of type `crypt` on top of it, named `offsite`. Everything is then encrypted before it leaves the server.
3. Keep the crypt passwords somewhere other than this server. Without them the copies cannot be read.
4. Run these:

```bash
mkdir -p /etc/embryo
echo 'EMBRYO_COPY_TO=offsite:backups' > /etc/embryo/backup.env
systemctl start embryo-backup.service && journalctl -u embryo-backup -n 5
```

The last line should say `copied to offsite:backups`. For Cloudflare R2, `deploy/second-place.sh` does steps 1, 2 and 4 without anybody seeing the key. **Step 3 stays yours:** keep what `second-place.sh show` prints somewhere else. Set how long the storage keeps old copies in its own settings.

`systemctl list-units --failed` shows when the last backup or copy failed. A copy that failed one night is caught up on the next.

### Restoring

Keep an independent record of the highest `reign` header from `GET /health`. Update it at each takeover. Keep the last issued number **per shop and voucher kind** with the underlying receipts or journal outside this database. A backup cannot tell you what happened after it.

Before restoring, block access from shops and integrations to **both** servers, stop retries and fence any lost primary. Keep access blocked through service restarts. Save the current data if possible. Compare the highest trusted reign from the old service, monitoring and tills. If the records are incomplete, keep the replacement isolated until you can establish that bound.

Set `LAST_REIGN` to the highest reign observed before recovery from those trusted external records. Never take this number from the replacement or the dump. On a replacement cluster, as root, run

```bash
embryo-restore /var/lib/embryo/backups/NAME.dump --after-reign "$LAST_REIGN" --reconcile-offline
```

The replacement must have a strictly higher reign. A cluster initialized too early can fail this check even when its database is empty. Use a freshly initialized cluster with a correct clock. Never lower the recorded value to force a restore. Only when restoring in place on the **same** cluster and timeline, use `--same-reign` instead. That requires an exact match. The number alone cannot prove cluster identity. Verify the destination independently.

`--reconcile-offline` confirms you have already blocked access. The script restarts the service for local checks. It does not close the network or change the numbering rules.

Photos come back from the folder `photos` beside the backup. If some are missing, it says which and goes on. Put the files there later and run `embryo-lite restore-photos <folder>`.

The script first loads the backup into a separate database. If the first check fails, it runs `upgrade` there and checks again. An unsupported schema or a failed check leaves the original database in place without stopping the service. Only after a successful check does it stop the server. It renames the old database and prints its new name. **Try this once before you need it.**

Before reopening, check the actual `/health` reign against the recorded bound. Vouchers and retry keys entered after the backup are gone. Their numbers can be used again, even for different sales. Reconcile against the independent records, including payment receipts, in the original order for each shop and voucher kind. Re-enter only verified missing transactions, preserving retry keys where available. Compare the resulting numbers and linked records, money and stock. Run `embryo-lite check`. Reconcile cached voucher IDs, queued returns and pending retries against the actual restored transactions before reconnecting tills. An old ID can now point to a different sale. If anything is missing or cannot be matched, keep shops offline and recover a later durable copy or investigate the discrepancy. A number alone cannot reconstruct a sale. Never take returns against an unreconciled number.

Once you are sure, remove the replaced database with `dropdb`, because it takes as much room as the live one.

## Updating

1. Run `systemctl start embryo-backup.service`.
2. Keep the old program: `cp /usr/local/bin/embryo-lite /root/embryo-lite.old`.
3. Install the new one and run `systemctl restart embryo-lite`.

Do this with `systemctl restart` or `stop`, not with `kill -9`. A server that stops in peace leaves the file `/var/lib/embryo/copies`, so that the computers and phones in the shops then fetch only what changed, and not every product again. The file holds the products, their prices and the stock, but no costs, and only the account `embryo` can read it. The first restart after a week makes them fetch everything all the same, so that no fault in one of their copies lasts longer. It may be deleted at any time. Nothing else depends on it.

### Moving to a newer version

When the tables changed, a program for the old ones cannot use them, and the other way round. So the order matters. As root, with the new program in this folder, while no shop is selling:

```bash
systemctl stop embryo-lite &&
systemctl start embryo-backup.service &&
install -m 755 embryo-lite /usr/local/bin/embryo-lite.new &&
sudo -u embryo env EMBRYO_DB='postgresql:///embryo?host=/var/run/postgresql' embryo-lite.new upgrade &&
cp /usr/local/bin/embryo-lite /root/embryo-lite.old &&
mv /usr/local/bin/embryo-lite.new /usr/local/bin/embryo-lite &&
rm -f /var/lib/embryo/copies
systemctl start embryo-lite
```

`deploy/test-server/setup.sh` does the same by itself.

`upgrade` changes the tables and keeps what is in them. It recalculates every total before it saves. If a step fails or something does not add up, it says so, the database stays as it was, and the old program goes on. To try it on a copy, follow the [restore checks](#restoring) on an isolated machine with the new program and a supported backup. A successful restore replaces the target database.

No server may run meanwhile. `upgrade` changes nothing when one is connected, and a server without connections finds out and stops writing. Programs from before `upgrade` existed do not find out and could still save a sale. So each of them must be stopped and unable to start again, on every machine that reaches the database: `systemctl disable --now embryo-lite` elsewhere, then `pgrep embryo-lite` finds none.

With [a second server](standby.md), stop the program on both, put the new one on both, and run `upgrade` on the main one. The other database follows by itself.

To go back, install the old program and restore the backup from before. Vouchers entered since then are lost, so decide early.
