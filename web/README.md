# The web app

Today's sales, the goods with their stock, and the reports, for a phone. It only reads. Selling stays in the shop's own app.

It is written in Svelte and served by a small Cloudflare Worker, which also passes its questions on to the server. So the app and the server have one address, and the phone only ever talks to a machine close by.

## What makes it fast

- The whole app is one file of about 35 KB, so it opens in one trip. Afterwards it opens from the phone itself.
- Every page shows the last figures at once, with their time, and replaces them when the new ones arrive.
- The goods are copied to the phone (`GET /copy`), and searching happens there. This is done by itself on good internet, and on a slow line when somebody asks for it. Until then the server searches.
- What a page needs is asked for together, never one after the other.

Measured with 20,000 products in Chromium with a processor four times slower than the test machine. The delays are simulated, so connecting for the first time comes on top.

| | 400 ms delay, 0.4 Mbit/s | 150 ms delay, 1.6 Mbit/s |
|---|---|---|
| First visit, until the sign-in page | 1.4 s | 0.4 s |
| Opened again, until the last figures | 0.25 s | 0.3 s |
| Opened again, until the newest figures | 0.55 s | 0.3 s |
| Search on the phone | 0.05 s | 0.05 s |
| Search through the server | 0.7 s | 0.4 s |
| Copying the goods, once | 50 s | 19 s |

## What stays on the phone

- Figures are wiped when somebody signs out, when the server ends the session, and when a right is taken away.
- The goods, their prices and stock are wiped when somebody signs out, when another person or shop signs in, and when the app is opened after seven days without the server. When a session merely ends, which happens every day, they are kept out of sight for the same person. They are not encrypted, and never hold costs.
- All open tabs show the same person.
- What a person may see is decided by the server alone. The app only hides pages that would be refused.

## Try it

With the server running on this machine (see the [README](../README.md)):

```bash
npm ci
EMBRYO_DB=postgresql://… node dev/seed.mjs   # optional: made-up shops in an empty database
npm run dev
```

`npm run check`, `npm test` and `npm run build` are what CI runs. `npm run build && npm run preview` runs the real Worker on this machine. Start it again after each build, because it keeps the old security headers.

`bash dev/demo.sh` makes a version that runs without a server, on made-up answers.

## Put it online

1. In `wrangler.jsonc`, set `SERVERS` to the address of the server. With a [standby](../docs/standby.md), give both with a comma between them.
2. `npm run build && npx wrangler deploy`
3. Tell the server who is asking, or wrong passwords of all visitors would count as those of one address. Make up a long random key, store it with `npx wrangler secret put WEB_KEY`, and add this to the Caddyfile, before the other `reverse_proxy`:

   ```
   @web header X-Web-Key the-key
   reverse_proxy @web 127.0.0.1:8088 {
   	header_up X-Forwarded-For {header.X-Web-Client}
   	header_up -X-Web-Key
   }
   ```

   This step has not been tried on a real server yet.
