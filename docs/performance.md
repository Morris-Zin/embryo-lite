# Measured speed and memory

Measured with a release build held to two processor cores. The database held 329,400 sales with about 2 million sale lines, 20,000 products and 5,000 customers. The file was 323 MB. The load came from the same machine on two other cores, so network time is not included. A rented server will give different numbers, mainly for posting, which waits for its disk.

## Memory

| State | Memory |
|---|---|
| Just started | 13 MB at most |
| After the load below | 37 MB |
| 300 connections at once | 47 MB |

## A busy day

50 sales of 10 lines, 300 scans, 30 name searches and 10 reports every second, all at once:

| Request | Half are faster than | 95% are faster than |
|---|---|---|
| Post a 10-line sale | 2.2 ms | 4.4 ms |
| Scan a product | 0.9 ms | 1.4 ms |
| Search products by name | 5.7 ms | 7.5 ms |
| Today's report | 2.8 ms | 5.3 ms |

## The limit

One kind of request at a time, as fast as the load tool could send:

| Request | Per second |
|---|---|
| Post a 10-line sale | 430 |
| Scan a product | 14,483 |
| Search customers by name | 2,431 |
| Search products by name | 346 |
| Today's report | 915 |
| Profit for one month, all shops | 11 |

Undoing a wrong purchase of the busiest product, with 58,684 stock movements, took 0.6 seconds. Other vouchers wait during that time.

`check` took 40 seconds and `backup`, which includes it, 42 seconds. Selling continues while they run.
