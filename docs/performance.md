# Measured speed and memory

Measured with a release build and PostgreSQL 18.7 sharing two processor cores and the settings in `deploy/embryo.conf`. The database held three years of made-up sales: 2.2 million vouchers, 11 million stock movements, 20,000 products and 5,000 customers in 4.8 GB. The load came from the same machine on two other cores, so network time is not included. A rented server will give different numbers, mainly for posting, which waits for its disk.

## A busy day

20 sales of 10 lines every second, which is far more than six shops make: half were posted within 6.1 ms and 95% within 7.1 ms.

## The limit

One kind of request at a time, as fast as the load tool could send:

| Request | Per second | Half are faster than |
|---|---|---|
| Post a 10-line sale | 577 | 21 ms |
| Scan a product | 2,252 | 3.5 ms |
| Search customers by name | 1,389 | 5.7 ms |
| Search products by name | 147 | 54 ms |
| Today's report | 3,949 | 2.0 ms |
| The newest 100 sales | 491 | 16 ms |
| Profit for one month, all shops | 1,335 | 5.9 ms |
| What each sale voucher earned, 100 at a time | 127 | 61 ms |
| All debts | 316 | 25 ms |

The server itself used 48 MB of memory at most. PostgreSQL has its own, about 1 GB with these settings.

## Slow jobs

Undoing a purchase from the start of the three years, of a product with 403,529 stock movements, took 5.5 seconds. 50 sales a second went on meanwhile. The slowest one took 40 ms.

`check` took 4 minutes and 30 seconds. Selling continues while it runs.

## What keeps it fast

- `day_totals` holds what the reports add up, for each shop and day. Only triggers write it, and `check` compares it with the vouchers.
- Product names are searched in memory (`src/catalog.rs`). Any change to a product is noticed through `products.revision`.
- A voucher locks only the products it moves (`lock` in `src/db.rs`), and writes all its lines in one statement.
- Undoing a purchase plays the product's history again before it locks anything (`src/costs.rs`).
- The app is usually far from the server, so one request should bring everything a page needs: `ids=` and `stock=all` in `GET /products`.
