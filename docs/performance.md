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
- An ordinary new sale takes six trips to the database with prepared statements, including the check for a saved reply. What needs no answer is sent along with the next question (`later` and `ask` in `src/db.rs`).
- No product stays locked while the disk writes. A voucher is saved first and confirmed only once it is on the disk. Whoever could have seen it earlier waits for the same moment (`src/unflushed.rs`), so nothing shown can disappear in a power cut.
- PostgreSQL guesses how many rows a step finds, and a wrong guess can turn milliseconds into seconds. It happened right after many rows were added (`look_again` in `src/bank.rs`) and with two conditions that nearly always agree (`recent_of_product` in `src/sales.rs`). Try new queries on a product with tens of thousands of sales, and once before `ANALYZE`.
- Reports, scans, vouchers and lists that take long have their own connections (`Db` in `src/db.rs`), so neither a report nor four people who write orders make a till wait for one. What reads a long history or many goods belongs to `list`, not `read`.

## Product lookups on 28 December

This separate comparison used release builds of `f5bfd3c` and the batched lookup on the same local PostgreSQL 18.7 database. The server, database and HTTP client shared a four-core CPU quota. PostgreSQL had 512 MiB of shared buffers and disk synchronization on. The database held a synthetic catalogue and stock for six shops, without years of sales. Only compare columns within this table.

| Request | Clients | Requests per run | Requests/s before → after | Median ms before → after | CPU time saved per request |
|---|---:|---:|---:|---:|---:|
| Scan one code | 8 | 5,000 | 1,191 → 1,197 | 6.3 → 6.2 | Within noise |
| Repeat a common name search | 6 | 1,500 | 514 → 598 | 11.0 → 9.3 | 20% |
| Vary the name search | 6 | 1,250 | 620 → 693 | 9.1 → 8.2 | 14% |
| Look up 30 products by number | 6 | 1,500 | 585 → 785 | 9.6 → 6.9 | 34% |
| Include stock in all shops | 6 | 750 | 453 → 655 | 12.9 → 8.8 | 36% |
| 500 products with stock in all shops | 2 | 60 | 35 → 86 | 53.5 → 21.4 | 58% |
| Match 100 exact codes | 1 | 150 | 27.6 → 161.9 | 33.2 → 5.8 | 78% |
| Match 20 names repeated five times | 1 | 50 | 11.1 → 83.3 | 91.2 → 12.2 | 84% |
| Match 100 different names per order | 1 | 12 | 5.9 → 19.2 | 168.0 → 44.1 | 63% |
| First page of the price list | 1 | 12 | 9.4 → 13.5 | 108.3 → 72.2 | 30% |

Each column gives the median of three runs per build, alternating which ran first. Each run started a fresh server and used persistent connections as an owner signed in to one shop. Each row had eight warm-up requests per client. CPU time includes the server and its PostgreSQL connections. Peak resident memory of the server alone across the entire run fell from 85.7 to 54.4 MiB.

There were 20,000 products. Every tenth code was a pack of six of the previous one. Pieces had five prices and 50 units in each shop. Packs had one price of their own. The names combined a grade, River, one of seven colours, Math and the product number. Searches used `river math` with or without a number. Starting at 1, each request advanced 47 places modulo 19,000. Batches used consecutive numbers, so successive orders could overlap. The repeated order used numbers 0 through 19. All orders asked for up to ten results per line.

On warm requests PostgreSQL logged 103 → 7 SELECTs for 100 codes and 205 → 9 for the repeated order, including sign-in checks. A single piece scan went from four to five SELECTs. The extra query travels with the other lookups. Scan throughput was effectively unchanged.

## Many tills asking together

Compared release builds of `2512df7` and the changes to copies, sales and session lookups. PostgreSQL 18.7, the server and a local HTTP client shared a four-core quota. PostgreSQL had 128 MiB of shared buffers and disk synchronization on. Each run began with a fresh copy of the same made-up database with 20,000 products, five prices apiece and 120,000 stock rows across six shops.

Each number is the median of three runs per build, alternating which went first. Clients used persistent connections and one signed-in owner. Peak memory is the server process alone, measured from its start through that row. The three copy rows shared a server after fetching all 40 pages once. The scan ran on the same server as `/me`. Each sale row had its own server.

| Request | Clients | Requests per run | Requests/s before → after | Median ms | 99th percentile ms | Peak MiB |
|---|---:|---:|---:|---:|---:|---:|
| Check a copy already up to date | 256 | 2,048 | 892 → 1,444 | 273 → 134 | 644 → 270 | 39.6 → 30.9 |
| Fetch the first page | 128 | 512 | 309 → 860 | 339 → 57 | 1,008 → 463 | 53.6 → 31.8 |
| Fetch pages in turn across all 40 cursors | 128 | 512 | 487 → 1,048 | 237 → 98 | 337 → 195 | 53.9 → 38.7 |
| Retry one saved 500-line sale | 200 | 200 | 73 → 82 | 1,463 → 1,621 | 2,718 → 2,430 | 109.9 → 51.4 |
| Ask who is signed in (`/me`) | 2,000 | 4,000 | 1,449 → 3,008 | 967 → 561 | 1,688 → 727 | 52.3 → 52.2 |
| Scan different product codes | 256 | 3,072 | 1,159 → 2,111 | 166 → 116 | 670 → 246 | 53.3 → 53.6 |
| Post different 10-line sales | 200 | 1,200 | 99 → 143 | 1,748 → 1,295 | 2,784 → 2,006 | 28.4 → 26.7 |

Timing varied considerably, even for scans, whose lookup did not change. The middle retry took longer. The clearest result for retries is memory. A separate burst of 500 retries per build also fell from 217.2 to 73.1 MiB. All replies in these runs succeeded. Every retry matched the original reply byte for byte. After each run the database had exactly 1,200 additional sales and request keys, 12,000 new lines, 12,000 fewer units and 1,200,000 more cents sold and paid.

To check the timing results, eight clients repeated each copy workload 1,024 times in total per run. Median CPU time per request across the server threads and their PostgreSQL connections fell from 4.35 to 1.18 ms for the first page and from 1.91 to 1.05 ms for an up-to-date copy. Each of the three runs after the change used less CPU than any of the three before for both requests. The unchanged scan varied from 1.20 to 2.30 ms across all six runs of 4,096 scans each. Small differences are hard to distinguish on this machine.

The server keeps one position per product and stock row (eight bytes each on this machine) so it can go straight to the next changes. It shares up to four encoded pages of at most 512 KiB each, for the same cursor and shop access, until the next refresh. Different pages still take turns being encoded. A waiting sale keeps the original request as compact JSON for comparison when retried.

A separate test used 3,000 different staff accounts across six shops, signing in 24 at a time. With 3,000 connections open, five rounds checked identity, product matches and shop visibility on a smaller catalogue of 3,000 products. All 15,000 reads passed. The server reached 199.1 MiB. This test measured neither simultaneous sign-ins nor 3,000 simultaneous sales.

## Selling while other tills retry

This comparison starts at the **after** version of the preceding test. For an ordinary sale the server now asks about the key with the session. A saved reply still requires the caller's shop and the original request fingerprint. A miss still has to win the unique key inside the transaction. A new sale takes one extra trip. It writes the locked shelves before taking the shop's voucher counter, then attaches the sale and line IDs to the movements. A refusal rolls everything back.

On the same four-core setup with disk synchronization on, each build ran four times, reversing which went first for each pair. Each run began from the same six-shop fixture with 1,201 sales. Each workload started a fresh server, signed in an owner and used persistent connections. The table gives medians across runs. Memory is peak resident memory of the server process. Timing varied enough that the small differences for new sales alone are inconclusive.

| Workload | Clients | Requests per run | Requests/s before → after | Median ms | 99th percentile ms | Peak MiB |
|---|---:|---:|---:|---:|---:|---:|
| Retry one saved 500-line sale | 200 | 200 | 100 → 296 | 1,263 → 504 | 1,950 → 668 | 51.5 → 31.8 |
| Sell 10 lines in one shop | 200 | 1,200 | 136 → 137 | 1,325 → 1,226 | 2,155 → 2,382 | 26.8 → 25.5 |
| Sell 10 lines across six shops | 200 | 1,200 | 278 → 291 | 661 → 621 | 1,081 → 1,166 | 27.4 → 29.6 |
| Sell the same 10 products in one shop | 100 | 600 | 111 → 120 | 795 → 776 | 1,388 → 1,113 | 23.5 → 22.9 |
| Mix new sales with large retries in one shop | 200 | 800 | 113 → 153 | 1,547 → 1,147 | 3,048 → 2,013 | 46.5 → 29.9 |

In the last row, 150 clients each posted four new 10-line sales and 50 each repeated the saved 500-line sale four times. Counting only new sales over the whole run, throughput rose from 85 to 115 per second. Their median fell from 1,531 to 1,167 ms and their 99th percentile from 3,017 to 2,007 ms. In every run the retries returned the original bytes. The database checks covered sales, amounts, receipts, keys, activity, stock and the movements for individual lines.

### 3,000 staff in six shops

A separate release run used 3,000 distinct staff accounts and 3,000 open connections. Sign-ins were staged 24 at a time. Each shop opened with 5,000 units of each of 240 products through stock adjustments. Each of 16 rounds sent one request per person. Groups rotated between sales of two to nine lines, expenses, returns, retries, deliberately changed requests, scans, identity checks, reports and reading back sales. All 48,000 requests gave the expected results, including 3,000 conflicts for changed bodies. None received `busy`.

Next all 3,000 posted a new one-line sale together. There were 937 `busy` replies. The clients retried with the same keys and all 3,000 sales finished in 8.15 seconds including those retries. Replaying all 3,000 again took 1.54 seconds. Across the mixed and burst rounds there were 54,000 logical requests in 61 seconds and the server peaked at 153.1 MiB. These are local measurements with a six-second queue timeout. They do not guarantee a production capacity.

The independent tally matched 9,000 sales, 35,928 sale lines, 71,862 units sold, 7,186,200 cents paid, 3,000 refunds and 3,000 expenses. It also checked each shop's totals and each product's remaining quantity and value, the stored answers, and the line IDs and costs of stock movements. The server's `check` printed `everything adds up`.

## Staff workflows on 29 December

This compares release builds of `d2b74fe` and `0adf958`. The [follow-up measurements in PR 166](https://github.com/Morris-Zin/embryo-lite/pull/166) use `0adf958` as their starting point for checkout and name searches. The client, server and PostgreSQL 18.7 shared a four-core quota on one machine. Each run started a new server and its own copy of the same database, with 512 MiB of PostgreSQL shared buffers and disk synchronization on. The synthetic data used the 20,000 products and six shops above, 10,000 customers, 108,000 opening stock balances and 130 sales. A staff account in one shop could see stock in all shops, its own sales and no costs.

The first two tables and the checkout figures use medians from six paired runs for timing and resident memory. The two builds took turns going first. Each refresh and price change was measured twice per run. For the first table and checkout, clients sent requests back to back on persistent connections after eight warm-ups each. CPU time comes from the server and its PostgreSQL connections, sampled from Linux process counters in 10 ms ticks. Small differences can fall within run-to-run variation. These are local measurements with short histories. A busy shop with years of sales and a slower disk can see different results.

**Checkout.** Six tills each rang up 150 baskets per run. For each basket they scanned three codes, searched for two products by name, checked stock for 30 products, looked up a customer by name or phone and posted the five items with the voucher shown. Every fifth basket included a look at the last 100 sales. Throughput went from 78.1 to 84.7 baskets a second, median time from 70.6 to 66.9 ms and the 95th percentile from 116.8 to 103.7 ms. CPU time per basket went from 34.0 to 31.8 ms and peak server memory from 34.8 to 30.9 MiB. CPU time per basket fell in all six pairs. Five of the six processed more baskets per second.

| Request | Clients | Requests | Requests/s | Median ms | 95th percentile ms | CPU ms/request | Change in bytes allocated |
|---|---:|---:|---:|---:|---:|---:|---:|
| Scan a code | 6 | 3,000 | 2,212.2 → 2,085.9 | 2.24 → 2.39 | 5.37 → 5.84 | 1.21 → 1.23 | −5% |
| Stock of 30 products in six shops | 4 | 850 | 1,033.5 → 1,162.5 | 3.12 → 3.17 | 6.87 → 6.65 | 2.34 → 2.38 | −20% |
| Search by product name | 4 | 800 | 970.6 → 1,009.5 | 3.03 → 3.42 | 8.41 → 7.65 | 2.50 → 2.35 | −37% |
| Match 100 different names | 1 | 22 | 25.7 → 23.8 | 34.98 → 38.32 | 56.10 → 57.60 | 40.91 → 43.86 | −78% |
| Last 100 sales | 4 | 500 | 603.5 → 750.5 | 5.71 → 4.66 | 12.26 → 10.18 | 4.28 → 3.57 | −59% |
| Last 1,000 sales | 2 | 80 | 68.5 → 124.8 | 26.66 → 12.84 | 48.07 → 26.61 | 26.38 → 14.94 | – |
| Open a one-line sale | 4 | 1,250 | 1,194.1 → 1,134.9 | 2.90 → 2.76 | 6.20 → 6.50 | 2.11 → 1.93 | +1% |
| Open a 100-line sale | 3 | 450 | 478.0 → 657.2 | 5.39 → 3.85 | 11.03 → 8.53 | 4.17 → 3.09 | −39% |
| Find a customer by name | 3 | 540 | 493.2 → 451.4 | 5.09 → 5.81 | 11.30 → 11.45 | 4.59 → 4.99 | −33% |
| Find a customer by phone | 3 | 510 | 493.2 → 541.7 | 5.43 → 4.89 | 10.12 → 9.56 | 5.08 → 4.29 | −9% |
| Post one line | 4 | 600 | 289.6 → 295.1 | 11.01 → 11.53 | 28.39 → 26.64 | 5.45 → 5.26 | −4% |
| Post five lines and show | 4 | 400 | 190.5 → 175.1 | 17.38 → 19.27 | 41.71 → 42.84 | 9.45 → 10.40 | −11% |
| Post 100 lines and show | 2 | 90 | 36.7 → 36.0 | 51.00 → 53.33 | 74.13 → 68.99 | 37.11 → 36.72 | −25% |
| Check for changes while fresh | 4 | 1,250 | 1,739.8 → 2,802.7 | 1.69 → 0.91 | 4.24 → 3.16 | 0.91 → 0.53 | – |

In the individual tests, product numbers advanced by 47 modulo 19,000, beginning at 1. Batches took consecutive numbers. Each line of a sale took one at the first price. The five-line and 100-line sales asked for the saved voucher with `show=true`. The client checked for a voucher in every such reply. The 1,000-sale list came after the sale posts, once there were enough sales. Each database passed `check` afterwards.

**Stock and prices.** The first computer fetched all of `/copy` in 39 pages. A second started from scratch while the same copy was still fresh. Then the first checked for changes, twice after five seconds with no changes and twice five seconds after a price edit that also affected a pack. Times cover the whole fetch and exclude the wait.

| Fetch | Elapsed ms | CPU ms | MB allocated |
|---|---:|---:|---:|
| First computer | 1142.4 → 427.0 | 1230 → 475 | 311.9 → 103.0 |
| Second computer | 106.6 → 55.3 | 85 → 40 | 258.3 → 39.3 |
| No change after five seconds | 80.9 → 69.1 | 110 → 105 | 28.0 → 18.1 |
| One price changed | 796.7 → 311.9 | 890 → 390 | 52.3 → 34.9 |

Peak resident memory of the server alone across the individual workloads, through the last price change, went from 99.5 to 67.7 MiB. The server keeps a position per product and stock row to find the next page. It shares unchanged product data and usually needs only two stock buffers during a refresh.

The allocation columns count bytes requested from the system allocator, including the full size of resized buffers, in a separate single-client run. They measure work over the request. Only some of that memory is in use at once. Matching 100 different names went from 25.5 to 5.5 MB per request. The server's peak live heap tracked in this run went from 31.5 to 24.2 MiB. A dash means no allocation count was taken.

**How much did the timing vary?** Some smaller requests looked slower in the first table. So both servers stayed up on separate copies of the database for a second test. The client alternated builds after each batch of one request type, reversing their order each round. It advanced through the product numbers between batches. These are medians of 12 rounds, with the same client counts as above.

| Request | Requests per batch | Requests/s | Median ms | CPU ms/request |
|---|---:|---:|---:|---:|
| Scan | 1,950 | 1,763 → 1,875 | 2.73 → 2.55 | 1.43 → 1.34 |
| Stock of 30 products | 540 | 838 → 874 | 3.89 → 3.94 | 2.81 → 2.74 |
| Search by product name | 670 | 860 → 812 | 3.95 → 4.10 | 2.63 → 2.69 |
| Match 100 different names | 26 | 36.5 → 38.3 | 24.59 → 23.70 | 24.23 → 25.00 |
| Open a one-line sale | 1,040 | 743 → 989 | 4.51 → 3.39 | 2.85 → 2.12 |
| Find a customer by name | 480 | 387 → 407 | 6.91 → 6.34 | 5.76 → 5.71 |
| Post one line | 340 | 241 → 266 | 14.01 → 12.74 | 6.54 → 5.88 |
| Post five lines and show | 245 | 179 → 201 | 18.71 → 17.19 | 10.53 → 9.06 |
| Post 100 lines and show | 48 | 54.6 → 57.7 | 34.33 → 31.15 | 27.50 → 24.69 |

Scans, customer name searches and posting five lines changed direction between tests. Product name searches took slightly longer at the median in both tests. Peak server memory for these shorter batches went from 44.5 to 45.4 MiB. The clearest savings were for the 1,000-sale list and full catalogue downloads, which used less CPU and finished sooner in every pair.

## Questions about years on 1 January

2.2 million made-up sales in three years, 11.3 million stock movements, 20,000 products and 5,000 customers. The program before and after took turns on the same database, on two processor cores that they shared with it. Medians of six answers each, in milliseconds. Every answer was the same.

| Question | Before | After |
|---|---:|---:|
| Stock ledger of the best seller (400,000 movements), three years | 4,800 | 27 |
| The same, one year | 1,153 | 38 |
| The same, one month | 174 | 18 |
| The same, one shop, three years | 2,671 | 25 |
| Stock ledger of an ordinary product, three years | 36 | 17 |
| Payments of a customer, by name or phone, three years | 1,142 to 1,215 | 5 |
| Sales of a customer, by name or phone, three years | 457 to 463 | 6 to 7 |
| Cash days of a year, six shops | 527 | 96 |
| Payments by a part of their number, one year | 423 | 431 |

Selling did not change: 16 tills saved 425 sales of ten lines a second before and 414 after, and one till took 5.3 ms before and 5.2 after (means of six turns each).

Old movements are added up in blocks of 500 (`move_blocks`), 19 MB for these three years. The upgrade makes them, in just under two minutes here. Later, whoever opens a ledger with 1,000 movements that are in no block has them added up right afterwards, up to 2,000 at a time, and the product cannot be sold for about 25 ms meanwhile. Searches for a word that cannot be a part of a voucher number start at the customers and the remarks. `embryo-lite check` adds the blocks up again, and took 131 instead of 84 seconds.

## Looking up the last selling price

The till asks `GET /products/{id}/recent-sales` to see what a product sold for. This is one of six lookups in `tests/busy/people.rs`. We have no count of real requests.

We compared release builds of `a3959bf` with and without the change on the same machine, each with its own copy of the data on PostgreSQL 18.7. One client alternated builds, reversing the order each round, with a persistent local HTTP connection to each. Times include reading the full response. Every pair had to give the same JSON. These measurements use fixed pack links. The tests cover cases where changing a link used to hide a sale. Both builds predate the later changes to the ledger and returns on main. Some runs shared the machine with compilation or tests. The timings apply to these fixtures and this machine.

**Made-up history.** Six shops, 5,000 customers, 2,000 codes and 600,000 vouchers at 550 per day, inserted directly for timing. Only the data for the lookup was loaded. For voucher `i` from 1 to 600,000 use shop `1 + i % 6` and customer `1 + (17 * i) % 5000`. If `i % 5 < 2`, sell code `5 + i % 1996`. Otherwise sell a pack of 24, 12 or 6 on multiples of 10007, 1009 or 101 respectively, taking the first match. Sell one piece on the rest. For five-line sales add codes `5 + (17 * i + 47 * j) % 1996` for `j` from 1 to 4. All three packs draw on the same stock as the piece. Of the 60,000 sales from that stock in shop 1, only six were packs of 24.

**One line per sale.** One comparison, three warm-ups, then 21 requests per build for each case. The owner sees the whole history of shop 1. The clerk sees their own sales there within 30 days.

| Code and reader | Median ms before → after | 95th percentile ms before → after |
|---|---:|---:|
| Piece, owner | 4.63 → 3.90 | 8.99 → 6.62 |
| Pack of 6, owner | 28.93 → 7.16 | 40.26 → 13.29 |
| Pack of 12, owner | 181.26 → 7.83 | 312.73 → 12.45 |
| Pack of 24, owner | 572.74 → 8.32 | 947.22 → 14.58 |
| Pack of 6, owner across shops | 11.71 → 9.94 | 44.05 → 24.17 |
| Piece, clerk | 4.26 → 5.84 | 10.60 → 10.10 |
| Pack of 6, clerk | 13.01 → 4.18 | 55.83 → 9.15 |
| Pack of 12, clerk | 16.96 → 6.47 | 39.45 → 15.98 |
| Pack of 24, clerk | 12.38 → 3.71 | 26.15 → 8.59 |

**Five lines per sale.** The same procedure on three million sale lines. In a preliminary run during compilation, the earlier build exceeded the ten-second statement timeout. We then read both copies of the sale lines and stock movements to warm the cache and repeated the comparison after the other work stopped. The table covers that completed run.

| Code and reader | Median ms before → after | 95th percentile ms before → after |
|---|---:|---:|
| Piece, owner | 5.41 → 4.15 | 10.09 → 7.37 |
| Pack of 6, owner | 50.37 → 5.40 | 88.52 → 21.13 |
| Pack of 12, owner | 895.04 → 10.09 | 1,346.08 → 24.14 |
| Pack of 24, owner | 1,920.36 → 6.37 | 2,757.03 → 14.75 |
| Pack of 6, owner across shops | 18.09 → 11.72 | 25.70 → 19.06 |
| Piece, clerk | 43.40 → 7.04 | 61.62 → 12.92 |
| Pack of 6, clerk | 30.50 → 6.94 | 55.11 → 19.98 |
| Pack of 12, clerk | 31.81 → 5.27 | 52.87 → 16.24 |
| Pack of 24, clerk | 29.09 → 5.27 | 41.35 → 13.52 |

**Mixed lookups.** Draw 1,050 lines with replacement from the five-line sales in shop 1 (Python Random, seed 47). Look up each line’s code once per build, alternating as above. Discard the first 50. This weights codes by the number of times they sold.

| Reader | Median ms before → after | 95th percentile ms before → after |
|---|---:|---:|
| Owner | 7.729 → 7.571 | 18.64 → 17.11 |
| Clerk | 6.263 → 5.663 | 43.02 → 13.44 |

**Costs.** The extra index used 38 MiB for 600,000 lines and 198 MiB for three million lines when maintained during loading. Allow time and space to build it during upgrade. On the one-line history the client then posted sales, 200 per build after 20 warm-ups at each size.

| Lines posted | Median ms before → after | 95th percentile ms before → after |
|---|---:|---:|
| 1 | 7.798 → 8.723 | 17.581 → 19.003 |
| 10 | 10.655 → 12.72 | 19.959 → 27.872 |

The biggest gains come when few movements for shared stock belong to the requested code. The shop filter happens on the sale. A code sold often elsewhere but rarely here can take longer to find. Across shops the query can repeat that work per shop. Owner requests use the list queue so a slow lookup does not occupy a till reader.
