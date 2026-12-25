#!/usr/bin/env bash
# Builds the demo into dist-demo, from a server that dev/seed.mjs has filled.
set -euo pipefail
cd "$(dirname "$0")/.."
npm run search
npx vite build --mode demo --outDir dist-demo
node dev/record.mjs "${1:-http://127.0.0.1:8088}" dist-demo/data.json
cd dist-demo
rm -f _headers sw.js app.webmanifest icon-*.png
sed -i 's|<title>Shops</title>|<title>Shops web app demo</title><meta name="claude:search" content="Demo of a phone web app for shop owners, in Burmese. Sign in as owner, manager, cashier or helper to see today'"'"'s sales by shop, search goods and stock, and open profit, voucher and debt reports. All data is made up.">|; /rel="manifest"/d; /apple-touch/d' index.html
