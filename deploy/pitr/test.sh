#!/bin/bash
# No network. Use only a private socket, a generated key and a disposable local repository.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
if [ "${1:-}" != --isolated ]; then exec env -i PATH="$PATH" LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}" bash "$here/test.sh" --isolated; fi
root=$(mktemp -d /tmp/embryo-pitr.XXXXXXXX)
chmod 700 "$root"
cd "$root"
export PGHOST=$root PGPORT=15432 PGUSER=postgres PGDATABASE=postgres
export PGBACKREST_CONFIG=$root/lab.conf
umask 077
mkdir log
start() {
    pg_ctl -D "$1" -l "$root/$1.log" -o "-c listen_addresses='' -k $root -p $PGPORT" start
}
query() { psql -XAt -v ON_ERROR_STOP=1 -c "$1"; }
stop() { pg_ctl -D "$1" -m fast stop; }
trap 'for d in source latest chosen; do if test -f "$d/postmaster.pid"; then stop "$d"; fi; done' EXIT
initdb -U postgres -A trust --locale=C.UTF-8 -D source >/dev/null
cat "$here/archive.conf" >>source/postgresql.conf
cat >lab.conf <<CONFIG
[global]
repo1-path=$root/repo
log-path=$root/log
lock-path=$root/locks
repo1-cipher-type=aes-256-cbc
repo1-cipher-pass=$(openssl rand -hex 32)
repo1-retention-full=2
repo1-bundle=y
start-fast=y
[embryo]
pg1-path=$root/source
pg1-socket-path=$root
pg1-port=$PGPORT
pg1-user=postgres
CONFIG
start source
pgbackrest --stanza=embryo stanza-create
query 'CREATE TABLE entries (id int primary key)'
"$here/run" backup
label=$(pgbackrest --stanza=embryo --output=json info | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["backup"][-1]["label"])')
query 'INSERT INTO entries VALUES (1)'
sleep 1
cut=$(date -u '+%Y-%m-%d %H:%M:%S+00')
sleep 1
query 'INSERT INTO entries VALUES (2)'
"$here/run" check
stop source
mv source disconnected
if "$here/recover" "$root/disconnected" "$label" latest; then exit 1; fi
restore() {
    "$here/recover" "$root/$1" "$label" "$2"
    start "$1"
    for i in {1..60}; do
        if [ "$(query 'SELECT pg_is_in_recovery()')" = f ]; then break; fi
        sleep 1
    done
    test "$(query 'SELECT pg_is_in_recovery()')" = f
    test "$(query 'SHOW archive_mode')" = off
    test "$(query "SELECT string_agg(id::text, ',' ORDER BY id) FROM entries")" = "$3"
    stop "$1"
}
restore latest latest 1,2
restore chosen "$cut" 1
echo "Both restores passed. Disposable test directory: $root"
