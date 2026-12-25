#!/usr/bin/env bash
# Run as root. Reads lines "name password" from standard input and prints only the names.
# Give it a file, so that the shell's history does not keep the passwords:
#   bash deploy/test-server/set-passwords.sh < FILE && shred -u FILE
set -euo pipefail
while read -r name password || [ -n "$name" ]; do
  case "$name" in '' | *[!a-z]*) echo "not a name" >&2; exit 1;; esac
  printf '%s\n' "$password" | (cd / && runuser -u embryo -- env EMBRYO_DB='postgresql:///embryo?host=/var/run/postgresql' embryo-lite reset-password "$name") >/dev/null
  (cd / && runuser -u embryo -- psql -q embryo -v ON_ERROR_STOP=1 -c "UPDATE users SET active = true WHERE username = '$name'")
  echo "password set for $name"
done
