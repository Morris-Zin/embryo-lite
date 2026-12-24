# Measured speed and memory

Measured with a release build and PostgreSQL 18.7 sharing two processor cores and the settings in `deploy/embryo.conf`. The database held three years of made-up sales: 2.2 million vouchers, 11 million stock movements, 20,000 products and 5,000 customers in 4.8 GB. The load came from the same machine on two other cores, so network time is not included. A rented server will give different numbers, mainly for posting, which waits for its disk.

## One till

One request at a time, without a pause: half of the 10-line sales were posted within 5.1 ms and 95% within 6.5 ms, and half of the scans took less than 1.0 ms.

## The limit

One kind of request at a time, as fast as the load tool could send:

| Request | Per second | Half are faster than |
|---|---|---|
| Post a 10-line sale | 483 | 33 ms |
| The same, when everyone sells the same product | 376 | 43 ms |
| Post a 500-line sale | 37 | 100 ms |
| Scan a product | 2,940 | 2.5 ms |
| Search customers by name | 1,734 | 2.1 ms |
| Search products by name | 904 | 8.6 ms |
| Prices and stock of 30 products | 581 | 6.7 ms |
| Today's report | 3,488 | 2.1 ms |
| The newest 100 sales | 1,791 | 4.3 ms |
| Profit for one month, all shops | 1,240 | 3.1 ms |
| What each sale voucher earned, 100 at a time | 150 | 26 ms |
| All debts | 244 | 32 ms |

The server itself used 47 MB of memory at most. PostgreSQL has its own, about 1 GB with these settings.

## More than can happen

These ran just before payment methods were added, on the same size of database, except the first one, which ran after.

- **The database killed three times in a rush.** All 1,614 confirmed sales were there exactly once, and `check` said `everything adds up`. The app was told `outcome_unknown` seven times and can safely send those again.
- **2,000 tills at once.** 8,329 requests in the test, none refused. Half took less than 4.4 s.
- **200 tills posting 500 lines each at once.** 463 saved, 39 refused with `busy`, none halfway.
- **150 tills sending the same six vouchers.** Six sales.
- **6,000 connections that send nothing or stop halfway.** Tills were still served, with waits of up to 4 s.
- **A disk that needs 5 ms more for each write.** 421 sales a second from 16 tills.

## Slow jobs

`check` took 59 seconds and 24 MB of memory. Selling continues while it runs.

Undoing a purchase from the start of the three years, of a product with 403,529 stock movements, took 5.5 seconds in an earlier version and has not been measured again.

## What keeps it fast

- `day_totals` holds what the reports add up, for each shop and day. Only triggers write it, and `check` compares it with the vouchers.
- Product names are searched in memory (`src/catalog.rs`). Any change to a product is noticed through `products.revision`.
- A voucher locks only the products it moves (`lock` in `src/db.rs`), and writes all its lines in one statement.
- Undoing a purchase plays the product's history again before it locks anything (`src/costs.rs`).
- The app is usually far from the server, so one request should bring everything a page needs: `ids=` and `stock=all` in `GET /products`.
- A sale takes six trips to the database. What needs no answer is sent along with the next question (`later` and `ask` in `src/db.rs`).
- No product stays locked while the disk writes. A voucher is saved first and confirmed only once it is on the disk. Whoever could have seen it earlier waits for the same moment (`src/unflushed.rs`), so nothing shown can disappear in a power cut.
- Reports, scans and vouchers have their own connections, so a slow report never makes a till wait for one.
