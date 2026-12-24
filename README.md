# Embryo Lite

A small, fast back office server for a group of retail and wholesale shops. One program and one database file cover sales, returns, receipts, purchases, transport costs, expenses, stock and branch profit.

It is written in Rust with Axum and SQLite. There is no separate database server, cache or worker to run.

## Try it

```bash
cargo build --release
echo 'a-long-password' | ./target/release/embryo-lite create-owner owner
./target/release/embryo-lite serve
```

The server listens on `127.0.0.1:8088` and keeps its data in `embryo.db`. Change these with `EMBRYO_BIND` and `EMBRYO_DB`.

## Commands

| Command | What it does |
|---|---|
| `serve` | Runs the server |
| `create-owner <username>` | Creates the database if there is none, and the one owner account |
| `reset-password <username>` | Sets a new password and signs that person out |
| `import products\|customers\|suppliers <file.csv>` | Adds every row, or none if any row is wrong |
| `import stock <shop code> <file.csv>` | Adds opening stock for one shop |
| `backup <new file>` | Copies the live database and checks the copy |
| `upgrade` | Brings an older database up to date and stops. `serve` does this too |
| `check` | Recalculates every total from the vouchers and reports differences |

CSV columns are listed in [the API guide](docs/api.md#csv-files).

## How it stays correct

- Money is whole cents and quantities are whole units. No amount is stored as a decimal fraction.
- Every voucher is one database transaction, written to disk before the reply is sent.
- Every voucher needs an `Idempotency-Key`. Sending it again after a lost reply returns the first answer and posts nothing.
- The oldest goods in a shop leave first, at what they cost. The last unit out takes whatever value is left, so rounding never piles up.
- Undoing a wrong purchase replays the product's history in every shop, so each branch's profit comes out as if the mistake was never made.
- Rights are read again inside each write, so removing someone's access takes effect at once.

The tests include a randomised comparison with a separately written model (`tests/model.rs`) and a test that kills the running server in the middle of posting sales (`tests/crash.rs`).

## Learn more

- [API guide](docs/api.md)
- [Running it on a server](docs/deploy.md)
- [Measured speed and memory](docs/performance.md)

## Licence

No licence is granted. The code is published for review only. All rights are reserved.
