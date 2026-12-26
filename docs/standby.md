# A second server that takes over

Two servers hold the same data. One serves the shops, the other keeps a copy and takes over by itself when the first is lost. A third, very small machine is a witness: it decides together with the others who may serve, so that a broken line between the two can never make both of them sell.

This does not replace backups. A mistake, such as a wrongly deleted database, reaches the copy within a moment. Keep the nightly backups and their second place from [deploy.md](deploy.md).

## What it promises

- **A confirmed sale is on both servers.** The till gets its answer only after both have written the sale to their disks. If the main server burns down a moment later, the sale is there.
- **Only one server can confirm sales.** The main one needs the standby's answer for every sale. Once the standby has taken over it stops answering, so an old main server that is cut off, or hangs, can confirm nothing. It also stops by itself as soon as it notices.
- **A lost standby does not stop the shops.** The main one waits up to about 10 seconds. Then it writes down with the witnesses that the standby is out of date, and goes on alone. From then on a standby that lacks sales is never allowed to take over. It catches up by itself when it is back.
- **Two of the three machines are enough.** With only one left, usually nothing is served until a person decides (see below), because one machine alone cannot know whether the others are gone or only out of reach. Only a main server that already went on alone may keep serving.

A sale that got no answer may or may not be saved. The app sends it again with the same `Idempotency-Key`, to whichever server is the main one, and it is saved once.

## How it works

PostgreSQL copies its log to the standby as it is written. [Patroni](https://patroni.github.io) runs beside each database, renews the main server's lease every few seconds with [etcd](https://etcd.io), which runs on all three machines, and turns the standby into the main server when the lease runs out.

`embryo-lite serve` runs on both servers and only ever uses the database on its own machine. While that is a copy it waits and does not listen. It starts to listen about a second after its database becomes the main one, and stops when that ends.

What the server itself does for this is small: `FLUSH` in `src/db.rs` waits for both disks, and `src/standby.rs` decides when to listen.

## How the apps find the main server

Each server has its own address, such as `a.example.com` and `b.example.com`, and its own certificate. Every app knows both. No address has to be moved, so nothing depends on a name being updated in time.

1. Keep using the server that answered last.
2. When it cannot be reached, answers 502 or 503, or takes longer than 8 seconds, ask `GET /health` of both at the same time, and wait at most 2 seconds. A 500 is no reason to change.
3. Use the one that answers 200. If both do, use the one with the higher number in the `reign` header. Remember the highest number seen, also after a restart, and never go back to a server with a lower one.
4. Send the same request again with the same `Idempotency-Key`. If neither server answers, ask again every second. A request that adds something and has no such key must not be repeated without asking the person.

During failover a sign-in stays valid because sign-ins are copied too. The reign grows when the other server takes over. Restoring a dump does not itself raise the reign. It comes from the PostgreSQL cluster creation time and timeline. Keep the highest observed reign in a trusted record outside the cluster. Use that record for the [restore checks](deploy.md#restoring) before reconnecting any shops. The web worker compares reigns during discovery in one running instance. A restart clears that memory, and a direct response from its usual address skips discovery. Never rely on the worker to fence an old server.

## What it needs

Two servers of the same size in one city but with different companies, and the smallest machine with a third company, or at least in another building. Each sale takes longer by the time a message needs to the other server and back, about 1 ms inside a city. Do not put them on different continents.

## Install

Do this on both servers unless it says otherwise. The files are in `deploy/standby`.

1. Connect the three machines with [WireGuard](https://www.wireguard.com/quickstart/). Give them private addresses such as 10.9.0.1, 10.9.0.2 and 10.9.0.3. Copying and voting only use these. Open the WireGuard port in the firewall for the other two machines, and nothing else than [deploy.md](deploy.md) names.
2. On all three machines, install etcd 3.6 from [its releases](https://github.com/etcd-io/etcd/releases) and compare the checksum. Put `etcd` and `etcdctl` in `/usr/local/bin`, run `useradd --system --shell /usr/sbin/nologin etcd`, fill in `etcd.env` and copy it to `/etc/etcd.env`. The names are `first`, `second` and `witness`. Copy `etcd.service` to `/etc/systemd/system`, then run `systemctl enable --now etcd` everywhere.
3. Install PostgreSQL 18 as in deploy.md, but let Patroni make the database. Ubuntu makes an empty one of its own that would start again at every boot and lock Patroni's out. Remove it right after installing, while it is still empty: `pg_dropcluster --stop 18 main`.
4. Install Patroni:

   ```bash
   apt install python3-venv
   python3 -m venv /opt/patroni
   /opt/patroni/bin/pip install 'patroni[etcd3]==4.1.6' 'psycopg[binary]==3.3.11'
   ```

5. Fill in `patroni.yml`. Make up the three passwords and use the same ones on both servers. Copy it and `deploy/embryo.conf` to `/etc/patroni`, then `chown -R postgres /etc/patroni && chmod 700 /etc/patroni`.
6. Copy `patroni.service`, run `systemctl enable --now patroni` on the first server, wait until it leads, then do the same on the second. `patronictl` shows both:

   ```bash
   sudo -u postgres /opt/patroni/bin/patronictl -c /etc/patroni/patroni.yml list
   ```

   One has to be `Leader`, the other `Sync Standby` and `streaming`.
7. Go on with deploy.md: the account and the database (on the leader only), the program and Caddy (on both, each with its own name), and `create-owner` (on the leader only). Leave out the lines about `embryo.conf` and `postgresql@18-main`.
8. Backups run on both servers. Give each its own folder in the second place, such as `offsite:backups/a` and `offsite:backups/b`. Restore on the main server only. The other one gets it by itself.
9. **Before the first shop uses it**, restart each of the three machines once, then switch off the main server the hard way. `list` has to look right again each time.

## The alarm

A standby that broke a month ago helps nobody. `embryo-alive` tells an outside service every minute that both servers are well, and that service writes to you when it hears nothing. Any service that expects a regular call works, such as [Healthchecks](https://healthchecks.io).

Install `jq` and `curl`, copy `embryo-alive` to `/usr/local/bin` and its two units to `/etc/systemd/system`, put `ADDRESS=` (this server's private address) and `ALIVE_URL=` (from the service) in `/etc/embryo/alive.env`, and run `systemctl enable --now embryo-alive.timer`. Use a separate call for each server, and **stop one server once to see that the message arrives.**

## Every day

- **Switch on purpose**, for example before an update that needs a restart: `patronictl -c /etc/patroni/patroni.yml switchover`. Tills wait a few seconds.
- **After a server was lost** and started again, it becomes the standby by itself. If `list` does not show it as `streaming` after ten minutes, copy it afresh: `patronictl -c /etc/patroni/patroni.yml reinit embryo NAME`.
- **Update PostgreSQL or the machine**: first the standby, then switch, then the other one.
- **Update embryo-lite**: put the new program on both servers, then restart it on the standby and on the main one. When its tables are newer, follow [Moving to a newer version](deploy.md#moving-to-a-newer-version) instead.
- **Never** end a database connection that waits for `SyncRep` with `pg_cancel_backend`, because a sale could then be confirmed that only one server has.

## When two of the three machines are gone

Nothing is served then. **First make certain that the other server is off and stays off**, in the control panel of the company that rents it out. If it came back together with the witness while this one is out of reach, the two would count as a majority and could serve without the sales made here.

Then, on the server that is left:

```bash
echo ETCD_FORCE_NEW_CLUSTER=true >> /etc/etcd.env
systemctl restart etcd
sed -i '/ETCD_FORCE_NEW_CLUSTER/d' /etc/etcd.env
```

It serves the shops after about half a minute, if it was the main server or an up-to-date standby. If it was neither, it lacks sales. Only `patronictl failover` makes it serve then, after asking you.

### Bringing the lost machines back

One machine at a time, the witness first. Start it in the company's rescue mode, or with its network off, and run `systemctl disable etcd patroni` before it can reach anything. A new machine needs only the install steps, without starting etcd. Then:

1. On the returning machine, start it normally and run `rm -r /var/lib/etcd/data`.
2. On the server that serves, add it. `NAME` is `witness`, `first` or `second`:

   ```bash
   etcdctl --endpoints=http://MY_ADDRESS:2379 member add NAME --learner --peer-urls=http://ITS_ADDRESS:2380
   ```

3. On the returning machine, put the two values that this printed, `ETCD_INITIAL_CLUSTER` and `ETCD_INITIAL_CLUSTER_STATE`, in `/etc/etcd.env` and run `systemctl enable --now etcd`.
4. On the server that serves, give it a vote. The number is the one that `member add` printed first:

   ```bash
   etcdctl --endpoints=http://MY_ADDRESS:2379 member promote NUMBER
   ```

5. If it is a database server, run `systemctl enable --now patroni` on it. `list` has to show it as `Sync Standby` before you go on.

## How it was tried

With made-up data on one machine with four cores, in three containers with these settings, PostgreSQL 18, Patroni 4.1.6 and etcd 3.6.14. Sixteen tills sold without a pause, 300 to 500 sales a second. Six of them kept trying one server only, to see whether an old main server confirms anything. Two more kept reading the newest sales on both. Afterwards every confirmed sale and every sale that had been shown was looked up in the main database, and `check` went through the books.

| What happened in the rush | Longest time without a sale |
|---|---|
| Main server switched off the hard way | 29 s |
| The same three times in one run, back and forth, 82,038 confirmed sales | 22 s each |
| Main server cut off from the other two, but not from the shops | 22 to 25 s |
| Patroni hangs on the main server | 0.8 s |
| Planned switch | 2.5 s |
| Only the main database crashes | 2.0 s |
| Standby switched off | 1.6 to 2.4 s |
| Witness switched off | none |
| etcd hangs on the witness and the standby | 0.1 s |
| All three machines switched off at once and started again | 6.3 s |
| Standby lost, then the main server, and only the old standby comes back | until the main server is back |
| Main server and witness lost for good, a person decides | 28 s after the command |

No confirmed sale was lost, none was saved twice, none that had been shown disappeared, and the books added up every time. In the last but one, the old standby lacked 14 seconds of sales and rightly refused to serve.

With both servers on that one machine, waiting for the standby made no difference in speed that could be measured.

Not tried: real rented servers, the distance between them, WireGuard, the units under systemd, the watchdog device, and the alarm.
