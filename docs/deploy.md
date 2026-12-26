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

As root, with a backup from the server or fetched with `rclone copy`:

```bash
embryo-restore /var/lib/embryo/backups/NAME.dump
```

Photos come back from the folder `photos` beside the backup. If some are missing, it says which and goes on. Put the files there later and run `embryo-lite restore-photos <folder>`.

It loads the backup beside the live database and checks it before it stops the server. The database it replaces is renamed, not deleted, and the last line says to what. If anything fails, the live one stays as it was. **Try this once before you need it.**

Vouchers entered after the backup are gone, and their numbers will be used again. Enter those vouchers again from the printed receipts before anyone takes returns.

Once you are sure, remove the replaced database with `dropdb`, because it takes as much room as the live one.

## Updating

Before replacing the running program, [try the update](#trying-an-update) on a separate machine with made-up shops. The database version and the [API numbers](api.md#signing-in) are different things. Even if the old till understands the new API, the new program may refuse the old tables. There is no automatic migration.

1. Run `systemctl start embryo-backup.service`.
2. Keep the old program: `cp /usr/local/bin/embryo-lite /root/embryo-lite.old`.
3. Install the new one and run `systemctl restart embryo-lite`. Use the [installation check](#install) to confirm that `/health` answers `ok`. The service keeps trying even when the program refuses to start.

Do this with `systemctl restart` or `stop`, not with `kill -9`. A server that stops in peace leaves the file `/var/lib/embryo/copies`, so that the computers and phones in the shops then fetch only what changed, and not every product again. The file holds the products, their prices and the stock, but no costs, and only the account `embryo` can read it. The first restart after a week makes them fetch everything all the same, so that no fault in one of their copies lasts longer. It may be deleted at any time. Nothing else depends on it.

If the new program refuses the database version on its first start, it has left the tables alone. Put the old program back and restart it on the same database. There is no need to restore a backup for this refusal.

If the new program has accepted vouchers, pause sales, including offline sales, and disconnect the tills before deciding how to go back. The old program may refuse a request that uses a new field, even with the key of an already saved voucher.

Installing the old program and [restoring](#restoring) the backup from step 1 loses every change since the backup, including sales made before the restart. It also loses the replies kept for their keys. A retry can make a new sale, and an old number can now mean a different sale. The restore starts the service again by itself. Keep the newer database and reconcile missing vouchers and unanswered requests before reconnecting the tills.

### Trying an update

Use a disposable machine with [the installation above](#install), no real data and no other tills. Changing `EMBRYO_DB` alone will not do. The restore script replaces the database named `embryo` and restarts `embryo-lite.service`. Keep both programs and do this on one business day.

1. With the old program, [create](api.md#setup) Shop A with zero opening cash, a supplier and a product at 1,000 cents a piece. Buy 10 pieces at 600 cents each on credit (`paid_cents` set to `0`). Sell 2 for cash. Take a backup. Sell one more for cash. Use a fresh [key](api.md#posting-vouchers-safely) for each voucher and keep the sale numbers, bodies and keys.
2. Leave the old server running. Put the new executable at `/usr/local/bin/embryo-lite.new` and run the following check. If it fails, stop the update and check that the old program still shows both sales. Never change the version number by hand.

   ```bash
   sudo -u embryo env EMBRYO_DB='postgresql:///embryo?host=/var/run/postgresql' /usr/local/bin/embryo-lite.new check
   ```

3. If it passes, save the old executable, install `embryo-lite.new` as `/usr/local/bin/embryo-lite` and restart the service. Check `/health` and its `api` header. Send the second sale again from the same shop with the same body and key. Expect the same number, two sales, 3,000 cents in the drawer and 7 pieces worth 4,200 cents. Sell one more for cash with a fresh key. Expect three sales and 6 pieces worth 3,600 cents.
4. Only in this rehearsal, put the old program back and restore the backup. Expect just the first sale, 2,000 cents and 8 pieces worth 4,800 cents. Both databases can pass `check` even though only one has all three sales.
