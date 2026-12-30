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

The nightly backup and its second place leave out the faces of [badge sign-ins](api.md#photos). The server deletes them after three months, and a copy elsewhere would stay. After a restore from such a backup they are gone, and the history still says who signed in. Physical copies of the whole database, as pgBackRest makes them, do hold these faces until the copies themselves expire. A restore from one can bring back faces that were deleted since, and the next nightly backup deletes those that are too old again.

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

[Try the update](#trying-an-update) on a separate machine with made-up shops. The [API numbers](api.md#signing-in) say which tills can talk to the server. The database version says which program can use the tables. Starting the server does not run `upgrade`.

**If the tables changed or you are unsure**, use [the upgrade procedure](#moving-to-a-newer-version) below. For a replacement with the same tables, use these steps.

1. Run `systemctl start embryo-backup.service`.
2. Keep the old program with `cp /usr/local/bin/embryo-lite /root/embryo-lite.old`.
3. Install the new one and run `systemctl restart embryo-lite`. Confirm that [the installation check](#install) gives `ok`. The service keeps trying even if the program refuses to start.

Do this with `systemctl restart` or `stop`, not with `kill -9`. A server that stops in peace leaves the file `/var/lib/embryo/copies`, so that the computers and phones in the shops then fetch only what changed, and not every product again. The file holds the products, their prices and the stock, but no costs, and only the account `embryo` can read it. The first restart after a week makes them fetch everything all the same, so that no fault in one of their copies lasts longer. It may be deleted at any time. Nothing else depends on it.

### Moving to a newer version

Pause sales, including offline sales, and stop retries. Keep the tills disconnected until the checks pass. Stop every other server that can reach this database and prevent it from starting again. In particular, an older program without the version guard can reconnect and write after a change even if no connections show now.

On the primary, as root with the new program in this folder, stop the service and back up with the old program. Keep the old executable before changing any tables. Run the following chain once. On any failure the chain stops. [Check the database](#going-back) before restarting.

```bash
systemctl stop embryo-lite &&
systemctl start embryo-backup.service &&
cp /usr/local/bin/embryo-lite /root/embryo-lite.old &&
install -m 755 embryo-lite /usr/local/bin/embryo-lite.new &&
db='postgresql:///embryo?host=/var/run/postgresql' &&
sudo -u embryo env EMBRYO_DB="$db" /usr/local/bin/embryo-lite.new upgrade &&
sudo -u embryo env EMBRYO_DB="$db" /usr/local/bin/embryo-lite.new check &&
mv /usr/local/bin/embryo-lite.new /usr/local/bin/embryo-lite &&
rm -f /var/lib/embryo/copies &&
systemctl start embryo-lite
```

Confirm `/health` and its `api` header before reconnecting. The check above also runs when the tables already match and `upgrade` has no work to do. For an older database the new program needs a step for each version in between. Never change the version number by hand.

The automated installer `deploy/test-server/setup.sh` handles schema changes during setup. It tries to restart the old program on failure. The manual commands above leave that decision to you.

`upgrade` changes the tables and keeps what is in them. It recalculates every total before it saves. If a step fails or something does not add up, it says so, the database stays as it was, and the old program goes on. To try it on a copy, follow the [restore checks](#restoring) on an isolated machine with the new program and a supported backup. A successful restore replaces the target database.

For a schema change the command checks for other connections. Newer servers also check the version when reconnecting. Neither check can stop a program that predates the guard. On other machines running the service, use `systemctl disable --now embryo-lite` and confirm that `pgrep embryo-lite` finds none before you begin.

With [a second server](standby.md), stop both programs before the backup. Run `upgrade` only on the primary. The other database follows by itself. Install the matching program on both and re-enable the stopped services after checking the upgrade.

### Going back

Keep shops and retries paused. Stop the service before replacing a program that keeps restarting. Run each candidate’s `check` command as `embryo` against the same database as above. If the old executable is under `/root`, stage a copy in `/usr/local/bin` first. If the upgrade was interrupted, the last message may have been lost after the change committed.

- **No change to the tables.** If the new program refused the version on first start or `upgrade` refused the database, confirm that the old program still passes `check`. Put it back and restart on the same database. There is no need to restore a backup for this refusal.
- **Tables upgraded.** If the old program no longer fits, keep the upgraded database. Finish installing the matching program or repair it before resuming. There is no automatic downgrade.
- **New vouchers accepted.** Preserve the current database and its saved replies. Even with the same tables, test the old program on a copy before switching back. It may refuse a request with a new field even when the key belongs to an existing voucher.

[Restoring](#restoring) an earlier backup loses later changes and their saved replies from the active database. A retry can then create another sale and an old number can refer to a different voucher. Keep the newer database. The restore restarts the service, so block access separately until you have reconciled receipts, unanswered requests, voucher numbers, money and stock.

### Trying an update

Use a disposable machine with [the installation above](#install), no real data and no other tills. Keep both programs. Do this on one business day.

1. With the old program, [create](api.md#setup) Shop A with zero opening cash, a customer, a supplier and a product at 1,000 cents a piece. Buy 10 pieces at 600 cents each on credit. Sell 2 for cash and then 1 more for cash. Keep the sale numbers, bodies and [keys](api.md#posting-vouchers-safely). Use a fresh key for each voucher.
2. Follow [the upgrade procedure](#moving-to-a-newer-version), taking the backup after both sales. On refusal, follow [Going back](#going-back) and verify that both sales remain. Otherwise send the second sale again from the same shop with the same body and key. Expect its original number, two sales, 3,000 cents in the drawer and 7 pieces worth 4,200 cents.
3. Sell one more for cash with a fresh key. Expect three sales, 4,000 cents and 6 pieces worth 3,600 cents. Check the supplier debt of 6,000 cents.
4. On a separate disposable installation, [restore](#restoring) the backup with the matching program. Changing `EMBRYO_DB` alone will not isolate a restore. The script replaces the database named `embryo` and restarts its service. Expect only the first two sales and their balances. Both databases can pass `check` even though only one has all three sales.
