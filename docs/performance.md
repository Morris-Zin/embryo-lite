# Measured speed and memory

Measured with a release build held to two processor cores. The database held 329,400 sales with about 2 million sale lines, 20,000 products and 5,000 customers. The file was 306 MB. The load came from the same machine on two other cores, so network time is not included. A rented server will give different numbers, mainly for posting, which waits for its disk.

## Memory

| State | Memory |
|---|---|
| Just started | 13 MB at most |
| After the load below | 31 MB |
| 300 connections at once | 40 MB |

## A busy day

50 sales of 10 lines, 300 scans, 30 name searches and 10 reports every second, all at once:

| Request | Half are faster than | 95% are faster than |
|---|---|---|
| Post a 10-line sale | 2.2 ms | 6.2 ms |
| Scan a product | 0.9 ms | 2.4 ms |
| Search products by name | 5.3 ms | 7.1 ms |
| Today's report | 3.4 ms | 6.2 ms |

## The limit

One kind of request at a time, as fast as the load tool could send:

| Request | Per second |
|---|---|
| Post a 10-line sale | 466 |
| Scan a product | 14,297 |
| Search customers by name | 2,866 |
| Search products by name | 472 |
| Today's report | 901 |
| Profit for one month, all shops | 11 |

`check` took 20 seconds and `backup` 16 seconds on this database.
