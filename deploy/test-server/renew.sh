#!/usr/bin/env bash
# Moves the test server to the version of this checkout, with fresh made-up shops. Everything
# typed in is set aside, and people keep their passwords. Run as root, with this checkout at the
# wanted commit: bash deploy/test-server/renew.sh HOST
set -euo pipefail
host="${1:?give the host name}"
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
as() { user="$1"; shift; (cd / && runuser -u "$user" -- "$@"); }
sql() { as postgres psql -qtA -v ON_ERROR_STOP=1 "$@"; }

old="embryo_before_$(date -u +%Y%m%dt%H%M%S)"
systemctl stop caddy embryo-lite
sql postgres <<SQL
SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = 'embryo' \g /dev/null
ALTER DATABASE embryo RENAME TO $old;
SQL
echo "the old data is in $old"
if ! bash "$here/setup.sh" "$host"; then
  echo "setup failed. To go back: put the old program back and rename $old to embryo" >&2
  exit 1
fi
# Only the scrambled passwords come over, for the names that exist again.
# format() quotes them, and nothing is printed.
sql "$old" -c "SELECT format('UPDATE users SET password_hash = %L, active = true WHERE username = %L;', password_hash, username) FROM users WHERE active" | sql embryo
sql embryo -c "SELECT count(*) || ' people can sign in with their old passwords' FROM users WHERE active"
