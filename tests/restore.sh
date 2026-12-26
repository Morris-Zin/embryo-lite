#!/bin/bash
# Run from the repository root after cargo build. Only the disposable container runs as root.
set -eu
binary=${1:-target/debug/embryo-lite}
docker run --rm -i --network none --entrypoint bash \
    -v "$(realpath "$binary"):/input/server:ro" \
    -v "$PWD/deploy:/input/deploy:ro" postgres:18 -seu <<'INNER'
cd /
useradd --system embryo
install -m 755 /input/server /usr/local/bin/embryo-lite
install -m 755 /input/deploy/embryo-{restore,backup} /usr/local/bin/
# No systemd here. Record exactly when the script would interrupt service.
printf '%s\n' '#!/bin/sh' 'echo "$*" >> /tmp/service' >/usr/local/bin/systemctl
chmod 755 /usr/local/bin/systemctl
install -d -o postgres -m 700 /data
runuser -u postgres -- initdb -D /data --auth-local=peer --auth-host=reject --locale-provider builtin --locale C.UTF-8 >/dev/null
runuser -u postgres -- pg_ctl -D /data -o "-c listen_addresses='' -k /var/run/postgresql" -l /data/server.log start
runuser -u postgres -- createuser embryo
runuser -u postgres -- createdb --owner embryo embryo
export EMBRYO_DB='postgresql:///embryo?host=/var/run/postgresql'
head -c 24 /dev/urandom | base64 | runuser -u embryo -- embryo-lite create-owner owner
runuser -u embryo -- embryo-backup /tmp/copy
dump=$(echo /tmp/copy/*.dump)

# Read the actual server's header independently of the restore script.
runuser -u embryo -- embryo-lite serve >/tmp/server.log 2>&1 &
server=$!
for i in {1..100}; do
    if (exec 4<>/dev/tcp/127.0.0.1/8088 && printf 'GET /health HTTP/1.0\r\nHost: x\r\n\r\n' >&4 && cat <&4) >/tmp/health 2>/dev/null; then break; fi
    sleep .1
done
reign=$(awk 'tolower($1) == "reign:" {print $2}' /tmp/health | tr -d '\r')
[[ $reign =~ ^[1-9][0-9]+$ ]]
kill "$server"
wait "$server" || true

database() {
    runuser -u postgres -- psql -XAt -v ON_ERROR_STOP=1 postgres -c \
        "SELECT oid FROM pg_database WHERE datname = 'embryo'"
}
original=$(database)
test -n "$original"
unchanged() {
    test ! -e /tmp/service
    test "$(database)" = "$original"
    test "$(runuser -u postgres -- psql -XAt -v ON_ERROR_STOP=1 postgres -c \
        "SELECT count(*) FROM pg_database WHERE datname ~ '^embryo_(restore|before)_'")" = 0
}

refuse() {
    if embryo-restore "$dump" "$@" >/tmp/refusal 2>&1; then
        echo "unexpected restore with $*" >&2
        exit 1
    fi
    if grep -Fq "$reign" /tmp/refusal; then
        echo "refusal offered the target reign" >&2
        exit 1
    fi
    unchanged
}
refuse
refuse --after-reign "$((reign - 1))"
refuse --after-reign invalid --reconcile-offline
refuse --after-reign "$((reign + 1))" --reconcile-offline
refuse --after-reign "$reign" --reconcile-offline
refuse --same-reign "$((reign - 1))" --reconcile-offline
# A valid dump beyond this program's upgrade range must fail while still staged.
runuser -u postgres -- createdb --owner embryo --template embryo future
runuser -u embryo -- psql -X -v ON_ERROR_STOP=1 future -c 'UPDATE schema_version SET version = version + 1'
runuser -u embryo -- pg_dump -Fc future >/tmp/future.dump
if embryo-restore /tmp/future.dump --same-reign "$reign" --reconcile-offline >/tmp/refusal 2>&1; then
    echo "unexpected restore of a newer database" >&2
    exit 1
fi
grep -F 'cannot upgrade database version' /tmp/refusal
unchanged
runuser -u embryo -- embryo-lite check

embryo-restore "$dump" --after-reign "$((reign - 1))" --reconcile-offline
test "$(database)" != "$original"
sleep 1
embryo-restore "$dump" --same-reign "$reign" --reconcile-offline
test "$(grep -c '^stop embryo-lite.service$' /tmp/service)" = 2
test "$(grep -c '^start embryo-lite.service$' /tmp/service)" = 2
runuser -u embryo -- embryo-lite check
runuser -u postgres -- pg_ctl -D /data stop
INNER
