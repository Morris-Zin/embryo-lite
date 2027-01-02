# A professional program as the judge

Our own tests can be wrong in the same way as the program, because the same people thought of both. So the same made-up events also went into [ERPNext](https://frappe.io/erpnext), which many companies keep their books with. `cases.json` has the events and what its books said afterwards: for each shop its goods, money, debts, and the profit of each day. `tests/judge.rs` sends the events through our routes and compares. It needs no ERPNext.

- ERPNext ran as it comes from its makers, 16.64.2, and was used through its web interface. Only setting it up, and its job that works costs out again after a late purchase, are started by command. Nothing of its code is here. What is set differently: oldest goods first, goods may be sold below zero, amounts are not rounded to whole kyat, and quantities have six decimals.
- Four stories have `published` answers. They come from the IFRS Foundation's [Educational Module 13](https://www.ifrs.org/content/dam/ifrs/supporting-implementation/smes/2026-modules/module-13.pdf) on inventories, examples 13, 14 and 43 and case study 3, part A. Both programs have to give these. Two of the examples print only the cost, so their selling prices, and the profit with them, are made up or left out.

## When the two differ

Neither is right by itself. Look for the rule. Then

- repair ours, or
- write into `OURS` in `stories.py` what we do, worked out by hand from [the rules](../../docs/accounting.md) and never copied from our program, with the reason. It lands in `ours` and `why`.

Every story thought of by hand is compared in full and to the cent, or `OURS` says what we do instead. Random stories are left out of a part where one of the known differences below happened in ERPNext. `not_compared` says which: `days` compares the profit of each shop without its days, `costs` leaves out the profit and what goods cost. Pieces, money and debts of every shop are compared to the cent in every story, and the rest of the random ones within one kyat, because the two round differently.

| Difference | Who follows the standard |
|---|---|
| Goods without any cost are sold. ERPNext refuses. We take them to cost the usual part of their list price, or what they were sold for if nothing is like them, and correct that when they are entered | Both: the cost belongs to the day of the sale (13.20), and a share of the price may stand for it where it comes close (13.16) |
| Goods go back to the supplier. ERPNext takes out what that purchase cost. We take out the oldest goods, so a profit or loss appears although nothing was sold. It evens out once the rest is sold, apart from transport, which the supplier does not give back | ERPNext, and textbooks. Ours is doubtful |
| Free pieces with a purchase. ERPNext keeps them as goods that cost nothing. With us they make the others cheaper | Ours: a discount lowers the cost of the purchase (13.6) |
| Goods sent to another shop. ERPNext makes one lot of them at the average. We keep each lot | Ours is closer to oldest first (13.18) |
| Transport for several products. ERPNext shares it by value, we by pieces, or as typed | Both. The standard leaves it open |
| Goods sold before they are entered. Both guess, ERPNext from what last came into that shop, we from the newest purchase of any shop (13.16). Once they are entered, both have the same | Both |
| Such goods come back from the customer after that. ERPNext takes them back at its guess, we at what they turned out to cost | Ours: that is what they cost (13.5) |
| A purchase that is undone. ERPNext changes the profit of the day of the sale, we book the difference today | Both, for books that are not published yet |

The numbers in brackets are paragraphs of the IFRS for SMEs Accounting Standard.

## New stories

For a new rule about money or goods, add a story to `CASES` in `stories.py` and ask the judge again. That takes about five minutes, with Docker and 10 GB of space:

```bash
bash tests/judge/start.sh
python3 tests/judge/stories.py 12 tests/judge/cases.json   # 12 random stories of each kind
cargo test --locked --test judge
JUDGE_CASE="sent to another shop" cargo test --locked --test judge
docker rm -fv judge judge-db judge-redis && docker network rm judge
```

It writes nothing if ERPNext cannot finish a story thought of by hand, or differs from a published answer. A random story that it cannot finish is printed and left out. Today that is one of 60. After some 400 stories ERPNext takes no more, because nobody works off its background jobs here. Then start it afresh.

Not in it yet: goods that come back broken, returns without a voucher, corrections of a sale, money paid ahead, a purchase that is replaced, and payments that are undone. Expenses, money from the owner and later payments are in one or two stories each.
