# The web app

Today's sales, the goods with their stock, and the reports, for a phone. It also turns the photo of an order page into an order. Selling stays in the shop's own app.

It is written in Svelte and served by a small Cloudflare Worker, which also passes its questions on to the server. So the app and the server have one address, and the phone only ever talks to a machine close by.

## What makes it fast

- The whole app is one file of about 51 KB, so it opens in one trip. Afterwards it opens from the phone itself.
- Every page shows the last figures at once, with their time, and replaces them when the new ones arrive.
- The goods are copied to the phone (`GET /copy`), and searching happens there. This is done by itself on good internet, and on a slow line when somebody asks for it. A copy that was begun goes on by itself after the line was cut. Until then the server searches.
- The phone keeps them as the server sent them, in a few dozen long texts and not as a record for each product. They are read back one text at a time when the app opens, so a finger does not wait for that. Then the search takes all goods in one go, which holds the page for about half a second with 20,000 products on a slow phone. Small changes are put together, and when they are half as much as the goods, all is stored again.
- The search on the phone is the server's own (`src/likely.rs`), built as WebAssembly in `search/`. So both find the same goods in the same order. Goods that fit equally well only do so if the database sorts names by `C.UTF-8`, as [docs/deploy.md](../docs/deploy.md) sets it up. It is a file of about 110 KB beside the page, fetched together with the goods, which adds about 2 seconds on the slowest line below. In browsers that cannot run it, the server searches.
- What a page needs is asked for together, never one after the other.

Measured with 20,000 products in Chromium with a processor four times slower than the test machine. The delays are simulated, so connecting for the first time comes on top.

| | 400 ms delay, 0.4 Mbit/s | 150 ms delay, 1.6 Mbit/s |
|---|---|---|
| First visit, until the sign-in page | 1.4 s | 0.4 s |
| Opened again, until the last figures | 0.25 s | 0.3 s |
| Opened again, until the newest figures | 0.55 s | 0.3 s |
| Search on the phone | 0.1 s | 0.1 s |
| Search through the server | 0.7 s | 0.4 s |
| Copying the goods, once | 50 s | 19 s |

## What stays on the phone

- Figures are wiped when somebody signs out, when the server ends the session, and when a right is taken away.
- The goods, their prices and stock are wiped when somebody signs out, when another person or shop signs in, and when the app is opened after seven days without the server. When a session merely ends, which happens every day, they are kept out of sight for the same person. They are not encrypted, and never hold costs.
- All open tabs show the same person.
- What a person may see is decided by the server alone. The app only hides pages that would be refused.

## Shop conversations

The **စကားဝိုင်း** page appears when this Worker has a channel service and the sign-in has a linked shop. Staff see the shop they are working in now. An owner can choose any linked shop. Send a message, or use **+** for a picture or a video with an optional caption. The page opens the latest 50 messages, with a button to load earlier ones. A picture or video is fetched only when someone opens it.

Keep the conversation open while sending. Pictures use the same on-device JPEG compression as order pages. MP4, MOV and WebM videos up to 512 MiB go in 5 MiB parts. Playback depends on browser support for the recording format. When the line fails, the page checks which parts arrived and tries again three times. The retry button keeps the same message number, even if the last answer was lost. Changing shop, leaving the page or closing the browser stops the transfer. The web app keeps no file or draft on disk.

The browser talks only to the existing web Worker. Messages, socket connections and the bytes of photos and videos go to the channel service on Cloudflare. None passes through the sales server. A new conversation asks that server for `GET /me`. Each open, visible conversation renews that check after about 270 seconds. A long upload can also request renewal. A hidden page closes its socket and reads back recent history on return. Leaving the conversation clears its cookie. A grant already issued can remain valid for up to five minutes after access changes.

To enable the page, use a separate channel service per environment. In the web Worker's Wrangler configuration add a service binding and an explicit map from local shop IDs to the channel names trusted by the mobile apps. For example, these fields belong alongside the existing settings:

```json
{
  "services": [{ "binding": "CHANNELS", "service": "shop-channels" }],
  "vars": {
    "SERVERS": "https://sales.example.org",
    "CHANNEL_SHOPS": { "1": "branch_a", "2": "branch_b" }
  }
}
```

Verify the map before use. Two local IDs mapped to the same channel disable conversations. Use `wrangler secret put DESKTOP_CHANNEL_KEY` on **both** Workers with the same independent random key of at least 32 bytes. Never use a web forwarding key or a session token. Without the service binding, mapping and signing key, existing pages work as before.

The web Worker checks the bearer session again for each `POST /api/channel/{visit}/open/{shop_id}/{revision}`. A change to an accessible shop’s mapping invalidates the revision supplied with `/me`, so a draft cannot be sent to a newly linked channel on renewal. It puts a five-minute HS256 grant in a Secure, HttpOnly, SameSite=Strict cookie scoped to one random visit path. The channel service verifies the signature, issuer `desktop`, audience `shop-channel`, subject `desktop:<user_id>`, mapped `shop_id`, `iat` and `exp`. The binding forwards the grant and only the headers needed for the selected operation. Use HTTPS. The ordinary development proxy connects straight to the sales server and does not serve conversations.

## An order from a photo

Somebody with `can_handle_orders` chooses a photo of a handwritten page or of a chat. The Worker has an AI model copy what is written, the server finds the products, and the person checks the lines and saves an order (`POST /orders`).

- The reader gets the names of what the shop sold most in the last 30 days (`GET /products/lately`). It then knows what difficult words can be, and says which of these products it recognised. On 150 lines of real pages, this and a better model put the right product first for 80% instead of 41%, and among the first five for 91%. On 85 lines of five pages that it had not been chosen on, it was 73% and 82%. The instructions were not tuned on these pages, but the model was chosen on them.
- A line is filled in when the reader recognised the product, or when one product fits clearly better than the next (`POST /products/likely`) and has the same numbers. When the two disagree, a person chooses. For the others the likeliest three are shown to choose from. Assorted goods, unknown pack sizes and unreadable numbers are always left to the person, and the order cannot be saved while one is open.
- For assorted goods the person picks the titles from a list (`GET /assorted`): what the shop has, best sellers first, with what is left and what this customer took last time.
- A dozen or a pack is the pack size of that product (`units_per_purchase_unit`), and never simply 12. A box or a carton counts as one only if the product is bought in it. The page shows the sum.
- The order keeps what was ordered, also when the page says that fewer are there. That number is shown beside the line.
- The photo goes to the company that runs the model, with everything that is on the page, and with the names of those products, the best sellers first. The server keeps it with the orders that were saved from it (`POST /photos`), so that whoever packs them can look at the page. When it cannot be sent, nothing is saved yet: the person is told, and sends it again or saves the order without it.

An order can also be typed during a call, or copied from a chat: the customer on the first line, then a product or a code with its number on each line. No AI model is used for that, so it always works.

Photos are off until the Worker knows a reader: `READER_URL` and `READER_MODEL` in `wrangler.jsonc`, and the key with `npx wrangler secret put READER_KEY`. The address has to answer like OpenAI's chat completions, with pictures and a JSON schema. `google/gemini-4-hydrogen` read best for its price in December 2026: about 0.65 US cents and 4 seconds a page, a third of what it cost before the answer was made short, the model was told not to think it through, and the page was read at the half price of `service_tier` `flex`. When that is full, the Worker asks once more at the usual price. The request also carries OpenRouter's `provider` setting, which leaves out companies that keep what they are sent, and `reasoning`, so the model has to know these settings. Set a monthly spending limit on the key, because the Worker does not count.

## Try it

With the server running on this machine (see the [README](../README.md)), and once `rustup target add wasm32-unknown-unknown`, which building the search needs:

```bash
npm ci
npm run search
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
