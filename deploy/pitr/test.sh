#!/bin/bash
# No network. Use only a private socket, a generated key and a disposable local repository.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
if [ "${1:-}" != --isolated ]; then exec env -i PATH="$PATH" LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}" bash "$here/test.sh" --isolated "$@"; fi
root=$(mktemp -d /tmp/embryo-pitr.XXXXXXXX)
chmod 700 "$root"
cd "$root"
export PGHOST=$root PGPORT=15432 PGUSER=postgres PGDATABASE=postgres
export PGBACKREST_CONFIG=$root/lab.conf
umask 077
mkdir log state
export EMBRYO_PITR_STATE=$root/state EMBRYO_PITR_POLICY=$root/policy
start() {
    pg_ctl -D "$1" -l "$root/$1.log" -o "-c listen_addresses='' -k $root -p $PGPORT" start
}
query() { psql -XAt -v ON_ERROR_STOP=1 -c "$1"; }
stop() { pg_ctl -D "$1" -m fast stop; }
trap 'for d in source latest chosen repaired; do if test -f "$d/postmaster.pid"; then stop "$d"; fi; done' EXIT
initdb -U postgres -A trust --locale=C.UTF-8 -D source >/dev/null
sed "s@/usr/local/lib/embryo-pitr/run@$here/run@" "$here/archive.conf" >>source/postgresql.conf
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
pgbackrest --stanza=embryo check
through="$(query 'SELECT (pg_control_system()).system_identifier')/"$(pgbackrest --stanza=embryo --output=json info | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["archive"][-1]["max"])')
if "$here/recover" "$root/invalid" "$label" latest --through "${through%/*}/0000000100000000000000FF"; then exit 1; fi
test ! -e "$root/invalid"
if "$here/recover" "$root/foreign" "$label" latest --through "0/${through#*/}"; then exit 1; fi
test ! -e "$root/foreign"
stop source
mv source disconnected
if "$here/recover" "$root/disconnected" "$label" latest --through "$through"; then exit 1; fi
restore() {
    "$here/recover" "$root/$1" "$label" "$2" --through "$through"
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

# Exercise an intentional gap only in this temporary, private repository.
if [ "${2:-}" != --outage ]; then exit 0; fi
mv disconnected source
start source
"$here/run" confirm "$label" --restored-and-reconciled
"$here/run" check
cp lab.conf intact
offline() {
    sed "s|^repo1-path=.*|repo1-path=$root/unavailable|" intact >next
    if [ "$1" = drop ]; then
        # Force the same failure at two segments instead of consuming gigabytes.
        echo "discard-above 32MiB ACCEPT-RECOVERY-GAPS" >policy
    else
        # An unrelated limit in pgBackRest must not override the default.
        sed -i '/^\[global\]/a archive-push-queue-max=16MiB' next
    fi
    mv next lab.conf
}
online() { cp intact next; mv next lab.conf; }
expect() {
    local code=$1 actual=0
    shift
    "$@" || actual=$?
    test "$code" = "$actual"
}
segment() { query 'SELECT pg_walfile_name(pg_current_wal_lsn())'; }
sale() {
    query "INSERT INTO entries VALUES ($1)"
    query 'SELECT pg_switch_wal()'
    sleep 1
}
offline retain
sale 3
sale 4
for i in {1..30}; do
    if [ "$(query 'SELECT failed_count FROM pg_stat_archiver')" -gt 0 ]; then break; fi
    sleep 1
done
test "$(query 'SELECT failed_count FROM pg_stat_archiver')" -gt 0
before=$(segment)
expect 1 "$here/run" check
expect 1 "$here/run" check
test "$(segment)" = "$before"
test "$(find source/pg_wal/archive_status -name '*.ready' | wc -l)" -ge 2
online
sale 5
pgbackrest --stanza=embryo --archive-timeout=90 check
"$here/run" check
offline drop
for i in {6..12}; do sale "$i"; done
for i in {1..30}; do
    if grep -q 'dropped WAL file' source.log; then break; fi
    sleep 1
done
grep 'dropped WAL file' source.log
expect 76 "$here/run" check
# This fixture has a two-segment queue. Files must be retained without
# a cap and dropped above the test limit, allowing one segment in flight.
test "$(find source/pg_wal/archive_status -name '*.ready' | wc -l)" -le 3
echo keep >policy
online
sale 13
pgbackrest --stanza=embryo --archive-timeout=90 check
pgbackrest --stanza=embryo verify
pgbackrest --stanza=embryo info
expect 76 "$here/run" check
expect 76 "$here/run" backup
expect 76 "$here/recover" "$root/broken" "$label" latest --through "$through"
test ! -e "$root/broken"
# A replacement without the original state still has to detect the gap.
mkdir clean
( export EMBRYO_PITR_STATE=$root/clean
  expect 76 "$here/recover" "$root/cold" "$label" latest --through "$through"
  test ! -e "$root/cold" )
"$here/run" repair
cp state/continuity.json candidate
"$here/run" repair
cmp state/continuity.json candidate
expect 76 "$here/run" check
expect 76 "$here/run" confirm "$label" --restored-and-reconciled
label=$(python3 -c 'import json; print(json.load(open("state/continuity.json"))["candidate"])')
sale 14
pgbackrest --stanza=embryo check
through="$(query 'SELECT (pg_control_system()).system_identifier')/"$(pgbackrest --stanza=embryo --output=json info | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["archive"][-1]["max"])')
stop source
restore repaired latest 1,2,3,4,5,6,7,8,9,10,11,12,13,14
start source
"$here/run" confirm "$label" --restored-and-reconciled
"$here/run" check
echo "Outage, gap refusal and verified restart passed."
