# Embryo Lite

A small, fast back office server for a group of retail and wholesale shops. One program and one PostgreSQL database cover sales, returns, receipts, purchases, transport costs, expenses, stock and branch profit.

It is written in Rust with Axum and needs PostgreSQL 18. There is no cache or worker to run.

## Try it

With PostgreSQL 18 running on the same machine:

```bash
createuser embryo && createdb --owner embryo embryo
cargo build --release
export EMBRYO_DB='postgresql://embryo@localhost/embryo'
echo 'a-long-password' | ./target/release/embryo-lite create-owner owner
./target/release/embryo-lite serve
```

The server listens on `127.0.0.1:8088`. Change that with `EMBRYO_BIND`. `EMBRYO_DB` is the address of the database, with `:password` after the user name if it has one.

## Commands

| Command | What it does |
|---|---|
| `serve` | Runs the server |
| `create-owner <username>` | Creates the tables if there are none, and the one owner account |
| `reset-password <username>` | Sets a new password and signs that person out |
| `import products\|customers\|suppliers\|sellers <file.csv>` | Adds every row, or none if any row is wrong. `sellers` says which suppliers sell goods that were never bought here |
| `import stock <shop code> <file.csv>` | Adds opening stock for one shop |
| `import debts <shop code> <file.csv>` | Adds what customers already owed one shop, a row for each unpaid voucher |
| `import ahead <shop code> <file.csv>` | Adds what customers had paid ahead in one shop, a row for each customer |
| `import old-sales <shop code> <file.csv>` | Adds what one shop sold with the program it used before, only for looking up |
| `import people\|attendance\|arrivals\|owed-goods\|photos <file.csv>` | Brings over what the shops still work with from the program they used before. The same file can come again |
| `import changes\|brought <file.csv>` | For shops that went back to that program for a while and come here again |
| `import old-purchases <shop code> <file.csv>` | The same for what the shop bought |
| `import old-records <file.csv>` | The same for expenses, moved money and transfers of all shops |
| `remove-old-sales\|remove-old-purchases <shop code> <from> <to>` | Takes out what files brought in for these days of a shop, such as after a file for the wrong shop |
| `remove-old-records <kind> <shop code> <from> <to>` | The same for records of one kind |
| `import supplier-debts <shop code> <file.csv>` | Adds what one shop already owed its suppliers, a row for each unpaid voucher |
| `upgrade` | Brings the database of an older version to this one, with everything in it, or changes nothing. See [Moving to a newer version](docs/deploy.md#moving-to-a-newer-version) |
| `check` | Recalculates every total from the vouchers and reports differences |
| `save-photos <folder>` | Writes the photos that the folder does not have yet, for a backup |
| `restore-photos <folder>` | Puts photos that the database lost back from that folder, and names those that are missing or damaged there |

CSV columns are listed in [the API guide](docs/api.md#csv-files).

## How it stays correct

- Money is whole cents and quantities are whole units. No amount is stored as a decimal fraction.
- Every voucher is one database transaction, written to disk before the reply is sent.
- Every voucher needs an `Idempotency-Key`. Sending it again after a lost reply returns the first answer and posts nothing.
- The oldest goods in a shop leave first, at what they cost. The last unit out takes whatever value is left, so rounding never piles up.
- Undoing a wrong purchase replays the product's history in every shop, so each branch's profit comes out as if the mistake was never made.
- Vouchers that touch different products are saved side by side. Those that share a product take turns, so no sale works from an old quantity or cost.
- Rights are read again inside each write, so removing someone's access takes effect at once.

The tests include a randomised comparison with a separately written model (`tests/model.rs`), twelve tills changing the same goods at once (`tests/together.rs`), and a server that is killed in the middle of posting sales (`tests/crash.rs`).

Each test makes a database of its own and drops it again. `EMBRYO_TEST_DB` names a server where that is allowed:

```bash
EMBRYO_TEST_DB='postgresql://embryo@localhost/postgres' cargo test
```

## Learn more

- [API guide](docs/api.md)
- [The web app](web/README.md)
- [Running it on a server](docs/deploy.md)
- [A second server that takes over](docs/standby.md)
- [Measured speed and memory](docs/performance.md)
- [What is proven, tested and still open](docs/verification.md)
- [Rules of accounting, and how each is checked](docs/accounting.md)
- [Adding something that changes the books](docs/safe-changes.md)

## Licence

No licence is granted. The code is published for review only. All rights are reserved.
