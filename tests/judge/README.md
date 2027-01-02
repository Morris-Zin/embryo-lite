# A professional program as the judge

Our own tests can be wrong in the same way as the program, because the same people thought of both. So the same made-up events also went into [ERPNext](https://frappe.io/erpnext), which many companies keep their books with. `cases.json` has the events and what its books said afterwards: goods in each shop, money, debts, and the profit of each day. `tests/judge.rs` sends the events through our routes and compares. It needs no ERPNext.

- ERPNext ran as it comes from its makers, 16.64.2 from the image `frappe/erpnext:v16`, and was only used through its web interface. Nothing of its code is here. Costs: oldest goods first. Goods may be sold below zero.
- Four stories have `published` answers. They are printed in the IFRS Foundation's [Educational Module 13](https://www.ifrs.org/content/dam/ifrs/supporting-implementation/smes/2026-modules/module-13.pdf) on inventories, examples 13, 14 and 43 and case study 3, part A. Both programs have to give these.

## When the two differ

Neither is right by itself. Look for the rule. Then

- repair ours, or
- write into `OURS` in `stories.py` what we do, worked out by hand from [the rules](../../docs/accounting.md) and never copied from our program, with the reason. It lands in `ours` and `why`.

`not_compared` is for random stories. It is decided from what ERPNext did, and never from our answer. Money, debts and the number of pieces are compared in every story, except that pieces are left out where the value of each lot is.

| Difference | Who follows the standard |
|---|---|
| Goods without any cost are sold. ERPNext refuses. We take them as free, so the profit of that day is too high | ERPNext. Ours is wrong |
| Goods go back to the supplier. ERPNext takes out what that purchase cost. We take out the oldest goods, so a profit or loss appears although nothing was sold. It evens out once the rest is sold | ERPNext, and textbooks. Ours is doubtful |
| Free pieces with a purchase. ERPNext keeps them as goods that cost nothing. With us they make the others cheaper | Ours: a discount lowers the cost of the purchase (13.6) |
| Goods sent to another shop. ERPNext makes one lot of them at the average. We keep each lot | Ours is closer to oldest first (13.18) |
| Transport for several products. ERPNext shares it by value, we by pieces, or as typed | Both. The standard leaves it open |
| Goods sold before they are entered. Both guess, ERPNext from the same shop, we from the newest purchase (13.16). Once they are entered, both have the same | Both |
| A purchase that is undone. ERPNext changes the day of the purchase, we book the difference today | Both, for books that are not published yet |

The numbers in brackets are paragraphs of the IFRS for SMEs Accounting Standard.

## New stories

For a new rule about money or goods, add a story to `CASES` in `stories.py` and ask the judge again. That takes about ten minutes, with Docker and 10 GB of space:

```bash
bash tests/judge/start.sh
python3 tests/judge/stories.py 12 tests/judge/cases.json   # 12 random stories of each kind
cargo test --locked --test judge
JUDGE_CASE="sent to another shop" cargo test --locked --test judge
docker rm -fv judge judge-db judge-redis && docker network rm judge
```

It prints stories that ERPNext refused or could not finish. Random ones are left out then. In version 16.64.2 it stops with an error for some goods that come back.

Not in it yet: goods that come back broken, returns without a voucher, corrections of a sale, money paid ahead, a purchase that is replaced, and payments that are undone.
