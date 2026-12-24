# What is proven, tested and still open

Three words are used strictly here. **Proved** means for every value within the limits given. **Tried in full** means every case of a stated size. **Tested** means the cases that were run, and no more.

All of it uses made-up shops. None of it says that a rule is the right one for a shop. It says that the program follows the rules in [the API guide](api.md).

## Money and cost

| What | How sure | Where |
|---|---|---|
| Sharing an amount gives every part its share, less than one cent off, and never loses or adds a cent. Returns of a line add up to the line | Proved for whole numbers of any size | `proofs/share.smt2` |
| That division never overflows, up to the largest stock value and quantity the program accepts | Proved | `src/proofs.rs` |
| Quantity times price, and packs times pieces, are exact or refused. Packs of up to 10,000 pieces | Proved | `src/proofs.rs` |
| The oldest goods leave first, goods sold below zero get their real cost later, and every cent is accounted for | Tried in full: 3.4 million histories of up to five steps, with up to 4 units and 4 cents a step, against a second and simpler version of the rule | `src/layers_every_case.rs` |
| Splitting transport and discounts over lines | Tried in full for four lines and small amounts | `src/layers_every_case.rs` |
| A correction, return or undone purchase on a later day costs the same as on the day itself, and never changes the sales, returns or costs of a day that is over | Tested: 4,861 vouchers in random order, with nights in between | `tests/days.rs` |
| One difference found on the shelf is never corrected twice | Tried in full: every order of four out of six steps, one after the other | `tests/shelf.rs` |

## Two people at the same moment

`tests/overlap.rs` stops one change before each message it sends to the database. It lets a second one run in between, and lets the first one finish. The books, and what both people were told, must be the same as if one had come after the other. It takes every kind of change with every other kind, one example of each.

This covers two at a time. `tests/together.rs` tests twelve tills at once, but only as it happens to fall.

## When something breaks

| What breaks | What was checked | How sure |
|---|---|---|
| The connection to the database, before and after every message of 49 kinds of change | Sent again, the change is there once: not lost, not twice, not half | Tried in full for one example of each kind (`tests/faults.rs`) |
| The server is killed in a rush of sales | Every confirmed sale is there once | Tested (`tests/crash.rs`) |
| PostgreSQL is killed in a rush of sales, five times, and keeps in memory what it can | Every sale that was confirmed, or seen in a list, is there once | Tested (`tests/crash.rs`) |
| Somebody looks while a sale is not on the disk yet | They wait, or see the books without it | Tried at every step of a sale (`tests/faults.rs`) |

## Who may see and do what

`tests/rights.rs` asks every route as someone without each right, with only the rights it needs, with none, as the owner and as a stranger. It reads the list of routes from the program, so a new one cannot be forgotten.

It also makes two groups of shops that differ in one secret only. Someone who may not know the secret asks everything there is to ask, with many filters, and tries changes. Every answer must be the same in both. The secrets are what another shop earned and when its people came, what goods cost, what a colleague sold, what should be in the drawer, and what people are paid.

Two answers are left out, because they are meant to tell a little: finding a sale by its number, and what a customer owes. `can_check_bank` shows the electronic payments of every shop, which is meant too.

## Still open

- No proof covers the whole program. The database statements are tested, not proved.
- Three or more changes at once, stopped at chosen steps.
- A power cut on the real server. A killed PostgreSQL loses what it had in memory, but not what the computer had. Saving through a power cut depends on PostgreSQL's `fsync`, which must stay on, and on a disk that does not lie about it.
- A broken disk, and a wrong clock on the server.
- How long an answer takes can tell something too. That was not measured.
- The app on the shop's computer, printers and scanners.
- Whether the results match the shops' old program. Only real vouchers can show that.

## Running it

`cargo test` runs all but the long ones. GitHub also runs the long ones, with a different twentieth of the overlaps each time.

```bash
cargo test --test faults --test overlap -- --ignored   # about an hour on 4 cores
OVERLAP_PART=2/20 cargo test --test overlap -- --ignored
cargo test --test crash -- --ignored                   # needs docker
DAYS_SEEDS=100 cargo test --test days
SHELF_STEPS=4 cargo test --test shelf
z3 proofs/share.smt2                                   # "unsat" six times
cargo kani                                             # Kani 0.69
```

Run the proofs again after changing `money.rs` or `links.rs`. GitHub does not.
