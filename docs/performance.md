# Measured speed and memory

Measured with a release build held to two processor cores. The database held 329,400 sales with about 2 million sale lines, 20,000 products and 5,000 customers. The file was 323 MB. The load came from the same machine on two other cores, so network time is not included. A rented server will give different numbers, mainly for posting, which waits for its disk.

## Memory

| State | Memory |
|---|---|
| Just started | 13 MB at most |
| After the load below | 40 MB |
| 300 connections at once | 41 MB |

## A busy day

50 sales of 10 lines, 300 scans, 30 name searches and 10 reports every second, all at once:

| Request | Half are faster than | 95% are faster than |
|---|---|---|
| Post a 10-line sale | 2.4 ms | 4.8 ms |
| Scan a product | 0.9 ms | 1.9 ms |
| Search products by name | 6.4 ms | 9.4 ms |
| Today's report | 6.6 ms | 10.2 ms |

## The limit

One kind of request at a time, as fast as the load tool could send:

| Request | Per second |
|---|---|
| Post a 10-line sale | 611 |
| Scan a product | 12,407 |
| Search customers by name | 2,649 |
| Search products by name | 361 |
| Today's report | 208 |
| Profit for one month, all shops | 5 |

Undoing a wrong purchase of the busiest product, with 58,684 stock movements, took 0.6 seconds. Other vouchers wait during that time.

The load test had posted thousands of sales on that one day, far more than a real day holds, which slows the reports about today.

`check` took 47 seconds and `backup`, which includes it, a little longer. Selling continues while they run. Upgrading this database from the version before took 10 seconds, including the copy it keeps.
