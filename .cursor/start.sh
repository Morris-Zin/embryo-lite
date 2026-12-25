#!/usr/bin/env bash
# Starts a throwaway PostgreSQL for the tests. Safe to run again.
set -euo pipefail
data="$HOME/postgres"
if [ ! -f "$data/PG_VERSION" ]; then
  initdb -D "$data" -U embryo --auth=trust --encoding=UTF8 --locale=C.UTF-8 >/dev/null
fi
if ! pg_isready -q -h localhost -U embryo; then
  # A copy of the disk may hold the lock of a server that is long gone.
  rm -f "$data/postmaster.pid"
  # Only test data lives here, so it need not survive a power cut.
  pg_ctl -D "$data" -w -l "$HOME/postgres.log" \
    -o "-c listen_addresses=localhost -c unix_socket_directories='' -c fsync=off -c max_connections=300" start
fi
pg_isready -h localhost -U embryo
