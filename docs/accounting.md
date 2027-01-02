# Rules of accounting

What the books follow, in plain words, and how each rule is checked. All amounts are made up. [The API guide](api.md) has the details of each voucher.

**Proved** means for every amount within the limits, by a program that looks for an exception and finds none. **Tried in full** means every case of a stated size. **Tested** means the cases that were run. Where a proof is about the rule and not about the program, the table says so.

## The books balance

What a shop has is always what it began with and what it earned:

> goods + money + what customers owe + what suppliers owe the shop − what the shop owes suppliers − what customers paid ahead
> = what it began with + what came from other shops and the owner + profit

An example. Shop A begins with nothing. The owner puts in 10,000. It buys 10 pens for 5,000, pays 300 for transport, and sells 4 pens for 3,200, of which the customer pays 2,000.

| It has | | It comes from | |
|---|---|---|---|
| 6 pens at 530 | 3,180 | The owner | 10,000 |
| Money: 10,000 − 5,000 − 300 + 2,000 | 6,700 | Profit: 3,200 − 4 × 530 | 1,080 |
| The customer owes | 1,200 | | |
| Together | 11,080 | Together | 11,080 |

If one of the two sides is different by a cent, some voucher lost money or made some up.

| Rule | How sure |
|---|---|
| Every kind of voucher, and undoing it, changes both sides by the same | Proved for the rule, for amounts of any size (`proofs/books.smt2`). Tested in the program: random vouchers of 30 kinds, with the sums of all shops together taken from the reports after each of them (`tests/accounting.rs`) |
| Each single shop balances too | Tested after the same vouchers, and after one example of every kind of change the server knows, but with what `embryo-lite check` adds up from the tables and not with the reports. `check` does the same for the real books |
| A refused voucher changes nothing in these sums | Tested (`tests/accounting.rs`) |
| A report for several days is the sum of its days, and the profit report and the drawers, the bank and the box tell of the same money | Tested (`tests/accounting.rs`) |

This finds money that is lost or made up. It does not find a voucher that is wrong in a balanced way, such as a cost taken from the newest goods and not from the oldest. The rules below are for that.

## What goods cost

| Rule | Example | How sure |
|---|---|---|
| Goods cost what was paid for them after discounts, and their part of the transport, which is shared by pieces. Free goods make the others cheaper | 10 for 5,000 and 300 for transport are 530 each | Tested (`tests/model.rs`, `tests/purchases.rs`) |
| In each shop the oldest goods are sold first. Each shop has its own line of goods | 5 at 100 and 5 at 120: selling 6 costs 620 | Tried in full for 3.4 million short histories (`src/layers_every_case.rs`), and tested against a second calculation (`tests/model.rs`) |
| When goods leave, their cost leaves with them. Nothing is lost or added | The 4 left are worth 480 | Proved on the program's own code, for goods of two ages in any quantity and of any value (`src/layers_proofs.rs`) |
| Goods sold before they were entered are taken to cost what the newest goods cost. Once they are entered, the difference is booked that day | Sold at 100, then entered at 110: 10 less profit | Proved for goods of one age: whatever cost they are taken to have, no cent is lost, and the difference is worked out right. Simpler steps stand for some of the program's own there. Which cost is taken is tried in full for the short histories. That it is booked, and on which day, is tested |
| Goods that are sold before anybody ever entered a cost of them are taken to cost the usual part of their list price: the middle one of at least five goods in their group. Without five, or if the middle one costs more than its price, they are taken to cost what they were sold for, so they earn nothing yet. Each sale keeps its estimate, and no other goods get it | List price 1,000, and the group usually costs 70 of 100. One sold at 900 costs 700. Entered next month at 650: that month gets 50 more, this one stays | Tested (`tests/estimates.rs`) |
| Goods that come back have the cost at which they were sold, or their real one if they were sold before they were entered and came in since | | Tested (`tests/model.rs`, `tests/returns_after_cover.rs`) |
| Goods sent to another shop keep their cost and their order. Nobody earns anything by it | | Tested. `check` adds it up |
| Undoing a purchase leaves the cost of everything as if it had never been entered. The difference is booked today | | Tested. See [the exception](#what-is-only-nearly-right) |
| Broken goods are a loss on the day they come back, for the shop that sold them. If they turn out fine, they are a gain on that day, for the shop that gets them | | Tested |
| Goods that are missing in a count are a loss at cost on the day of the count, and goods that are found are a gain | | Tested |

## Sales, debts and money

| Rule | Example | How sure |
|---|---|---|
| A sale counts on its day, also when nobody paid yet. Money counts on the day it comes | Sold for 3,200 on Monday, 1,200 of it paid on Friday: sales of Monday, money of Friday | Tested |
| A discount on a voucher is shared among its lines, and the parts add up to it | | Proved for whole numbers of any size: the cents that rounding leaves over are never more than the lines that lost some (`proofs/share.smt2`). That the program hands them out right is tried in full for small amounts (`src/layers_every_case.rs`) |
| Bringing back everything gives back exactly what it cost, in however many parts | 3 for 1,000: 333, 333 and 334 | Proved for whole numbers of any size (`proofs/share.smt2`) |
| A customer's oldest debt is paid first. Goods that come back clear debts first, and only the rest is paid out | | Tested |
| Money that a customer paid ahead, or left with the shop when goods came back, is a debt of the shop, and no sale. It pays what they owe that shop, or goes back to them. So nobody has money ahead in a shop and owes it something | | Tested. `check` looks for it |
| Mending a wrong sale hands out at most the money that came in for it. What was paid ahead, or with other goods that came back, stays with the shop for the customer | 1,000 on credit, of which 200 was paid ahead, should have been 900: nothing is handed out, and 700 is owed | Tested (`tests/corrections.rs`, `tests/model.rs`, `tests/judge.rs`) |
| A shop and a supplier never both owe each other | | Tested. `check` looks for it |
| Money that the owner puts in or takes out, or that goes to another shop, is neither profit nor a cost | | Tested |
| Paying a supplier is no cost. The goods are, once they are sold | | Tested |
| Debts and goods from before count as what the shop began with, and not as profit | | Tested |
| Quantity times price is exact, or the voucher is refused. Where the program divides an amount, each part is less than a cent off, or less than one kyat where whole kyat are divided, and the parts add up to the amount | | The first is proved on the program's own code (`src/proofs.rs`), the second is proved for whole numbers of any size (`proofs/share.smt2`). In the program, sharing among lines is tried in full for small amounts, and what comes back in parts is tested |

## Profit

> sales − goods brought back − (what the sold goods cost − what those brought back cost) − expenses ± goods lost or found ± corrected costs ± goods sent back to suppliers

- What was sold on a day that is over, and what it cost, never changes. A later correction counts on the day it is made. Tested (`tests/days.rs`).
- An expense that is undone is taken off the day it was entered, so the profit of that day does change. The same is so for the money of a payment that is undone.

## What is only nearly right

These are choices, and the books balance with each of them. Somebody who reads the profit should know them.

- **A drawer that is short.** A wrong count is shown to the owner, but it is not in the profit. Enter what is missing as an expense, if it should be.
- **A customer who will never pay.** The debt stays, and the sale stays a profit. To give it up, enter the payment and an expense of the same amount. Setting a debt from before to 0 is not a loss in the profit either.
- **Expenses count on the day they are paid.** Rent for a year is all in one month.
- **Goods that go back to a supplier** leave at what they cost when they were bought, if the return names the purchase. So nothing is gained or lost, apart from their transport, which the supplier does not give back, or a price that was agreed otherwise. Several lines of one product in one purchase, also free ones, have one average cost, so a part of them can show a profit or loss until all are back or sold. If they were sold meanwhile, the oldest other goods leave instead. Then a profit or loss appears that day although nothing was sold, and it evens out once the rest is sold. That is also so for a return without a purchase, and for goods that came back together with others of another cost: from one line of a sale, or from a return to the supplier that was undone.
- **Goods nobody ever entered a cost for** have an estimated one when they are sold below zero. The profit of their day stays nearly right, and the difference counts on the day they are entered, which can be in a later month. A purchase forgotten for months is a mistake and no estimate, so look at what the profit report says is still estimated before a month is called finished.
- **A wrong purchase of goods that nobody entered a cost for before or after,** and that is undone, leaves its cost on what was sold, came back without a voucher or went to another shop meanwhile. That corrects itself when the goods are entered right. Goods of a transfer that were lost and turned up keep such a cost.
- **Goods that came back without a voucher, and that nobody ever entered a cost for,** are in stock for nothing. The day they come back has too little profit, and the day they are sold again too much.
- **Goods sold below zero with a program before database version 50** that had no cost then count as free. They get their cost when they are entered, or when any purchase of that code is undone. This is the one case in which undoing a purchase at once does not bring back exactly the same profit.
- **One shop takes money for the sale of another.** Each shop's money and debts are right, but no report says what one shop then owes the other.
- **What all goods are worth** is not in any report yet, so nobody can see both sides of the balance on a screen. `check` compares them.

## What a professional program says

All of the above could be wrong in the same way in the program and in its tests. So made-up events were also entered into ERPNext, and its books are compared with ours in `tests/judge.rs`, together with worked answers that the IFRS Foundation publishes. [`tests/judge/README.md`](../tests/judge/README.md) lists where the two differ and who follows the standard.

## What these checks do not tell

- No proof covers the whole program. The proofs are about the arithmetic, and about the rule for each voucher. The database statements are tested.
- The tests use made-up shops. They show that the program follows these rules, and not that the vouchers say what happened in the shop.

## When something new is added

A new table that holds goods, money or a debt belongs in the first check in `src/ops.rs`. If it is forgotten, the books usually do not balance and the tests say so. They stay silent when a voucher changes two forgotten amounts by the same, or when no test has such a voucher. So add it to `figures()` in `tests/accounting.rs` too, with a voucher that uses it. A new rule about money or goods, or a changed one, needs a story in `tests/judge`. A new kind of voucher belongs in `proofs/books.smt2` and in `next()` of `tests/accounting.rs`.

```bash
cargo test --test accounting
ACCOUNTING_SEEDS=100 cargo test --test accounting   # longer
z3 proofs/books.smt2                                # "unsat" 17 times
cargo kani -Z stubbing
```
