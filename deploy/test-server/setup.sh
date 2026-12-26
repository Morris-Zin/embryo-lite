#!/usr/bin/env bash
# Sets up a server for trying the apps on made-up shops, on a fresh Ubuntu 24.04 with 1 GB of
# memory. Builds from this checkout. Run as root: bash deploy/test-server/setup.sh HOST
# Nobody can sign in until set-passwords.sh has run. It switches off SSH for root and with a
# password, so have another way in first. If it stops halfway, run it again.
#
# With "real" after HOST it sets up the shops' own server instead, on a machine with 4 GB: no
# made-up shops, nobody who can sign in, the usual settings and build, and a firewall. Then make
# the owner with `create-owner`, as in docs/deploy.md.
set -euo pipefail
host="${1:?give the host name}"
kind="${2:-test}"
case "$kind" in test | real) ;; *) echo "the second word is real or nothing" >&2; exit 1;; esac
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
root=$(cd "$here/../.." && pwd)
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a HOME=/root
apt() { apt-get -yq -o DPkg::Lock::Timeout=600 "$@"; }
as() { user="$1"; shift; (cd / && runuser -u "$user" -- "$@"); }
sql() { as postgres psql -qtA -v ON_ERROR_STOP=1 "$@"; }

# Building needs more than 1 GB. Running does not.
if [ ! -f /swapfile ]; then
  fallocate -l 4G /swapfile && chmod 600 /swapfile && mkswap /swapfile >/dev/null
  echo '/swapfile none swap sw 0 0' >> /etc/fstab
  swapon /swapfile
  echo 'vm.swappiness=10' > /etc/sysctl.d/90-swap.conf
  sysctl -q -p /etc/sysctl.d/90-swap.conf
fi

apt update
apt install ca-certificates curl gnupg xz-utils build-essential unattended-upgrades fail2ban
curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc | gpg --dearmor --yes -o /usr/share/keyrings/pgdg.gpg
echo 'deb [signed-by=/usr/share/keyrings/pgdg.gpg] https://apt.postgresql.org/pub/repos/apt noble-pgdg main' > /etc/apt/sources.list.d/pgdg.list
curl -fsSL https://dl.cloudsmith.io/public/caddy/stable/gpg.key | gpg --dearmor --yes -o /usr/share/keyrings/caddy.gpg
echo 'deb [signed-by=/usr/share/keyrings/caddy.gpg] https://dl.cloudsmith.io/public/caddy/stable/deb/debian any-version main' > /etc/apt/sources.list.d/caddy.list
apt update
apt install postgresql-18 caddy
apt upgrade

# Security updates by themselves, also from the two added sources, and a restart at 03:30
# Myanmar time when one needs it.
cat > /etc/apt/apt.conf.d/52embryo <<'C'
Unattended-Upgrade::Origins-Pattern { "site=apt.postgresql.org"; "site=dl.cloudsmith.io"; };
Unattended-Upgrade::Automatic-Reboot "true";
Unattended-Upgrade::Automatic-Reboot-Time "21:00";
C
cat > /etc/apt/apt.conf.d/20auto-upgrades <<'C'
APT::Periodic::Update-Package-Lists "1";
APT::Periodic::Unattended-Upgrade "1";
C
printf 'PasswordAuthentication no\nPermitRootLogin no\n' > /etc/ssh/sshd_config.d/10-embryo.conf
systemctl reload ssh || true
# The test server's firewall belongs to the company that rents it out.
if [ "$kind" = real ]; then
  apt install ufw
  for port in 22/tcp 80/tcp 443/tcp; do ufw allow "$port"; done
  ufw --force enable
fi

# The programs. The test server builds them with settings that need less memory.
if [ ! -x /root/.cargo/bin/cargo ]; then
  curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
fi
cd "$root"
if [ "$kind" = test ]; then export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=64; fi
nice /root/.cargo/bin/cargo build --release --locked
node=v24.12.0
if [ ! -x "/opt/node-$node-linux-x64/bin/node" ]; then
  work=$(mktemp -d)
  curl -fsSL -o "$work/node-$node-linux-x64.tar.xz" "https://nodejs.org/dist/$node/node-$node-linux-x64.tar.xz"
  (cd "$work" && curl -fsSL "https://nodejs.org/dist/$node/SHASUMS256.txt" | grep " node-$node-linux-x64.tar.xz\$" | sha256sum --check --quiet)
  tar -xJf "$work/node-$node-linux-x64.tar.xz" -C /opt
  rm -r "$work"
fi
export PATH="/opt/node-$node-linux-x64/bin:/root/.cargo/bin:$PATH"
# The web app searches on the phone with the server's own code.
rustup target add wasm32-unknown-unknown
(cd web && npm ci --no-audit --no-fund && npm run build)

# As in docs/deploy.md.
id embryo >/dev/null 2>&1 || useradd --system --home-dir /var/lib/embryo --shell /usr/sbin/nologin embryo
# When the tables changed, what the shops entered moves with them. The backup is made by the
# program that fits it, and the new one takes its place only once the tables fit that. So whatever
# stops this halfway, running it again goes on from there.
needed=$(sed -n 's/^pub const SCHEMA_VERSION: i64 = \([0-9]*\);$/\1/p' src/db.rs)
# Each question by itself, so that this stops when there is no answer.
has=$(sql -c "SELECT 1 FROM pg_database WHERE datname = 'embryo'")
if [ -n "$has" ]; then has=$(sql embryo -c "SELECT to_regclass('schema_version')"); fi
if [ -n "$has" ]; then has=$(sql embryo -c 'SELECT version FROM schema_version'); fi
db="postgresql:///embryo?host=/var/run/postgresql"
resume_setup() {
  echo "Keep the shops paused and keep the database. Fix the error and rerun this checkout of setup.sh with the same arguments. Check /health and its api before reconnecting. See docs/deploy.md." >&2
}
upgrade_stopped() {
  # Even a failed command may have committed. check waits for the upgrade lock.
  if as embryo env EMBRYO_DB="$db" /usr/local/bin/embryo-lite check && systemctl start embryo-lite; then
    echo "Upgrade stopped. The old program passed check. Confirm /health before reconnecting." >&2
  else
    resume_setup
  fi
}
changing_tables() { [ -n "$has" ] && [ "$has" != "$needed" ]; }
if changing_tables; then
  trap upgrade_stopped EXIT
  systemctl stop embryo-lite
  systemctl start embryo-backup.service
  cp /usr/local/bin/embryo-lite /root/embryo-lite.old.new
  cmp /usr/local/bin/embryo-lite /root/embryo-lite.old.new
  sync /root/embryo-lite.old.new
  mv -T /root/embryo-lite.old.new /root/embryo-lite.old
  # A retry after commit sees matching tables and skips this block.
  rm -f /var/lib/embryo/copies
fi
install -m 755 target/release/embryo-lite /usr/local/bin/embryo-lite.new
cmp target/release/embryo-lite /usr/local/bin/embryo-lite.new
sync /usr/local/bin/embryo-lite.new
if changing_tables; then
  as embryo env EMBRYO_DB="$db" /usr/local/bin/embryo-lite.new upgrade
  trap resume_setup EXIT
fi
# Replace once, by rename on the same filesystem. Never truncate the installed program.
mv -T /usr/local/bin/embryo-lite.new /usr/local/bin/embryo-lite
install -m 755 deploy/embryo-backup deploy/embryo-restore /usr/local/bin/
install -m 644 deploy/*.service deploy/*.timer /etc/systemd/system/
install -d -o embryo -g embryo -m 700 /var/lib/embryo
install -m 644 deploy/embryo.conf /etc/postgresql/18/main/conf.d/embryo.conf
if [ "$kind" = test ]; then install -m 644 "$here/postgresql.conf" /etc/postgresql/18/main/conf.d/embryo-small.conf; fi
systemctl restart postgresql@18-main
systemctl daemon-reload
sockets='host=/var/run/postgresql'
new_database() { as postgres createdb --owner embryo --template template0 --encoding UTF8 --locale-provider builtin --locale C.UTF-8 "$1"; }
if [ -z "$(sql -c "SELECT 1 FROM pg_roles WHERE rolname = 'embryo'")" ]; then as postgres createuser embryo; fi
missing=$(sql -c "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM pg_database WHERE datname = 'embryo')")
stop_seed() {
  systemctl stop embryo-seed 2>/dev/null || true
  PGOPTIONS='-c client_min_messages=warning' sql -c 'DROP DATABASE IF EXISTS embryo_seeding WITH (FORCE)' -c 'DROP ROLE IF EXISTS embryo_seeder'
}
# What an earlier try left half done, wherever it stopped.
if [ "$kind" = test ]; then stop_seed; fi
if [ -n "$missing" ] && [ "$kind" = real ]; then
  new_database embryo
elif [ -n "$missing" ]; then
  systemctl stop caddy embryo-lite
  # The seed's people get a password for this one run. This is called embryo only once nothing
  # given out meanwhile opens it.
  trap stop_seed EXIT
  new_database embryo_seeding
  # The seed moves vouchers into the past, which only a superuser may, and signs in over TCP.
  seed=$(openssl rand -hex 24)
  people=$(openssl rand -hex 24)
  sql <<<"CREATE ROLE embryo_seeder SUPERUSER LOGIN PASSWORD '$seed'"
  echo "owner-$people" | as embryo env EMBRYO_DB="postgresql:///embryo_seeding?$sockets" embryo-lite create-owner owner
  systemd-run --quiet --collect --unit embryo-seed --uid embryo --setenv "EMBRYO_DB=postgresql:///embryo_seeding?$sockets" /usr/local/bin/embryo-lite serve
  curl -fsS --retry 10 --retry-connrefused http://127.0.0.1:8088/health
  EMBRYO_DB="postgresql://embryo_seeder:$seed@127.0.0.1/embryo_seeding" SEED_PASSWORD="$people" node web/dev/seed.mjs http://127.0.0.1:8088
  systemctl stop embryo-seed
  # Sign-ins, keys of assistants and offline passes would outlive a new password.
  sql embryo_seeding <<'SQL'
BEGIN;
UPDATE users SET active = false;
DELETE FROM sessions;
UPDATE agents SET ended_at = extract(epoch FROM now())::bigint WHERE ended_at IS NULL;
DELETE FROM agent_codes;
DELETE FROM agent_tokens;
UPDATE offline_passes SET token_hash = 'withdrawn ' || id;
COMMIT;
SQL
  # What the shops' computers hold belongs to the database before this one.
  rm -f /var/lib/embryo/copies
  sql -c 'DROP ROLE embryo_seeder' -c 'ALTER DATABASE embryo_seeding RENAME TO embryo'
  trap - EXIT
fi
# Without an owner there is nothing in it, and the server does not start.
owner=$(sql embryo -c "SELECT to_regclass('users')")
if [ -n "$owner" ]; then as embryo env EMBRYO_DB="postgresql:///embryo?$sockets" embryo-lite check; fi
systemctl enable embryo-lite.service embryo-backup.timer
if [ -n "$owner" ]; then
  systemctl start embryo-backup.timer
  systemctl restart embryo-lite
fi
trap - EXIT

rm -rf /var/www/embryo
install -d /var/www/embryo
install -m 644 web/dist/* /var/www/embryo/
rm -f /var/www/embryo/_headers
# The hash of the script and the style changes with every build.
policy=$(sed -n 's/^ *Content-Security-Policy: //p' web/dist/_headers)
awk -v host="$host" -v policy="$policy" '{ gsub(/HOST/, host); gsub(/POLICY/, policy); print }' "$here/Caddyfile" > /etc/caddy/Caddyfile
systemctl restart caddy
if [ -z "$owner" ]; then
  echo "setup done. Now create-owner, then: systemctl start embryo-lite embryo-backup.timer"
  exit
fi
curl -fsS --retry 5 --retry-connrefused http://127.0.0.1:8088/health
echo
echo "setup done"
