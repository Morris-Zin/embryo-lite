# API guide

Requests and replies are JSON. Amounts are whole cents (`150000` is 1,500 kyat). Quantities are whole units. Dates are `YYYY-MM-DD` in Myanmar time.

## Signing in

`POST /login` with `{"username", "password", "shop_id"}` returns `{"token", "shop_id"}`. Send the token as `Authorization: Bearer <token>`. It lasts 16 hours.

`shop_id` can be left out by staff with one shop. Staff with several get `choose_a_shop` and the list to choose from. The owner can leave it out, but needs one to post vouchers. Such an owner gets [lists](#lists) of every shop, and adds `?shop_id=` for one shop, also for today's report.

| Route | Notes |
|---|---|
| `GET /health` | Answers `ok` while this server can serve the shops. No sign-in needed. With two servers, [standby.md](standby.md) says how an app uses the number in the `reign` header. The header `api` says what an app can rely on: it goes up with every change that a newer app needs. The header `oldest` is the lowest number an app may have been written for. An older one has to be updated before it can save anything |
| `POST /badge-login/begin` | Send the scanned `badge`. Returns a single-use `challenge`, valid for 60 seconds on this server, and `left`, which only apps from before api 46 need. No token yet |
| `POST /badge-login/verify` | Send the `challenge` and `front`, a hex-encoded unmirrored JPEG of whoever signs in (320 × 240, at most 640 on a side). `turned` may be there and is not looked at. Returns the same session as login in the first allowed shop plus `shop_ids`. For several shops, ask which one before opening the till and use `/switch-shop`. Start over after any failure |
| `POST /logout` | Answers 204 with no body |
| `POST /switch-shop` | `{"shop_id"}`. Goes on in another shop the person may work in, without the password. Answers like `/login`. The old token stops working at once, so sign in again if the answer got lost. The owner can send `null` for no shop |
| `GET /me` | Who is signed in, their shop and rights, and `today`, the business date. Only the [web Worker](#shop-conversations-in-the-web-app) can add `channels` |
| `PUT /password` | Owner only, because several people can share a sign-in. `{"current_password", "password"}` for the own one, `{"user_id", "password"}` for someone else. Signs that person out everywhere, this session included |

Only enable a badge on a trusted counter and treat the QR as a password. **Anyone with a copy of it gets in.** Nothing judges the photo, not even whether there is a face: the server keeps `front` with that sign-in, for the owner's [history](#who-did-what-and-when), for three months. After a failed sign-in it keeps nothing. A sign-in makes no attendance entry.

## Shop conversations in the web app

These addresses belong to the [web Worker](../web/README.md#shop-conversations). The sales server only answers its usual `GET /me`. When conversations are configured, the Worker adds `channels` to `GET /api/me`. It contains `shops`, an array of local shop IDs, and `revision`, an opaque string identifying their links to conversations. Staff get only their current shop if linked. The owner gets all linked shops. Hide conversations if the field is absent or the list is empty.

Use a fresh random UUID as `{visit}` each time a person opens a conversation. Use the same origin for all requests. The Worker rechecks the bearer session at each grant, then uses a Secure, HttpOnly, SameSite=Strict cookie limited to that visit for the channel service. A grant can remain valid for up to five minutes after a change of access. Never reuse a draft across visits or a changed revision.

| Web route | Access and result |
|---|---|
| `POST /api/channel/{visit}/open/{shop_id}/{revision}` | Bearer session and a current link to that shop. Answers `{"seconds":300}` and sets the cookie. Repeat before expiry. On 403 discard the visit and refresh `/api/me` |
| `POST /api/channel/{visit}/leave` | Clears the visit cookie, even after sign-out |
| `GET /api/channel/{visit}/messages` | Visit grant. Up to 50 recent messages in ascending order, under `messages`. Use `?before=seq` or `?after=seq` for another page |
| `GET /api/channel/{visit}/socket` | Visit grant. WebSocket upgrade for new messages. Read history again on reconnection |
| `POST /api/channel/{visit}/messages` | Visit grant. Send `{id,text}`, up to 2,000 UTF-16 units. Answers with the message |
| `POST /api/channel/{visit}/uploads` | Visit grant. Send `{id,text,mime,size}`. A caption may be empty. JPEG up to 5 MiB or MP4, MOV or WebM up to 512 MiB. Answers with `parts` already saved and `complete` |
| `PUT /api/channel/{visit}/uploads/{id}/{part}` | Original sender in this shop. Send raw bytes in 5 MiB parts numbered from 1, with a possibly shorter last part. Answers 204 |
| `POST /api/channel/{visit}/uploads/{id}/complete` | Original sender in this shop. Publishes a complete upload once and answers with the message |
| `GET /api/channel/{visit}/media/{id}` | Visit grant. The published attachment in this shop. A single byte range gets 206 |
| `HEAD /api/channel/{visit}/media/{id}` | Same access and headers as GET, without the bytes |

Each message has `id` (lowercase UUID), `seq` (order within its shop), `sender`, `text`, `createdAt` (Unix milliseconds), `mime` and `size` (bytes). A plain message has empty `mime` and zero `size`. Use the same ID and content on a retry. After a lost reply to an upload, repeat registration, send only missing parts and repeat completion. A 401 requires a new grant. A 409 means the ID conflicts or parts are missing. The channel service can return an empty error body.

## Errors

Every error is `{"error": "<code>", "detail": ...}`. Show your own text for each code. A rejected first submission changes nothing. A refusal on a retry can follow a successful save. After a 500 or 503, or no answer at all, nobody knows: send it again with the same `Idempotency-Key`. That posts it once or checks the saved result against current access.

| Status | Meaning |
|---|---|
| 400 | Broken JSON, or a bad number in the address |
| 401 | Not signed in, or access was removed |
| 403 | Not allowed |
| 404 | Does not exist, or is outside your shop or history |
| 408 | `too_slow`: the rest of the request did not arrive within 15 seconds. Send it again with the same key |
| 405, 413, 415 | A mistake in the app: wrong method, too much data, or not sent as JSON |
| 409 | Conflicts with current data, such as `not_enough_stock` |
| 422 | The request itself is wrong |
| 429 | Too many wrong passwords, or too many sales looked up. Wait |
| 500, 503 | The server or its database has trouble: `internal`, `busy` or `outcome_unknown`. Send it again with the same key |

These are the ones staff can meet. Others point to a mistake in the app.

| Code | When | `detail` |
|---|---|---|
| `wrong_login` | Wrong name or password, account switched off, unlinked badge, expired challenge or rejected pictures | |
| `forbidden` | Not allowed | `right`, if the owner can give it |
| `not_enough_stock` | The shop holds too little. For sales, only where `sell_without_stock` is `false` | `product_id`, `on_hand` |
| `total_changed` | A price changed while selling | `total_cents` |
| `price_missing` | No price at that level | `product_id`, `price_level` |
| `price_not_allowed` | The price is not on the list | `product_id` |
| `discount_too_large` | A discount above the amount, or on free goods | `product_id`, if it is a line |
| `product_off_sale` | | `product_id` |
| `credit_needs_customer` | Money is due but no customer is named | |
| `paid_more_than_due` | Also for payments to suppliers | `due_cents`, unless it is someone else's sale |
| `more_than_ahead` | More is given back than the customer has [paid ahead](#money-paid-ahead) | `ahead_cents` |
| `money_given_back` | A payment, or money from before, is taken away, but the customer got it back already | `missing_cents` |
| `already_asked` | Another correction of this sale waits for an answer | `asked_by` |
| `pack_changed` | A code holds another number of pieces than when somebody asked for the correction. Refuse it and ask again | `product_id` |
| `returned_more_than_sold` | | `sale_line_id`, `returnable`, unless it is someone else's sale |
| `cost_unknown` | Stock added without a cost, of goods that never had one | `product_id` |
| `which_customer` | Choose who gets the goods and retry with the same key | A list of `id`, `name`, `phone` and `here` |
| `possible_duplicate` | The phone number is on file | The matching records |
| `already_exists` | A code, barcode, name or old number is taken | `product_id` and `name`, or `field`, with `numbers` for old debts |
| `count_missing` | A product that was sent has no count | `product_ids` |
| `already_received` | A new count is below what is already in stock | `product_id` |
| `more_than_the_difference` | Settling more than is open | `product_id`, `open_qty` |
| `product_repeated` | One product on two transfer lines, or one stock on two lines of a correction | `product_id` |
| `more_than_bought` | More goods go back to the supplier than are left of that purchase line | `purchase_line_id`, `left_stock_qty` |
| `less_than_paid` | An old debt to a supplier below what was already paid for it | `paid_cents` |
| `more_than_paid` | A price above what was paid for goods that go back to the supplier | `purchase_line_id`, `left_cents` |
| `received_more_than_due` | More money from a supplier than it owes for returned goods | `due_cents` |
| `purchase_has_returns` | Goods of a purchase that is voided or replaced went back to the supplier. Void those returns first | `returns`, their numbers |
| `purchase_or_product` | A return to a supplier needs `purchase_line_id` on every line with a `purchase_id`, and `product_id` without one | |
| `supplier_required`, `another_supplier` | A return to a supplier names none, or not the one of its purchase | |
| `code_linked_since` | A voided return to a supplier, or the purchase it names, is of a code that was linked since | `product_id` |
| `old_debt` | A purchase that is a [debt from before](#debts-from-before) cannot be voided or replaced | |
| `goods_already_used` | A voided purchase's goods are gone, or their code was linked since | `product_id`, `on_hand`, `needed` |
| `already_voided` | | |
| `already_changed` | The side that the owner closes was opened again since | `turn` |
| `other_side` | This kind of work is written down in [the program that stands by](#another-program-that-stands-by) | |
| `already_answered` | Somebody approved, refused or withdrew the correction meanwhile | `status` |
| `waiting_for_owner` | A cash expense waits for the owner, or staff counted the drawer wrong too often | |
| `already_closed` | The day's cash is right or accepted | |
| `day_changed` | The owner accepts a count that is no longer the newest, or the cash changed meanwhile | |
| `too_late` | The voucher is too old for this person to replace or void, or a return with `only_this_sale` is of a sale from another day | |
| `more_than_waiting` | Deciding about more broken goods than are left | `left_qty` |
| `reason_required` | A void or a replacement without a reason, a correction for another reason without a note, or refusing one without saying why | |
| `offline_sales_off` | The shop does not sell while the server cannot be reached | |
| `offline_number_used` | Another sale has this number on its slip | |
| `parked_gone` | The parked voucher was already saved or deleted | |
| `too_many_parked` | 100 vouchers are parked already | |
| `too_many_lookups` | Within an hour, 30 looks at sales of other people or other shops: by number, by a customer's unpaid sales, by what a customer bought, what a customer has ahead, or by a refused return, payment or money given back | |
| `invalid_link`, `link_too_deep` | A code linked to itself, or to or from another packing code | |
| `linked_since` | A transfer counted or corrected under a code that became a packing code after it was sent. Send a new transfer instead | `product_id` |
| `goods_on_the_way` | A code to be linked is in an unfinished transfer | `product_id` |
| `group_in_use` | A group that is deleted still has products or subgroups, a subgroup still has products | `products`, and `subgroups` for a group |
| `all_fields_required` | A change left fields out | `missing` |
| `changed_since` | Someone else changed the record after it was read | `version` |
| `stock_changed`, `due_changed`, `returned_changed`, `refund_changed`, `moved_since` | The stock, the debt or the goods are no longer as the person saw them, see [Saying what the person saw](#saying-what-the-person-saw) | What to send next |
| `invalid_photo` | Not a JPEG, damaged, or too many pixels | |
| `unknown_photo` | See [Photos](#photos) | `photo_id` |
| `too_many_photos` | One thing has 20 at most, only an [old record](#records-from-before) can have more | |
| `price_changed` | Somebody else changed a price before it was typed over | `product_id`, `level`, `seen_cents` |
| `prices_changed` | Prices are no longer as the preview showed them. Show it again | |
| `price_too_low` | A change would leave goods without a price | `product_ids` |
| `nothing_to_change` | Every chosen price is already so | |
| `already_entered` | The arrival belongs to another purchase | `purchase_id` |
| `already_sold` | The order became another sale meanwhile | `sale_id`, the newest one, and `seen_sales` |
| `answer_changed` | Somebody else wrote down another answer about a new book | `seen_answers` |
| `already_an_order` | The answer became an order. Cancel that one and answer again | `order_id` |
| `wishes_changed` | Answers changed, or became orders, before orders were made of them | `customers`, with what each one wants now |
| `book_without_code` | Orders need the `product_id` of the new book | |
| `code_changed` | The new book has another code by now, and its unit can be another one. Show it and ask again | `product_id`, or `seen_product_id` for an answer |
| `waiting_changed` | More or fewer customers wait for a new book that is to be closed, or want another number of one that gets another code | `seen_waiting`, `seen_waiting_qty` |
| `sale_of_another_order` | A sale is only for one order | `order_id` |
| `already_matched` | A payment or a line of the bank is in another match already. Undo that one first | |
| `shop_code_in_use` | Vouchers of the shop carry its code, so it cannot change any more | |

## Asking several questions in one trip

`POST /together` with `{"paths": ["/me", "/transfers?open=true&shop_id=2"]}` takes up to 100 `GET` questions and answers `{"answers": [{"status": 200, "body": ...}, ...]}` in the same order. Each one is answered as if it had been asked alone, with the same rights, limits and errors. So one can be 403 while the others are 200, and after a sign-out in the middle the rest are 401. They are read one after another, not at the same moment.

An answer can be `null`. Then nothing is known about that question, and it has to be asked alone. That happens

- to routes that cannot be asked here: photos, `/health`, `/agents`, `/outbox`, the sign-in pages of assistants, `/together` itself, and addresses that do not exist,
- when the questions before it took 4 seconds together, or it was not answered by then,
- when the answers before it came to 512 kB.

It changes nothing, so it can be sent again. A server from before this route answers 404: ask one at a time there. Assistants cannot use it.

## Posting vouchers safely

Routes marked **key** need an `Idempotency-Key` header of 8 to 100 characters.

1. Make a new random key when staff press Save.
2. If no reply arrives, send the same request with the same key until one does.
3. Never make a new key for a voucher whose outcome is unknown.

A refused first submission does not use up its key. A key that was used for different content, or in another shop, is refused with `idempotency_key_reused`. Staff who changed shops before a reply came must sign in to the first shop again to resend.

On a retry of a supplier return, refund, supplier payment, customer or sale receipt, transfer count or correction, the server may refuse to show a saved answer. If `detail.already_saved` is exactly `true`, tell staff “Saved earlier. You can no longer view the details.” Stop resending and keep the key for reconciliation. This confirms the original save only. It says nothing about the current balance or whether someone later undid the voucher.

Only the original person signed into the same shop can receive this confirmation for a matching request. Older replies and assistant submissions have no such confirmation. After a server downgrade, an older server may answer `idempotency_key_reused` for a matching key saved by a newer server. A customer receipt saved before the server recorded which shops contributed to the balance can be withheld if that customer has sales elsewhere and the shop now collects only its own debts.

**After a lost answer, a refusal without `detail.already_saved: true` means the outcome is unknown.** No status code alone proves the voucher was unsaved. Keep the original key and request. If access prevents a retry, have someone with access check the records before taking further action.

`POST /sales?show=true` and `POST /purchases?show=true` add `voucher` to the answer: the saved voucher as `GET /sales/{id}` or `GET /purchases/{id}` gives it, read after it was saved. With a key that was sent before, it shows the voucher as it is now. It is left out when this person may not see the voucher or it cannot be read at once, and by older servers. Then ask for it.

Routes without **key** can be sent again too. They change nothing the second time, and some then answer 409, such as `already_answered`, `already_undone` or `not_open`. After a lost reply that means it worked.

## Saying what the person saw

Two people can work on the same thing without knowing of each other. So whoever acts on something they read says what they read. If it is no longer so, the answer is 409 and nothing is saved. Show the new value and ask again. Never send it again without asking.

| Request | Field | Where it comes from | Refused with |
|---|---|---|---|
| `PUT` of a product, customer, supplier, shop, staff account, person, payment method, bank account, order, customer group, product group or subgroup, new book, parked voucher or owed goods | `version` | The record's `version`. It changes with every change | `changed_since`. If the record already is as it was sent, that counts as saved |
| `POST /stock-checks`, on every line | `last_move` | `GET /products?counting=true` with `q` or `ids`. Ask when the product is first scanned, before it is counted | `moved_since`, with the `product_ids` to count again |
| `POST /stock-adjustments` | `seen_qty` | `base_qty` of that shop where there is one, otherwise `qty` | `stock_changed`, with `seen_qty` |
| `POST /stock-adjustments` with `lines`, on every line | `seen_qty` | The same | `stock_changed`, with `lines`: the `product_id` and `seen_qty` of each one that changed |
| `POST /sale-steps/{id}/take-back` | The mark's `id`, in the path | The sale's `steps` | Nothing. A mark that a colleague took back stays taken back, and a newer one stays |
| `POST /sales/{id}/receipts`, `POST /purchases/{id}/payments` | `seen_due_cents` | `due_cents` | `due_changed`, with `seen_due_cents` |
| `POST /sales` with an `order_id` | `seen_sales`, 0 if left out | The number of the order's `sales` | `already_sold`, with `seen_sales` |
| `POST /new-books/{id}/customers/{customer_id}/answer` | `seen_answers` | The customer's `answers`, or 0 | `answer_changed`, with `seen_answers` |
| `POST /new-books/{id}/orders`, on every customer | `qty` | The customer's `qty` | `wishes_changed`, with `customers` |
| `POST /new-books/{id}/orders` | `product_id` | The book's `product_id` | `code_changed`, with `product_id` |
| `POST /new-books/{id}/customers/{customer_id}/answer`, in the address (`?seen_product_id=7`), which may leave it out | `seen_product_id`, 0 for none | The book's `product_id`, because the `qty` counts in its unit | `code_changed`, with `seen_product_id` |
| `PUT /new-books/{id}` with another `product_id`, in the address (`?seen_waiting_qty=4`), which may leave it out | `seen_waiting_qty` | The book's `waiting_qty`, because it counts in the new code's unit from then on | `waiting_changed`, with `seen_waiting_qty` |
| `POST /new-books/{id}/close` | `seen_waiting` | The book's `waiting` | `waiting_changed`, with `seen_waiting` |
| `POST /returns`, which may leave it out | `seen_refund_cents` | The value of the goods minus `due_cents` in `GET /customers/{id}/due`, not below 0. With `only_this_sale`, minus the sale's own `due_cents` | `refund_changed`, with `seen_refund_cents` |
| `POST /corrections`, on every line of `less` | `seen_returned_qty` | The line's `returned_qty` | `returned_changed`, with `sale_line_id` and `seen_returned_qty` |
| `POST /corrections/{id}/approve` | `seen_refund_cents` | `now.refund_cents` of the correction | `refund_changed`, with `seen_refund_cents`, or `returned_changed` when goods came back since somebody asked |
| `POST /old-debts/{id}/correct` | `seen_due_cents`, and `seen_total_cents`, which may be left out | its `due_cents` and `total_cents` | `due_changed`, with both |
| `POST /old-supplier-debts/{id}/correct` | `seen_goods_cents` | its `goods_cents` | `due_changed`, with `seen_goods_cents` |
| `POST /customers/{id}/receipts` | `seen_due_cents` | the sum of `due_cents` in `GET /customers/{id}/unpaid` | `due_changed`, with `seen_due_cents` |
| `POST /customers/{id}/paybacks` | `seen_ahead_cents` | `ahead_cents` in `GET /customers/{id}/ahead` | `ahead_changed`, with `seen_ahead_cents` |
| `POST /old-ahead` | `seen_amount_cents` | `from_before_cents` in `GET /reports/ahead`, or 0 | `amount_changed`, with `seen_amount_cents` |
| `POST /purchase-returns/{id}/receive` | `seen_open_cents` | `open_cents` | `due_changed`, with `seen_open_cents` |
| `POST /returns`, on every line with a `sale_line_id` | `seen_returned_qty` | The line's `returned_qty` | `returned_changed`, with `sale_line_id` and `seen_returned_qty` |
| `POST /purchase-returns`, on every line with a `purchase_line_id` | `seen_returned_stock_qty` | The line's `returned_stock_qty` | `returned_changed`, with `purchase_line_id` and `seen_returned_stock_qty` |
| `POST /price-list/typed`, on every price | `seen_cents` | The price in the list, or `null` | `price_changed`, with `seen_cents` |
| `POST /price-list/changes` | `seen` | `POST /price-list/preview` | `prices_changed` |

A new price also changes the `version` of the product, and of the packing codes that follow its price. Send `last_move` back unchanged, including when it is negative or zero. A change in quantity, pack size or link can require a fresh count. Correcting only the cost keeps the count valid.

`PUT /products/{id}/prices` needs no version, because it only changes the levels it names. The answer for someone else's sale leaves the new value out.

An arrival and its purchase must be of the same supplier, and an order and its sale of the same customer. If not, the answer is `unknown_reference`. When a corrected purchase has another supplier, the arrival is open again.

## Selling

`POST /sales` returns `id`, `number`, `subtotal_cents`, `discount_cents`, `total_cents`, `paid_cents` and `due_cents`.

| Route | Body |
|---|---|
| `POST /sales` **key** | `customer_id`, `price_level`, `lines`, `discount_cents`, `paid_cents` or `payments`, `due_cents`, `remark`, `salesperson_id`, `parked_id`, `order_id` and `seen_sales`, see [What was not sent](#what-was-not-sent) |
| `GET /salespeople` | Needs `can_sell`. Everybody who works in any shop, to choose from: `id`, `name` and the `shop` where they usually are. Those of this shop come first |
| `GET /sales` | List. See [Lists](#lists) |
| `GET /sales/{id}` | One sale with its lines |
| `POST /sales/{id}/receipts` **key** | `amount_cents`, `method_id` and `seen_due_cents`, for money paid later for this sale |
| `POST /customers/{id}/receipts` **key** | The same, for money that clears the customer's oldest sales. With `keep_rest`, also for more than that. See [Money paid ahead](#money-paid-ahead) |
| `GET /customers/{id}/unpaid` | What this customer still owes this shop, in the order in which it is cleared |
| `GET /receipts` | List |
| `POST /receipts/{id}/void` **key** | `{"reason"}`. See [Undoing](#undoing-a-voucher) |

```json
{
  "customer_id": 12,
  "price_level": 2,
  "lines": [{ "product_id": 7, "qty": 3 }],
  "paid_cents": 100000,
  "due_cents": 20000
}
```

- The price comes from `price_level` on the line, then on the sale, then the customer where the shop has `uses_customer_prices` and the product has a price at that level, then the shop's default. Send the number the screen shows.
- A line can carry `unit_price_cents` instead. It must be one of the product's listed prices, unless the person has `can_type_prices`.
- `paid_cents` is money taken now, all of it in cash. If some of it is not cash, send `payments` instead: `[{"method_id", "amount_cents"}]`, with each method once. See [Payment methods](#payment-methods). Every part gets a receipt of its own. Sending both gives `paid_twice`.
- What is paid plus `due_cents` must equal the total the server calculates. If not, the reply is `total_changed` with the right total. This stops a price change from becoming a debt nobody noticed. Leave out `due_cents` for a fully paid sale.
- `discount_cents` on a line comes off that line, and on the sale off the whole voucher. `"foc": true` gives a line away: its amount is 0 and it needs no price. Both need `can_discount`.
- A line's `amount_cents` is after its own discount, so lines add up to `subtotal_cents`. The total is that minus the sale's `discount_cents`. `voucher_discount_cents` is the line's share of it, in whole kyat if the discount and all lines are, and `refundable_cents` is what is left to refund.
- A sale with money due needs a customer.
- Stock comes from the shop the person signed in to. See [Selling below zero](#selling-below-zero).
- `remark` is free text of up to 500 characters, shown on the sale and in the list.
- A sale cannot be voided. Correct it with a return, or [ask for a correction](#corrections-of-a-sale). One with `old_debt` is a [debt from before](#debts-from-before).
- In `GET /sales/{id}`, `due_cents` is what is owed now: `total_cents` minus `paid_cents` minus `credited_cents`, which is what the customer's returns and money paid ahead took off this sale. `from_ahead_cents` is the part that was [paid ahead](#money-paid-ahead). From `api` 49 on, `GET /sales` and `GET /reports/sales-profit` have it too. `returned_cents` is the value of its own goods that came back. Each line has an `id`, which returns need, a `returned_qty`, and the product's `group` and `subgroup`. `payments` lists the money taken for it, with `date`, `method_id`, `method` and `amount_cents`. People with `can_collect_debts` also get `receipt_cents`, the whole payment, which may have cleared other sales too, and `credits`, the returns that took something off this one, with `return_id`, `number`, `date` and `amount_cents`. Money that was given back is only on the return.
- A line's `price_level` is `null` when the price was typed and is not the price of the chosen number, and for sales made before this was recorded.
- `salesperson_id` is who served the customer, one of the [people](#people-and-attendance) and not an account. It can be left out, and it gives nobody a right to see the sale. Somebody who left since can still be sent. Sales have `salesperson_id` and `salesperson`, the name, in the list too, both `null` where `sold_by` is.
- Sales have `sold_by`, the username, or `null` when a return finds someone else's sale, and `customer_phone`, in the list too. Purchases have `supplier_phone`, `old_debt`, and `group` and `subgroup` on each line.
- A shop with `takes_all_payments` can take money for any shop's sales, and its `unpaid` lists them all with `shop_id` and `shop`. The money counts in the shop that took it.
- `POST /sales/{id}/receipts` returns the receipt's `number` and what is still due.
- `POST /customers/{id}/receipts` takes one payment for several sales. It clears the sale of the oldest day first, then the next, and the last one maybe only in part. It returns the receipt's `id` and `number`, `due_cents`, which is what is still due on all, and `sales` with `sale_id`, `number`, `date`, `amount_cents` and the sale's own `due_cents`. It is one receipt, so it is voided as a whole, and a bank statement shows it as one amount.
- In `GET /receipts`, `customer_id` is who paid, `null` when the sale names nobody, and `sales` has the `sale_id`, `number` and `amount_cents` of every sale that a payment was for. `sale_id` and `sale_number` are `null` when the payment was made for the customer and not for one sale.

### Money paid ahead

From `api` 48 on. A customer can leave money with a shop. It pays what that customer buys later in the same shop and does not pay at once. So nobody has money ahead in a shop and owes it something at the same time.

| Route | Body |
|---|---|
| `GET /customers/{id}/ahead` | `ahead_cents`, what the customer has in this shop, and `moves`, the newest 100 that made it so. Needs `can_collect_debts` |
| `POST /customers/{id}/paybacks` **key** | `amount_cents`, `seen_ahead_cents` and `method_id`, to give money back. Returns `id`, `number` and `ahead_cents`, what is left. Needs `can_collect_debts` |
| `POST /old-ahead` **key** | `shop_id`, `customer_id`, `amount_cents` and `seen_amount_cents`, for what somebody had paid ahead before the shop began to use this system. Returns both `amount_cents` and the `ahead_cents` that there is now. Only the owner |
| `GET /reports/ahead` | Everybody who has money with a shop, or had some from before: `customer_id`, `customer`, `phone`, `shop_id`, `shop`, `ahead_cents` and `from_before_cents`. Needs `can_see_profit`. Staff only get their own shop |

- More than the customer owes is refused with `paid_more_than_due`. If the customer really leaves the rest there, ask the person, and send it again with `"keep_rest": true`. The reply and `GET /receipts` have the rest as `ahead_cents`. Somebody who owes nothing can pay ahead in the same way.
- Send a sale as always: `paid_cents` is the money taken now, and `due_cents` the rest. What the customer has ahead then pays the rest, as far as it goes. The reply has `from_ahead_cents`, and `due_cents` is what is still owed after it. So show it before the sale is saved (`ahead_cents` in `GET /customers/{id}/due`), or the person at the counter asks for too much.
- A debt from before, or one that is owed again because a payment was voided, is paid from it too.
- The money counts in the drawer on the day it came, and on the day it was given back, where it is part of `refunded_cents`. When it pays a sale, no money moves.
- Voiding a payment takes its rest away too. If that was used already, the newest sales that it paid are owed again. If it was given back in money, the answer is `money_given_back`.
- Money given back cannot be voided. If it was entered by mistake, take it in again with `keep_rest`. What a return left here can be given back too.
- `moves` have `kind`, `number`, `date` and `amount_cents`, below zero when it became less. `from_before` was there at the start and has the day on which it was first entered, `paid` has the number of the payment, `returned` that of the return, `used` that of the sale, with the date of the sale, and `handed_back` that of the money given back. After a void, what was undone is no longer there.
- Goods that come back clear what the customer owes. The rest is handed out, or becomes money ahead if the [return](#returns) has `keep_rest`. That is also so for goods that were paid with money ahead. Only when a sale is mended, with `only_this_sale` or a [correction](#corrections-of-a-sale), nothing is handed out that did not come in for it.
- In `GET /receipts`, a payment that was all kept has empty `sales`, and its `sale` in `GET /bank-day` is `null`.
- `amount_cents` of `POST /old-ahead` takes the place of what was entered for this customer and shop before, and `seen_amount_cents` is that, 0 the first time. 0 takes it away. A longer list goes in with [a file](#csv-files).

### Debts from before

When a shop begins to use this system, its customers may already owe it something. The owner enters each unpaid voucher with `POST /old-debts` **key**: `shop_id` and up to 500 `debts`, each with `customer_id`, the `number` of the old voucher, its `date`, and `due_cents`, what is still owed for it. All of them are saved or none. The reply has their `ids`. A longer list goes in with [a file](#csv-files) on the server. A number can be used once in all shops together (`already_exists`, with `numbers`), also when its debt is 0 by now. Then add something to it, such as a letter. A request with the same number twice gets `same_number_twice`, with the `number`, and an empty number or one of more than 40 letters gets `invalid_number`.

An old debt is then a sale with `"old_debt": true`, no lines, and the number `OLD` and a space before the old one. Payments and returns clear it like any other, the oldest first. It is not in the sales, vouchers or profit of any day. `GET /sales` does list it on its own date, so leave it out when adding up that list, and `sold_by` is who entered it. Money that comes in for it counts on the day it comes.

`GET /old-debts?shop_id=&before_id=` lists them, 100 at a time, the newest first: `id`, `number`, `shop_id`, `shop`, `customer_id`, `customer`, `phone`, `date`, `total_cents`, `paid_cents`, `credited_cents`, `due_cents`, `created_at`, `entered_by`, and `changes` with `created_at`, `changed_by`, `due_before_cents` and `due_cents`. The first change is the entry itself. If an amount was copied wrong, `POST /old-debts/{id}/correct` **key** sets `due_cents`, what is really owed now, with `seen_due_cents`. Send `seen_total_cents` too. Without it a debt that was corrected and then paid looks as if nobody had touched it. 0 takes the debt away. From `api` 54 on, `total_cents` can take the place of `due_cents`: what was really owed for it at first. Use it when [money paid ahead](#money-paid-ahead) has paid some of the wrong debt, because only then that money is there again for other debts. Less than was paid for it in money or with returned goods is refused with `less_than_paid` and `paid_cents`. Voiding a payment that was made for it before still makes that amount due again. All three are only for the owner.

The shop may also owe its suppliers for goods that came before. `POST /old-supplier-debts` **key** and `GET /old-supplier-debts` do the same for them, by the same rules, with `supplier_id` and `supplier` instead of the customer, and `goods_cents` instead of `total_cents`. The numbers are counted apart from those of the customers.

Such a debt is then a purchase with `"old_debt": true`, no lines and no transport. No stock, cost or cash of any day has it, and nobody becomes a seller of anything by it. It is paid like any other purchase, by its own shop, and counts in what the shop owes. `GET /purchases` lists it on its own date, so leave it out when adding up that list. What the supplier still had to give for goods that went back is taken off what is owed at once, the oldest first. It cannot be voided or replaced, that gives `old_debt`. Correct it instead. Goods cannot go back with its `purchase_id`, only without one. An arrival cannot be entered as it.

`POST /old-supplier-debts/{id}/correct` **key** sets `goods_cents`, what the shop owed for it when it was entered, with `seen_goods_cents`. It is not what is left of it now: payments stay, and what returned goods took off it is set off anew, the oldest first. So a wrong debt that is set to 0 gives that back to the others, or the supplier owes it again. Less than was paid for it is refused with `less_than_paid` and `paid_cents`. Undo the payment first. The reply has `goods_cents`, `paid_cents`, `credited_cents` and `due_cents`. In `changes` of the list, both amounts are `goods_cents` before and after.

### Sales from before

What a shop sold with the program it used before can be looked up here. Such vouchers only come in with [a file](#csv-files) on the server, and nobody can change them. Nothing else counts them: no stock, debt, drawer or day, and no other list or report shows them unless it is asked [`with_old=true`](#old-and-new-vouchers-in-one-list). The opening stock and the [debts from before](#debts-from-before) already contain what they did.

| Route | Notes |
|---|---|
| `GET /old-sales` | Needs `can_see_all_vouchers`, because nobody has old vouchers of their own. `from`, `to`, `shop_id`, `before_id`, `q` and `unpaid` as in [Lists](#lists), and `customer_id`. Without dates it begins with the newest one. If the voucher of `before_id` was replaced by a newer file or taken out, the answer is 409 `changed_since`: load the list again from the start |
| `GET /old-sales/{id}` | The same rights. One voucher with its `lines` |
| `GET /old-sales/totals?by=&from=&to=&shop_id=` | Needs `can_see_profit`. Staff only get their own shop. `by=customer` also needs `can_see_all_vouchers`, and staff get it only within `history_days` |

Staff see old vouchers only of their own shop and within its `history_days`.

- A voucher has `id`, `shop_id`, `shop`, `number`, `is_return`, `date`, `sold_at` in seconds since 1970 or `null`, `customer_id`, `customer`, `phone`, `goods_cents`, `discount_cents`, `other_cents`, `total_cents`, `was_paid_cents`, `was_due_cents`, `cost_cents`, and `"old_program": true`. Show a clear mark that it is from the program before.
- `was_paid_cents` and `was_due_cents` are what the old program said when the file was made. Never collect money by them: what is still owed is in the debts from before. `was_due_cents` is below zero where somebody paid too much.
- `customer` and `phone` are what the voucher said. `customer_id` is there only if both fit exactly one customer. `other_cents` is transport and whatever else was added to the goods, or taken off.
- A return has `is_return` and amounts above zero, like a sale.
- A line has `code`, `name`, `qty`, `unit_price_cents`, `amount_cents`, `cost_cents`, and `product_id` if a product has that code. The old program rounded some amounts, so an amount is not always quantity times price.
- `cost_cents` is what the old program took the goods to cost, for the whole line or voucher, or `null`. It is left out without `can_see_costs`.

`by` is `day`, `month`, `shop` or `customer`. The answer has `from`, `to`, `totals` for the whole period, and `rows`:

- Each has `vouchers`, `sales_cents`, `returns`, `returns_cents`, `net_sales_cents`, `other_cents`, `cost_cents`, `gross_profit_cents` and `without_cost`. All after `returns_cents` are sales minus returns. The gross profit leaves out `other_cents`, and vouchers without a cost, which `without_cost` counts. The last three need `can_see_costs`.
- `day` has `date`, `shop_id` and `shop`, for up to 366 days, otherwise `period_too_long`. `month` has `month`, such as `2026-01`, and the same. The newest come first. A day or month without any voucher has no row.
- `shop` has `shop_id`, `shop`, `first_date` and `last_date`, so it also tells what there is.
- `customer` has `customer_id`, `customer`, `phone`, `first_date` and `last_date`, over all the shops asked for. Those who bought the most come first, and only 500 of them, so rows can add up to less than `totals`.

### Purchases from before

What a shop bought with the program it used before, from [a file](#csv-files) too, and counted by nothing else either. `GET /old-purchases`, `GET /old-purchases/{id}` and `GET /old-purchases/totals` do the same as the three for [sales from before](#sales-from-before), with these differences:

- All three need `can_see_all_vouchers` and `can_see_costs`. The totals do not need `can_see_profit`, but staff get them only within `history_days`, whatever `by` is.
- `supplier_id`, `supplier` and `bought_at` stand for `customer_id`, `customer` and `sold_at`, also in what is asked for, and `by=supplier` for `by=customer`. `unpaid` finds what the shop still owed.
- A voucher also has a `note`.
- `cost_cents` is what the goods cost with transport. So it can be more than `amount_cents`.
- The totals have `bought_cents` and `net_bought_cents` instead of `sales_cents` and `net_sales_cents`, and no `gross_profit_cents`.

### Records from before

What else the shops wrote down in a program they used before, and that has no goods here. It comes in with [a file](#csv-files), nobody can change it, and nothing else counts it.

| Route | Notes |
|---|---|
| `GET /old-records` | Needs `can_see_all_vouchers`, because nobody has old records of their own. `kind`, `from`, `to`, `shop_id`, `before_id` and `q`, which looks through all texts of a record, but not through details whose name ends in `_id`, or is its amount in kyat. The newest hundred. 409 `changed_since` as with sales from before |
| `GET /old-records/{id}` | The same rights. One record |
| `GET /old-records/totals?by=&kind=&from=&to=&shop_id=` | Needs `can_see_profit` too. A row for each `kind` and shop, with `by=month` for each kind, shop and `month`, such as `2026-01`, or with `by=title` for each kind and `title` over all the shops asked for. Each has `records`, `amount_cents`, `first_date` and `last_date`. Nothing deleted is in it |

Staff only get their own shop, within its `history_days`, and nothing that was deleted. An owner also gets what belongs to no single shop, with `shop_id` `null`.

A record has `id`, `kind`, `shop_id`, `shop`, `date`, `happened_at` in seconds since 1970 or `null`, `amount_cents` or `null`, `title`, `status`, `note`, `details`, which are names with texts, `deleted`, and `"old_program": true`. Show a clear mark that it is from the program before. The amount of `ledger_expense`, `ledger_withdrawal`, `money_move` and `ledger_purchase_cost` is what was spent, taken out or moved, or below zero if that much came back. `ledger_debt` is what the customer owed. For all other kinds an amount below zero is money that went out. Photos are those of `old_record`, see [Photos](#photos).

| `kind` | Also needs |
|---|---|
| `ledger_expense`, money that was spent | `can_enter_expenses` |
| `ledger_withdrawal`, money the owner took out, and `money_move`, money moved from one account to another | Owner |
| `transfer` of goods from its shop to another, without the goods | |
| `ledger_payment`, money that a customer paid, on a debt or ahead, and `ledger_debt`, what a customer owed on a voucher without goods | |
| `ledger_purchase_cost`, money paid for a purchase beside the goods, such as transport. No report counts it, because it is in the cost of the goods | `can_see_costs` |
| `payment`, `delivery`, `stock_check` | |
| `expense` | `can_enter_expenses` |
| `cash`, money put into the drawer or taken out | `can_move_cash` |
| `arrival`, `owed` | `can_receive_goods` |
| `day`, what a whole day brought in | `can_see_profit` |
| `purchase`, `debt` between a shop and its suppliers | `can_see_costs` |
| `bank`, a line of a bank statement without a payment | Owner |

A kind that somebody may not see is left out of the list without a word.

### Selling below zero

While a shop's `sell_without_stock` is `true`, staff can sell goods that are on the shelf but not in the computer. `stock_here` then goes below zero. When it is `false`, such a sale gives `not_enough_stock`. Everything else that takes stock away is always refused when the shop holds too little.

Goods sold below zero are taken to cost the same as the newest goods that came in, in any shop. If nobody ever entered a cost of them, the cost is [estimated](#goods-that-never-had-a-cost). When goods come in, they first cover what was sold early. If they cost more or less, the difference is booked that day in that shop as `cost_corrections_cents`. The profit of such a sale is therefore only final once its goods are entered.

If such goods come back on their voucher, or a correction takes them off it, they go into stock at the real cost once their goods were entered, so nothing is gained or lost on goods that were not sold in the end. Pieces that are still missing are taken back first, at the cost they were taken to have. If the code was linked in between, the cost known at that moment stays. Broken goods that turn out fine, and returns from before `api` 44, keep the cost of the day of the sale.

#### Goods that never had a cost

From `api` 51 on, goods that are sold below zero before anybody entered a cost of them have an estimated one. Before, they counted as free, and the whole price as profit. Sales that are in the books stay as they are.

- **The estimate** is the product's own price at level 1, times the part of that price which goods of the same `group` usually cost. Usually means the middle one of all in the group that have such a price and a cost somebody entered, and there must be five of them. What the customer paid makes no difference, so free goods cost as much as others.
- **Without five such goods**, without a group or without a price at level 1, nobody can tell. The same is so where the middle one costs more than its own price, because such prices are not real ones. The goods are then taken to cost what they were sold for, so they earn nothing for now. Free goods cost nothing then.
- Each sale keeps its own estimate. When the goods are entered, the difference is booked that day as `cost_corrections_cents`, also in a later month. The day of the sale stays as it is. If that purchase is undone, the same estimates are back.
- What comes in is for the oldest sales first, and so is what the report still calls estimated. Packs that became pieces while they were missing count on the day their codes were linked.
- It is never shown as the cost of the product, and other goods do not get it: a count that adds some still gives `cost_unknown`.

It is close enough for the profit of a day or a month, and not for one voucher. So show it as estimated. See `estimated_cost_cents` and `unknown_cost_cents` in the [profit report](#expenses-and-reports).

`GET /stock-below-zero` shows the owner what still has to be entered or counted. It lists every shop, up to 1,000 rows.

### Selling while the server cannot be reached

The owner allows this for each shop with `sells_offline`, which is off at first. It is for sales in cash, paid in full, by people who signed in that day with the server.

| Route | Body |
|---|---|
| `POST /offline-pass` | Needs `can_sell`, and a session in a shop. Ask for it after signing in and after changing shops. Returns `token`, `number`, `date` and `now`. In a shop that does not allow it: `offline_sales_off` |
| `POST /offline-sales` **key** | With the pass's `token` instead of the session's: `place`, `sold_at`, `customer_id`, `lines`, `discount_cents`, `paid_cents`, `remark`, `salesperson_id`, `parked_id`. A salesperson that the server does not know is left out. Returns `id`, `number`, `offline_number` and `total_cents` |
| `GET /offline-sales?shop_id=&open=true` | Owner. What came in this way, with `differences`. Up to 100, newest first. For more, send the last `sale_id` as `before_id` |
| `POST /offline-sales/{id}/seen` | Owner. Takes the sale with this `sale_id` off the open ones |
| `GET /offline-missing` | Owner. Slips that never came, though later ones of the same pass did: `pass_id`, `number`, `first`, `last`, `shop`, `sold_by` and `date`. Up to 100 |
| `POST /offline-missing/{pass_id}/seen` | Owner. `last`, the end of the last gap on the screen. Takes the gaps of this pass up to there off that list |

A pass records the sales of one person on one day in one shop. It opens nothing else, works however late they arrive, and needs nobody to be signed in. So the computer sends them itself as soon as the server answers, oldest first.

- The slip shows the pass's `number`, a dash and `place`, which counts the sales of the pass from 1: `A-T57-3`. The usual `number` comes with the reply. Searching sales finds both, and a sale's `offline_number` keeps the first.
- Write the sale and its key to the disk before printing the slip, and delete it only after a reply with status 200.
- When `POST /sales` gave no answer, the same sale can be made offline with the same key. It is then saved once, whichever of the two arrived, and the reply says under which number. If the goods, prices, discounts, customer or way of paying are not the same, both are saved, and `sent_twice` tells the owner. Another remark or salesperson makes no second sale, and the one that arrived first keeps its own.
- The key goes with the person: a sale that one person tried at `POST /sales` cannot be made with another person's pass under the same key.
- A `place` more than 1,000 after the last one that arrived is refused as `invalid_request`.
- A line can say how many `units` a packing had when it was sold. The stock goes down by today's number.
- Every line names its `price_level` and the `unit_price_cents` the customer paid. `paid_cents` is the whole total.
- `sold_at` is the time by the computer's clock, in seconds since 1970. `now` in the pass tells how far that clock is off. The sale counts for the pass's `date`, whatever `sold_at` says. A time before the pass was given out, after that day or after now is moved to the nearest one that can be true. `told_at` keeps what was sent.
- The goods are gone and the money is in the drawer, so none of what follows is refused. It goes into `differences` for the owner. Only a request that makes no sense is refused, such as an amount that does not add up. Keep such a sale and show it.

| `kind` | Meaning |
|---|---|
| `price` | The list has another price now. The sale keeps `paid_cents`; `price_cents` is the new one, or `null` |
| `off_sale` | The product was taken off sale |
| `below_zero` | The shop holds `on_hand` after it, although it does not sell below zero |
| `shelf_counted` | These goods were counted or corrected after the sale and before it arrived, so the count did not know of it |
| `drawer_counted` | The day's drawer was counted before it arrived. The day opens again |
| `not_allowed` | The person may no longer sell, give discounts or sign in |
| `late` | It arrived after the day it counts for |
| `units` | The packing held `told_units` pieces when it was sold, and `units` were taken off the stock |
| `sent_twice` | The same key came with `other_sale_id` (`other_number`) too, and that sale is different. One of the two may not have taken place |
| `clock` | The computer's clock was more than ten minutes away from any time that can be true |

### Parking an unfinished voucher

| Route | Body |
|---|---|
| `POST /parked` **key** | `kind`, which is `sale` or `purchase`, and `body`, any JSON. Returns `id` |
| `GET /parked?kind=sale` | The caller's own in this shop, with `id`, `created_at` and `body` |
| `PUT /parked/{id}` | `{"body", "version"}` |
| `DELETE /parked/{id}` | |

A parked voucher holds no stock and has no number. Send its id as `parked_id` when the real sale or purchase is posted. Both happen together, so two tills cannot save it twice. If the sale is refused, it stays parked.

## Corrections of a sale

Whoever made a sale can say what it should have been and why, and somebody with `can_fix_recent_vouchers` allows it with one click. Nothing changes before that.

| Route | Notes |
|---|---|
| `POST /corrections` **key** | Needs `can_sell`, and the sale must be one that the caller can see. `sale_id`, `reason`, `note`, `less`, `refund_method_id` and `more`. Returns `id`. A sale has one open correction at a time (`already_asked`) |
| `GET /corrections?open=true&shop_id=&sale_id=&before_id=` | Up to 100, newest first. Who can answer sees those of every shop where they work, wherever they signed in. Others see their own from the shops where they work |
| `GET /corrections/{id}` | One, with the sale before and after |
| `POST /corrections/{id}/approve` **key** | Needs `can_fix_recent_vouchers`. `seen_refund_cents`. Makes the change |
| `POST /corrections/{id}/refuse` **key** | Needs `can_fix_recent_vouchers`. `reason` |
| `POST /corrections/{id}/withdraw` **key** | Only for the person who asked. No body |
| `GET /not-found-goods?shop_id=` | Needs `can_check_stock`. See below |

```json
{ "sale_id": 90, "reason": "not_found", "note": "Looked on both floors",
  "less": [{ "sale_line_id": 301, "qty": 2, "seen_returned_qty": 0 }],
  "more": { "customer_id": 12, "paid_cents": 0, "due_cents": 40000,
            "lines": [{ "product_id": 8, "qty": 1 }] } }
```

- `reason` is `changed_mind`, `not_found`, `typed_wrong` or `other`, which needs a `note`.
- `less` is what comes off the lines of the sale. `more` is what is sold instead or on top: a sale as `POST /sales` takes it, without `parked_id`, `order_id` and `photos`. At least one of the two is needed (`nothing_to_change`). For another price, take the goods off and add them with the new one. For another customer, take everything off and add it for the right one. Without a `salesperson_id`, the new sale gets the one of the first. People who may not see whose sale it was get no salesperson in `more` either, unless the seller asked, whose name they read in `asked_by`.
- The sale itself stays as it was printed. Approving posts a return for `less` and a new sale for `more`, both or none, with today's date and in the name of the person who asked. So the drawer and the day of the sale stay as they were, and today's change.
- What comes back is taken off this sale's own debt, on any day. The money that was paid for it goes back, as `refund_cents`, by `refund_method_id`. Left out, that is cash, however the sale was paid. What [money paid ahead](#money-paid-ahead) or other goods that came back had paid for it is `ahead_cents`: no money goes back for that. It pays the new sale if that is for the same customer, then the customer's oldest unpaid sales in that shop, and the rest stays ahead. `now`, the reply to approving and the lists have `ahead_cents` from `api` 54 on.
- Staff can approve corrections of sales from today and the three days before. Older ones are for the owner (`too_late`). Whoever may approve can also approve what they asked for themselves. The history names both people.
- A price that the list had when they asked stays good until it is answered, and one that came on the list since is good too. So does another price of the sale, for the same customer and for no more goods than come off at that price, as long as the code still holds the same goods and as many. Any other price can be asked for, but only somebody with `can_type_prices` can approve it (`price_not_allowed`), and a discount or free goods need `can_discount`. `listed` of a line in `more` says whether its price was on the list, or one of the sale that may be repeated, when they asked, and `now.problem` whether it can be approved now. All of an approval belongs to one day, also when it takes place around midnight.
- A correction has `sale_number`, `sale_date`, `shop`, `customer`, `asked_by`, `asked_at`, `mine`, `reason`, `note`, `status` (`open`, `approved`, `refused` or `withdrawn`), `answered_by`, `answered_at` and `answer`. Once approved it has the `return_number` and `new_sale_number` with their ids, `returned_cents`, `refund_cents` to hand back, `sold_cents`, and `paid_cents` to take from the customer at once. What they pay later does not change it. An answer can be read as long as other vouchers, counted from the day it was given, and for at least three days.
- `GET /corrections/{id}` adds `lines`, every line of the sale with its `qty` when they asked and its `new_qty`, `sale_discount_cents`, which is not taken off the lines, and `more` with its lines, prices and amounts. While it is open, people who can answer also get `now`: `returned_cents`, what the goods that come off are worth after the discount, the `refund_cents` that would go back in money, and the `problem` if they cannot approve it. That is `too_late`, `returned_changed`, `forbidden` with the missing `right`, `pack_changed` or `product_off_sale` with the `product_id`, or `unknown_reference` with the `method_id` of a way of paying that is not used any more. The stock is only looked at when it is approved.
- Goods that went off sale since can still be sold again to correct their number or price, but not more than come off.
- If the sale belongs to an order, the new sale joins it when it is for the customer of the order, or the order names none. Goods that were not found or typed wrong then count as not sent, so they are on the customer's [list of what is missing](#what-was-not-sent), unless the rest of the order was settled before.

Goods that were not found go back into the stock of the computer, where they were not. `GET /not-found-goods` lists them for 30 days from the approval, until somebody counts them or corrects their stock with the reason `count`. Accepting a count from before the approval does not take them off. Each has `shop_id`, `shop`, `product_id`, `code`, `name`, `unit`, `qty`, `times`, which is the number of corrections, and `last_at`.

## Returns

`POST /returns` returns `id`, `number`, `total_cents`, `refund_cents` and `ahead_cents`, and `credits` for people with `can_collect_debts`.

| Route | Body |
|---|---|
| `POST /returns` **key** | One of the two forms below |
| `GET /returns`, `GET /returns/{id}` | |
| `GET /sales/by-number/{number}` | Finds the sale printed on a customer's receipt |
| `GET /customers/{id}/due` | What this customer owes, as one sum, and `ahead_cents`, what they have [paid ahead](#money-paid-ahead) here |
| `GET /customers/{id}/products/{product}` | When this customer bought this product here, how many and on which sale |

```json
{ "sale_id": 90, "lines": [{ "sale_line_id": 301, "qty": 1, "seen_returned_qty": 0 },
                           { "sale_line_id": 301, "qty": 2, "seen_returned_qty": 0, "broken": true }] }
```

```json
{ "customer_id": 12, "lines": [{ "product_id": 7, "qty": 1, "unit_price_cents": 40000 }] }
```

- Use the first form whenever the sale is known. It uses the original price and refuses more than was sold.
- Returning `qty` pays back `floor(net * (returned + qty) / sold)`, less what was already given for this line, where `net` is `amount_cents - voucher_discount_cents`. If `net` is in whole kyat, `floor` rounds down to whole kyat, otherwise to cents. The last pieces give the rest, so a sale that comes back completely gives back exactly what it cost.
- The value of a return comes off the customer's oldest unpaid sale first, then the next, whichever sale the goods are from. These are the sales in `GET /customers/{id}/unpaid`. `refund_cents` in the reply is what is left, to hand back. `credits` in `GET /returns/{id}` lists the sales, with `sale_id`, `number`, `date` and `amount_cents`, for people with `can_collect_debts`.
- Before a return is saved, `GET /customers/{id}/due` gives the `due_cents` that it comes off first. Send what the person was told would be handed back as `seen_refund_cents`. If it is not that any more, the answer is `refund_changed` with the right `seen_refund_cents`, and nothing is saved. It can be left out, because the reply says how much to hand back before anybody does.
- From `api` 49 on, `"keep_rest": true` leaves the money with the shop for what the customer buys next, as [money paid ahead](#money-paid-ahead). Ask the person whether the customer takes the money or leaves it. The value still comes off what the customer owes first. What is left is then `ahead_cents` in the reply and in `GET /returns`, and `refund_cents` is 0. `seen_refund_cents` is what is left, as without it. It works in both forms, but needs a customer (`credit_needs_customer`), and it does not go with `only_this_sale` (`invalid_request`). If the customer leaves only a part, keep all of it and [give the other part back](#money-paid-ahead), which needs `can_collect_debts`.
- `"only_this_sale": true` mends a sale that was typed wrong, such as for the wrong customer: take its goods back with it, then enter the right sale. The value comes off what this sale itself still owes. Of the rest, `refund_cents` is at most the money that came in for this sale and did not go back yet. If [money paid ahead](#money-paid-ahead) or other goods that came back had paid for it, that part is `ahead_cents` and stays in the shop: it pays the customer's oldest unpaid sales there, or waits for the next one. Apart from that, the customer's other sales stay as they are. `seen_refund_cents` is the whole rest. Up to `api` 53 all of it was handed back. It works in the first form only, otherwise the answer is `invalid_request`, and only on the day of the sale, also for the owner. Later it is `too_late`. A sale that was paid in two ways needs a return for each way, because a return hands back in one. If the sale belongs to an order, its goods still count as sent, so save the order again with only the right sale in `sale_ids`.
- `GET /customers/{id}/products/{product}` helps to decide whether to accept goods without a voucher, and gives what the first form needs: `sale_id`, `number`, `date`, `sale_line_id`, `product_id`, `code`, `unit`, `qty`, `returned_qty`, `unit_price_cents`, `foc` and `refundable_cents`, newest first, up to 100 lines. Packs and single pieces are found by either code, if they share their stock now or did when they were sold. Without `can_take_old_returns` it shows the days in the shop's history.
- `broken` works in both forms. See [Broken goods](#broken-goods).
- `can_take_old_returns` is needed for a sale outside the shop's history, and for the second form. While the shop's `returns_without_voucher` is `true`, `can_take_returns` is enough for the second form. The owner can turn it on and off at any time.
- Every return in the second form is [marked for the owner](#who-did-what-and-when) as `without_voucher`, with who took it, `amount_cents`, `refund_cents`, `ahead_cents` if money was left here, and the customer in `about`, empty if none was named. Nobody checks whether that customer owes something, so a return without a customer deserves a look. Nor does anybody notice if the same goods come back once more with their sale.
- The second form works without `customer_id` too. Then all of it is handed back.

### Broken goods

The customer gets the usual refund for a line with `broken`, but the goods do not go into stock. The shop that sold them loses what they cost, on that day.

| Route | Body |
|---|---|
| `GET /broken` | What still waits, newest first. With `can_check_broken` for every shop or one `shop_id`, otherwise what the caller took back |
| `POST /broken/{id}/check` **key** | `{"qty", "outcome", "note"}`. Needs `can_check_broken` |
| `GET /broken/checked` | What was decided, between `from` and `to`. `cost_cents` needs `can_see_costs`. The owner also sees `taken_by` and `checked_by` |

| `outcome` | What happens |
|---|---|
| `damaged` | Received and broken. It stays a loss |
| `good` | Nothing was wrong. It joins the stock of the shop the caller signed in to, and its cost is booked there as a stock count change |
| `missing` | Owner. It never arrived |

A line can be decided in parts. `left_qty` is what still waits. Both lists take `before_id`.

## Photos

An app makes a photo smaller before it sends it, for example to 1600 pixels on the longer side. The server takes a JPEG of up to 1.5 MB, 8.4 million pixels and 4096 pixels on one side, with `Content-Type: image/jpeg` and the picture itself as the body. Turn it upright and leave out where it was taken: the server keeps the file as it is.

| Route | Notes |
|---|---|
| `POST /photos` | Returns `id`, `width` and `height`. The photo waits until a voucher names it in `photos`. Until then only the person who sent it can see it, and after 30 days it is deleted |
| `POST /photos?for=expense&of=12` | The same, for something that is already saved |
| `GET /photos?for=expense&of=12` | Its photos in the order they were added. For a `receipt`, those of its sale follow, except a payment made with `POST /customers/{id}/receipts`. `may_remove` says whether to offer that |
| `GET /photos/{id}` | The JPEG |
| `GET /photos/{id}/small` | The same with 360 pixels on the longer side, for lists |
| `GET /photos/recent` | All that the caller may see, newest first, in parts of up to 60. Those of old records only with `for=old_record`. `for`, `shop_id`, `from` and `to` narrow it down. Returns `photos`, each with the `title` of what it belongs to, and `before` to send for the next part, or `null` after the last one |
| `GET /photos/counts?for=sale&of=7,8,9` | How many each of up to 200 has, such as `{"8": 2}`, for a mark in a list |
| `DELETE /photos/{id}?for=expense&of=12` | Takes it off. Staff can do that on the day they added it, the owner always. The owner still sees it in the list of that voucher, with `removed_at` and `removed_by`. Sent again it is back, and says who brought it |
| `PUT /products/{id}/photos/{photo}/first` | Needs `can_change_prices`. The photo that stands for the product |

These take `photos`, a list of up to 20 numbers, and save it together with everything else: `POST /sales`, `/sales/{id}/receipts`, `/purchases`, `/purchases/{id}/payments`, `/expenses`, `/arrivals`, `/owed-goods`, `/orders`, `/new-books` and `/stock-checks`. A purchase that replaces another keeps its photos. One photo can be named on several vouchers by the person who sent it, except a photo kept for a `noted_payment`. Until a photo is used, a colleague in the same shop who has its number can name it too. `unknown_photo` means that it is gone or somebody else's.

Every request needs the usual sign-in, also for the picture itself: a number alone opens nothing. A person sees a photo if they may see one of the things it belongs to.

| `for` | Who sees and adds |
|---|---|
| `product` | Everyone sees it. Adding needs `can_change_prices`. The first one becomes the product's `photo_url`, as `photos/{id}`. A `photo_url` can also be an `https://` address somewhere else |
| `sale`, `receipt`, `return`, `purchase`, `purchase_return`, `supplier_payment`, `expense`, `cash_move` | Whoever sees the voucher |
| `transfer`, `cash_move` | The receiving shop sees them too |
| `transfer`, `arrival`, `owed`, `order`, `delivery`, `stock_check` | Whoever has the right for that work, in that shop |
| `new_book` | Whoever sees the book |
| `attendance` | An event of a day's record, by the `event_id` of the scan. `can_manage_people` sees it. Whoever scanned the badge can add it, until the next day |
| `late_scan` | The same for a badge that was scanned while the server was away. Once a manager agrees, its photos belong to that day |
| `old_record` | Whoever sees the [record](#records-from-before). Nobody adds one or takes one off |
| `sign_in` | The face of whoever signed in with a badge, by the `id` of the line in the [history](#who-did-what-and-when). Only the owner sees it. Nobody adds one or takes one off, and `GET /photos/recent` has them only with `for=sign_in`. It is deleted after three months, and the line stays |
| `person` | A face. `can_record_attendance` or `can_manage_people` sees it in every shop. Adding needs `can_manage_people` |

Sending the same photo again gives the same `id`, so it needs no `Idempotency-Key`. A request may take 60 seconds. 503 `busy` means that many photos are arriving at once, or four from this person: send it again.

## Products

| Route | Body |
|---|---|
| `GET /products?q=` | An exact code or barcode comes back alone with `"exact": true`. Otherwise up to 30 similar products, the likeliest first |
| `GET /products?ids=1,2,3` | Up to 500 products by number, in that order. Numbers that do not exist are left out. Good for opening a voucher again |
| `GET /products?group=&subgroup=&brand=&q=` | Products of a group or brand by name, 30 at a time. For the next page, send the last one's `id` as `after_id`. Every filter can be left out |
| `GET /copy?after=` | For a copy on a shop's computer, to look goods up while the server cannot be reached. See [below](#a-copy-in-the-shop) |
| `GET /products/choices` | What to choose from: `brands`, `units`, and `groups` with a `name` and its `subgroups` |
| `GET /product-groups` | The groups by name, each with `id`, `version`, `code`, `name`, `remark` and its `subgroups` with `id`, `version` and `name`. `group` is what its products have as their `group`: `012 - Pens` for the code `012`, only the name without a code |
| `POST /product-groups` **key** | `name`, and if wanted `code` and `remark`. Returns `id` and `group`. Needs `can_change_prices`, as all changes on these routes |
| `PUT /product-groups/{id}` | `name`, `code`, `remark` and `version`, all given. All products of the group get the new name |
| `DELETE /product-groups/{id}?version=` | Only without products and subgroups, see `group_in_use` |
| `POST /product-subgroups` **key** | `group_id` and `name`. Returns `id` |
| `PUT /product-subgroups/{id}`, `DELETE /product-subgroups/{id}?version=` | `name` and `version`. The same as with a group |
| `GET /products?...&stock=all` | Adds `stock` to each product: what `GET /products/{id}/stock` returns |
| `GET /products/{id}` | One product |
| `GET /products/{id}/cost` | Needs `can_see_costs`. `cost` as in the [price list](#many-prices-at-once), for one `sale_unit` of this code |
| `GET /products/{id}/moves?shop_id=&before_id=` | Owner. What moved the stock in one shop, see [below](#what-moved-the-stock) |
| `GET /products/{id}/recent-purchases` | Needs `can_purchase`. The latest lines of this code, up to 30, from the purchases in this shop that the person also finds in `GET /purchases`. A purchase with a paid and a free line comes twice: `purchase_id`, `number`, `date`, `supplier`, `qty` of `unit`, `stock_qty` of `sale_unit`, `unit_price_cents`, `foc`, and `landed_unit_cost_cents` for one `sale_unit` with transport. With `all_shops=true`, only for the owner, from every shop, and each line names its `shop` |
| `POST /products` | `code`, `barcode`, `name`, `brand`, `group`, `subgroup`, `sale_unit`, `purchase_unit`, `units_per_purchase_unit`, `photo_url`, `prices`, `active` |
| `PUT /products/{id}` | The same fields and `version`, all given. `null` empties one. Only `prices` can be left out. Needs `can_change_prices` |
| `GET /products/{id}/ledger?from=&to=&shop_id=&before_id=` | Needs `can_see_ledger`. The stock ledger: opening balance, everything that came and went with its price, closing balance. See [below](#the-stock-ledger) |
| `GET /stock-ledger?ids=&from=&to=&shop_id=` | From `api` 50 on. Needs `can_see_ledger`. Opening balance, what came, what went and closing balance of up to 100 products. See [below](#many-products-at-once) |
| `PUT /products/{id}/prices` | `{"1": 50000, "4": null}`. Only the levels given change. `null` or `0` removes one. Needs `can_change_prices` |
| `GET /products/{id}/prices` | Owner. Who changed which price, and when |
| `GET /products/{id}/stock` | Quantity in the caller's shop, and with `can_see_other_shops_stock` in every shop. `unit_cost_cents` needs `can_see_costs`. `on_the_way_qty` is on its way to that shop |
| `GET /products/{id}/recent-sales?customer_id=` | The latest sales of this product that the caller can see, up to 30 lines. `created_at` and `total_cents`, the whole voucher after discounts as in `GET /sales/{id}`, tell sales without a customer apart. Older servers leave both out. `customer_id` is optional. With `all_shops=true`, only for the owner, from every shop, and each line names its `shop` |
| `POST /stock-adjustments` **key** | Owner. `shop_id`, `product_id`, `reason`, `qty_change`, `unit_cost_cents`, `seen_qty`, `note`. For many products at once, see [below](#correcting-many-products-at-once) |
| `GET /stock-adjustments` | Owner. What was corrected by hand, with `code`, `name`, `unit`, `entered_by`, `created_at` and `note`. Without `shop_id` in every shop. See [Lists](#lists) |

A product with a `group` or `subgroup` that is not in the list yet adds it, whoever saves the product. A subgroup is added only together with a group. So a form that was open while a colleague renamed or deleted the group brings the old name back. Look at the list before saving. Capital letters, spaces and Burmese digits make no other group: the product gets the name that is in the list.

A product has the fields above plus `id`, `prices` such as `{"1": 50000}`, and `stock_here` for the caller's shop.

`photo_url` is an `https://` address, or `photos/{id}` for one of the product's own [photos](#photos).

Search looks in the name, code and brand. Spaces, letter case, and Burmese or Latin digits make no difference. Only people with `can_change_prices` find products that are off sale by name.

`GET /products?q=` also finds goods from a part of a name, a misspelling, the first letters of English words, or the letters that a code begins with. A word that few products have counts most. The first 12 words and 200 letters count. A number at the beginning is the grade of a school book, and books of another grade come far behind. With a group, a brand or `after_id`, every word must be in the name, code or brand as it was typed.

| Route | Body |
|---|---|
| `GET /products/lately` | `code` and `name` of up to 200 products that sold most often in the caller's shop in the last 30 days, a week ago counting half. For whoever reads a handwritten order. Needs `can_handle_orders` |
| `POST /products/likely` | For the lines of an order. `texts`, at most 100, and `most`, how many products to give for each, at most 10. Gives a list for each text, the likeliest product first, with `points`: an exact code or barcode has 3000, a whole name about 900 and never 1000 without the code. One such request is answered at a time. Two products with nearly the same points need a person to choose |
| `GET /short-names` | What staff call a maker or a title for short: `id`, `version`, `short`, `means` and `active` of each |
| `POST /short-names`, `PUT /short-names/{id}` | Owner. `short`, one word, and `means`, up to six words, what the search looks for as well when it is typed. `active` false takes it out of the search. `PUT` also needs `version` |

Do not sell a result with `"active": false`: it is off sale. Do not pick a result with `"exact": false` without asking.

`reason` is `opening` for stock held before this system, or `count` for a counting difference. Only `count` changes profit. Added stock needs `unit_cost_cents`. The one in `GET /products/{id}/stock` is a good suggestion: what the newest goods cost in any shop, rounded down, or `null` when none came in yet. The reply is `{"on_hand"}`.

### Correcting many products at once

`POST /stock-adjustments` also takes up to 500 lines for one shop. All of them are saved, or none.

```json
{ "shop_id": 1, "reason": "count", "note": "Shelf 4",
  "lines": [{ "product_id": 7, "qty_change": -2, "seen_qty": 30 },
            { "product_id": 9, "qty_change": 5, "seen_qty": 0, "unit_cost_cents": 40000 }] }
```

- The reply has `lines` with the `product_id` and `on_hand` of each. In `GET /stock-adjustments` each is a row of its own.
- If the stock of some changed since, the answer is `stock_changed` and `lines` names them all, with the `seen_qty` of now. Only those have to be looked at again.
- Without `unit_cost_cents`, goods that are added cost as much as the newest known ones. If those turn out to be a wrong purchase, their cost is worked out again. If nobody knows a cost yet, the answer is `cost_unknown`.
- Leave out products whose number is right. Two lines for the same stock, such as a dozen and its piece, are refused with `product_repeated`.
- Every refusal of a line names its `product_id`.

### What moved the stock

`GET /products/{id}/moves` gives the owner `moves`, 50 at a time, the newest first, and `more`. For the next page, send the last one's `id` as `before_id`. Without `shop_id` it is the shop the owner signed in to.

- Each has `date`, `username`, `qty`, which is below zero for goods that left, and `balance`, what the shop held after it. `number` is the voucher's and `ref_id` its id.
- `kind` is `sale`, `return`, `purchase`, `void` for a purchase that was undone, `purchase_return` for goods that went back to the supplier, or came back in because that was undone, `transfer`, with `other_shop`, `opening`, or `count`. The last two have no voucher, unless a decision about a transfer made the `count`.
- A packing code answers for the piece code that holds its stock. `product_id` and `unit` say what is counted.
- A corrected purchase or transfer has several lines, so that the balances add up. Lines that only changed a value are left out.

### The stock ledger

`GET /products/{id}/ledger` tells what happened to the stock of one product from the day `from` to the day `to`, both included. Without them it is this month so far. Without `shop_id` the owner gets all shops together, wherever they signed in. Others need `can_see_ledger` and get only the shop they signed in to, with what everybody did there on any day. Without `can_see_costs`, what the shop paid is `null`: `cost_cents`, the prices of purchases, returns to suppliers and corrections, and the `party` and `note` of purchases and returns to suppliers. Who sent, counted or settled a transfer, or decided about broken goods, and why, only the owner sees here: for others `username` and `note` of these lines are `null`.

- `opening_qty` is what was there before the first day, and `closing_qty` what was left after the last.
- `totals` has `in_qty` and `out_qty` for every kind of movement in those days, such as `"sale": {"in_qty": 0, "out_qty": 120}`. Kinds that did not happen are left out. The opening balance and all of them make the closing balance. `sold_cents` is what the sales came to after discounts, before anything was brought back.
- `moves` has 200 lines at a time, the newest first, and `more`. For the next page, send the last one's `id` as `before_id`. They are in the order of day and time, so a sale made while the server was away stands where the goods were sold, not where it arrived.
- Each line has what is described under [What moved the stock](#what-moved-the-stock), and `created_at`, `shop_id`, `shop`, and `party`, the customer or supplier. `cost_cents` is what the goods cost that moved, below zero when they left.
- `goods` is what the voucher or the correction says: `code`, `qty` and `unit` as they were typed, `unit_price_cents`, `amount_cents` after discounts, and `foc`. A purchase can have several. A price that nobody typed is `null`. Transfers have none.
- `note` is the remark, the reason for undoing something, or why the stock was corrected.
- A `count` can come from a decision and not from a correction by hand. `cause` then is `not_broken` for goods that came back as broken and were fine, or `found`, `lost_by_sender` or `lost_by_receiver` for a transfer, whose `number` and `ref_id` it has.
- Of all shops together, goods on their way between two shops are in neither. Broken goods that a customer brought back never went into stock, so they are not here either.

#### Many products at once

From `api` 50 on, `GET /stock-ledger?ids=1,2` gives the quantities of up to 100 products for a list of goods. `from`, `to` and `shop_id`, and who sees which shop, are as above.

- `products` are in the order of `ids`. Ids that do not exist are left out, and one that comes twice is there once. More than 100, or anything but numbers, is `invalid_ids`.
- Each has the `id` that was asked for, and `product_id` and `unit`, what its stock is counted in. A packing code has the numbers of its piece code.
- `opening_qty`, `closing_qty` and `totals` are those of the ledger.
- `in_qty` is what came and `out_qty` what went. The opening balance and what came, without what went, make the closing balance. A purchase or a return to the supplier that was undone in the same days is in neither, although `totals` shows it both ways. An older one that was undone in these days left, or came back, in them. Of all shops together, a transfer is in both, and so is what a corrected transfer took back.

### Many prices at once

The list for people who set prices, and changes of many of them. All of it needs `can_change_prices`. The last six rows also need `can_change_many_prices`, and those about suppliers `can_purchase`.

| Route | Body |
|---|---|
| `GET /price-list?group=&subgroup=&brand=&q=` | `products` by name, 1,000 at a time, and `more`. For the next page, send the last one's `id` as `after_id` |
| `POST /price-list/typed` | `prices`, up to 500, each with `product_id`, `level`, `seen_cents` and `price_cents`. `null` takes a price away. Each `seen_cents` is what the list showed before any of them. Answers with the `products` as the list shows them |
| `POST /price-list/preview` | A change as below. Shows what it would do and saves nothing |
| `POST /price-list/changes` **key** | The same change with `seen` from the preview |
| `GET /price-list/suppliers` | See [Prices by supplier](#prices-by-supplier) |
| `POST /price-list/sellers` | `supplier_id`, `products` and `sells`. See the same place |
| `GET /price-list/copies` | The kept copies, the newest first: `id`, `name`, `username`, `created_at` and `change`. The newest 200 that changes made, and all that people made |
| `POST /price-list/copies` **key** | `name`. Keeps all prices as they are now |

A product in the list has `prices`, and with `can_see_costs` also `cost`: `purchase_cents`, `transport_cents`, `total_cents` for one `sale_unit`, and the `date`. They are of the newest purchase in any shop, under its own code or one linked to it now, with its discounts and free goods. For goods that never were in a purchase only the total is known. `cost` is `null` when nothing is. A packing code has `base` and `own_prices`.

```json
{ "brands": ["Brand A", "Brand B"], "levels": [1, 2], "percent_hundredths": 550, "round_to_cents": 1000, "seen": "5f1c…" }
```

- Which products: `products` with their numbers, or `"all": true`, or any of `brands`, `groups` and `subgroups`. A product has to be in one of the brands and in one of the groups, as far as both are given. Those that are off sale change too.
- `levels` are the price numbers.
- How: one of `percent_hundredths` (550 is 5.5%, below 0 is cheaper), `add_cents` (below 0 too), `set_cents`, or `copy_id` to go back to a copy.
- `round_to_cents` rounds to the nearest multiple, in whole kyat. Without it, prices are rounded to 1 kyat. If rounding would turn a rise into a fall, or leave nothing of a price, the price stays as it is.
- A percentage or an amount skips products without a price at that number. A packing code that follows its piece rises with it and gets no price of its own, if both are chosen.
- Going back makes every chosen price what it was. A price that a product did not have then is taken away. A packing code that followed its piece does so again, or gets the price it had if it is no longer linked that way. Products that are newer than the copy keep their prices.

The preview has `seen`, the first 500 products as `lines` with their `prices` (`level`, `old_cents`, `new_cents`, and `follows` for packing codes that only follow), and these counts, which are of all products:

| Field | Meaning |
|---|---|
| `changed_products`, `changed_prices` | What will be different, with the packing codes that follow |
| `same_prices` | Chosen, but the rounding leaves them as they are |
| `not_in_copy` | Prices that stay because the product is newer than the copy |
| `packs_left` | Packing codes with a price of their own that were not chosen, although their piece changes |

`POST /price-list/changes` answers with the counts and `copy_id`: it first keeps a copy of all prices as they were.

### Prices by supplier

A supplier raises their prices by 5%, so everything that comes from them should cost more. `GET /price-list`, the preview and the change take two more fields for that:

- `supplier_id`: only what this supplier sells.
- `sold_by`: `one` for goods that only one supplier sells, `several` for those that more than one sells, `nobody` for those of which no supplier is known.

Together, `{"supplier_id": 4, "sold_by": "one"}` are the goods that only come from this supplier. In a change they can stand alone. Beside `products`, `all`, `brands`, `groups` or `subgroups` they leave out some of those. With either of them, each product in the list also has `suppliers`, each with `id` and `name`. If somebody buys the same goods from another supplier between the preview and the change, and that alters which products are chosen, the answer is `prices_changed`.

`GET /price-list/suppliers` answers with all `suppliers`, each with `id`, `name` and the number of products that are `one` and `several`, and with `nobody`, the number of products without a supplier. Products that are off sale count too.

All of this needs `can_purchase` beside the two rights for prices, because it shows who sells what.

Who sells a product:

- The purchases of all shops tell it, except undone ones. Codes that are linked always have the same suppliers.
- For goods that were never bought here, `POST /price-list/sellers` with `"sells": true` says it, or [a file](#csv-files).
- `"sells": false` takes the products away from the supplier, for example when they no longer have them. It counts until the next purchase from them. The correction of an older purchase that had these goods already is not a new one. Whoever says it last is right, so it asks for nothing that the person saw.
- What is said counts for all linked codes, also after they are taken apart. A "yes" stays when the purchase that said the same is undone.
- The answer has `changed`, the number of products for which this was not said yet.

### A copy in the shop

`GET /copy` gives every product with its prices, and the stock, in pages of at most a few hundred kilobytes. Send `after` from the last reply to get only what changed since. While `more` is true, ask again at once. After that, every 15 seconds is plenty: the server looks for changes at most every 5 seconds.

- `anew` true means: throw the old copy away, this is the start of a new one. That happens when the person may see other shops than before, after another server took over or this one crashed, after a restart that could not keep what the server held, and after the first restart after a week.
- `products` have the fields of `GET /products` without the stock and without empty fields, and `search_text`, which holds the name, code and brand in the spelling that searches use.
- `short_names` has pairs of a word and what it stands for. It comes with a new copy and whenever one has changed, and then holds all of them.
- `stock` has rows of product, shop, quantity and quantity on its way, in the units the stock is held in. A product or shop that is missing has none.
- `as_of` is when it was read, in seconds since 1970. Show the age beside every figure from a copy.
- Costs are never in it. Without `can_see_other_shops_stock` it holds the caller's shop only. An owner who signed in without a shop gets every shop.

### Linked codes

`PUT /products/{id}/link` with `{"base_product_id": 7, "units": 12}` makes a code a packing code: one dozen is 12 of product 7. The body `null` takes the link away. Needs `can_change_prices`.

- Stock is held in pieces only. Sales, returns, purchases, transfers and stock adjustments accept either code. `stock_here` and `qty` of a packing code are the full packs its pieces make.
- A packing code can have its own prices, such as a dozen that is cheaper than twelve pieces. At a price number it has none for, it costs as much as its pieces and changes with them. `prices` holds both kinds, and `own_prices` lists the numbers of its own ones. Setting a price to `null` makes it follow the piece again. Changing whether a pack follows its piece changes its version and reaches the next copy even when the amount stays the same. A price list preview counts that change. The price history shows only changes in the amount. Setting one to what it already is changes nothing, so a form can send all five back.
- Stock the code still held becomes pieces at the same cost. Its earlier purchases can no longer be voided.
- Those goods stay that many pieces of that product, also if the size of the pack or its piece changes later. Returns with a voucher, corrections, broken goods, returns to a supplier and `cost` follow that. A code that stands alone again keeps what comes back to it, with a voucher or without, broken or not. Of links that were changed before database version 45 only the newest is known.
- Products show `base` with `id`, `code`, `name`, `sale_unit`, `units` and `stock_here`, or `null`, and `packs` with the codes linked to them.
- `GET /products/{id}/stock` of a packing code adds `loose_qty` and `base_qty`.
- Transfers are kept in pieces. A dozen and five pieces become one line of 17.
- Count stock on the piece code. A packing code hides loose pieces.

## Customers and suppliers

| Route | Body |
|---|---|
| `GET /parties/customers?q=` | Searches names, or phones when `q` has no letters. With `can_see_profit` each has `due_cents`, and `owing=true` lists up to 100 who owe something, the most first. `limit`, up to 5,000, asks for another number, with and without `owing` |
| `POST /parties/customers` | `name`, `phone`, `address`, `allow_duplicate`, and any of the fields below |
| `PUT /parties/customers/{id}` | `name`, `phone`, `address` and `version`, all given. Any of the fields below: one that is left out stays as it is, and `null` empties it |

| Field | Of | Notes |
|---|---|---|
| `price_level` | Customers | The price number they usually pay. Changing it needs `can_change_prices` |
| `viber` | Customers | The number they use Viber with, if it is not their `phone`. Written like a phone, otherwise `phone_required` |
| `gate`, `gate_address` | Customers | The bus or cargo station that takes their goods |
| `gate_opens`, `gate_closes` | Customers | Such as `08:00` and `17:30`. One can be known without the other, and it can close after midnight. Otherwise `invalid_time` |
| `credit_limit_cents` | Both | How much a customer may owe, or how much a supplier lets the shops owe. Only for a warning: no sale or purchase is refused over it. 0 means nothing at all, `null` no limit. Changing it needs `can_change_prices` for a customer and `can_pay_suppliers` for a supplier |
| `credit_days` | Suppliers | Days until they want their money. Changing it needs `can_pay_suppliers` |
| `bank_account` | Suppliers | Where to pay them, as they wrote it. Until `api` 24, changing it needed `can_pay_suppliers` |

All of them are in the answers of `GET`. A right is only needed for a value that changes, so a form can send everything back. A field of the other kind is refused unless it is `null`.

To warn before a sale, add its `due_cents` to the one in `GET /customers/{id}/due` and compare with `credit_limit_cents`. What the customer has [ahead](#money-paid-ahead) comes off it.

`due_cents` is what is still owed to the caller's shop, or to every shop for an owner signed in without one. A shop with `takes_all_payments` also sees only its own here, and finds one customer's debts in all shops with `GET /customers/{id}/unpaid`. For suppliers it needs `can_pay_suppliers`.

Use `/parties/suppliers` for suppliers. Searching suppliers needs `can_purchase` or `can_pay_suppliers`, adding or changing them `can_purchase`, and adding or changing customers needs `can_add_customers`. Searches return up to 30, or up to `limit`: first the very name that was typed, then names that begin with it, then the others by name. A phone number already on file returns `possible_duplicate` with the matches. Send `"allow_duplicate": true` only after staff have looked at them. A `PUT` that keeps the name and the phone never gets it.

## Purchases and transport costs

| Route | Body |
|---|---|
| `POST /purchases/preview` | Shows costs beside current prices. Saves nothing |
| `POST /purchases` **key** | `supplier_id`, `lines`, `discount_cents`, `freight_cents`, `paid_cents`, `method_id`, `freight_method_id`, `remark`, `parked_id`, `arrival_id`, `replaces_id` with `reason` |
| `GET /purchases`, `GET /purchases/{id}` | One purchase has its `lines`, `payments` with `date`, `method` and `amount_cents`, and `returns`. Both have `freight_method` |
| `POST /purchases/{id}/void` **key** | `{"reason"}`. See [Undoing](#undoing-a-voucher) |
| `POST /purchases/{id}/payments` **key** | `amount_cents`, `method_id` and `seen_due_cents`, for money paid later. Needs `can_pay_suppliers` |
| `GET /suppliers/{id}/unpaid` | The purchases this shop still owes for, the oldest day first. Needs `can_pay_suppliers` |
| `GET /supplier-payments` | List |
| `POST /supplier-payments/{id}/void` **key** | `{"reason"}`. From History the owner sends `activity_id` too. A different payment, purchase or amount gives `changed_since` |

```json
{
  "supplier_id": 3,
  "freight_cents": 300000,
  "lines": [
    { "product_id": 7, "qty": 10, "unit_price_cents": 100000, "new_prices": { "1": 160000 } },
    { "product_id": 8, "qty": 20, "unit_price_cents": 50000 }
  ]
}
```

- `qty` and `unit_price_cents` are per purchase unit, such as a box. Stock rises by `qty` times `units_per_purchase_unit`.
- `paid_cents` is what the supplier got now. Left out, the goods are fully paid. The rest shows as `due_cents`, less `credited_cents`, which the supplier still owed for [returned goods](#goods-that-go-back-to-the-supplier). Transport is never owed to the supplier. It is taken to be paid on the day of the purchase.
- `method_id` is how the supplier was paid, and `freight_method_id` how the transport was. See [Payment methods](#payment-methods).
- Transport is shared by stock quantity. To share it by hand, put `freight_cents` on every line. The lines must add up to the voucher's `freight_cents`.
- `new_prices` changes only the levels it names. Leave it out to keep every price.
- `discount_cents` and `foc` work as on sales, and need no right. They lower the cost. Paid and free goods of one product come in together at one cost.
- For a packing code, `base_unit_cost_cents` is the cost of one piece, `base_prices` its prices now, and `base_new_prices` changes them.
- Changing prices this way needs `can_change_prices`. Recording a purchase does not.
- `goods_cents` is after both discounts.
- Each line of the reply and the preview has `stock_qty`, `amount_cents`, `freight_cents`, `unit_freight_cents` and `landed_unit_cost_cents`. The two unit costs are rounded down for display.

### Goods that go back to the supplier

| Route | Body |
|---|---|
| `POST /purchase-returns` **key** | Needs `can_purchase`. `supplier_id`, `purchase_id`, `lines`, `received_cents`, `method_id`, `remark` |
| `GET /purchase-returns`, `GET /purchase-returns/{id}` | One return has its `lines`, `refunds`, which is money that came, and `credits`, the purchases it was taken off. Its lines have `cost_cents` with `can_see_costs` |
| `POST /purchase-returns/{id}/receive` **key** | `amount_cents`, `method_id` and `seen_open_cents`, for money that comes later. Needs `can_pay_suppliers` |
| `GET /suppliers/{id}/open-returns` | The returns this supplier still owes the shop for. Needs `can_pay_suppliers` |
| `POST /purchase-returns/{id}/void` **key** | `{"reason"}` |
| `POST /supplier-refunds/{id}/void` **key** | `{"reason"}`, for one amount of money that was typed wrong. Its `id` is in `refunds` |

```json
{
  "purchase_id": 12,
  "received_cents": 200000,
  "lines": [{ "purchase_line_id": 31, "qty": 2 }, { "purchase_line_id": 32, "qty": 5, "unit": "sale", "unit_price_cents": 45000 }]
}
```

- With a `purchase_id`, every line names a `purchase_line_id` of it. It has to be a purchase of the caller's shop that they find in `GET /purchases`. In `GET /purchases/{id}` each line has `returned_stock_qty`, to compare with `stock_qty`, and `returnable_cents`, the most the supplier can still give for it.
- Without one, `supplier_id` is needed, and every line has a `product_id` and a `unit_price_cents`.
- `qty` and the price are per purchase unit. With `"unit": "sale"` they are per sale unit, such as single pieces from a box.
- Left out, the price is what was paid after discounts, so free goods go back for nothing. Part of a line gives whole kyat if the whole line does, and its last pieces give the rest of what was paid for them. So a part gives what all pieces that went back so far are worth together, less what was already given for them, but never less than nothing or more than `returnable_cents`. A return that was voided is as if it never happened. Pieces that went back at an agreed price count as given for what they would have given without it, so the others do not make up for it. Transport does not come back.
- With a `purchase_id`, the goods leave stock at what they cost when they came in that purchase, with their share of the transport. They are found by that cost: goods in the shop count as the same if one costs at least the whole cents that one cost then, and at most one cent more, because what is left of goods that do not divide evenly costs a little more. The oldest of these leave first. If there are not enough, because they were sold meanwhile, the oldest other goods leave for the rest. Without a `purchase_id` it is the oldest goods, as with a sale, and so it was for every return before `api` 52. Those keep their cost in the books.
- What the supplier gives, minus what those goods cost, is `supplier_returns_cents` in the profit report of that day. If the shop holds too little, the answer is always `not_enough_stock`, so enter the purchase first.
- `total_cents` is what the supplier gives. `received_cents` is the part that comes as money at once, and 0 if left out.
- The rest is taken off what the shop owes this supplier: first that purchase, then the oldest ones. That is `credited_cents`. What is still left is `open_cents`. It is taken off the next purchase from this supplier that is not fully paid, by itself, or comes as money later. Both amounts, `credits` and `unpaid=true` need `can_pay_suppliers`, because they tell what the shop owes.

### Correcting a purchase

Post the right one with `replaces_id` and a `reason`. The server saves it and voids the old one together. With `can_correct_purchases`, staff can replace their own purchase until midnight. After that the answer is `too_late`. With `can_fix_recent_vouchers` they can replace anyone's from today and the three days before. The owner can replace any.

The new purchase takes over the payments, on the days they were made. Left out, `paid_cents` is the same amount, or all of the goods if the old one was fully paid. A larger amount adds a payment today. A smaller one comes off the newest payments, and needs `can_pay_suppliers` if someone else made them. A `method_id` corrects how all of these payments were made. Without one they stay as they are, and a payment added today is made like the newest of them. Transport also stays on the day it was first paid, with the same `freight_method_id` unless another one is given. That is also so for transport that was forgotten the first time.

### Undoing a voucher

Purchases, returns to suppliers, money from suppliers, expenses, receipts, payments to suppliers and cash moves can be voided, but not a purchase that is an [old debt](#debts-from-before). The owner can void any. Someone with `can_fix_recent_vouchers` can void those of their shop from today and the three days before. A purchase counts as old as the oldest payment for it or its transport, and a return to a supplier as old as the oldest money that came for it. A sale is undone with a return.

A return to a supplier that is voided takes its money and credit with it, and the goods come back into stock at what they cost when they left.

If only a payment from the supplier is voided, the return still stands. What is open again comes off the purchase that the return belongs to first, then off the oldest other unpaid purchases from that supplier in that shop. The supplier still owes the rest.

`GET /voids` shows the owner everything that was undone, newest first: `kind`, `number`, `date`, `amount_cents`, `entered_by`, `voided_by`, `reason` and `voided_at`. It takes `shop_id` and `before_id`.

### Undoing a wrong purchase

This also voids its payments. What returned goods took off it is taken off other purchases of that supplier instead, or owed by the supplier again. A purchase whose own goods went back gives `purchase_has_returns`.

Voiding a purchase works even after some of its goods were sold, returned or sent to another shop. The server works out what every shop's stock and sales would have cost without it. Goods that only the wrong purchase explains then count as sold before they were entered, as in [Selling below zero](#selling-below-zero). The difference is booked today as `cost_corrections_cents`, in the shop that gained or lost it.

If the shop holds fewer goods than the purchase brought in, its stock goes below zero. Where `sell_without_stock` is `false`, the answer is `goods_already_used` instead. If the goods really arrived, correct the purchase as above.

Prices set with `new_prices` stay as they are. Change them back by hand.

## Moving stock between shops

| Route | Body |
|---|---|
| `POST /transfers` **key** | `to_shop_id`, `lines` with `product_id`, `qty` and optional `requested_qty`. The sending shop posts it |
| `GET /transfers` | Sent and received |
| `GET /transfers?open=true` | Only those that still need someone, however old |
| `GET /transfers/{id}` | One transfer with its lines and `events` |
| `POST /transfers/{id}/count` **key** | `lines` with `product_id` and `qty`, and an optional `note`. The receiving shop posts it |
| `POST /transfers/{id}/correct` **key** | `lines` with `product_id` and `qty`, and an optional `note`. The sending shop posts how many it really sent |
| `POST /transfers/{id}/settle` **key** | Owner. `reason`, and `lines` with `product_id`, `qty` and `outcome` |

1. **Send.** Goods leave the sender's stock and are on the way. They join the receiver's stock when counted. Where `sell_without_stock` is `true`, the receiver can sell them before that, and its stock is below zero until the count. `requested_qty` records what was asked for. With it, `qty` can be `0` when there was none to send.
2. **Count.** The receiving shop sees what was sent and writes down what arrived. Every product sent needs a count, and `0` must be typed. A forgotten one gives `count_missing` with `product_ids`. Products that are not on the voucher can be added.
3. **Compare.** What arrived goes into the receiver's stock, up to the quantity sent, at the sender's cost. The rest shows as `missing_qty` or `extra_qty`.
4. **Explain.** If goods turn up later or are sent afterwards, the receiving shop counts again with the new total for that product. If the voucher was wrong, the sending shop corrects it. Otherwise the owner settles the difference.

A correction gives the new `qty` of a product, not the change. Lines left out stay as they are, and products that were forgotten can be added. More goods leave the sender's stock today, and fewer go back into it. If the receiver had already counted the extra goods, they go into its stock at once. `qty` cannot go below what was received or settled: that gives `already_received` with `lowest_qty`. A transfer that is `done` can be corrected on the day it was sent, and with `can_fix_recent_vouchers` for 3 days after that.

A count cannot go below what is already in stock. That gives `already_received`, and a stock count corrects it instead. Every count and decision stays in `events`. Only the owner sees who made them, and the reasons.

`status` is `on_the_way`, `different` or `done`. `recounted` is true when a product was counted more than once. The owner can look there for counts that were changed to fit.

The owner can also settle missing goods before anyone has counted. Lists show a transfer on the day it was sent and the day it was last counted, corrected or settled.

| `outcome` | For | What happens |
|---|---|---|
| `back_to_sender` | Missing | Returns to the sender's stock |
| `lost_by_sender`, `lost_by_receiver` | Missing | That shop bears the loss, as a stock count change |
| `also_sent` | Extra | Leaves the sender's stock and joins the receiver's. `sent_qty` grows |
| `found` | Extra | For goods settled as lost that turned up. They join the receiver's stock as a stock count change |
| `miscounted` | Extra | No stock changes |

## Who did what and when

Every request that changes something for the shops leaves one line, saved together with the change. A request that is sent again, or that asks for what is so already, leaves none. An assistant that renews its access leaves none either, nor does what is done on the server's command line, except a new password. Only the owner reads them.

| Route | Notes |
|---|---|
| `GET /activity?user_id=&shop_id=&from=&to=&kind=&unusual=&before_id=` | The newest 100 lines. Without dates, those of today. A question covers at most 366 days. For the next page, send the last one's `id` as `before_id` |
| `GET /activity/accounts?from=&to=&shop_id=` | Every account, owners first, with `id`, `username`, `owner`, `active`, how many `lines` it left in those days, how many of them are `unusual`, `first_at` and `last_at` |

A line has

- `id`, `at` in seconds since 1970, `user_id`, `username`, `owner`, `shop_id` and `shop`. It is the shop of the voucher, order, stock or person it is about, wherever the owner signed in. For what belongs to no shop, such as a price, it is where they signed in, and empty if they chose none.
- `kind`, such as `sale`, `purchase`, `stock_correction`, `transfer`, `price_change` or `sign_in`. [activity.rs](../src/activity.rs) has all of them. `kind=sale,return` asks for more than one.
- `ref_id`, the `id` of what was made or changed, where there is one. `label` is its number or name, and `about` who or what else it concerns, such as the customer, supplier or other shop. Both are as they were then.
- `amount_cents`, if money is involved. For a correction of a sale the amounts are in `detail`, because there can be two.
- `detail`, with more about it, such as `reason`, `note`, `lines`, or `prices` with the old and new ones (the same twice if a packing code only lost its own price and now follows the piece). An edit has `changes`: each field with what it was and what it is, or `null` if it is only a reference to something else. A new `supplier` has its `bank_account`, if one was written down. For a `void`, `of` says what was undone and `entered_by` whose it was. A sale that was made without the server has `sold_at`, because `at` is when it arrived. A `sign_in` says `how`: `password` or `badge`. With a badge, `about` is whose card it was and `photo` the number of the picture taken then, which is deleted after three months, see [Photos](#photos). Sign-ins from before this was written down have neither.
- `unusual`, why the owner should look at it, or `null`. `unusual=true` asks for all of these, and a word from this table for one sort.

| `unusual` | |
|---|---|
| `undone` | A voucher was voided, a purchase replaced by a corrected one, or a correction of a sale approved |
| `big_discount` | The customer pays at least 10% less than the goods cost at the price number of the sale. Discounts on a line or the voucher, free goods and a lower typed price all count |
| `stock_reduced` | Stock was made smaller by hand, or goods lost in a transfer were written off |
| `price_changed` | The price list changed |
| `below_zero` | A sale took the stock of something below zero. Later sales of it do not count until there is stock again |
| `without_voucher` | Goods came back without the sale they are from |
| `late_expense` | An expense was posted to an earlier day |

From API 47, the owner can read one party with `GET /parties/customers/{id}` or `GET /parties/suppliers/{id}`. These return the editable fields and version without computing debts.

On a conditional request, `live=true` returns `{"today":"YYYY-MM-DD"}` if the end date has rolled over. Optionally pass `watch=kind,id,paid,credited,returned,voided` using cents and a final 0 or 1. Use `sale`, `purchase` or `purchase_return`, with received in place of paid for supplier returns and zero for absent amounts. An unchanged list with a changed voucher returns `{"refresh":true}`. If both changed, this object also contains the new array under `rows`.

For an owner voiding a purchase or purchase return from history, include `seen_settlement` with the ordered `ids` of the active payments or refunds, `paid_cents` (received on returns), `credited_cents` and `freight_cents` (zero on returns). A different settlement at save time returns 409 `changed_since`. Read it again before confirming.

From API 47, deleting an empty product group or subgroup records the original creation fields in `detail.before`. To restore it, submit those fields through the usual group or subgroup creation route with a new request key. The new record has its own ID. If its group was deleted too, restore the group first and send the new group's ID as `group_id`. An old deletion with no snapshot cannot be restored this way.

From API 47, `compact=true` replaces details over 1,024 bytes with `{"deferred":true}` and fills missing payment references from the unique voucher number in the same shop. Fetch that one line with `id=` and the same dates without `compact` for full details. For a repeat read, send `known=` with the comma-separated IDs of that page in order (empty for an empty page, at most 100 positive IDs). The answer is JSON `null` if the IDs match, otherwise the normal array. This checks membership and order only. Omit it to refresh names.

A live list asks for the newest page again every few seconds and shows the lines whose `id` it does not have. Asking only for what is newer would miss a line: one that takes longer to save can appear below a newer one.

## Entries made without a connection

On `POST /expenses`, `POST /arrivals` and `POST /owed-goods`, include
`"late": {"shop_id": 2, "at": 1780000000, "clock_sure": true}` when sending
an entry after reconnecting. Only a phone that stays signed in may send `late`. Everyone
else gets `forbidden`, the owner too. Use the same key and body on every retry, even after
the time limit. Adding or removing the clock details on retry returns the original reply.
Changing the business details still gives `idempotency_key_reused`. Sign in to the same shop with the usual rights. The phone sets
`clock_sure` only if it checked its clock against the server and the clock has
not moved since. `at` is Unix seconds, at most seven days old or 300 seconds ahead
(`invalid_time` for a sure clock). Outside that range with an unsure clock,
goods use the day received, and an expense waits with `needs_date` true.
History shows `late` with the original `at`, `clock_sure` and
`received_at` in seconds. The date is the local day of `at`, using receipt time
for a clock slightly ahead. Arrivals and owed goods always go on that day.

A late expense waits if its clock is uncertain, its method is now switched off
(`method_active` is false), or its day has **any** cash count. Unknown methods are
always refused. An ordinary online expense still requires an active method.
An expense that waits returns
`{"waiting": true, "late_entry_id": 1}` instead of a voucher. It affects no
money yet. A repeat returns that same reply even after the owner answers.
Other expenses go straight into the day they were made.

| Request | Meaning |
|---|---|
| `GET /late-entries?shop_id=&answered=&before_id=` | Owner. Waiting expenses, or past decisions with `answered=true`. Newest 100 by entry id. Send the last id as `before_id` for more. |
| `POST /late-entries/{id}/answer` **key** | Owner. Send the listed `version`, `allow` and, for a refusal, a nonblank `reason`. For approval send `count_id`, even when null. |

Review the amount, shop, method, date, author and clock before answering.
If `needs_date` is true, approval requires an explicit date. A payment method
valid when submitted stays valid for approval even if it was switched off later.
For approval use the listed latest `count_id` or null when no count exists.
If the clock was wrong, the owner can supply `date` within the original seven-day
window through receipt day. Use that day's latest count id from `GET /cash-day`.
A newer count gives `day_changed`. Another answer gives `changed_since`.
Approval creates one expense attributed to its author. The decision records
the owner separately. A closed drawer whose expected cash changes shows
`changed`. The reply has `late_entry_id`, `accepted` and `expense_id` (null on
refusal). Answered entries keep the reason or the expense id and `posted_date`.
Photos waiting with the entry are visible to the owner as `late_entry` and move
to the expense on approval.

## Expenses and reports

| Route | Notes |
|---|---|
| `POST /expenses` **key** | `category`, `note`, `amount_cents`, `method_id` |
| `GET /expenses` | |
| `GET /expenses/categories` | Needs `can_enter_expenses`. The names used before, the most used first |
| `POST /expenses/{id}/void` **key** | `{"reason"}` |
| `GET /reports/today` | Needs `can_see_totals`. Sales, returns, money received and money due for one shop. `paid_to_suppliers_cents` and `received_from_suppliers_cents` are left out without `can_see_costs` or `can_pay_suppliers`, and so is `freight_paid_cents` |
| `GET /reports/profit?from=&to=&shop_id=&with_old=` | Needs `can_see_profit`. Profit per shop. Staff only get their own |
| `GET /reports/sales-profit?from=&to=&shop_id=&customer_id=&before_id=&limit=&with_old=` | What each sale voucher earned. Needs `can_see_profit`, `can_see_all_vouchers` and `can_see_costs`. Staff only get their own shop, within its `history_days`. See [Old and new sales together](#old-and-new-sales-together) |
| `GET /reports/supplier-debts` | Needs `can_pay_suppliers`. What each shop owes each supplier, as `due_cents`, and what the supplier owes for returned goods, as `open_cents`. Staff only get their own shop |
| `GET /reports/debts` | Needs `can_see_profit`. Who owes what, to which shop. Staff only get their own |
| `GET /reports/running-out?shop_id=&within=` | From `api` 53 on. What will soon be gone in each shop. Needs `can_see_totals` and `can_see_all_vouchers`. Staff only get their own shop. See [What runs out](#what-runs-out) |

### What runs out

`GET /reports/running-out` lists the products of each shop that last at most `within` days (0 to 90, 7 if left out, anything else is 422 `invalid_days`) if it goes on selling as in the 28 days before today, `from` to `to`. What is gone already comes first, with `days_left` 0.

- The stock is that of the moment of the answer. `last_sale_date` is the day on which the shop last sold in this system, or `null`. The stock of a shop that does not sell here is only as new as what was loaded, so do not show it as today's.
- `days` is on how many of the 28 days the shop sold anything. `days_left` counts such days. With fewer than 7 of them `products` is empty, because nobody can say yet.
- A product is only listed if it sold on at least 3 of these days, so that one large order does not count as what usually goes.
- `stock_qty` and `sold_qty` are in the unit of the code that holds the stock. Packing codes are counted in it, by the link of today, and have no row of their own. A product is left out once it and all its packing codes are switched off. What came back is taken off, by the day it came back. Goods of a sale before `from` are not, unless they came back in the program from before, which does not say which sale they are from.
- The [sales from before](#sales-from-before) count too. If a code, with its packing codes, was sold in both programs on the same day, only the larger quantity counts, because a shop that tries this system enters each sale in both.
- `elsewhere` is where other shops have it, the most first. It is left out without `can_see_other_shops_stock`.
- Goods that another shop has sent and that have not arrived are not counted.
- Staff get the quantities of all 28 days, also if their `history_days` are fewer, but no voucher, customer or amount.
- A shop has at most 200 `products`, and `count` says how many there are.

### Old and new sales together

`GET /reports/sales-profit?with_old=true` also has the [sales from before](#sales-from-before), in one list by date, the newest first. On one day the old ones come last.

- An old voucher has `"old_program": true` and `other_cents`. Its `id` is that of `GET /old-sales/{id}`, and a sale of this system can have the same one. If the last voucher of a page is an old one, send `before_old=true` with its `before_id`. If a newer file replaced it, the answer is 409 `changed_since`: start again.
- `entered_by` is empty, `remark` is `null`, and `created_at` is the start of its day if no time is known. `due_cents` is what is owed for it now, by its [debt from before](#debts-from-before), and everything else counts as paid. From `api` 36 on, before that both were what the old program said.
- `cost_cents` and `gross_profit_cents` are `null` if the old program had no cost for some of the goods, on the voucher and on such a line. The gross profit leaves out `other_cents`. A line's `product_id` can be `null`, and its `unit` empty.
- `totals` are of both. They also have `other_cents`, and `without_cost`, which counts the old vouchers and returns that no cost and no profit has. Old returns are in the same three amounts as others: `returns_cents`, `returned_cost_cents` and `gross_profit_after_returns_cents`.
- If a shop sells in both programs on the same days, both are counted.

With `customer_id` only that customer's vouchers are listed, and `totals` is `null`: add up the list. `supplier_id` is refused with `invalid_party`.

Today's report has `vouchers`, `sales_cents`, `returns_cents`, `net_sales_cents`, `received_cents`, `refunded_cents`, `net_received_cents`, `due_from_today_cents` and `expenses_cents`. `paid_to_suppliers_cents` is money that went to suppliers, and `received_from_suppliers_cents` money they gave back for returned goods. `freight_paid_cents` is money paid for transport, on the day it was paid. None of these four is part of `net_received_cents`. What the drawer should hold is in [Counting the drawer](#counting-the-drawer).

The profit report has one row per shop in `shops`:

| Field | Meaning |
|---|---|
| `net_sales_cents` | Sales minus returns |
| `cost_of_goods_cents` | What those goods cost, with transport |
| `estimated_cost_cents` | The part of that cost which is only [estimated](#goods-that-never-had-a-cost), because those goods are still not entered. 0 once the shop has them |
| `unknown_cost_cents` | The same for goods without an estimate. They are taken to cost what they were sold for, so no profit of them is in this report yet |
| `gross_profit_cents` | `net_sales_cents` minus `cost_of_goods_cents` |
| `expenses_cents` | |
| `stock_count_changes_cents` | Value gained or lost by counting |
| `cost_corrections_cents` | Value gained or lost by undoing wrong purchases, and by goods sold before they were entered |
| `supplier_returns_cents` | What suppliers gave for returned goods, minus what those cost |
| `net_profit_cents` | Gross profit, minus expenses, plus the three lines above |
| `net_received_cents` | Money received minus refunds |
| `paid_to_suppliers_cents` | Money that went to suppliers. It is not a cost: the goods are |
| `received_from_suppliers_cents` | Money that suppliers gave back for returned goods |
| `freight_paid_cents` | Money paid for transport. It is already in the cost of the goods, once they are sold |

From `api` 37 on, `GET /reports/profit?with_old=true` also counts the [sales from before](#sales-from-before) and the expenses of kind `ledger_expense` that came in with [a file](#csv-files). Older servers leave them out without a word, and so does this one for whoever has no `can_see_all_vouchers`.

- `net_sales_cents` has the goods of the old vouchers, without their `other_cents`, minus old returns.
- `without_cost_cents` is the part of it that nobody knows the cost of. It is in no cost and no profit, so the gross profit is the sales minus the cost minus this.
- The four fields about money received and paid are `null` for a shop that has something from before in the period: the old program did not say on which day the money came.
- If a shop sells in both programs on the same days, both are counted.

The report of sale vouchers has `totals` for the whole period and `vouchers`, the newest 100 of them, or up to 1,000 with `limit`. For the next page, send the last one's `id` as `before_id`.

- A voucher has `id`, `number`, `date`, `created_at`, `shop_id`, `shop`, `customer`, `entered_by`, `salesperson_id`, `salesperson`, `remark`, `subtotal_cents`, `discount_cents`, `total_cents`, `returned_cents`, `paid_cents`, `credited_cents`, `due_cents`, `cost_cents`, `gross_profit_cents` and `lines`.
- A line has `id`, `product_id`, `code`, `name`, `unit`, `qty`, `foc`, `price_level`, `unit_price_cents`, `discount_cents`, `amount_cents`, `voucher_discount_cents`, `cost_cents` and `gross_profit_cents`. `amount_cents` is before the voucher's discount, as in `GET /sales/{id}`. The gross profit is after both discounts. `"cost_estimated": true` or `"cost_unknown": true` is there if nobody had entered a cost when it was sold, and stays after the goods came in.
- `totals` has `vouchers`, `pieces`, `subtotal_cents`, `discount_cents`, `total_cents`, `paid_cents`, `due_cents`, `cost_cents` and `gross_profit_cents`. Packs count as the pieces in them.
- Returns are not taken off a voucher's profit. `totals` has `returns_cents` and `returned_cost_cents` for goods that came back in the period, whenever they were sold. `gross_profit_after_returns_cents` is the gross profit of the profit report.
- The cost is what the goods were taken to cost on the day. If a purchase is undone later, the profit report shows the difference in `cost_corrections_cents`.

The debts report has one row per customer and shop, with `vouchers`, `oldest` and `due_cents`.

Sales and money received are separate figures. A credit sale adds to the first only. A later payment adds to the second only.

Transport is part of the cost of goods. Do not also enter it as an expense.

## Cash and other ways to pay

### Payment methods

| Route | Body |
|---|---|
| `GET /payment-methods` | `id`, `name`, `cash`, `box` and `active` of each, cash first |
| `POST /payment-methods`, `PUT /payment-methods/{id}` | Owner. `name`, `active`, and `box` for a new one. `PUT` also needs `version` |

There is one method with `cash: true`. It goes into the drawer, can be renamed, and cannot be switched off. The owner adds the others, such as a bank or a mobile wallet.

Sales, receipts, returns, purchases, payments to suppliers, money from them and expenses all say how the money went. Wherever the method is left out, it is cash. An unknown or inactive one gives `unknown_reference`. Lists show its name as `method`, or `refund_method` on returns.

### Moving cash

| Route | Notes |
|---|---|
| `POST /cash-moves` **key** | Needs `can_move_cash`. `direction`, `amount_cents`, `other_shop_id`, `box`, `note` |
| `GET /cash-moves` | What went in or out of this shop's drawer. See [Lists](#lists) |
| `POST /cash-moves/{id}/void` **key** | `{"reason"}` |

This is for cash that was neither earned nor spent. With `direction` `out` it leaves the caller's drawer. With `other_shop_id` it joins that shop's drawer on the same day. Without, it went to the owner, the bank or the safe. With `in` it came from there. The shop that gives cash to another shop enters it, so `in` with `other_shop_id` gives `sender_enters_it`.

### The box for small expenses

A method with `box: true` is a box of cash beside the drawer. There is one such method, and every shop has its own box. A cash move with `box: true` and `direction` `out` fills it from the drawer, and `in` puts money back. Before the owner has added the method, both give `no_box`. Expenses paid with it take the money out. Nothing else can be paid with it.

| Route | Notes |
|---|---|
| `GET /box?date=&shop_id=` | Needs `can_enter_expenses`. `method_id`, `name`, `balance_cents` at the end of the day, and the day's `put_in_cents` and `spent_cents` |

The balance is below zero when more was spent than was put in, so somebody forgot to write a refill down.

### Counting the drawer

| Route | Notes |
|---|---|
| `POST /cash-counts` **key** | Needs `can_close_day`. `counted_cents`, and `date` for a day that was forgotten |
| `GET /cash-day?date=&shop_id=` | Needs `can_close_day`. One day and its counts |
| `GET /cash-days?from=&to=&shop_id=` | Owner. `status`, `expected_cents`, `counted_cents` and `difference_cents` of each shop and day, up to 200. Days on which nothing was sold, paid or counted are left out |
| `POST /cash-counts/accept` **key** | Owner. `shop_id`, `date`, `reason`, and the `count_id` and `expected_cents` the owner sees. Closes a day although its last count is wrong. If either is no longer right, the answer is `day_changed`. A day without a count gives `count_first` |

The drawer should hold:

1. the shop's `opening_cash_cents`, which is the change that always stays in it,
2. plus cash received that day, also for older sales and for other shops' sales, and cash from suppliers for returned goods,
3. minus cash paid back, cash expenses, cash paid to suppliers and transport paid in cash,
4. plus and minus cash moves.

The cash day includes `has_waiting_expenses`. Until the owner answers all waiting
cash expenses for that day, a new count gives `waiting_for_owner` without using a try.
Only the owner gets `waiting_expenses` and `waiting_expenses_cents`, the count and
sum of proposals waiting for the owner for this shop and day across all methods.
They do not affect expected cash until approved.

Everything in the drawer is counted, and `0` must be typed. The count is saved first. The reply is the same as `GET /cash-day`, also when a count is sent again: the day as it is now, as this person may see it. It has `status`, `tries_left` and `counts`, each with an `id` and a `result` of `match`, `short` or `over`. A count matches when it is off by no more than the shop's `cash_difference_cents`. Only the owner also gets `expected_cents`, `difference_cents` and `methods`, which shows where the day's money came from and went. In `methods`, `total_cents` and `moved_cents` can be below zero, the other amounts never are, and the opening cash is in none of them. Of the owner's own counts, staff see only that there was one.

Staff can count today, yesterday, and any day within `history_days`. A new `opening_cash_cents` is for today and for days that were never counted. The next count of an older day still uses the one of its last count.

| `status` | Meaning |
|---|---|
| `open` | Not counted yet |
| `count_again` | The last count was wrong. Staff can count again, `tries_left` times |
| `for_owner` | Five counts were wrong, or ten in all on a day that kept changing. Staff get `waiting_for_owner`. The owner counts or accepts it |
| `closed` | A count was right, or the owner accepted it. Another count gives `already_closed`. If the cash changes, the day opens again, and a newer count replaces what was accepted |
| `changed` | The day's cash changed after the last count, for example because a voucher was undone. It has to be counted again, with new tries, or the owner accepts the last count. If the cash goes back to what it was, the day is again what it was before |

## People and attendance

People are everyone who works in the shops. Most have no account. They move between shops from day to day, so `shop_id` is only where they usually are.

| Route | Notes |
|---|---|
| `GET /people` | Needs `can_manage_people`. Everyone in every shop, each with the newest `photo` of their face. Only the owner gets `monthly_pay_cents` |
| `POST /people` **key**, `PUT /people/{id}` | Owner. `name`, `shop_id`, `joined`, `monthly_pay_cents`, `active`. `PUT` needs all of them and `version` |
| `POST /people/{id}/badge` | Needs `can_manage_people`. A new `badge`, to be printed as a QR code. It is told only once, and the old one stops working. Managers can do this for people who usually work in their shop |
| `PUT /people/{id}/badge` | Needs `can_manage_people`. `card` is what the code on a card says that they already carry, 16 to 200 characters. It becomes their badge, and the one before stops working. `invalid_card` when it is shorter or longer, `card_in_use` when it is the badge of somebody who works here |
| `GET /shops/{id}/hours`, `PUT /shops/{id}/hours` | `start` and `end`, such as `08:00`, or both `null`. Reading them needs `can_manage_people`. Only the owner changes them |
| `POST /attendance/look` | Needs `can_record_attendance`. Whose `badge` this is, to show the name before anything is written down: `person` with `name` and `photo`, their `status` today as in the list below, `shop`, `came_at`, `left_at`, `asked_at`, `has_to_ask` when leaving here now needs a manager, and `now`, the server's time. `late_came` is when they came today while the server was away, if no manager has agreed yet. Whoever then leaves is sent to `/attendance/late` too, because their day has not begun. Who has `can_manage_people` can send `person_id` instead |
| `POST /attendance/scan` **key** | Needs `can_record_attendance`. `action` is `come` or `leave`, with the scanned `badge`. Who has `can_manage_people` can send `person_id` instead |
| `POST /attendance/late` **key** | Needs `can_record_attendance`. A badge that was scanned while the server was away: `action`, `badge`, the time `at`, and `clock_sure` if the computer's clock was compared with the server's and did not move since. Up to 7 days old, or `invalid_time`. It counts once a manager agrees |
| `GET /attendance/today` | Needs `can_record_attendance`. The same as `GET /attendance` for today in the caller's shop, without the photos that were taken at the door |
| `GET /attendance/waiting` | Needs `can_manage_people`, as all routes below. Who asked to leave. The owner sees every shop |
| `POST /attendance/{id}/answer` | `allow`, `note` |
| `GET /attendance?date=&shop_id=` | One day in one shop: who came there, and who usually works there and has no record. `status` is `here`, `asked`, `left`, `absent` or `none`. `photo` is their face, `came_photo` and `left_photo` were taken at the door, and `start` and `end` are the shop's working hours |
| `GET /attendance/late` | Late scans that nobody has answered, the oldest first, each with `photo`. The owner sees every shop |
| `POST /attendance/late/{id}/answer` | `allow`. Agreeing writes the scan into its day, and allows that it was early when they left. `already_here`, `not_here` or `already_left` when it does not fit that day, and `asked_later` when they asked to leave after it |
| `GET /attendance/days?from=&to=&shop_id=` | Everyone who usually works in the shop, each with their `days`, for a month on one page. `open` lists the days on which anybody came to that shop |
| `GET /people/{id}/attendance?from=&to=` | Every day of one person, each with its `events` and the `photo` of each. For someone who usually works elsewhere, a manager sees only the days in their own shop |
| `POST /attendance/absences` **key** | `absences`, each with `person_id` and `dates`. A day that has a record keeps it |
| `PUT /attendance` | Corrects a day: `person_id`, `date`, `shop_id`, `came_at`, `left_at`, `reason`. `left_at` can be until 06:00 of the next day. Both times `null` means absent |
| `GET /attendance/summary?from=&to=&shop_id=` | For each person `present`, `absent`, `never_left` and `minutes` worked. Starts with this month |

Times are in seconds since 1970, dates are the shops' days. Everyone has one record a day, in the shop where they came in. The answer to a scan has the `person`, the time `at`, the `event_id` to which a photo can be added, or `null` when nothing was written down, and a `status`:

| `status` | Meaning |
|---|---|
| `came`, `left` | Written down |
| `already_here` | They came before. Nothing changed. Also has `known: true`, so a phone has nothing to keep |
| `asked` | It is within the hours of the shop where they scan, so a manager has to agree. Once one does, they have left at the time they asked |

A person who is still here cannot leave in the first ten seconds after arrival,
including exactly ten seconds. In any shop, both `POST /attendance/look` and
`POST /attendance/scan` with `leave` return `too_soon` (409) in that interval.
No request to leave is made. Another `come` still says `already_here`.

Whoever left cannot come back the same day (`already_left`). A manager corrects the record instead. Leaving without having come gives `not_here`, and an old or unknown badge `unknown_badge`. Until 06:00, whoever leaves ends the day before. Whoever asked to leave and stayed until the end of the working hours just scans again.

## Goods at the door

These routes need `can_receive_goods` and move no stock. Everyone in a shop sees all of them. With `open=true` a list shows what is still open from any day. Otherwise it takes `from`, `to` and `before_id` like other [lists](#lists). `photo` is the address of a picture that is kept somewhere else.

For owed goods send exactly one of `customer_id` and `customer_name`. Names ignore case, extra spaces and invisible marks. Burmese and Latin digits count alike. With `sale_id` the buyer must match that sale.

- Without a phone, a name picks the one customer known here by a sale, debt, order or owed goods. With `customer_phone`, only a unique match of both name and phone is picked, even across shops.
- If the name exists but nobody can be picked, or only the phone is on file under another name, 409 `which_customer` lists the matches. `here` says whether this shop knows each one. Retry with the same key and the chosen `customer_id` instead of the name.
- If it is none of them, keep the name and send `new_customer: true`. That works with a phone that nobody of this name has. Without a phone it works only while this shop knows nobody of this name, because two such entries could not be told apart. Then ask for a phone, or for something that sets the name apart, such as the street, and send that in `customer_name`. With neither, a second person of that name can only be added through `/parties/customers`, with a phone. If someone has since become known here, choose again.
- A name with no matches creates a customer together with the goods. Both kinds of creation need `can_add_customers`. The entry in the owner's history says so: its `detail` has the name as `new_customer`. Without a phone the number is empty. Adding customers through `/parties/customers` still requires a phone, and changing one who has none does not. A phone that is on file cannot be emptied (`phone_required`).

| Route | Notes |
|---|---|
| `GET /arrivals`, `POST /arrivals` **key** | Exactly one of `supplier_id`, `supplier_name`, `transfer_id` and `"between_shops": true`, with `badge` of who brought them, `photo` and `note` |
| `PUT /arrivals/{id}/purchase` | Needs `can_purchase` instead. `purchase_id` says which purchase it was entered as, and `null` takes that back. Better is `arrival_id` on the purchase itself, which joins them as it is saved. An arrival is entered once: another purchase is refused with `already_entered` |
| `POST /arrivals/{id}/cancel` | `reason` |
| `GET /owed-goods`, `POST /owed-goods` **key** | Goods a customer bought and still has to get: `customer_id` or `customer_name`, optional `customer_phone`, `note`, `sale_id`, `photo` |
| `PUT /owed-goods/{id}` | `note`, `photo`, `receipt_back` and `version`. After the delivery only `receipt_back` can change |
| `POST /owed-goods/{id}/deliver` | `photo` as proof |
| `POST /owed-goods/{id}/cancel` | `reason` |

`GET /owed-goods?delivered=true` lists only delivered goods, newest delivery first. Here `from` and `to` are inclusive delivery days in Yangon, both defaulting to today. The returned `date` is still the original entry day. Deliveries in the same second come in descending `id` order. For the next 100 keep the same filters and send the last row's `id` as `before_id`. Combining `delivered=true` with `open=true` gives `invalid_request`.

For goods from another shop use `transfer_id` when there is a transfer voucher. Without one, send `"between_shops": true` with an active deliverer's `badge` (missing or unknown gives `unknown_badge`). Show these rows as goods from another shop with `brought_by`, the photo and note. The supplier and transfer fields stay null. This records no stock or cost. Neither purchase route accepts these goods (`not_open`). They are `done` as soon as they are saved and never appear in `GET /arrivals?open=true`. A mistake can still be cancelled with a reason. It then shows as `cancelled`.

An ordinary arrival is `open` until its purchase is entered or its transfer is counted, so an open one means goods that are here but not in stock. If its purchase is corrected, it follows the new one. If the purchase is undone, it is open again.

## Orders and deliveries

What customers ordered, and who prepares and brings it. These routes need `can_handle_orders`. Everyone in a shop sees all its orders. An order moves no stock and is no sale: the goods are sold with one or more sale vouchers, which the order names. Lists work as at the door, except that closed orders are found by the day they were delivered, collected or cancelled, and that `open=true` takes no `before_id`. Then urgent and old orders come first, up to 1000.

| Route | Notes |
|---|---|
| `GET /orders`, `POST /orders` **key** | `customer_id` or `destination`, or both. `lines` with `product_id` and `qty`, `note`, `photo`, and at least one of these three. `urgent` |
| `GET /orders/{id}` | With its `lines`, its `sales` (`id`, `number`, `date`) and the `work` of everyone who prepared it |
| `PUT /orders/{id}` | `destination`, `note`, `photo`, `urgent`, `sale_ids`, `version`. `sale_ids` are all sales of the order. Better is `order_id` on the sale itself, which needs `can_handle_orders` and joins them as it is saved. New ones must be vouchers the caller can see. After the delivery only `sale_ids` can change. For other goods, cancel it and enter a new one |
| `POST /orders/{id}/start` **key**, `/finish` **key** | `status`, the one the order is shown with, and `badge` of who does it, or `person_id` with `can_manage_people`. `photo` when finished |
| `POST /orders/{id}/back` **key** | `status` and `reason`. One stage back, for example when the check found something missing |
| `POST /orders/{id}/collected` | The customer came for a packed order. No body |
| `POST /orders/{id}/cancel` | `reason` |
| `GET /customers/{id}/missed` | What this customer ordered here and did not get. See [What was not sent](#what-was-not-sent) |
| `POST /orders/{id}/settled` | `settled`: `true` when the customer does not want the rest, `false` to take that back |
| `GET /order-work?from=&to=&shop_id=` | Needs `can_manage_people`. How many orders each person `gathered`, `checked` and `packed` |
| `GET /deliveries`, `POST /deliveries` **key** | `order_ids`, `note`, and `badge` or `person_id` of who brings them |
| `POST /deliveries/{id}/deliver` | `photos` as proof, and `came_back` with the `order_ids` that nobody took. They wait for another delivery. If all came back (`nothing_delivered`), cancel the delivery |
| `POST /deliveries/{id}/cancel` | `reason`. Its orders wait for another delivery |

An order goes from `ordered` to `gathered`, `checked`, `packed` and `delivered`. Several people can start one stage, and it is finished once all of them are. A delivery takes only packed orders of the shop that are on no other delivery. Otherwise the answer is `orders_not_ready` with their `order_ids`. An order on a delivery cannot be changed back or cancelled until the delivery is (`on_a_delivery`).

| Error | Meaning |
|---|---|
| `moved_on` | The order has another `status` by now, given in `detail`. Show it again |
| `not_started` | This person did not start the stage, or is done already |
| `already_packed` | There is no stage left |
| `nothing_done_yet` | It cannot go back, because nobody has begun |
| `not_open` | It was delivered, collected or cancelled |

Someone who starts and never finishes holds the order up. A manager can finish for them, also after they left the shops, or anyone can send the order `back`. Before anything is gathered, that only stops who was at it. Stopped work does not count in `/order-work`.

### On the way to the buyer

`GET /sales` and `GET /sales/{id}` give each sale its `steps`: `id`, `step`, `marked_at` and `marked_by`, in the order they were marked. The steps are `at_gate` when the goods reached the bus or cargo station, `accepted` when it took them, and `arrived` when the buyer has them. They work with and without an order, in any order, and none is needed. `steps` is `null` for a colleague's sale that was only found by its number.

| Route | Notes |
|---|---|
| `POST /sales/{id}/steps` **key** | `step`. A step that is already marked stays as it is, and its `id` is given. The sale must be one that the caller can see. A debt from before has no goods (`nothing_sold`) |
| `POST /sale-steps/{id}/take-back` | Takes back a wrong mark. No body. Then the step can be marked again |

Both need `can_handle_orders`. `POST /deliveries/{id}/deliver` marks the sales of the orders that did not come back: `at_gate` if the customer has a `gate`, otherwise `arrived`. `POST /orders/{id}/collected` marks `arrived`. A sale that joins its order later is not marked by itself.

### Pre-orders for new books

A shop tells its customers of a book before it is there, and writes down who wants how many. Nothing is gathered for such a wish yet. Once the book has arrived, wishes become orders like any other, and what was sent with which voucher is seen there. **The server sends no messages.** Staff send them, and say here whom they told.

| Route | Notes |
|---|---|
| `GET /customer-groups?shop_id=&customer_id=` | The shop's lists of customers with the same interest: `id`, `name`, `version` and how many `customers`. With `customer_id`, `member` says whether that one is in it. These routes need `can_handle_orders`, and changes also `can_add_customers` |
| `POST /customer-groups` **key** | `name` |
| `GET /customer-groups/{id}` | With its `customers`: `id`, `name`, `phone`, `viber` |
| `PUT /customer-groups/{id}` | `name`, `active`, `version`. One that is not active is in no list any more, and its name is free |
| `POST /customer-groups/{id}/members` | `add` and `remove`, the numbers of customers. The others stay |
| `GET /new-books`, `POST /new-books` **key** | `name`, and if known `about`, `message`, `price_cents`, `expected_on`, `product_id`, `photos`. The owner can name the `shop_id` that takes the orders. Seeing needs `can_handle_orders` or `can_change_prices`, and so do entering and changing. The list works as for orders, except that the newest is on top |
| `GET /new-books/{id}` | With `can_handle_orders` also `asked`, every customer on its list |
| `PUT /new-books/{id}` | `name`, `about`, `message`, `price_cents`, `expected_on`, `product_id`, `version`. Entering and changing a book both answer its `version` after that, which stays the same when nothing changed |
| `POST /new-books/{id}/customers` | `group_ids` and `customer_ids` to put on the list. Who is on it stays as they are. Someone who joins a group later is not added by itself |
| `POST /new-books/{id}/customers/remove` | `customer_ids`. Who was told or has answered stays, and is counted in `kept` |
| `POST /new-books/{id}/told` | `customer_ids`, and `told`: `true` after the message was sent, `false` to take that back |
| `POST /new-books/{id}/customers/{customer_id}/answer` | `answer` (`order`, `later`, `no` or `null`), `qty` for an `order` and otherwise `null`, `note`, and `seen_answers`. Also for customers who are not on the list and called, with 0 |
| `POST /new-books/{id}/orders` **key** | The `product_id` on the screen, and `customers`, up to 500 with `customer_id` and the `qty` on the screen. Makes one order for each and gives `orders` with `customer_id` and `order_id`. If too few books came, name only some: the others go on waiting |
| `POST /new-books/{id}/close` | `closed`: `true` when the book is over, with `seen_waiting`, the `waiting` on the screen. `false` opens it again. A closed one cannot be changed (`not_open`), and is shown as long as the vouchers of that day |

`{name}` in `message` stands for the customer's name. The app puts it in, and sends to `viber`, or to `phone` if that is empty.

A book has these counts: `customers` on its list, `to_tell` who were neither told nor have answered, `later`, `refused`, `wanted` and `wanted_qty` for all pre-orders, and `waiting` and `waiting_qty` for those that are no order yet. `here_qty` is what the shop has of its code now, or `null`. So `here_qty` above 0 with `waiting` above 0 means: the book is here, send it. With `asked` comes `free_qty`: what is left of `here_qty` when the orders made of this list have taken what they still need. A rest that is `settled` is not needed any more, and what the customer bought in other sales since comes off it. It is `null` for a book without a code, and 0 when the shop never had it. It counts in pieces, so it is right too when the book had another code when they were made.

A customer in `asked` has `told_at`, `told_by`, `answer`, `qty`, `note`, `answers`, `answered_at`, `answered_by`, and once there is an order its `order_id`, `order_status`, `sales`, and `sent_qty` and `missing_qty` as in the next part. An answer that became an order cannot be changed (`already_an_order`), and neither can the lines of that order. If the order is cancelled, `order_status` is `cancelled`, the wish does not count any more, and a new answer can be given.

`answered_at` is also the place in the line: orders are made in that order, and an app that has too few books offers them the same way. It stays, with `answered_by`, when only the `note` of an `order` changes or its `qty` goes down. A higher `qty`, or `order` after another answer or a cancelled order, goes to the end.

A `qty` is counted in the `unit` of the book's code. So another code changes what the numbers mean: 4 of a single book become 4 packs. That also goes for answers from before the book had a code. An app says so before it saves another `product_id` while `waiting` is above 0.

`sales` has only the number and the date of a voucher. In a book that is shown they stay for everybody who may see `asked`, also when the voucher is older than the days that person may open: whether a customer got the book is what the list is for. Opening such a voucher or order still gives 404.

### What was not sent

An order can become several sales, for example when some goods come days later. Send each with the `order_id`, and from the second on with `seen_sales`, the number of `sales` that the order had on the screen. If it has more by now, the answer is `already_sold`, so that two people do not send the same goods.

A line of an order has its `qty`, `sent_qty` and `missing_qty`, and the same in pieces: `units` in one, `sent_pieces` and `missing_pieces`. A dozen can be sent in single pieces and the other way round. `sent_qty` and `missing_qty` are `null` when a part of a pack was sent. Free goods count as sent, and goods that came back later still do, except by a [correction](#corrections-of-a-sale) because they were not found or typed wrong.

`GET /customers/{id}/missed` lists what is missing, to put it into the customer's next order: `order_id`, `date`, `product_id`, `code`, `name`, `unit`, `ordered_qty`, `sent_qty` and `missing_qty`. If only a part of a pack is missing, it names the code of the single pieces. It covers orders of the last 180 days that were sold in part. Something leaves the list when the customer orders or buys it again in this shop, or with `settled`. Everyone with `can_handle_orders` sees this list and can send or settle what is on it, although the order itself may be too old for them to open. That is on purpose: the rest is often sent much later.

### Choosing an assortment

`GET /assorted?q=&customer_id=` helps when a customer orders assorted goods, for example of one maker, and the salesperson picks them. It needs `can_handle_orders` and at least one word in `q` (`words_required`). `customer_id` is optional.

`products` are up to 100 that match and are in the caller's shop, the ones that sold most since `from` first: `id`, `code`, `name`, `unit`, `left_qty`, and `sells`, which is false when none was sold in that time. With a customer, `last_bought` and `last_bought_qty` say when and how many this customer took the last time in this shop, or `null`. `sold_qty` is there only with `can_see_totals`. No amounts of money are shown.

The last time can be longer ago than `history_days`, and the sale can be somebody else's. That is on purpose: it is a date and a number, never the voucher.

For someone without `can_see_all_vouchers`, each look with a customer counts as a look at sales of other people (`too_many_lookups`).

## Counting goods on the shelf

Staff count some goods, and the server compares them with what the shop has to have at that moment. No stock changes until the owner corrects it. These routes need `can_check_stock`.

| Route | Notes |
|---|---|
| `GET /stock-checks`, `POST /stock-checks` **key** | `lines` with `product_id`, `last_move` and the counted `qty`, which can be 0. `note`, `photo`, and `badges` of who counted. Everyone in a shop sees all of its checks. The owner sees every shop when no `shop_id` is given. With `open=true` only checks that wait for the owner, from any day |
| `POST /stock-check-lines/{id}/correct` **key** | Owner. `came_since_qty`, `went_since_qty`, `note`, and `unit_cost_cents` when goods were found. Posts a stock adjustment with `reason` `count` over the difference |
| `POST /stock-check-lines/{id}/accept` | Owner. `note` says why nothing is corrected |

Count everything of a product that is in the shop. Boxes and pieces that are linked are one stock: count both in the same check, and they are added up in pieces. A line has the `counted_qty`, the `expected_qty`, the `difference_qty` and a `status`:

| `status` | Meaning |
|---|---|
| `same` | Nothing differs |
| `open` | It waits for the owner. When goods are counted again before the owner answers, the new line is open too, even if nothing differs any more, and has the first difference as `earlier_difference_qty` |
| `corrected`, `accepted` | The owner answered |
| `overtaken` | The goods were counted again, corrected with a stock adjustment, or linked with another code |

What is sold after the count does not matter, because only the difference is corrected. So enter sales before counting their goods, not after. Other movements can explain a difference, such as a purchase that was entered later, or the return of a sale that was a mistake. An open line gives what came in and went out as `came_since_qty` and `went_since_qty`. The owner looks whether that is the difference, and then accepts the line or sends both numbers to correct it. If they are others by now, the answer is `goods_moved` with the new ones. If fewer are left than are missing (`not_enough_stock`), count again.

Only the owner sees the `answer` to a line. `GET /products/{id}/stock` suggests a `unit_cost_cents`.

## One electronic payment for two shops

Record each shop’s real receipt in that shop. The following actions group the two receipts for the bank. They never post money, pay down debt, move goods or change the cash count. Use a signed-in person with `can_collect_debts` and the correct shop selected for local actions. Assistants and shop phones cannot act. The owner can read all shops. Ordinary receipt visibility and history limits apply in each shop. `GET /receipts` includes `method_id` and `revision`.

| Route | What to send or expect |
|---|---|
| `GET /payment-groups?before_id=&waiting=` | Up to 100, newest first. Defaults to waiting requests, refusals for the source, and broken groups. Pass `waiting=false` to include history. |
| `GET /payment-groups/{id}` | State, version, both shop IDs, method, source day, total and shares, source revision and the visible local receipt. Owner also sees both receipts, match ID and the events in version order. |
| `POST /payment-groups` **key** | Source sends `source_receipt_id`, `source_revision`, `source_cents`, `target_shop_id` and `total_cents`. The other shop’s share is total less source, both positive. Only a free live electronic receipt qualifies. |
| `POST /payment-groups/{id}/ask` **key** | Same fields plus current group `version`. Source may refresh an edited request or ask again after refusal, including another target. |
| `POST /payment-groups/{id}/answer` **key** | Target only. Send `version`, `source_revision` and either `decision=link` with `target_receipt_id`, `target_revision` and exact `target_cents` of the same method, or `decision=refuse` with a nonempty `reason`. |
| `POST /payment-groups/{id}/withdraw` **key** | Source sends `version`, `source_revision`. Release the asked or refused receipt. No reason needed. |
| `POST /payment-groups/{id}/match` **key** | Owner sends `version`, `source_revision`, `target_revision` if linked, `total_cents` and one free `line_id` of that amount and method. For a refusal, also send a `reason`. This explains the difference without paying the remainder. |
| `POST /payment-groups/{id}/release` **key** | Owner reviews a broken group. Send `version`, current `source_revision`, current `target_revision` if there was a target receipt, and `reason`. This releases holds only. A new group needs a new request. |

Success gives `id`, `version` and `state` as saved for that action. Retry a lost answer as the same person and shop with the same body and key. A 409 `payment_group_changed` means the payment, request, availability or match no longer fits. Read again before making a new decision. An edited open request with `needs_refresh` needs a fresh ask. Refusal leaves the rest open. A voided pending source leaves the waiting lists. Correcting either linked receipt immediately breaks the group and reopens any bank match. History stays.

A linked group counts once on the source day in `GET /bank-days`. Day detail keeps both components with `group_id`, `group_state`, `group_version` and `group_cents`. For an explanation, actual received cents exclude the `difference_cents`. Suggestions for a group are exact whole amounts. Held receipts cannot match individually, even by hand. Undoing a bank match does not withdraw a group.

## Electronic payment proofs

A shop that still sells elsewhere can keep evidence of an electronic payment. A proof leaves sales, receipts, debts, profit, stock, cash and the drawer unchanged. The owner can read every shop. Staff need `can_collect_debts` and see their own shop within its history window. Assistants have no access to these routes.

| Request | What it does |
|---|---|
| `POST /noted-payments` **key** | In the selected shop, record `paid_at` in Unix seconds, `method_id` and `amount_cents`. Optional `reference`, `photo_id`, `sender`, `customer_name`, `note` and `reviewed`. Returns `id`. |
| `GET /noted-payments?shop_id=&from=&to=&before_id=` | Up to 100 proofs, greatest id first, including voids. Defaults to today and the selected shop, or all shops for an owner signed in without a shop. |
| `GET /noted-payments/{id}` | One proof with its `id`, `version`, `shop_id`, `shop`, `date`, `method`, `user_id`, `entered_by`, `created_at`, `voided`, `voided_by`, `voided_at`, `void_reason` and the recorded fields. The list shows the same fields. |
| `POST /noted-payments/{id}/void` **key** | The owner or a signer in that shop for a payment from today. Give the `version` seen and a nonempty `reason`. A stale version gives `changed_since`. Only the same person can retry the key. Returns `id`. A second void with a new key gives `already_voided`. |

The business day comes from `paid_at` in shop time. For staff it must be today. A phone that kept the entry while the line was down can send it later, within the days that the shop's history shows, and the owner can note any day. Use a positive time up to five minutes ahead of the server (`invalid_time`), a positive amount within the usual limit and an active electronic payment method (`electronic_method_required`). Use a waiting photo uploaded in this shop or reuse a photo from a voided entry still visible in the shop. A live payment keeps its photo (`photo_already_noted`). Both entries keep the photo after a correction. Read it with `GET /photos?for=noted_payment&of=` and the proof id.

Repeated use of a nonempty reference on that method in any shop gives `reference_already_noted`. A reference of up to six digits counts as only the end of a number, which many payments share. It gives that warning only for the same amount on the same day, also when one of the two has more digits than the other. The same method, amount and day in another shop gives `amount_already_noted`. Both warnings include `detail.earlier`, the five newest matching amounts in other shops. It shows only `shop` (name), `amount_cents`, `note` and `paid_at` to help check whether a customer showed the same proof twice. Voided entries never count. Only after checking the payment, send `reviewed: true` to confirm it. To correct a payment, void it and enter it again.

A shop's first sale here with any goods still out sets the cutoff. From that sale's day onward, `shop_already_selling` stops new proofs, including late entries and reviewed payments. A partial return still counts, even if only free goods remain. Once all goods on a sale come back, that sale no longer counts. Old debts carried forward do not count.

## Finding electronic payments at the bank

Compares receipts with bank statements. It never changes a voucher or a total. All routes need `can_check_bank`, and only the owner matches by hand or undoes a match.

A noted payment competes for a free bank line in the same automatic matching pass as ordinary receipts and two-shop groups. Matching uses the same business day, method, amount and equal-count rule. Each payment appears once. The owner can also send `{"noted_payment_id":1,"line_id":2}` with a key to `POST /bank-matches` for one free exact amount and method. This body cannot contain receipt IDs, other lines or a reason for a different amount. An already matched item gives `already_matched`. Voiding the note or undoing the statement frees the match in the same transaction. An explicit owner undo prevents that pairing from returning automatically.

`GET /bank-days` counts live noted amounts with the other electronic payments. `GET /bank-day` keeps `noted_payments` separate from the receipt rows, each with its `noted_payment_id`, shop, paid time, amount, reference, match ID and kind. Match history includes `noted_payment_id` and the original paid amount. None of this creates a receipt or changes a sale, debt, counted drawer or stock.

| Route | Notes |
|---|---|
| `GET /bank-accounts` | Where the money arrives |
| `POST /bank-accounts` **key**, `PUT /bank-accounts/{id}` | Owner. `method_id` for a new one, `name`, and `since` and `until`, the first and last day on which customers paid into it. `PUT` also needs `version` |
| `POST /bank-statements` **key** | `account_id`, `from_at` and `to_at`, the first and last second it covers, and `lines` of money that came in: `at`, `amount_cents`, `sender`, `reference`. Answers how many are `new` and `known`, and how many payments it `found` |
| `GET /bank-statements?before_id=` | The statements that were added, newest first |
| `POST /bank-statements/{id}/undo` | Owner. `reason`. For a statement of the wrong account. Its lines no longer count and their matches are undone. If a newer one covers some of the same time, that one has to go first (`newer_statement_first`) |
| `POST /bank-matches/find?from=&to=` | Looks again, for payments that were entered after the statement. As long as a day is not `covered`, what was found by itself can change: if there are more payments of an amount than lines, all of them are shown as not found, because nobody can tell which one is wrong |
| `GET /bank-days?method_id=&from=&to=` | For each day how much was `found`, was `explained` by the owner, is `not_in_bank` and is `only_in_bank`, and whether it is `covered`. The method cannot be cash or the box |
| `GET /bank-day?method_id=&date=&shop_id=` | One day's `payments`, those not found first, and the lines `only_in_bank` |
| `GET /receipts/{id}/likely-lines` | Free lines of about the same amount, at most three days away |
| `POST /bank-matches` **key** | Owner. `receipt_ids`, `line_ids`, `reason` |
| `GET /bank-matches?before_id=` | Every match that was made, also the undone ones |
| `POST /bank-matches/{id}/undo` | Owner. `reason` |

A statement can be added twice or overlap another. Lines that say the same are one payment, unless one statement has them more than once. A statement can cover 62 days, but a request can have only 256 KB, so send a long one in parts.

Payments are found by themselves when, on one day and for one method, there are as many payments of an amount as lines of that amount. Everything else is for the owner, who can match several payments with several lines. If the sums differ, or one side is empty, a `reason` is needed, and the payments count as `explained` instead of `found`. A match the owner undid is not made again by itself. When a receipt is voided, its match is undone and the lines are free.

`covered` is true once the statements of every account in use cover the whole day. Until then, do not call a payment missing: it may be in a statement that nobody has added yet.

## Setup

These are for the owner, except `GET /shops` and the vouchers' heading.

| Route | Body |
|---|---|
| `GET /shops`, `POST /shops`, `PUT /shops/{id}` | `code`, `name`, `history_days`, `default_price_level`, `scan_asks_qty`, `sell_without_stock`, `takes_all_payments`, `uses_customer_prices`, `cash_difference_cents`, `opening_cash_cents`, `sells_offline`, `returns_without_voucher`, `slip`. Only the owner gets the two amounts |
| `PUT /shops/{id}/slip` | `name`, `address`, `phones`, `footer`, `version`. Also for staff with `can_change_slip`, in the shop they signed in to |
| `GET /staff`, `POST /staff` | `username`, `password`, `shop_ids`, and the rights below |
| Badge access | Several workers can sign in to one account, each with their own card, and a card opens one account. `GET /staff` has `badges`, each with a `person_id`, in the order they were sent. On `PUT /staff`, `badges` is the whole new list. Who is new in it also needs `version`, their `version` in `/people`. An empty list takes everybody off, and without the field all stay. A changed or missing card gives `check_badge`, one that opens another account `already_exists` with the `field` `badge_person_id` and the `person_id`. Replacing a card, taking it off or disabling the worker ends only the sessions of that card. Disabling the account takes all cards off |
| Badge access before API 46 | `badge_person_id` is the first card of the account, or null. Sent with `badge_person_version`, it puts another worker's card in the place of that one, and zero takes it off. The other cards stay. If both fields are sent, `badges` counts only where this one names the first card as it is |
| `PUT /staff` | `user_id`, `shop_ids`, `active`, `version`, and all the rights. `can_see_ledger` and `can_change_slip` stay as they are when they are left out |

`scan_asks_qty` tells the till what a scan does: `true` asks for the quantity, `false` adds one at once. New shops start with `true`, and so does `sell_without_stock`. `takes_all_payments` and `uses_customer_prices` start with `false`. `PUT` needs `version` and every field up to `uses_customer_prices`. The two amounts are explained in [Counting the drawer](#counting-the-drawer) and start with `0`. `sells_offline` starts with `false`, see [Selling while the server cannot be reached](#selling-while-the-server-cannot-be-reached), and so does `returns_without_voucher`, see [Returns](#returns). Left out of a `PUT`, these four stay as they are, and so does `slip`.

`slip` is what the vouchers of a shop say about it: `name`, `address`, `phones` and `footer`, all empty at first. Apps print the shop's `name` when `slip.name` is empty. Only `name` is a single line. At most 100, 300, 200 and 300 characters, or the code is `text_too_long`. Other control characters are `invalid_text`, because printers can take them for commands. The `version` is the one of the shop, from `GET /shops`. A voucher printed again shows the heading of today, not the one it was first printed with.

`history_days` is how many business days of vouchers staff can see. `1` means today only, and `4` means today and the three days before. A shop's `code` starts its voucher numbers and cannot change after the first one.

| Right | New staff | Allows |
|---|---|---|
| `can_sell` | On | Selling |
| `can_discount` | On | Discounts and free goods when selling |
| `can_take_returns` | On | Returns of a sale from the shop's history |
| `can_collect_debts` | On | Seeing what a customer owes, taking money for it and noting electronic payment proofs |
| `can_add_customers` | On | Adding and changing customers |
| `can_purchase` | On | Entering purchases and returns to suppliers, and seeing, adding and changing suppliers |
| `can_correct_purchases` | On | Replacing their own purchase on the same day |
| `can_transfer` | On | Sending, counting and seeing transfers |
| `can_enter_expenses` | On | Entering expenses |
| `can_change_prices` | Off | Changing products, links and the price list |
| `can_change_many_prices` | Off | Changing many prices at once, and keeping and bringing back copies of the price list. Needs `can_change_prices` too |
| `can_type_prices` | Off | Selling at a price that is not listed |
| `can_take_old_returns` | Off | Returns without a voucher, or from an older sale. A shop with `returns_without_voucher` allows the first to everybody with `can_take_returns` |
| `can_see_all_vouchers` | Off | Vouchers made by others in the shop. Purchases and returns to suppliers also need `can_see_costs` |
| `can_see_costs` | Off | What goods cost |
| `can_see_other_shops_stock` | On | Stock in every shop |
| `can_see_ledger` | Off | The stock ledger of every product in their shop, with what others sold and at which price |
| `can_change_slip` | Off | The name, address, phone numbers and footer on the vouchers of their shop. Customers may pay to a number they read there |
| `can_see_totals` | Off | Today's report of their shop |
| `can_see_profit` | Off | The profit and debts reports of their shop |
| `can_check_broken` | Off | Seeing the broken goods of every shop and deciding about them |
| `can_pay_suppliers` | Off | Seeing what their shop owes suppliers and the other way round, paying it, and taking money for returned goods |
| `can_fix_recent_vouchers` | Off | Replacing or voiding anyone's vouchers in their shop from today and the three days before. Approving and refusing [corrections of sales](#corrections-of-a-sale), in every shop where they work. To find them in the lists they also need `can_see_all_vouchers` and `can_see_costs` |
| `can_close_day` | On | Counting the drawer at the end of the day |
| `can_move_cash` | Off | Writing down cash that went to or came from outside the shop, and seeing it |
| `can_manage_people` | Off | Seeing who works in their shop and when, answering who asks to leave, and correcting it |
| `can_record_attendance` | On | Scanning badges |
| `can_receive_goods` | On | Writing down goods that came in, and goods still owed to customers |
| `can_handle_orders` | On | Orders, who prepares them, and deliveries |
| `can_check_stock` | On | Counting goods on the shelf, and seeing the checks of their shop |
| `can_check_bank` | Off | Adding bank statements, and seeing the electronic payments of every shop |

A route whose right is missing answers `forbidden` with the right's name. The owner has all of them, and only the owner sees accounts. Rights left out for a new account take the values above.

Dates always come from the server. Nobody can post or change a voucher for another day. The one exception is a sale from a day on which the server could not be reached, and its day comes from the pass the server gave out.

## Phones that stay signed in

A phone that lies in a shop asks for no password every morning. It is an account of its own, so what it saves names the phone. Nobody can sign in to it with a password, and it is not in `GET /staff`.

| Route | Notes |
|---|---|
| `GET /phones?shop_id=` | Needs `can_manage_people`, as the next three do, in the caller's shop. The owner sees every shop. `id`, `name`, `shop_id`, `shop`, `added_by`, `added_at`, `seen_at` to the hour, `status`, `code_waits` and what it may do. `status` is `new` before it began, `on`, `unused` after 30 days in which it saved nothing, or `off`. The `name` is saved in small letters. One that is switched off gets its number behind the name, and the name is free again |
| `POST /phones` | `name`, `shop_id`, and what it may do: `can_record_attendance`, `can_receive_goods`, `can_enter_expenses`, `can_add_customers` and `can_collect_debts` (on a phone only [electronic payment proofs](#electronic-payment-proofs)), all on when left out. Nobody can give a phone a right they do not have. Answers with its `id` and the `code` that it begins with |
| `POST /phones/{id}/code` | A new `code`, for a phone that lost its key or for another in its place. The one that has the key now works until the code is used |
| `POST /phones/{id}/end` | Switches it off for good. What it was saving is saved before this answers, or refused |
| `POST /phones/enroll` | Not signed in. `code`, and a `key` that the phone makes itself: 64 random hexadecimal digits. Answers with `id`, `name` and `shop_id`, and with the same when the phone asks again. A phone may keep its key when it gets the place of another, and leaves its own. A code works once and for ten minutes, or the code is `unknown_code` |

From then on it sends `Authorization: Phone <key>` instead of `Bearer`. Everything else is `forbidden` but these: `/me`, `/copied`, `GET /sides`, `/sides/heard`, `/attendance/look`, `/scan`, `/late` and `/today`, arrivals and owed goods except which purchase they were entered as, expenses, electronic payment proofs, `GET /payment-methods`, finding customers, 30 at most, and adding them, sending and showing a photo, and `GET /photos` for an arrival, owed goods, an expense or a payment that it may see. It keeps its key when it is refused with 401, and shows that somebody has to let it begin again. An entry keeps its `Idempotency-Key` under a new key. Another place is another account, so a phone sends what still waits before it takes one, or an entry could be saved twice. It finds customers only with `can_add_customers` or `can_receive_goods`. With `can_enter_expenses` it sees all expenses of its shop from today, not only its own, and may take back those that it entered itself. Without it, it sees none. With `can_collect_debts` the same goes for electronic payment proofs, and it never sees what a customer owes.

## Another program that stands by

Shops that used another program can go back to it at any moment, as long as it knows everything that was written down here. `sides` says for each shop and kind of work (`arrivals`, `owed_goods`, `attendance`, `expenses`, `payments`) where it is written down: `here`, `there`, or `closing`, which is nowhere for a moment. Without sides, none of this does anything. Once there is one, work of a shop that has none is refused like that of the other side.

A courier, a small program beside the server, carries everything over. Its key opens the routes marked with "Courier" and nothing else: `Authorization: Courier <key>`. The server knows only its SHA-256, from `EMBRYO_COURIER`. With it, a server that starts writes none of these kinds down before the courier has sent `PUT /sides`, also when there are no sides yet. So set it only where a courier runs.

| Route | Notes |
|---|---|
| `GET /sides` | `sides` of the caller's shop: `shop_id`, `shop`, `kind`, `side`, `turn` and `sure`. The owner sees every shop, and how many records are `waiting` to go over and since when, and those that were `refused`, with `why` |
| `PUT /sides` | Courier. `asked`, the number from `GET /outbox` that was read before the other program was asked: with an older one nothing changes. `sides`, each with `shop_id`, `kind`, `side` and `turn`, as the other program has them. The higher `turn` counts. With the same one only what is `closing` changes, to `here` or `there`. `lacks: true` closes in any case, until a higher `turn`: this server was put back from a backup and the other program has more of that work. `newest`, if the other program was told a higher number than `seq`: what changes from now on gets higher ones. `look`: `was`, the number from that `GET /outbox`, and `now`, how far the other program has counted. If this server has a lower one than `was`, it was put back from a backup meanwhile, and nothing of the request counts. Answers with what counts here now, also `brought`. The other side opens only when this one is closed |
| `POST /sides/stop` | The owner. `shop_id`, `kind` and the new `turn`. Closes this side at once. What is being saved is saved before the answer |
| `POST /sides/heard` | A phone saw a higher `turn` at the other program. Nothing of that `kind` is written down here until the courier has asked there |
| `GET /outbox` | Courier. `seq`, the newest change here, `waiting`, how many records still have to be told, `ask`, `true` while this server waits to hear the sides again, `asked`, a number to send back with them, `look`, how far the other program had counted when it last said so (lower than before: this server was put back from a backup), `sides`, each with the `shop_id`, `kind`, `side` and `turn` that this server knew, and `brought`, the `turn` for which everything was brought over, and `records`, up to 50 that the other program does not have as they are now: `kind`, `here`, `seq`, `shop_id`, `shop`, `changed_at` and the whole `record`, whose `id` is the key it was sent with. A `late_expense` waits for the owner here. For the other program it is an expense like any other, and the `expense` that the owner makes of it has the same `id` |
| `POST /outbox/told` | Courier. `told`, each with `kind`, `here` and `seq`, and `refused` with the reason if the other program did not take it |
| `GET /outbox/photos/{id}` | Courier |
| `POST /outbox/again` | The owner. Tries what was refused once more |
| `POST /copied` | `keys` of entries, up to 100. Answers with `copied`, those that the other program has too. Until then the phone that sent them keeps them. `saved` are those of the caller that this server wrote down, for a phone that never got the answer: `key`, `kind`, `id` as the first answer had it, and `status`. That is `came`, `left` or `asked` for a `scan`, and `waiting`, `accepted` or `refused` for a `late_scan` or a `late_expense`. A key in neither list was not written down here, so the phone sends it again |

A change that belongs to the other side is refused with `other_side`, and nothing is saved. That also happens after a start of the server, until the courier has been there. An entry with a key that the other program knew already is not saved twice: the answer has `known`, with the number of the record here or, for something finished, its `old_record_id`. What comes in with `embryo-lite import` never goes back.

A record names the customer or supplier as they are now. When the name or phone of one changes, their goods that are still owed, or that arrived and are not entered as a purchase, go over again from the shops that write them down here, also while that side is `closing`. While it is `there`, nothing goes over, and not later either. Such a change is never refused because of a side.

## AI assistants

An assistant that speaks the Model Context Protocol connects at `POST /mcp`, with a token that opens nothing else. It asks for one person, and never sees more than that person may see at that moment. It can park a voucher, but not save, void or pay one, or change a price.

These routes are for the owner.

| Route | Notes |
|---|---|
| `GET /agents`, `POST /agents` | `name` and `user_id` say who may connect an assistant. That person then signs in. `sees_vouchers`, `sees_money` and `prepares` are off when left out. It ends after 90 days, or when the same person is allowed again. With `key`, the answer has a `token` for a program instead, which is told only once, and `shop_id` is the only shop it reads, also for stock. It is needed unless the owner's program sees everything and prepares nothing |
| `POST /agents/{id}/end` | Its next question is refused |
| `GET /agents/{id}/calls` | The last 100 things it asked for |

Without `sees_money` it gets no costs, purchases, expenses or reports. Amounts are in whole kyat for assistants, and phone numbers and addresses are left out, though a search finds a voucher by a phone number that the person gives. A list that is too long has `rows` and says in `left_out` how many are missing. After 60 questions in a minute it gets `too_many_calls`.

### Signing in

The person gives their assistant the address `https://shop.example.com/mcp`. The assistant's app opens `/authorize`, a page of this server, where they type their shop name and password. The app never sees the password. It works only when the server knows its own address, from `EMBRYO_URL`, and only for the apps listed in `src/connect.rs`.

| Route | Notes |
|---|---|
| `GET /.well-known/oauth-protected-resource`, also with `/mcp` after it, and `GET /.well-known/oauth-authorization-server` | Tell the app where to sign in |
| `GET /authorize`, `POST /authorize` | The page, and the way back to the app with a code that works once, for a minute |
| `POST /token` | A form. Gives a token for an hour, and a refresh token that works once. An error has only `error`, as OAuth says |

A new password, ending the permission, or switching the person off ends the assistant's tokens at once. Switching off also ends keys.

An assistant that prepares vouchers, or does not see everything, needs a shop, also for the owner. It can have 20 parked vouchers that nobody has opened and removed yet, apart from the person's own.

What it parked is in `GET /parked` of that person, with `prepared_by`, `why` and `lines` in the `body`.

## Lists

`GET /sales`, `/receipts`, `/returns`, `/purchases`, `/purchase-returns`, `/supplier-payments`, `/expenses`, `/cash-moves` and `/transfers` take `from`, `to`, `shop_id` and `before_id`. Without dates they show today. Staff see only what they entered themselves, and cash that came from another shop, within the shop's `history_days`, unless they have `can_see_all_vouchers`. They return up to 100 rows, newest first, or up to 1,000 with `limit`. For the next page, send the last row's `id` as `before_id`. Older servers ignore `limit` without a word and send 100. So a page of exactly 100 rows is not the end, also for whoever asked for more: go on with `before_id`.

An owner who signed in without a shop and sends no `shop_id` gets the newest 100 rows of all shops together, and pages in the same way. Each row has `shop_id` and `shop`, the name. Transfers and cash moves have `from_shop_id`, `from_shop`, `to_shop_id` and `to_shop` instead, and one between two shops comes once.

Sales, purchases and both kinds of return have `created_at`, in seconds since 1970, and returns the `sale_number`.

`q` finds part of the voucher's number, the customer's or supplier's name or phone, or the remark. On sales, purchases and returns to suppliers it also finds the exact total in kyat, such as `41400`. Expenses are found by category and note, and receipts and supplier payments also by the number of a voucher they paid. Spaces and letter case make no difference. `/transfers` and `/cash-moves` have no `q`. With `unpaid=true`, `/sales`, `/purchases` and `/purchase-returns` show only vouchers that still have something owed.

From `api` 21 on, `customer_id` gives only one customer's `/sales`, `/receipts` and `/returns`, and `supplier_id` one supplier's `/purchases`, `/purchase-returns` and `/supplier-payments`. Older servers leave it out without a word and send everybody's. Send `from` to look further back than today. The wrong one of the two is refused with `invalid_party`. `other_shop_id` gives only the `/transfers` with that shop at the other end, or at either end when all shops are listed.

### Old and new vouchers in one list

From `api` 36 on, `with_old=true` on `/sales`, `/returns`, `/purchases` and `/purchase-returns` also gives the vouchers from before, by date, the newest first. On one day the old ones come last. Older servers leave it out without a word. Whoever may not see the old ones, as under [Sales from before](#sales-from-before), gets only the others. All other filters work on both.

- An old voucher has `"old_program": true` and the same fields as the others in that list. What nobody knows is `null`, such as `sold_by` and `entered_by`, and `created_at` where no time is known. Its `id` is that of `GET /old-sales/{id}` or `GET /old-purchases/{id}`, and a voucher of this system can have the same one. Nobody can change it, or take goods back with it.
- If the last voucher of a page is an old one, send `before_old=true` with its `before_id`. If a newer file replaced it, the answer is 409 `changed_since`: start again.
- A voucher that is a [debt from before](#debts-from-before) too comes once, as the old voucher with its goods. `due_cents` is what is owed now, and `debt_id` the sale or purchase of the debt: pay that one. Everything else counts as paid, whatever the old voucher said, because payments were often not marked on it. A debt without an old voucher stands for itself, as before, and so does one whose old voucher is on a day outside the list. They belong together only if the debt was entered with exactly the number of the old voucher, in the same shop.
- A sale has `other_cents` too, which is in its `total_cents`. For a purchase the same is `freight_cents`, and `paid_cents` and `due_cents` are of the goods with it.
- For a return, `refund_cents` or `received_cents` is the money that was given back.

From `api` 38 on `/expenses` does the same with the [records from before](#records-from-before) of kind `ledger_expense`, for whoever has `can_see_all_vouchers` and `can_enter_expenses`. Their `id` is that of `GET /old-records/{id}`. `method` is the account the money was taken from. `number`, `category`, `method`, `entered_by` and `amount_cents` are `null` where the file did not tell them, and an amount below zero came back. What was deleted is not in the list.

From `api` 39 on `/transfers` does the same with the old records of kind `transfer`, for whoever has `can_see_all_vouchers`. A shop gets those that it sent and those that it received. The receiving shop is the one whose code is in the `to_shop` of the `details`; if there is none with that code, `to_shop_id` is `null` and `to_shop` is that text. `status` is `null`, because nobody knows whether the goods were counted, so with `open=true` there are none. With `with_old=true` all transfers come by date. Read the goods, as far as somebody noted them, with `GET /old-records/{id}`, which the receiving shop may ask too.

From `api` 40 on `/cash-moves` does the same with the old records of kinds `ledger_withdrawal` and `money_move`, for the owner only. With `shop_id` it has those that the file gave to that shop, although no drawer was at either end: `from_shop_id` and `to_shop_id` are `null`. Such a row also has `kind`, `title` and `account`, the account the money was taken from. `amount_cents` is what went out.

From `api` 41 on `/products/{id}/recent-sales` and `/products/{id}/recent-purchases` do the same with the lines of old sales and old purchases of this product, for whoever may see those. They come by date then, still up to 30 lines, without old returns. Of this system the 300 last entered are looked at. `all_shops=true` works on both, and `customer_id` on `recent-sales`. It also finds an old sale whose [debt from before](#debts-from-before) names that customer. The `sale_id` or `purchase_id` of an old one is that of `GET /old-sales/{id}` or `GET /old-purchases/{id}`. `foc` is `true` where the price was 0. An old purchase counts in the unit the product is sold in, and `landed_unit_cost_cents` is `null` where the file had no cost.

## The next number

`GET /next-numbers` gives the number that each kind of voucher would get now in the caller's shop. The owner can name another with `?shop_id=`, and has to after signing in without one.

```json
{ "S": "A-S-000007", "RT": "A-RT-000001", "P": "A-P-000003" }
```

The kinds are `S` sale, `RT` return, `R` receipt, `P` purchase, `PR` goods back to a supplier, `SP` payment to a supplier, `SR` money from a supplier, `T` transfer, `E` expense and `C` cash move. A kind is left out for people who may not enter it. The number is a guess: it is not kept for anybody, so show the one that the voucher got as soon as it is saved.

## CSV files

The first row must hold these exact column names. Columns can be in any order. An error names the record, counted from the first row after the names. Amounts are in kyat, such as `1500` or `1,500.50`.

| File | Needed | Optional |
|---|---|---|
| products | `code`, `name`, `sale_unit` | `barcode`, `brand`, `group`, `subgroup`, `purchase_unit`, `units_per_purchase_unit`, `photo_url`, `price1` to `price5`, `pack_of` with `pack_units` |
| customers, suppliers | `name`, `phone` | `address` |
| stock | `code`, `qty`, `unit_cost` | |
| sellers | `code`, `supplier`, which is the supplier's name | `phone`, needed only where two suppliers have the same name |
| ahead | `phone`, `name`, `amount`, what the customer had [paid ahead](#money-paid-ahead). Phone and name must both fit. A customer who has some from before in this shop is refused with `already_exists` | |
| debts, supplier-debts | `phone`, `name`, `number`, `date`, `due`. Phone and name must both fit the customer or supplier | |
| old-sales | `number`, `kind`, which is `sale` or `return`, `date`, `total`, `paid`, `code`, `qty`, `price`, `amount` | `time`, such as `16:05`, `customer`, `phone`, `discount`, `other`, `name`, `cost` |
| old-purchases | The same, with `purchase` for `sale` | The same, with `supplier` instead of `customer`, and `note` |
| old-records | `kind`, `id`, `date`. See [Records from before](#records-from-before) | `shop`, its code, `time`, or instead `at`, such as `2026-12-01 16:05:30`, `amount`, `title`, `status`, `note`, `details`, a JSON object whose values are all texts, `deleted`, which is `true` or `false` |

`sellers` says who sells goods that were never bought here, see [Prices by supplier](#prices-by-supplier). A row for each product and supplier. The same file can come twice, but it also gives back what somebody took away from a supplier in between.

Several rows of `stock` for one product are goods that cost different amounts. They have to follow each other, the oldest first, because the oldest goods are sold first. Two in a row at the same cost are refused, because one of them is probably there twice. Leave `unit_cost` empty where nobody knows it: the goods are there and count as worth nothing. `qty` can be below zero for goods that the old program sold before anybody entered them. That takes one row, with what one piece probably cost. Goods that come in cover these first, as when [selling below zero](#selling-below-zero), and a difference in cost is booked that day.

`stock` is refused with `already_has_stock` for a product that ever got opening stock in that shop, even if it is sold out. Linking a code that has stock, or was sold below zero, counts too. Such goods can be added by hand with `POST /stock-adjustments`.

Two customers or two suppliers in a file may have the same phone number if their names differ. The same name and phone a second time, in the file or on the server, is refused with `already_exists`. Spaces and letter case do not make another name.

[Debts from before](#debts-from-before) says what becomes of the rows of `debts` and `supplier-debts`. The dates are like `2026-12-01`.

`old-sales` has a row for each line of a voucher. What belongs to the whole voucher is the same on all its rows, which follow each other: `number`, `kind`, `date`, `time`, `customer`, `phone`, `discount`, `other`, `total` and `paid`. The `amount` of all lines, minus `discount`, plus `other`, must be the `total`. `cost` is for the whole line. `other`, `total`, `paid` and `cost` can be below zero. A customer or a code that is not known here stops nothing, but only those that are here already get linked, so import products and customers first. The file replaces everything of the shop from its first to its last day, so it can come again after something was corrected in the old program. A file must therefore have all vouchers of those days. The command says how many vouchers it replaced. What a file cannot reach, such as a last day that has become empty, or a file for the wrong shop, `remove-old-sales` takes out. A number that the shop already has on a day before or after the file is refused. Make one file for each month. A file that covers more than 31 days is refused, because one wrong date would take out everything in between. People can go on selling meanwhile.

`old-purchases` follows the same rules, and `remove-old-purchases` takes them out.

`old-records` has a row for each record of any shop, and no shop in the command. `id` is what the old program called it, up to 100 characters, and the only one of its `kind`. A record that is there already and that the file has differently now is changed, and its photos go with it to another shop or day. One that a newer file leaves out stays, so take the days out first with `remove-old-records <kind> <shop code> <from> <to>`, or send it as `deleted`. Taking records out also takes away their photos.

### What the shops go on working with

These files bring over what the shops still work with when they leave the program they used before. `id` is what that program called the thing, up to 100 characters, and the server remembers it. It can be in a file once. So the same file can come again and adds only what is not here yet. What people did here since stays as it is. A file comes in whole or not at all, except `photos`.

| File | Needed | Optional |
|---|---|---|
| people | `id`, `name`, `shop`, `joined`, `active`, which is `true` or `false` | `monthly_pay`, `here` |
| attendance | `id`, `person`, which is the `id` of a row of `people`, `date`, `shop` | `came`, `left`. Without `came` the person was absent |
| arrivals | `id`, `shop`, `at`, `supplier`. Only those that still wait | `note` |
| owed-goods | `id`, `shop`, `at`, `customer`, `note`, `receipt_back`. Only those that still wait | `phone`, `here` |
| photos | `for`, `id`, `file`, which lies beside the list or in a folder there | |
| changes | `kind`, `id`, `decided`. Only if the work was here before | `record` |
| brought | `shop`, `kind`, `turn` | |

- Bring them in this order. `shop` is the code of a shop. Days are like `2026-12-01`, and `came`, `left` and `at` like `2026-12-01 08:05:30` or `2026-12-01 08:05`, in the time of the shops. None can be in the future.
- `here` is the number of the same person or customer on this server. A person who was entered here by hand has to be named that way, or a file with the same name is refused. They keep what was entered here, also their photo, only `joined` becomes the earlier day.
- A customer is found by name, and by phone if there is one. If that is not exactly one, the file is refused until `here` says which.
- A person has one record a day. `left` can be in the night after, before 6:00. If somebody was there before the day they `joined`, that day becomes the earlier one.
- `for` in `photos` is `person`, `came` or `left` with the `id` of an attendance, `arrival`, `owed`, `expense`, `payment`, or `old` with a kind, such as `old expense`. A photo must be one that `POST /photos` takes. They come in a few at a time while people can go on working. Those that cannot be read are named at the end, and all others are in. After an interruption, send the same list again. A photo that somebody took off here since does not come back. A `person` who has a photo here keeps it, and one from the list is left out.

Shops that went [back to the other program](#another-program-that-stands-by) for a while can come here again, from `api` 42 on. Only that program wrote anything down meanwhile, so what it has now counts. Bring `people`, then `changes`, then the others, `brought` last.

- `changes` has a row for each thing that this server has and that is different there. `kind` is `person`, `attendance`, `late_scan`, `arrival`, `owed`, `expense` or `payment`, `id` what the other program calls it, and `record` how it is there now, as JSON. Every field has to be there unless it is optional below:
  - `person`: `name`, `shop`, `joined`, `active`, optional `monthly_pay`, and `old_photos`: the SHA-256 of each photo they have here, if another one comes with `photos` and takes their place
  - `attendance`: `date`, `shop`, optional `came`, `left`, and `now`, if that program calls this day something else from now on
  - `late_scan`: `accepted`, `answered`
  - `arrival`: `date`, `cancelled`, optional `supplier`, `note`, `brought_by`
  - `owed`: `note`, `receipt_back`, `cancelled`, optional `delivered` and `customer` with `name`, `phone` and `here`, if it is another one now
  - `expense` and `payment`: `{}`. It is undone here, and comes in as an old record as it is there, so it counts once
  - `old` with a kind, such as `old bank`: `{}`. That program does not have this old record any more
- The file is refused while the work is written down here, also in the shop that something moves to, while the other program was not told yet what changed here, if both changed the same thing, if an expense was counted in the drawer here, and if cancelled goods were entered as a purchase. In the last three cases, and only there, `decided` can be `true` once somebody has looked at it. Without `record`, that says that nothing has to change here.
- `old-records` refuses what this server still counts or still has open.
- `brought` says that everything is here for this `turn` of the work of a shop. The other program opens this side only after that.

A spreadsheet can spoil a file when it saves it. A code, barcode or phone such as `8.85E+12` and a text with `??` are refused. A lost 0 at the start of a code cannot be noticed.
