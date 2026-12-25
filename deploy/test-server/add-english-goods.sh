#!/usr/bin/env bash
# Adds the made-up products of english-goods.csv, with stock in all six made-up shops.
# Nothing else changes, and what an earlier run added stays as it is. Run as root after setup.sh: bash deploy/test-server/add-english-goods.sh
set -euo pipefail
here=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
PATH="$(echo /opt/node-*-linux-x64/bin):$PATH"
work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
node "$here/english-goods.mjs" "$work"
chmod -R a+rX "$work"
load() { (cd / && runuser -u embryo -- env EMBRYO_DB='postgresql:///embryo?host=/var/run/postgresql' embryo-lite "$@"); }
has() { [ -n "$(cd / && runuser -u embryo -- psql -qtA -v ON_ERROR_STOP=1 embryo -c "SELECT 1 FROM products p WHERE p.code = 'E1001' $1")" ]; }
# Each file goes in whole or not at all, so its first line tells.
has '' || load import products "$work/products.csv"
for shop in A B C D E F; do
  has "AND EXISTS (SELECT 1 FROM stock_moves m JOIN shops s ON s.id = m.shop_id WHERE m.product_id = p.id AND m.kind = 'opening' AND s.code = '$shop')" ||
    load import stock "$shop" "$work/stock-$shop.csv"
done
load check
# The program keeps the list of goods in memory.
systemctl restart embryo-lite
curl -fsS --retry 10 --retry-connrefused http://127.0.0.1:8088/health
echo
echo "goods added"
