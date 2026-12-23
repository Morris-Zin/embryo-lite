# Running it on a server

These steps are for Ubuntu or Debian. A small rented server (2 cores, 4 GB) is far more than it needs.

## Install

Build on a machine with Rust and the same or an older Linux version, then copy `target/release/embryo-lite` and the `deploy` folder to the server. On the server, as root:

```bash
useradd --system --home-dir /var/lib/embryo --shell /usr/sbin/nologin embryo
install -m 755 embryo-lite deploy/embryo-backup deploy/embryo-restore /usr/local/bin/
install -m 644 deploy/*.service deploy/*.timer /etc/systemd/system/
install -d -o embryo -g embryo -m 700 /var/lib/embryo
systemctl daemon-reload
```

Create the owner account. Run this line by itself, then type the password. It shows as you type.

```bash
sudo -u embryo env EMBRYO_DB=/var/lib/embryo/embryo.db embryo-lite create-owner owner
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

A checked backup is made every night in `/var/lib/embryo/backups`, and the newest 14 are kept. To make one at any time, as root:

```bash
systemctl start embryo-backup.service
```

Copy only finished backups, never the live `embryo.db`.

### A second place

A lost server takes its own backups with it. [rclone](https://rclone.org) can copy each new backup to cloud storage such as Backblaze B2, Cloudflare R2 or Google Drive.

1. Install it with `apt install rclone`.
2. Run `sudo -u embryo rclone --config /var/lib/embryo/rclone.conf config`. Add your storage, then add a second remote of type `crypt` on top of it, named `offsite`. Everything is then encrypted before it leaves the server.
3. Keep the crypt passwords somewhere other than this server. Without them the copies cannot be read.
4. Run these:

```bash
mkdir -p /etc/embryo
echo 'EMBRYO_COPY_TO=offsite:backups' > /etc/embryo/backup.env
systemctl start embryo-backup.service && journalctl -u embryo-backup -n 5
```

The last line should say `copied to offsite:backups`. Set how long the storage keeps old copies in its own settings.

`systemctl list-units --failed` shows when the last backup or copy failed. A copy that failed one night is caught up on the next.

### Restoring

As root, with a backup from the server or fetched with `rclone copy`:

```bash
embryo-restore /var/lib/embryo/backups/NAME.db
```

It checks the backup before it stops the server. The database it replaces is moved aside, not deleted. If anything fails, it puts the old database back and starts the server again. **Try this once before you need it.**

Vouchers entered after the backup are gone, and their numbers will be used again. Enter those vouchers again from the printed receipts before anyone takes returns.

## Updating

1. Run `systemctl start embryo-backup.service`.
2. Keep the old program: `cp /usr/local/bin/embryo-lite /root/embryo-lite.old`.
3. Install the new one and run `systemctl restart embryo-lite`.

If the new version stores data differently, it upgrades the database when it starts. It first keeps the old one as `embryo.db.version2`, or whichever version it was. The older program can only open that copy.

To go back, as root:

```bash
install -m 755 /root/embryo-lite.old /usr/local/bin/embryo-lite
embryo-restore /var/lib/embryo/embryo.db.version2
```

Vouchers entered since the update are lost, so decide early.
