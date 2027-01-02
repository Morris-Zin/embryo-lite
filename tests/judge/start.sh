#!/usr/bin/env bash
# Starts ERPNext 16 on this machine as it comes, with an empty made-up company.
# The passwords are for these containers only. They answer nobody outside this machine.
set -euo pipefail
image=${JUDGE_IMAGE:-frappe/erpnext:v16.64.2}
docker network create judge
docker run -d --name judge-db --network judge --tmpfs /var/lib/mysql:size=3g \
  -e MARIADB_ROOT_PASSWORD=local mariadb:11.8 \
  --character-set-server=utf8mb4 --collation-server=utf8mb4_unicode_ci --skip-character-set-client-handshake
docker run -d --name judge-redis --network judge redis:7-alpine
docker run -d --name judge --network judge -p 127.0.0.1:8090:8000 "$image" sleep infinity
docker exec judge-db sh -c 'until mariadb-admin ping -h127.0.0.1 -uroot -plocal --silent; do sleep 1; done'
docker exec judge bash -euc '
  bench set-config -g db_host judge-db
  bench set-config -g redis_cache redis://judge-redis:6379/0
  bench set-config -g redis_queue redis://judge-redis:6379/1
  bench set-config -g redis_socketio redis://judge-redis:6379/1
  bench new-site judge.local --mariadb-user-host-login-scope=% --db-root-password local \
    --admin-password admin --install-app erpnext --set-default >/dev/null
  bench --site judge.local execute frappe.desk.page.setup_wizard.setup_wizard.setup_complete --kwargs "$(
    cat <<JSON
{"args": {"language": "English", "country": "Myanmar", "timezone": "Asia/Yangon", "currency": "MMK",
 "company_name": "Shops", "company_abbr": "S", "chart_of_accounts": "Standard",
 "fy_start_date": "2027-01-01", "fy_end_date": "2027-12-31", "full_name": "Judge",
 "email": "judge@example.com", "password": "judge-local-1"}}
JSON
  )"'
docker exec -d judge bash -c 'cd sites && ../env/bin/gunicorn -b 0.0.0.0:8000 -w 2 --threads 2 -t 300 frappe.app:application'
until curl -sf -o /dev/null -H "Host: judge.local" --noproxy 127.0.0.1 http://127.0.0.1:8090/api/method/ping; do sleep 1; done
