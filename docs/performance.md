# Measured speed and memory

Measured with a release build held to two processor cores. The database held 329,230 sales with about 2 million sale lines, 20,000 products and 5,000 customers. The file was 327 MB. The load came from the same machine on two other cores, so network time is not included. A rented server will give different numbers, mainly for posting, which waits for its disk.

## Memory

| State | Memory |
|---|---|
| Just started | 14 MB at most |
| After the busy day below | 35 MB |
| After the limits below | 68 MB |
| `check`, which runs beside the server | 22 MB |

## A busy day

50 sales of 10 lines, 300 scans, 30 name searches and 10 reports every second, all at once:

| Request | Half are faster than | 95% are faster than |
|---|---|---|
| Post a 10-line sale | 2.8 ms | 4.1 ms |
| Scan a product | 0.9 ms | 1.8 ms |
| Search products by name | 1.9 ms | 3.5 ms |
| Today's report | 0.9 ms | 2.8 ms |

## The limit

One kind of request at a time, as fast as the load tool could send:

| Request | Per second |
|---|---|
| Post a 10-line sale | 594 |
| Scan a product | 11,442 |
| Search customers by name | 3,537 |
| Search products by name | 1,348 |
| Today's report | 17,883 |
| Profit for one month, all shops | 4,941 |
| All debts, 9,845 unpaid sales | 16 |

## Slow jobs

Undoing a purchase of the busiest product, with 67,774 stock movements. Other vouchers wait during that time. The numbers include signing in, about 0.05 seconds:

| The purchase is | Time |
|---|---|
| The newest one | 0.06 s |
| One with a tenth of the year after it | 0.14 s |
| From the middle of the year | 0.29 s |
| From the start of the year | 0.6 s |

`check` took 20 seconds and `backup`, which includes it, a little longer. Selling continues while they run. Upgrading this database from version 5 took 12 seconds, including the copy it keeps.

## What keeps it fast

- `day_totals` holds what the reports add up, for each shop and day. Only triggers write it, and `check` compares it with the vouchers.
- Product names are searched in memory (`src/catalog.rs`). Any change to a product is noticed through `products.revision`.
- A second thread copies the write-ahead log into the database, so no sale has to wait for that.
- Undoing a purchase plays the product's history again only from where it can differ (`src/costs.rs`).
- The app is usually far from the server, so one request should bring everything a page needs: `ids=` and `stock=all` in `GET /products`.
