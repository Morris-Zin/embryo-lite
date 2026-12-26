#!/usr/bin/env bash
# Sends the backups to a Cloudflare R2 bucket too, encrypted before they leave. Run as root:
#   second-place.sh key                          makes a key for the hand-over, prints its public half
#   second-place.sh set ACCOUNT BUCKET FOLDER TOKEN_ID < SEALED
#   second-place.sh show > FILE                  what a restore on another machine needs. Secret!
# SEALED is the value of an R2 token that may only write objects in this bucket, encrypted with
# that public half (RSA-OAEP with SHA-256, base64), so that nobody on the way sees it.
set -euo pipefail
umask 077
hand=/etc/embryo/handover.key
conf=/var/lib/embryo/rclone.conf
mkdir -p /etc/embryo
chmod 755 /etc/embryo
case "${1:-}" in
key)
  [ -f "$hand" ] || openssl genrsa -out "$hand" 3072
  openssl rsa -in "$hand" -pubout
  ;;
set)
  account="${2:?account}" bucket="${3:?bucket}" folder="${4:?folder}" token="${5:?token id}"
  [ ! -f "$conf" ] || { echo "$conf is there already, and its passwords open the older copies" >&2; exit 1; }
  # The one of Ubuntu 24.04, 1.60, asks R2 something it does not know after each upload, and
  # calls a copy that arrived a failure.
  version=v1.76.1 sum=4518e2fe43af85d241153f03e85e0fc16f52d89c07425fc500cfa23b8b59d108
  if [ "$(rclone version 2> /dev/null | head -1)" != "rclone $version" ]; then
    package=$(mktemp --suffix .deb)
    curl -fsSL -o "$package" "https://downloads.rclone.org/$version/rclone-$version-linux-amd64.deb"
    echo "$sum  $package" | sha256sum --check --quiet
    dpkg -i "$package" > /dev/null
    rm "$package"
  fi
  # R2 takes the SHA-256 of a token as its secret key.
  secret=$(tr -d ' \r\n' | base64 -d |
    openssl pkeyutl -decrypt -inkey "$hand" -pkeyopt rsa_padding_mode:oaep -pkeyopt rsa_oaep_md:sha256 |
    sha256sum | cut -d' ' -f1)
  first=$(openssl rand -hex 24) second=$(openssl rand -hex 24)
  cat > "$conf.new" <<C
# To read the copies elsewhere: password $first and password2 $second
[r2]
type = s3
provider = Cloudflare
access_key_id = $token
secret_access_key = $secret
endpoint = https://$account.r2.cloudflarestorage.com
acl = private
no_check_bucket = true

[offsite]
type = crypt
remote = r2:$bucket
filename_encryption = off
directory_name_encryption = false
password = $(printf %s "$first" | rclone obscure -)
password2 = $(printf %s "$second" | rclone obscure -)
C
  chown embryo:embryo "$conf.new"
  mv "$conf.new" "$conf"
  # The names stay readable, so that the bucket can delete old databases and keep the photos.
  echo 'EMBRYO_COPY_TO=offsite:'"$folder" > /etc/embryo/backup.env
  rm "$hand"
  echo "NOW keep what 'show' prints in a safe place that is not this server. Without it nobody can"
  echo "read the copies once this server is lost."
  if ! systemctl start embryo-backup.service; then
    journalctl -u embryo-backup -n 20 -o cat
    echo "everything is set, but the first copy failed, see above. Repair the cause, then run:" >&2
    echo "  systemctl start embryo-backup.service. If the token is wrong, delete $conf first, begin" >&2
    echo "  again with 'key', and make a new token. That also makes new passwords." >&2
    exit 1
  fi
  journalctl -u embryo-backup -n 5 -o cat
  ;;
show) cat "$conf" ;;
*)
  sed -n '2,7p' "$0"
  exit 1
  ;;
esac
