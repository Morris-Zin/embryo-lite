#!/usr/bin/env bash
# Tries a new server with three years of made-up sales before the first real one. Run as root on
# the server, in this order, after deploy/test-server/setup.sh HOST real:
#   run.sh fill            made-up shops, about 6 GB. Refused if anybody can sign in already
#   run.sh speed           how fast its disk, one till, and all tills at once are
#   run.sh rush SECONDS    sixteen tills. Restart the machine the hard way meanwhile. It prints
#                          each confirmed sale, so catch that on another computer
#   run.sh books < FILE    is every sale in what rush printed there once, and do the books add up
#   run.sh empty           throws the made-up shops away and leaves the server as it was before
# The made-up owner has a random password. It and the sign-ins are only in /root/rehearsal.
set -euo pipefail
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
work=/root/rehearsal
umask 077
mkdir -p "$work"
cd "$work"
as() { user="$1"; shift; (cd / && runuser -u "$user" -- "$@"); }
sql() { as postgres psql -qtA -v ON_ERROR_STOP=1 embryo "$@"; }
lite() { as embryo env EMBRYO_DB='postgresql:///embryo?host=/var/run/postgresql' embryo-lite "$@"; }
new_database() { as postgres createdb --owner embryo --template template0 --encoding UTF8 --locale-provider builtin --locale C.UTF-8 embryo; }
up() { curl -fsS --retry 20 --retry-delay 1 --retry-connrefused http://127.0.0.1:8088/health; echo; }
sign_in() {
  : > tokens
  for shop in 1 2 3 4 5 6; do
    printf '{"username":"owner","password":"%s","shop_id":%s}' "$(cat password)" "$shop" |
      curl -fsS http://127.0.0.1:8088/login -H 'content-type: application/json' -d @- |
      python3 -c 'import json, sys; print(json.load(sys.stdin)["token"])' >> tokens
  done
}
storm() { ./storm 127.0.0.1:8088 tokens "$@"; }
# The mark lies in the database itself, so a backup and a renamed database have it too, and a
# real database put in its place does not. Only what has the mark of this rehearsal is deleted.
has_mark() {
  local there
  there=$(as postgres psql -qtA -v ON_ERROR_STOP=1 "$1" -c "SELECT to_regclass('rehearsal.mark')")
  [ -n "$there" ] || return 1
  there=$(as postgres psql -qtA -v ON_ERROR_STOP=1 "$1" -c 'SELECT mark FROM rehearsal.mark')
  [ -n "$there" ] && [ "$there" = "$(cat "$work/filled")" ]
}
made_up() {
  if [ ! -s "$work/filled" ] || ! has_mark embryo; then
    echo "the database on this server is not the made-up one. Nothing was done" >&2
    exit 1
  fi
}

case "${1:-}" in
fill)
  # On a line of its own, so that a database that does not answer stops this.
  used=$(sql -c "SELECT to_regclass('users')")
  [ -z "$used" ] || { echo "somebody uses this server already" >&2; exit 1; }
  # From its own folder, because the version of Rust is written down in this checkout.
  (cd "$here/storm" && CARGO_TARGET_DIR="$work/build" nice /root/.cargo/bin/cargo build --release --locked)
  install -m 700 build/release/storm storm
  systemctl stop embryo-lite
  openssl rand -hex 24 > password
  lite create-owner owner < password
  openssl rand -hex 16 > filled
  as embryo psql -q -v ON_ERROR_STOP=1 embryo -c "CREATE SCHEMA rehearsal; CREATE TABLE rehearsal.mark AS SELECT '$(cat filled)' AS mark"
  sql < "$here/seed.sql"
  rm -f /var/lib/embryo/copies
  systemctl start embryo-lite
  up
  sign_in
  ;;
speed)
  made_up
  echo "== machine"
  nproc; free -m; df -h /
  echo "== how long one safe write to the disk takes"
  as postgres /usr/lib/postgresql/18/bin/pg_test_fsync -s 2 -f /var/lib/postgresql/18/fsync.tmp | awk '/fdatasync .*ops/ && !told++'
  echo "== warming up"
  storm 5 sale:8 scan:4 name:2 list:2 > /dev/null
  vmstat 5 > vmstat.txt & watch=$!
  echo "== one at a time"
  for kind in sale scan name; do storm 5 "$kind:1"; done
  echo "== a very busy day in six shops: 20 sales, 60 scans and 20 searches a second"
  storm 20 sale:30:20 scan:30:60 name:20:20 today:6:6 list:6:6
  free -m
  echo "== as fast as it can, one kind at a time"
  for kind in sale:16 hot:16 huge:4 scan:8 name:8 stock:4 cust:4 list:8 today:8 profit:4 debts:4; do storm 4 "$kind"; done
  kill "$watch"
  echo "== most taken by other customers of the same machine, in percent"
  awk 'NR > 3 && $17 > most { most = $17 } END { print most + 0 }' vmstat.txt
  echo "== memory afterwards"
  free -m
  grep VmHWM "/proc/$(systemctl show -P MainPID embryo-lite)/status"
  ;;
rush)
  made_up
  STORM_KEYS=1 storm "${2:?how many seconds}" sale:16
  ;;
books)
  made_up
  {
    echo 'CREATE TEMP TABLE told (key text); COPY told FROM STDIN;'
    # A line that was cut off is no sale anybody was told about.
    tr -d '\r' | grep -xE 'storm-[0-9]+-[0-9]+' | sort -u
    cat <<'S'
\.
SELECT count(*) || ' confirmed, ' || count(r.key) || ' found' FROM told LEFT JOIN requests r USING (key);
SELECT count(DISTINCT r.response::jsonb ->> 'number') || ' numbers, ' ||
       (SELECT count(*) FROM sales s WHERE s.number IN (SELECT r2.response::jsonb ->> 'number' FROM told JOIN requests r2 USING (key))) || ' sales'
  FROM told JOIN requests r USING (key);
S
  } | sql
  time lite check
  ;;
empty)
  made_up
  systemctl stop embryo-lite
  as postgres dropdb embryo
  # What a rehearsed restore replaced.
  older=$(as postgres psql -qtA -v ON_ERROR_STOP=1 -c "SELECT datname FROM pg_database WHERE datname LIKE 'embryo\_before\_%'")
  for old in $older; do
    if has_mark "$old"; then as postgres dropdb "$old"; else echo "left alone, not made-up: $old"; fi
  done
  # The made-up shops have no photos, so none are touched.
  if [ -d /var/lib/embryo/backups ]; then
    find /var/lib/embryo/backups -maxdepth 1 -name 'embryo-*.dump' -newer filled -delete
  fi
  rm -f /var/lib/embryo/copies
  new_database
  cd / && rm -r "$work"
  echo "empty again. Now create-owner, then: systemctl start embryo-lite embryo-backup.timer"
  ;;
*)
  sed -n '2,11p' "$here/run.sh"
  exit 1
  ;;
esac
