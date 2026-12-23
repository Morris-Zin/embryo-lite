# Running it on a server

These steps are for Ubuntu or Debian. A small rented server (2 cores, 4 GB) is far more than it needs.

## Install

Build on a machine with Rust and the same or an older Linux version, then copy `target/release/embryo-lite` and the `deploy` folder to the server. On the server, as root:

```bash
useradd --system --home-dir /var/lib/embryo --shell /usr/sbin/nologin embryo
install -m 755 embryo-lite deploy/embryo-backup /usr/local/bin/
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

A checked backup is made every night in `/var/lib/embryo/backups`, and the newest 14 are kept. These are on the same disk, so **also copy them somewhere else**. A lost server takes its local backups with it. Copy only finished backups, never the live `embryo.db`.

To make one at any time, as root:

```bash
systemctl start embryo-backup.service
```

To restore, as root, run these one at a time and stop if one fails. Put the backup's name in the fourth line.

```bash
systemctl stop embryo-lite
cd /var/lib/embryo
old="replaced-$(date +%s)"; mkdir "$old" && mv embryo.db* "$old"/
install -o embryo -g embryo -m 600 backups/NAME.db embryo.db
sudo -u embryo env EMBRYO_DB=/var/lib/embryo/embryo.db embryo-lite check
systemctl start embryo-lite
```

The third line moves the old database's `-wal` and `-shm` files away with it. Left behind, they would damage the restored one.

Vouchers entered after the backup are gone, and their numbers will be used again. Enter those vouchers again from the printed receipts before anyone takes returns.

## Updating

Run `systemctl start embryo-backup.service`, replace `/usr/local/bin/embryo-lite`, then run `systemctl restart embryo-lite`. The program refuses to open a database made by a different version of its tables instead of guessing.
