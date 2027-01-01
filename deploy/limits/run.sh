#!/usr/bin/env bash
# How much a server can take, measured on the server itself while the shops are closed.
# Nothing of the shops is touched: this makes a database system, a server and an account of its own,
# fills them with made-up shops, measures, and takes all of it away again.
#
#   run.sh look      what runs here now. Only reads
#   run.sh start     begins the test in the background and comes back at once
#   run.sh report    how far it is, and every number so far
#   run.sh stop      ends it and takes everything away. Also happens by itself at the end,
#                    when the shops' own server is ill, when the disk gets full, and at 01:30 in Yangon
#
# The made-up part runs as the account `limits`, which the shops' database refuses.
set -euo pipefail
work=/var/lib/limits
log=/var/log/limits-test.log
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
live=http://127.0.0.1:8088
[ "$(id -u)" = 0 ] || { echo "run this as root" >&2; exit 1; }

as() { local user="$1"; shift; (cd / && runuser -u "$user" -- "$@"); }
shops() { as postgres psql -p 5432 -XqtA -v ON_ERROR_STOP=1 -d embryo "$@"; }
made_up() { as limits psql -h /var/run/postgresql -p 5499 -XqtA -v ON_ERROR_STOP=1 -d limits "$@"; }
free_gb() { df -BG --output=avail /var/lib/postgresql | tail -1 | tr -dc 0-9; }
# Seconds until 01:30 in Yangon. The nightly backup comes at 02:00.
left() { local end; end=$(date -d "$(TZ=Asia/Yangon date -d '12 hours' +%F) 01:30 +0630" +%s); echo $((end - $(date +%s))); }
counted() { # only counts, never names. Compared before and after
  shops -F ' ' -c "SELECT 'version', version FROM schema_version
    UNION ALL SELECT 'sales', count(*) FROM sales UNION ALL SELECT 'purchases', count(*) FROM purchases
    UNION ALL SELECT 'returns', count(*) FROM sale_returns UNION ALL SELECT 'transfers', count(*) FROM transfers
    UNION ALL SELECT 'expenses', count(*) FROM expenses UNION ALL SELECT 'receipts', count(*) FROM receipts
    UNION ALL SELECT 'stock_moves', count(*) FROM stock_moves UNION ALL SELECT 'products', count(*) FROM products
    UNION ALL SELECT 'customers', count(*) FROM customers UNION ALL SELECT 'accounts', count(*) FROM users"
}

look() {
  echo "== time"; date -u; TZ=Asia/Yangon date; uptime
  echo "== program"
  sha256sum /usr/local/bin/embryo-lite
  curl -sS -m 5 -D - -o /dev/null "$live/health" | grep -iE '^(HTTP|api|oldest|reign)' || echo "the shops' server does not answer"
  git -C /opt/embryo-src rev-parse HEAD 2>/dev/null || true
  grep -c MALLOC_MMAP_THRESHOLD_ /etc/systemd/system/embryo-lite.service || true
  grep -c '^Environment=EMBRYO_COURIER' /etc/systemd/system/embryo-lite.service || true
  ls -d /opt/embryo-src/deploy/rehearsal 2>/dev/null || echo "no rehearsal tool there"
  systemctl is-active embryo-lite postgresql@18-main caddy embryo-backup.timer || true
  echo "== what the shops' database holds (counts)"
  counted
  echo -n "products whose cost a changed link may have spoiled: "
  shops -c "SELECT count(DISTINCT v.product_id) FROM stock_moves v WHERE v.kind = 'void' AND v.product_id IN (
    SELECT m.product_id FROM broken_checks b JOIN stock_moves m ON m.kind = 'count' AND m.line_id = b.id
    JOIN sale_return_lines r ON r.id = b.return_line_id JOIN sale_lines s ON s.id = r.sale_line_id
    WHERE COALESCE(s.stock_product_id, s.product_id) = m.product_id AND m.qty <> s.units * b.qty)"
  echo "moves of stock by kind and shop:"
  shops -F ' ' -c "SELECT shop_id, kind, count(*), min(created_at), max(created_at) FROM stock_moves GROUP BY 1, 2 ORDER BY 1, 2"
  echo "== backups"
  ls -l --time-style=full-iso /var/lib/embryo/backups/*.dump 2>/dev/null | awk '{print $5, $6, $7, $9}' | tail -3
  journalctl -u embryo-backup.service -n 6 --no-pager -o short-iso 2>/dev/null | grep -iE 'copied|only on|not every|fail|finished|deactivated' || true
  echo "== machine"
  nproc; free -m; df -h /
  echo "== traffic since the last start of the machine"
  ip -s link show "$(ip route show default | awk '{print $5; exit}')" | tail -4
  echo "== anything else"
  ls /var/lib/postgresql/18; [ ! -e /var/run/reboot-required ] || echo "a restart is waiting"
  systemctl list-timers --no-pager | head -12
}

take_away() {
  trap '' INT TERM
  systemctl stop limits-watch limits-server limits-caddy 2>/dev/null || true
  # Only ever the made-up database system, by its name.
  if [ -d /etc/postgresql/18/limits ] || [ -d /var/lib/postgresql/18/limits ]; then
    systemctl stop postgresql@18-limits 2>/dev/null || true
    pg_dropcluster --stop 18 limits || true
    rm -rf /var/lib/postgresql/18/limits /etc/postgresql/18/limits
  fi
  rm -rf /run/systemd/system/postgresql@18-limits.service.d "$work" /var/lib/private/limits /var/lib/limits-state
  systemctl daemon-reload
  if id limits >/dev/null 2>&1; then pkill -9 -u limits || true; sleep 1; userdel limits || true; fi
  rm -f /var/log/postgresql/postgresql-18-limits.log*
}

after() {
  echo "== taking everything away"
  take_away
  echo "== afterwards"
  ls /var/lib/postgresql/18; df -h / | tail -1; free -m | sed -n 2p
  curl -sS -m 5 -D - -o /dev/null "$live/health" | grep -iE '^(HTTP|api)' || echo "THE SHOPS' SERVER DOES NOT ANSWER"
  counted > /root/limits-after.txt || true
  if cmp -s /root/limits-before.txt /root/limits-after.txt; then echo "the shops' database: every count as before"
  else echo "THE SHOPS' DATABASE CHANGED MEANWHILE"; diff /root/limits-before.txt /root/limits-after.txt || true; fi
  rm -f /root/limits-before.txt /root/limits-after.txt
  echo "ALL REMOVED"
}

serve() {
  systemctl stop limits-server 2>/dev/null || true
  systemctl reset-failed limits-server 2>/dev/null || true
  # As the shops' own server runs, with the same program and the same limit of memory.
  systemd-run --quiet --collect --unit limits-server --uid limits -p StateDirectory=limits-state -p MemoryMax=512M \
    -p LimitNOFILE=20000 -p OOMScoreAdjust=800 -p CPUWeight=60 -p IOWeight=60 \
    --setenv 'EMBRYO_DB=postgresql:///limits?host=/var/run/postgresql&port=5499' --setenv EMBRYO_BIND=127.0.0.1:8099 \
    --setenv MALLOC_ARENA_MAX=2 --setenv MALLOC_MMAP_THRESHOLD_=131072 "$work/embryo-lite" serve
  curl -fsS --retry 40 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:8099/health 2> /dev/null
  systemctl show -P MainPID limits-server > "$work/server.pid"
  head -1 /var/lib/postgresql/18/limits/postmaster.pid > "$work/db.pid"
}

measure() { as limits bash "$work/measure.sh" "$@"; }

books() { # every sale that was confirmed in the file is there once
  grep -xE 'storm-[0-9]+-[0-9]+' "$1" | sort -u > "$work/told" || true
  chmod a+r "$work/told"
  { echo 'CREATE TEMP TABLE told (key text); COPY told FROM STDIN;'; cat "$work/told"; printf '\\.\n'
    echo "SELECT count(*) || ' confirmed, ' || count(r.key) || ' found, ' || count(DISTINCT r.response::jsonb ->> 'number') || ' different numbers' FROM told LEFT JOIN requests r USING (key);"; } | made_up
}

test_all() {
  trap after EXIT
  trap 'exit 143' TERM
  echo "== start"; date -u
  counted > /root/limits-before.txt
  (take_away) # apart, because it stops listening to an order to stop
  useradd --system --no-create-home --shell /usr/sbin/nologin limits
  install -d -m 750 -o limits -g limits "$work"
  echo "== building the tester"
  cp -r "$here/load-src" "$work/src"
  (cd "$work/src" && CARGO_TARGET_DIR="$work/build" nice "${CARGO:-/root/.cargo/bin/cargo}" build --release --locked 2>&1 | tail -1)
  install -m 755 "$work/build/release/load" "$work/load"; rm -rf "$work/build" "$work/src"
  # A copy, so that an update of the shops' program meanwhile changes nothing here.
  install -m 755 /usr/local/bin/embryo-lite "$work/embryo-lite"
  install -m 644 "$here/photo.jpg" "$here/measure.sh" "$here/../rehearsal/seed.sql" "$here/more.sql" "$here/Caddyfile" "$work/"
  openssl rand -hex 16 > "$work/word"
  for i in $(seq 3000); do echo "$(cat "$work/word")-till-$i"; done > "$work/tokens"
  chown limits "$work/word" "$work/tokens"; chmod 600 "$work/word" "$work/tokens"

  echo "== a database system of its own"
  pg_createcluster 18 limits -p 5499 --start-conf=manual -- --locale-provider=builtin --locale=C.UTF-8 --encoding=UTF8 > /dev/null
  install -m 644 "$(ls /etc/postgresql/18/main/conf.d/embryo.conf "$here/../embryo.conf" 2>/dev/null | head -1)" /etc/postgresql/18/limits/conf.d/embryo.conf
  # If memory gets short, this one goes first, and the shops' programs come first at the processor.
  mkdir -p /run/systemd/system/postgresql@18-limits.service.d
  printf '[Service]\nOOMScoreAdjust=600\nEnvironment=PG_OOM_ADJUST_VALUE=800\nCPUWeight=60\nIOWeight=60\n' > /run/systemd/system/postgresql@18-limits.service.d/last.conf
  systemctl daemon-reload
  systemctl start postgresql@18-limits
  as postgres psql -p 5499 -Xq -c 'CREATE ROLE limits LOGIN' \
    -c 'GRANT SET ON PARAMETER session_replication_role TO limits' -c 'CREATE DATABASE limits OWNER limits'

  echo "== made-up shops, three years of sales"
  openssl rand -hex 24 | as limits env 'EMBRYO_DB=postgresql:///limits?host=/var/run/postgresql&port=5499' "$work/embryo-lite" create-owner owner
  SECONDS=0
  made_up -f "$work/seed.sql" 2>&1 | grep -v "denied to vacuum" | tail -1
  made_up -v word="$(cat "$work/word")" -f "$work/more.sql"
  echo "filled in $SECONDS s"; df -h / | tail -1
  serve
  systemd-run --quiet --collect --unit limits-caddy --uid limits -p OOMScoreAdjust=800 -p CPUWeight=60 \
    --setenv XDG_DATA_HOME="$work/caddy" --setenv XDG_CONFIG_HOME="$work/caddy" --setenv HOME="$work" \
    caddy run --adapter caddyfile --config "$work/Caddyfile"

  echo "== machine"
  as postgres /usr/lib/postgresql/18/bin/pg_test_fsync -s 2 -f /var/lib/postgresql/18/limits/fsync.tmp | awk '/fdatasync .*ops/ && !told++'
  measure 127.0.0.1:8099 warm > /dev/null
  vmstat 5 > "$work/vmstat.txt" & seen=$!
  for part in ${PARTS:-one kinds sales people}; do echo "==== $part"; measure 127.0.0.1:8099 $part; done
  echo "==== through the web server with encryption, as the shops come in"
  N="300 900 1500" R="50 150 250" measure tls:127.0.0.1:8443 both
  echo "==== far past the limit"
  measure 127.0.0.1:8099 over
  echo "==== a long rush"
  L="${LONG:-420}" measure 127.0.0.1:8099 long
  echo "==== the server and then the database killed in a rush"
  (as limits env STORM_KEYS=1 "$work/load" 127.0.0.1:8099 "$work/tokens" 40 busy:16 > "$work/keys") & rush=$!
  sleep 10; echo "server killed"; systemctl kill -s KILL limits-server; sleep 2; serve
  sleep 8; echo "database killed"; kill -9 "$(cat "$work/db.pid")"; sleep 2
  pkill -9 -u postgres -f '18/limits' || true
  systemctl reset-failed postgresql@18-limits || true
  for _ in 1 2 3 4 5 6 7 8; do systemctl start postgresql@18-limits && break; sleep 2; done
  wait "$rush" || true
  grep -v '^storm-' "$work/keys" || true
  books "$work/keys"
  echo "==== do the books add up"
  SECONDS=0
  as limits env 'EMBRYO_DB=postgresql:///limits?host=/var/run/postgresql&port=5499' "$work/embryo-lite" check && echo "check took $SECONDS s"
  kill "$seen"
  echo "most of the processor taken by other customers of the same machine, percent:"
  awk 'NR > 3 && $17 > most { most = $17 } END { print most + 0 }' "$work/vmstat.txt"
  echo "most waiting for the disk, percent:"
  awk 'NR > 3 && $16 > most { most = $16 } END { print most + 0 }' "$work/vmstat.txt"
  made_up -c "SELECT pg_size_pretty(pg_database_size('limits')), (SELECT count(*) FROM sales)"
  echo "MEASURED"
}

watch() { # ends the test when the shops' own server is ill or the disk gets full
  local ill=0
  while sleep 2; do
    if curl -fsS -m 3 -o /dev/null "$live/health"; then ill=0; else ill=$((ill + 1)); fi
    if [ "$ill" -ge 4 ]; then echo "STOPPED: the shops' server did not answer four times" >> "$log"; break; fi
    if [ "$(free_gb)" -lt 5 ]; then echo "STOPPED: less than 5 GB of disk left" >> "$log"; break; fi
  done
  systemctl stop --no-block limits-test
}

case "${1:-}" in
look) look ;;
start)
  ! systemctl is-active --quiet limits-test || { echo "it is running already"; exit 1; }
  [ "$(free_gb)" -ge 15 ] || { echo "less than 15 GB of disk are free, not started" >&2; exit 1; }
  [ "$(awk '/MemAvailable/ { print int($2 / 1024) }' /proc/meminfo)" -ge 1800 ] || { echo "less than 1,800 MB of memory are free, not started" >&2; exit 1; }
  time=$(left)
  hour=$(TZ=Asia/Yangon date +%-H)
  if [ "$hour" -ge 2 ] && [ "$hour" -lt 20 ]; then echo "only from 20:00 to 00:30 in Yangon" >&2; exit 1; fi
  [ "$time" -ge 3600 ] || { echo "too late: it has to be over at 01:30 in Yangon" >&2; exit 1; }
  curl -fsS -m 3 -o /dev/null "$live/health" || { echo "the shops' server does not answer, not started" >&2; exit 1; }
  : > "$log"; chmod 600 "$log"
  systemctl reset-failed limits-test 2>/dev/null || true
  systemd-run --quiet --collect --unit limits-test -p RuntimeMaxSec="$time" -p TimeoutStopSec=180 -p KillMode=control-group \
    -p OOMScoreAdjust=700 -p "StandardOutput=append:$log" -p "StandardError=append:$log" \
    -p "ExecStopPost=/bin/bash $here/run.sh clean" --setenv CARGO="${CARGO:-/root/.cargo/bin/cargo}" --setenv LONG="${LONG:-420}" --setenv PARTS="${PARTS:-}" \
    /bin/bash "$here/run.sh" all
  systemd-run --quiet --collect --unit limits-watch /bin/bash "$here/run.sh" watch
  echo "started. It takes about 45 minutes. Ask with: run.sh report"
  ;;
all) test_all ;;
watch) watch ;;
clean) if id limits >/dev/null 2>&1; then after; fi; systemctl stop --no-block limits-watch 2>/dev/null || true ;;
report) systemctl is-active limits-test || true; cat "$log" ;;
stop) systemctl stop limits-test 2>/dev/null || true; take_away; tail -12 "$log" ;;
*) sed -n '2,14p' "$here/run.sh"; exit 1 ;;
esac
