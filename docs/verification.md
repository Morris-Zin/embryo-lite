# What is proven, tested and still open

Three words are used strictly here. **Proved** means for every value within the limits given. **Tried in full** means every case of a stated size. **Tested** means the cases that were run, and no more.

All of it uses made-up shops. None of it says that a rule is the right one for a shop. It says that the program follows the rules in [the API guide](api.md). [The rules of accounting](accounting.md) has those for money and goods in plain words. The sizes below are those of the long runs made on 24 December 2026. What GitHub repeats is smaller, and [listed at the end](#running-it).

## Money and cost

| What | How sure | Where |
|---|---|---|
| Sharing an amount gives every part its share, less than one cent off, and never loses or adds a cent. Shares in whole kyat follow the same rule, counted in kyat. Returns of a line add up to the line. When an amount is split over lines, the leftover cents are never more than the lines that lost some | Proved for whole numbers of any size | `proofs/share.smt2` |
| That division never overflows, up to the largest stock value the program accepts and for any quantity | Proved | `src/proofs.rs` |
| Quantity times price, and packs times pieces, are exact or refused. Packs of up to 10,000 pieces | Proved | `src/proofs.rs` |
| The oldest goods leave first, goods sold below zero get their real cost later, and every cent is accounted for | Tried in full: 3.4 million histories of up to five steps, with up to 4 units and 4 cents a step, against a second and simpler version of the rule | `src/layers_every_case.rs` |
| When goods leave or come in, no cent of their cost is lost, also below zero | Proved on the program's own code. Goods that leave: of two ages, with simpler steps in place of `add` and of those that divide. Goods below zero: of one age, and there `take` is replaced by a simpler step too, and the cost that is assumed can be any | `src/layers_proofs.rs` |
| What a shop has and is owed, less what it owes, is what it began with and what it earned | Proved for the rule of each kind of voucher. Tested in the program: 100 runs of 150 random steps in three shops | `proofs/books.smt2`, `tests/accounting.rs`, and `embryo-lite check` |
| The rest of splitting transport and discounts over lines: it adds up, and every line is less than one cent off | Tried in full for four lines with weights up to 6 and amounts up to 12 cents | `src/layers_every_case.rs` |
| A correction, return or undone purchase on a later day costs the same as on the day itself, and never changes the sales, returns or costs of a day that is over | Tested: 5,938 vouchers in random order, with nights in between | `tests/days.rs` |
| One difference found on the shelf is never corrected twice | Tried in full: every order of four steps, out of six kinds of step, one after the other | `tests/shelf.rs` |

## Recent sale prices

Run `z3 proofs/recent_sales.smt2`. Each of the five pairs should print `unsat` for a proof and `sat` for a counterexample.

For one sold code in one shop, sorting by sale id (`sales.id`) and then line id gives the same order as sorting by stock movement id. [The model](../proofs/recent_sales.smt2) proves this for any pair of lines under these assumptions.

- Sequence values rise in allocation order. The schema uses the default sequence cache of one.
- Sales in a shop wait for the same counter before allocating a sale id. They hold it through commit.
- Within a voucher, `SAVE_SALE` inserts lines in input order and movements in line id order.

Two shops can finish in the opposite order. The model gives an example and proves that a line in the first N must be in the first N of its own group. The query takes the first N direct sales and the first N pack lines per shop, then merges them by movement id. The API test puts the last movement of one sale after another shop's movements to exercise this case.

The last pair checks that the two groups cover each sold line exactly once, assuming one movement per line with the stock code that `SAVE_SALE` records. The direct lookup needs to exclude movements for packs. Otherwise selling a box could also show up as a sale of one piece. The API test checks the pack index entry count after both kinds of sale.

The model also checks the minimum used to stop reading older sales. It assumes that the query visits each visible day and returns its lowest sale id. An offline sale can make the oldest day the wrong place to stop. A pack sold under one piece code and then unlinked can make a search by today's stock miss a line.

With `with_old=true`, merging live lines into the imported ones in date order can only push an imported line further down the list. The model checks that reading 30 imported lines is sufficient. It also shows why the [300-line window](api.md) matters. One sale today followed by 300 lines entered late for yesterday can leave today's sale out of the result. The window is part of the existing contract.

`tests/together.rs` checks the order against actual movements after concurrent writes. `tests/api.rs` compares the route with the posted lines across 16 pairs of link states, two shops, customer filters and different rights. `tests/old_sales.rs` checks repeated imports spanning 1 to 33 days alongside live sales. These tests exercise the database and routes outside the model.

## Two people at the same moment

`tests/overlap.rs` stops one change before each message it sends to the database. It lets a second one run in between, and lets the first one finish. The books, and what both people were told, must be the same as if one had come after the other. It takes every kind of change in `changes()` in `tests/common/lab.rs`, one example of each, and each of them with every other.

- When the second one neither ends nor visibly waits within 0.3 seconds, the first one goes on. The test counts these as unclear. The server itself makes them wait when the first one is saved but not on the disk yet.
- Not compared: internal numbers and which rows they link, times, stored replies, and the answer to a cash count.
- Both changes are right here, and the program puts them in a row. When someone acts on a screen that a colleague has made old, that is not enough. See [below](#acting-on-an-old-screen).
- This covers two at a time. `tests/together.rs` tests twelve tills at once, but only as it happens to fall.

## Acting on an old screen

Two people can each do something that is allowed, one after the other, and still harm the shop together, because the second one has not seen what the first one did. So whoever acts on something they read sends what they read. If it is no longer so, nothing is saved and the answer says what is true now. [Safe changes](safe-changes.md) has the rules for new code.

| What happened | How sure |
|---|---|
| Goods were sold between counting a shelf and saving the count | Tried in full: every order of four steps, with counting and saving apart (`tests/shelf.rs`) |
| Two people correct the same stock, write down the same part payment, or take back the same goods | Tested (`tests/people.rs`) |
| Two people enter one delivery as a purchase, or sell one order | Tested (`tests/people.rs`) |
| A window that was open for a while would undo what a colleague changed in the same record, such as a price or a right that was taken away | Tested for each kind of record (`tests/people.rs`) |
| A new route forgets all this | A test reads the list of routes. Each needs a key, a version, or a written reason (`tests/rights.rs`) |

A till that sells offline cannot notice in time, so the owner is told instead.

Two people who both type in the same expense look like two expenses. No program can tell.

## When something breaks

| What breaks | What was checked | How sure |
|---|---|---|
| The connection to the database, before and after every message of the same kinds of change. Not cut: messages that only prepare a statement, and the connection that checks who is signed in | Sent again, the change is there once: not lost, not twice, not half | Tried in full for one example of each kind (`tests/faults.rs`) |
| The same cuts in the middle of whole stories: buy on credit, pay a part, bring goods back, close the day. Also a lost answer, a restart, and somebody else's work in between | The books equal those of the same story on a day without trouble | Every message of 15 stories tried, and mixed stories by chance (`tests/journeys.rs`) |
| Absurd input: one or more things in a right request become something that nobody should send | No fault of the server, no trace of what was refused, nothing twice, everything adds up, every list still opens | Tested by chance for every change in `changes()` (`tests/hostile.rs`) |
| The server is killed in a rush of sales | Every confirmed sale is there once | Tested (`tests/crash.rs`) |
| PostgreSQL is killed in a rush of sales, five times, and keeps in memory what it can | Every sale that was confirmed, or seen in a list, is there right after the restart, and once | Tested (`tests/crash.rs`) |
| About 80 people in six shops do every kind of everyday work at once, some of them wrongly, while answers get lost and the server is killed | Stock, drawers, debts, reports and the value of all goods are what a second set of books says, which hears only what was accepted | Tested (`tests/busy`). Its first lines say how to make the day longer and heavier |
| Somebody looks while a sale is not on the disk yet | They wait, or see the books without it | Tried at every step of a sale (`tests/faults.rs`) |

### Kinds of change that are neither cut nor overlapped

`NOT_IN_THE_LAB` in `tests/rights.rs` names their routes, with the reasons. The ordinary tests cover these, without cuts or overlaps at chosen steps. A new route that changes something needs an example or a line on that list, or that file fails. A new kind of change on a route that already has an example is not noticed: whoever writes it has to add the example.

## Who may see and do what

`tests/rights.rs` asks every route as someone without each right, with only the rights it needs, with none, as the owner and as a stranger. Any answer but "forbidden" counts as allowed, also "not found". It reads the list of routes from the program, so a new one cannot be forgotten.

It also makes two groups of shops that differ in one secret only. Someone who may not know the secret asks everything there is to ask, with many filters, and tries changes. Every answer must be the same in both. The secrets are what another shop earned and when its people came, what goods cost, what a colleague sold, what should be in the drawer, and what people are paid.

Some rights give a secret away on purpose, so the person in the test does not have them:

| Secret | Taken away |
|---|---|
| Another shop, and what people are paid | None. The person has every right that staff can have |
| Costs | `can_see_costs`, `can_see_profit`, `can_pay_suppliers` |
| A colleague's sales, and the drawer | `can_see_all_vouchers`, `can_see_ledger`, `can_see_totals`, `can_see_profit` |

Times at which something was entered or read are not compared. Two answers are left out, because they are meant to tell a little: finding a sale by its number, and what a customer owes. `can_check_bank` shows the electronic payments of every shop, which is meant too.

## Still open

- No proof covers the whole program. The database statements are tested, not proved.
- The kinds of change named above, cut or overlapping at chosen steps.
- Three or more changes at once, stopped at chosen steps.
- A power cut on the real server. A killed PostgreSQL loses what it had in memory, but not what the computer had. Saving through a power cut depends on PostgreSQL's `fsync`, which must stay on, and on a disk that does not lie about it.
- A broken disk, and a wrong clock on the server.
- How long an answer takes can tell something too. That was not measured.
- The app on the shop's computer, printers and scanners.
- Whether the results match the shops' old program. Only real vouchers can show that.

## Running it

| | GitHub, every time | Long run |
|---|---|---|
| Histories of goods, rights, sales not on the disk yet | All | The same |
| Connection cuts, killed PostgreSQL | All | The same |
| Overlaps | A fortieth, another one each time | All |
| Shelf | Orders of three steps | Four steps |
| Whole stories with trouble | 12 mixed ones | 100, and every cut in each of the 15 |
| Absurd input | 1,500 requests | As many as you like: 250 a second on 4 cores |
| Later days | 8 runs of 90 steps | 100 runs |
| The whole books | 8 runs of 150 steps | 100 runs |
| Proofs | None | All |

```bash
cargo test --test faults --test overlap -- --ignored   # about an hour on 4 cores
OVERLAP_PART=2/40 cargo test --test overlap -- --ignored
cargo test --test crash -- --ignored                   # needs docker
JOURNEYS_RUNS=100 cargo test --test journeys -- --include-ignored   # every cut: 7 minutes
HOSTILE_ASKS=100000 cargo test --test hostile
DAYS_SEEDS=100 cargo test --test days
SHELF_STEPS=4 cargo test --test shelf
ACCOUNTING_SEEDS=100 cargo test --test accounting
z3 proofs/share.smt2                                   # "unsat" six times
z3 proofs/books.smt2                                   # "unsat" 17 times
cargo kani -Z stubbing                                 # Kani 0.69
```

Run the proofs again after changing `money.rs`, `layers.rs` or `links.rs`.
