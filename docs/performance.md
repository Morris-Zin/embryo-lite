# Measured speed and memory

Measured with a release build and PostgreSQL 18.7 sharing two processor cores and the settings in `deploy/embryo.conf`. The database held three years of made-up sales: 2.2 million vouchers, 12 million stock movements, 20,000 products and 5,000 customers in 6.1 GB. The load came from the same machine on two other cores, so network time is not included. A rented server will give different numbers, mainly for posting, which waits for its disk.

The table was measured on the evening of 24 December 2026 with database version 16. The machine ran faster then than when earlier tables were made, so don't compare them. Side by side on the same machine, this version posts as many sales as the one from that morning. It scans about a quarter less per second and searches names at a third of the speed, because the search now forgives mistakes.

### Since then

On 25 December the server was changed to look inside names faster and to ask the database less often. Old and new ran in turn on the same machine and database, twice:

| Request, as fast as the load tool could send | Before | After |
|---|---|---|
| Post a 10-line sale | 667 a second | 779 |
| Scan a product | 2,462 | 4,065 |
| Search products by name | 433 | 959 |
| Prices and stock of 30 products | 363 | 651 |
| Who am I, the smallest question | 7,440 | 10,231 |
| The newest 100 sales, today's report | no difference | |

A made-up day of six shops (`tests/busy`), about 80 people at once who each do something more often than every second, 350 requests a second in all:

| Half are faster than, and 99% | Before | After |
|---|---|---|
| Search or scan | 2.1 ms, 41 ms | 1.1 ms, 13 ms |
| Post a sale | 5.6 ms, 46 ms | 3.1 ms, 46 ms |
| Post a purchase | 8.7 ms, 113 ms | 7.8 ms, 65 ms |
| Scan a badge | 2.3 ms, 26 ms | 2.3 ms, 24 ms |

When 80 people sign in within the same second, each waits about a second, because checking a password is slow on purpose.

What limits a sale now is the database: it checks some 60 references, writes the lines, movements and totals, and puts them on the disk. These steps protect the books, so they stay.

## One till

One request at a time, without a pause: half of the 10-line sales were posted within 2.9 ms and 95% within 4.2 ms, and half of the scans took less than 0.8 ms.

## The limit

One kind of request at a time, as fast as the load tool could send:

| Request | Per second | Half are faster than |
|---|---|---|
| Post a 10-line sale | 829 | 19 ms |
| The same, when everyone sells the same product | 700 | 23 ms |
| Post a 500-line sale | 62 | 62 ms |
| Scan a product | 3,386 | 2.3 ms |
| Search customers by name | 2,320 | 1.6 ms |
| Search products by name | 536 | 15 ms |
| Prices and stock of 30 products | 442 | 9.0 ms |
| Today's report | 3,593 | 2.0 ms |
| The newest 100 sales | 1,718 | 4.5 ms |
| Profit for one month, all shops | 1,400 | 2.8 ms |
| What each sale voucher earned, 100 at a time | 233 | 15 ms |
| All debts | 339 | 23 ms |

The server itself used 28 MB of memory while selling, and 92 MB at most after changing all prices and saving photos. PostgreSQL has its own, about 1 GB with these settings.

## Bigger jobs

| Job | Time |
|---|---|
| Change 93,671 prices at once | 1.6 s, and 0.24 s to show them first |
| Save a purchase of 500 lines with 1,000 new prices | 0.07 s, and 0.01 s to show it first |
| Save photos of 314 KB, 8 at a time | 62 a second; more at once are refused with `busy` and can be sent again |
| Match a week of bank payments, about 1,900 lines | 0.2 s |
| Look at 60 days of bank payments again, about 18,000 matches | 0.25 s |
| The price list, 391 KB | 0.07 s |

## More than can happen

These ran just before payment methods were added, on the same size of database, except the first one, which ran after.

- **The database killed three times in a rush.** All 1,614 confirmed sales were there exactly once, and `check` said `everything adds up`. The app was told `outcome_unknown` seven times and can safely send those again.
- **2,000 tills at once.** 8,329 requests in the test, none refused. Half took less than 4.4 s.
- **200 tills posting 500 lines each at once.** 463 saved, 39 refused with `busy`, none halfway.
- **150 tills sending the same six vouchers.** Six sales.
- **6,000 connections that send nothing or stop halfway.** Tills were still served, with waits of up to 4 s.
- **A disk that needs 5 ms more for each write.** 421 sales a second from 16 tills.

## A restart

A computer or phone in a shop then asks for what changed. Measured with 20,000 products in six shops, 200 changed quantities and 20 changed prices, over a line that is slow on purpose:

| Line | Fetching everything | After `systemctl restart` |
|---|---|---|
| 400 ms there and back, 0.4 Mbit/s | 62 s, 40 requests, 2.2 MB | 1.4 s, one request, 4 KB |
| 150 ms there and back, 1.6 Mbit/s | 19 s | 0.8 s |

The first column still counts for a new computer, and for all of them after a crash or when another server took over.

## Slow jobs

`check` took 64 seconds. Selling continues while it runs.

Undoing a purchase from the start of the three years, of a product with 403,529 stock movements, took 5.5 seconds in an earlier version and has not been measured again.

## What keeps it fast

- `day_totals` holds what the reports add up, for each shop and day. Only triggers write it, and `check` compares it with the vouchers.
- Product names are searched in memory (`src/catalog.rs`), and each different word is compared only once (`Shelf` in `src/likely.rs`). Any change to a product is noticed through `products.version`.
- A voucher locks only the products it moves (`lock` in `src/db.rs`), and writes all its lines in one statement.
- A scan, a search and a sale only find rows by their numbers, so PostgreSQL plans their queries once per connection (`keep_plans` in `src/db.rs`). Planning took longer than looking. Don't use it for a query with optional conditions, or one through a long history.
- Undoing a purchase plays the product's history again before it locks anything (`src/costs.rs`).
- The app is usually far from the server, so one request should bring everything a page needs: `ids=` and `stock=all` in `GET /products`.
- A sale takes five trips to the database, with finding out who asks. What needs no answer is sent along with the next question (`later` and `ask` in `src/db.rs`).
- No product stays locked while the disk writes. A voucher is saved first and confirmed only once it is on the disk. Whoever could have seen it earlier waits for the same moment (`src/unflushed.rs`), so nothing shown can disappear in a power cut.
- PostgreSQL guesses how many rows a step finds, and a wrong guess can turn milliseconds into seconds. It happened right after many rows were added (`look_again` in `src/bank.rs`) and with two conditions that nearly always agree (`recent_of_product` in `src/sales.rs`). Try new queries on a product with tens of thousands of sales, and once before `ANALYZE`.
- Reports, scans, vouchers and lists that take long have their own connections (`Db` in `src/db.rs`), so neither a report nor four people who write orders make a till wait for one. What reads a long history or many goods belongs to `list`, not `read`.
