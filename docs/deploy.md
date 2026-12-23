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

Create the owner account. Type the password when it waits for one.

```bash
sudo -u embryo env EMBRYO_DB=/var/lib/embryo/embryo.db embryo-lite create-owner owner
systemctl enable --now embryo-lite.service embryo-backup.timer
curl http://127.0.0.1:8088/health
```

## Put HTTPS in front

Never open port 8088 to the internet. Install [Caddy](https://caddyserver.com/docs/install), point your domain at the server, put the domain in `deploy/Caddyfile`, and copy it to `/etc/caddy/Caddyfile`. Then run `systemctl reload caddy`.

Allow only SSH, port 80 and port 443 in the firewall. Keep Caddy on the same machine: the server trusts the visitor address it reports only from there.

## Backups

A checked backup is made every night in `/var/lib/embryo/backups`, and the newest 14 are kept. These are on the same disk, so **also copy them somewhere else**. A lost server takes its local backups with it.

To restore, as root:

```bash
systemctl stop embryo-lite
cd /var/lib/embryo
mkdir replaced && mv embryo.db* replaced/
install -o embryo -g embryo -m 600 backups/<file>.db embryo.db
sudo -u embryo env EMBRYO_DB=embryo.db embryo-lite check
systemctl start embryo-lite
```

Move the `-wal` and `-shm` files away together with the old database, as above. Sales made after the backup are not in it.

## Updating

Back up, replace `/usr/local/bin/embryo-lite`, then run `systemctl restart embryo-lite`. The program refuses to open a database made by a different version of its tables instead of guessing.
