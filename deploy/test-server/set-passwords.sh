#!/usr/bin/env bash
# Run as root. Reads lines "name password" from standard input and prints only the names.
set -euo pipefail
while read -r name password; do
  printf '%s\n' "$password" | (cd / && runuser -u embryo -- env EMBRYO_DB='postgresql:///embryo?host=/var/run/postgresql' embryo-lite reset-password "$name") >/dev/null
  case "$name" in *[!a-z]*) exit 1;; esac
  (cd / && runuser -u embryo -- psql -q embryo -c "UPDATE users SET active = true WHERE username = '$name'")
  echo "password set for $name"
done
