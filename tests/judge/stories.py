"""Makes up what happens in shops, asks ERPNext what its books say, and writes cases.json. See README.md."""

import json, random, sys, time
import erpnext as judge


def L(item, qty, price, **k):
    return dict(item=item, qty=qty, price=price, **k)


N = dict(do="night")


def buy(*l, **k):
    return dict(do="buy", lines=list(l), **k)


def sell(*l, **k):
    return dict(do="sell", lines=list(l), **k)


CASES = [
    (
        "the example in docs/accounting.md",
        [
            dict(do="owner_in", amount=1000000),
            buy(L("PEN", 10, 50000), freight=30000, paid=500000),
            sell(L("PEN", 4, 80000), paid=200000),
        ],
    ),
    (
        "oldest first over two purchases",
        [buy(L("P", 5, 10000)), N, buy(L("P", 5, 12000)), N, sell(L("P", 6, 20000))],
    ),
    (
        "a discount on a line and on the voucher when buying",
        [
            buy(L("P", 4, 10000, off=4000), L("Q", 5, 8000), off=7600),
            sell(L("P", 1, 20000), L("Q", 1, 20000)),
        ],
    ),
    (
        "free goods with a purchase",
        [buy(L("P", 10, 10000), L("P", 2, 10000, free=True)), sell(L("P", 3, 20000))],
    ),
    (
        "transport shared by value",
        [buy(L("P", 10, 30000), L("Q", 10, 10000), freight=40000), sell(L("P", 5, 50000), L("Q", 5, 20000))],
    ),
    (
        "a discount on a sale",
        [buy(L("P", 10, 10000)), sell(L("P", 4, 20000, off=5000), L("P", 1, 20000), off=9500, paid=50000)],
    ),
    ("a piece given away", [buy(L("P", 10, 10000)), sell(L("P", 2, 20000), L("P", 1, 20000, free=True))]),
    (
        "goods that come back the next day",
        [
            buy(L("P", 5, 10000)),
            sell(L("P", 3, 20000), paid=60000, **{"as": "s"}),
            N,
            buy(L("P", 5, 13000)),
            dict(do="take_back", of="s", qty=1),
            N,
            sell(L("P", 5, 20000)),
        ],
    ),
    (
        "goods that come back while money is owed",
        [
            buy(L("P", 5, 10000)),
            sell(L("P", 3, 20000), paid=10000, **{"as": "s"}),
            dict(do="take_back", of="s", qty=2),
        ],
    ),
    (
        "goods that come back from a voucher with a discount",
        [
            buy(L("P", 5, 10000)),
            sell(L("P", 4, 20000), off=8000, paid=72000, **{"as": "s"}),
            N,
            dict(do="take_back", of="s", qty=3),
        ],
    ),
    (
        "sent to another shop",
        [
            buy(L("P", 5, 10000)),
            buy(L("P", 5, 12000)),
            dict(do="send", item="P", qty=7, to="B"),
            sell(L("P", 6, 20000), shop="B"),
            sell(L("P", 1, 20000)),
        ],
    ),
    (
        "missing in a count, and found",
        [
            buy(L("P", 5, 10000)),
            buy(L("P", 5, 12000)),
            dict(do="count", item="P", change=-6),
            N,
            dict(do="count", item="P", change=2, cost=12000),
        ],
    ),
    (
        "sent back to the supplier",
        [
            buy(L("P", 5, 10000)),
            N,
            buy(L("P", 5, 12000), **{"as": "b"}),
            dict(do="send_back", of="b", qty=3),
            sell(L("P", 1, 20000)),
        ],
    ),
    (
        "paid later, on both sides",
        [
            buy(L("P", 5, 10000), **{"as": "b"}),
            sell(L("P", 2, 20000), **{"as": "s"}),
            N,
            dict(do="collect", of="s", amount=15000),
            dict(do="pay", of="b", amount=30000),
            dict(do="spend", amount=2500),
        ],
    ),
    (
        "sold before it was entered, and it cost more",
        [buy(L("P", 1, 10000)), sell(L("P", 1, 20000)), N, sell(L("P", 2, 20000)), N, buy(L("P", 5, 11000))],
    ),
    (
        "sold before it was entered, and it cost less",
        [buy(L("P", 1, 10000)), sell(L("P", 3, 20000)), N, buy(L("P", 5, 8000)), sell(L("P", 1, 20000))],
    ),
    (
        "sold before it was entered, in two purchases",
        [
            buy(L("P", 1, 10000)),
            sell(L("P", 6, 20000)),
            N,
            buy(L("P", 3, 11000)),
            N,
            buy(L("P", 4, 13000)),
            sell(L("P", 1, 20000)),
        ],
    ),
    (
        "sold before it was entered, and some came back first",
        [
            buy(L("P", 1, 10000)),
            sell(L("P", 4, 20000), paid=80000, **{"as": "s"}),
            N,
            dict(do="take_back", of="s", qty=1),
            N,
            buy(L("P", 5, 12000)),
        ],
    ),
    (
        "sold in one shop, and the goods only ever came to another",
        [
            buy(L("P", 2, 10000)),
            N,
            buy(L("P", 3, 12000)),
            sell(L("P", 2, 20000), shop="B"),
            N,
            dict(do="send", item="P", qty=4, to="B"),
        ],
    ),
    (
        "goods without any cost, sold before they were entered",
        [sell(L("P", 2, 20000)), N, buy(L("P", 5, 11000))],
    ),
    (
        "goods without any cost, sold before they were entered, beside others of their group",
        # Here every list price is 1,000.
        [
            buy(*(L(f"Paper/{c}", 1, c) for c in (500, 600, 700, 800, 2000))),
            sell(L("Paper/P", 2, 900)),
            N,
            buy(L("Paper/P", 5, 650)),
        ],
    ),
    (
        "a purchase that was undone before anything was sold",
        [
            buy(L("P", 5, 10000)),
            buy(L("P", 5, 12000), **{"as": "b"}),
            dict(do="undo", of="b"),
            sell(L("P", 2, 20000)),
        ],
    ),
    (
        "a purchase that was undone after its goods were sold",
        [
            buy(L("P", 2, 10000), **{"as": "b"}),
            buy(L("P", 5, 12000)),
            sell(L("P", 3, 20000)),
            N,
            dict(do="undo", of="b"),
        ],
    ),
    (
        "boxes of three, bought and sold beside single pieces",
        [
            buy(L("P", 4, 30000, box=True)),
            N,
            buy(L("P", 5, 12000)),
            sell(L("P", 4, 45000, box=True), L("P", 3, 20000)),
        ],
    ),
    (
        "sent back to the supplier, from a purchase with a discount",
        [
            buy(L("P", 4, 10000), L("Q", 5, 8000), off=8000, **{"as": "b"}),
            dict(do="send_back", of="b", qty=1),
            dict(do="send_back", of="b", line=1, qty=2),
        ],
    ),
    (
        "sent back to the supplier, and the transport is lost",
        [
            buy(L("P", 5, 10000)),
            N,
            buy(L("P", 5, 12000), freight=5000, **{"as": "b"}),
            dict(do="send_back", of="b", qty=2),
        ],
    ),
    (
        "sent back to the supplier, but some of them are sold",
        [
            buy(L("P", 5, 10000), **{"as": "b"}),
            N,
            buy(L("P", 5, 12000)),
            sell(L("P", 4, 20000)),
            dict(do="send_back", of="b", qty=3),
        ],
    ),
    (
        "sent back to the supplier at a cost that does not divide",
        [
            buy(L("P", 2, 9000)),
            buy(L("P", 7, 10000), freight=300, **{"as": "b"}),
            N,
            sell(L("P", 4, 20000)),
            dict(do="send_back", of="b", qty=3),
        ],
    ),
    (
        "the second line of a voucher with a discount comes back",
        [
            buy(L("P", 5, 10000), L("Q", 5, 5000)),
            sell(L("P", 2, 20000), L("Q", 4, 10000), off=8000, paid=72000, **{"as": "s"}),
            dict(do="take_back", of="s", line=1, qty=2),
        ],
    ),
    (
        "goods sold with a discount of their own come back",
        [
            buy(L("P", 5, 10000)),
            sell(L("P", 4, 20000, off=8000), paid=72000, **{"as": "s"}),
            dict(do="take_back", of="s", qty=2),
        ],
    ),
    (
        "sold before it was entered, and it comes back after that",
        [
            buy(L("P", 1, 10000)),
            sell(L("P", 3, 20000), paid=60000, **{"as": "s"}),
            N,
            buy(L("P", 5, 12000)),
            N,
            dict(do="take_back", of="s", qty=3),
        ],
    ),
    (
        "found, and nobody says what it cost",
        [buy(L("P", 5, 10000)), N, dict(do="count", item="P", change=2)],
    ),
    (
        "sold too early in a shop that only got older goods",
        [
            buy(L("P", 2, 10000)),
            buy(L("P", 2, 12000)),
            dict(do="send", item="P", qty=2, to="B"),
            sell(L("P", 3, 20000), shop="B"),
        ],
    ),
    (
        "sold too early after older goods came back",
        [
            buy(L("P", 1, 10000)),
            sell(L("P", 1, 20000), **{"as": "s"}),
            buy(L("P", 1, 12000)),
            sell(L("P", 1, 20000)),
            dict(do="take_back", of="s", qty=1),
            sell(L("P", 2, 20000)),
        ],
    ),
    (
        "goods that come back broken",
        [
            buy(L("P", 5, 10000)),
            buy(L("P", 5, 12000)),
            sell(L("P", 6, 20000), paid=120000, **{"as": "s"}),
            N,
            dict(do="take_back", of="s", qty=2, broken=True),
        ],
    ),
    (
        "broken goods that turn out fine the next day",
        [
            buy(L("P", 5, 10000)),
            sell(L("P", 4, 20000), paid=50000, **{"as": "s"}),
            N,
            dict(do="take_back", of="s", qty=3, broken=True, **{"as": "b"}),
            N,
            dict(do="found_good", of="b", item="P", qty=2),
            sell(L("P", 3, 20000), paid=60000),
        ],
    ),
    (
        "broken goods that turn out fine in another shop",
        [
            buy(L("P", 5, 10000)),
            sell(L("P", 4, 20000), paid=80000, **{"as": "s"}),
            dict(do="take_back", of="s", qty=1, broken=True, **{"as": "b"}),
            dict(do="found_good", of="b", item="P", qty=1, shop="B"),
        ],
    ),
    (
        "brought back without the voucher",
        [
            buy(L("P", 5, 10000)),
            sell(L("P", 4, 20000), paid=80000),
            N,
            dict(do="take_back_loose", item="P", qty=2, price=18000),
            sell(L("P", 3, 20000), paid=60000),
        ],
    ),
    (
        "brought back broken and without the voucher",
        [
            buy(L("P", 5, 10000)),
            sell(L("P", 4, 20000)),
            N,
            dict(do="take_back_loose", item="P", qty=2, price=18000, broken=True),
        ],
    ),
    (
        "a wrong number on a sale is corrected",
        [
            buy(L("P", 9, 10000)),
            sell(L("P", 5, 20000), paid=100000, **{"as": "s"}),
            N,
            dict(do="correct", of="s", less=dict(line=0, qty=2)),
        ],
    ),
    (
        "other goods were sold than the sale says",
        [
            buy(L("P", 5, 10000), L("Q", 5, 7000)),
            sell(L("P", 3, 20000), paid=20000, **{"as": "s"}),
            N,
            dict(do="correct", of="s", less=dict(line=0, qty=3), more=dict(lines=[L("Q", 3, 15000)], paid=30000)),
        ],
    ),
    (
        "a wrong price is corrected after older debts",
        [
            buy(L("P", 9, 10000)),
            sell(L("P", 2, 20000)),
            N,
            sell(L("P", 3, 20000), paid=60000, **{"as": "s"}),
            dict(do="correct", of="s", less=dict(line=0, qty=3), more=dict(lines=[L("P", 3, 19000)], paid=57000)),
        ],
    ),
    (
        "paid ahead, and bought later for more",
        [
            buy(L("P", 9, 10000)),
            dict(do="collect", amount=50000),
            N,
            sell(L("P", 4, 20000)),
            N,
            dict(do="collect", amount=60000),
            dict(do="pay_back", amount=10000),
        ],
    ),
    (
        "the money of a return stays for the next purchase",
        [
            buy(L("P", 9, 10000)),
            sell(L("P", 4, 20000), paid=80000, **{"as": "s"}),
            N,
            dict(do="take_back", of="s", qty=2, keep=True),
            N,
            sell(L("P", 1, 20000)),
        ],
    ),
    (
        "goods come back from somebody who paid ahead",
        [
            buy(L("P", 9, 10000)),
            sell(L("P", 4, 20000), paid=80000, **{"as": "s"}),
            dict(do="collect", amount=30000),
            dict(do="take_back", of="s", qty=1),
        ],
    ),
    (
        "a payment ahead was typed wrong, after it was used",
        [
            buy(L("P", 9, 10000)),
            dict(do="collect", amount=50000, **{"as": "c"}),
            sell(L("P", 2, 20000)),
            dict(do="undo", of="c"),
        ],
    ),
    (
        "payments that are undone",
        [
            buy(L("P", 9, 10000), **{"as": "b"}),
            dict(do="pay", of="b", amount=40000, **{"as": "p"}),
            sell(L("P", 2, 20000), **{"as": "s"}),
            dict(do="collect", of="s", amount=30000, **{"as": "c"}),
            dict(do="undo", of="p"),
            dict(do="undo", of="c"),
        ],
    ),
    (
        "a purchase typed wrong is replaced before anything is sold",
        [
            buy(L("P", 9, 10000), paid=90000, **{"as": "b"}),
            dict(do="replace", of="b", lines=[L("P", 8, 11000)], paid=88000, freight=8000),
            sell(L("P", 2, 20000)),
        ],
    ),
    (
        "a purchase typed wrong is replaced after goods were sold",
        [
            buy(L("P", 5, 10000), paid=50000, **{"as": "b"}),
            sell(L("P", 2, 20000)),
            dict(do="replace", of="b", lines=[L("P", 5, 11000)], paid=55000),
            sell(L("P", 2, 20000)),
        ],
    ),
]
# Worked answers that the makers of the standard publish: IFRS Foundation, Educational Module 13
# Inventories, IFRS for SMEs Accounting Standard, 2026. Amounts are as printed, times 100.
PUBLISHED = [
    (
        "published, example 13: duty and transport are part of the cost, selling is not",
        [buy(L("P", 1, 12000), freight=500), dict(do="spend", amount=500)],
        dict(goods={"A P": [1, 12500]}),
    ),
    (
        "published, example 14: a discount for a large order",
        [buy(L("P", 100, 50000, off=1000000))],
        dict(goods={"A P": [100, 4000000]}),
    ),
    (
        "published, example 43: oldest first",
        [
            dict(do="opening", item="P", qty=1000, cost=1000),
            N,
            sell(L("P", 200, 2000)),
            N,
            buy(L("P", 400, 1500)),
            N,
            buy(L("P", 200, 2000)),
            N,
            sell(L("P", 900, 2000)),
        ],
        dict(goods={"A P": [500, 850000]}, profit={"A 1": 200000, "A 4": 850000}),
    ),
    (
        "published, case study 3 part A: a year of oldest first",
        [
            buy(L("P", 5000, 1000)),
            N,
            buy(L("P", 2000, 1100)),
            N,
            sell(L("P", 2000, 1200)),
            N,
            buy(L("P", 3000, 1100)),
            N,
            buy(L("P", 2500, 1200)),
            N,
            sell(L("P", 5000, 1400)),
            N,
            sell(L("P", 4000, 1300)),
            N,
            buy(L("P", 6000, 1250)),
            N,
            buy(L("P", 2500, 1350)),
            N,
            sell(L("P", 3000, 1300)),
            N,
            sell(L("P", 1000, 1600)),
            N,
            buy(L("P", 3000, 1400)),
            N,
            sell(L("P", 5000, 2000)),
        ],
        dict(
            goods={"A P": [4000, 5550000]},
            profit={
                "A 2": 400000,
                "A 5": 1800000,
                "A 6": 700000,
                "A 9": 225000,
                "A 10": 350000,
                "A 12": 3600000,
            },
        ),
    ),
]


def rnd(seed, below=False, shops="A", move=False, back=False, undo=False):
    """One kind of difference at a time: `move` sends goods between shops, `back` sends them to the supplier."""
    r = random.Random(seed)
    out = []
    sales = []
    buys = []
    held = {(s, i): 0 for s in shops for i in "PQ"}
    n = 0
    for s in shops:
        for i in "PQ":
            q = r.randint(1, 6)
            held[s, i] = q
            out.append(dict(do="opening", shop=s, item=i, qty=q, cost=100 * r.randint(50, 150)))
    for _ in range(18):
        n += 1
        s = r.choice(shops)
        i = r.choice("PQ")
        w = r.random()
        nm = f"v{n}"
        if w < 0.18:
            out.append(N)
        elif w < 0.42:
            ls = [L(x, r.randint(1, 7), 100 * r.randint(50, 150)) for x in r.sample("PQ", r.randint(1, 2))]
            tot = sum(l["qty"] * l["price"] for l in ls)
            k = {}
            if r.random() < 0.3:
                k["off"] = 100 * r.randint(1, tot // 1000)
            if r.random() < 0.4 and len(ls) < 2:
                k["freight"] = 100 * r.randint(1, 90)
            if r.random() < 0.5:
                k["paid"] = tot - k.get("off", 0)
            out.append(buy(*ls, shop=s, **k, **{"as": nm}))
            for j, l in enumerate(ls):
                held[s, l["item"]] += l["qty"]
                if "off" not in k and "freight" not in k:
                    buys.append([nm, s, j, l["item"], l["qty"]])
        elif w < 0.76:
            ls = [L(x, r.randint(1, 6), 100 * r.randint(120, 300)) for x in r.sample("PQ", r.randint(1, 2))]
            if not below and any(held[s, l["item"]] < l["qty"] for l in ls):
                continue
            tot = sum(l["qty"] * l["price"] for l in ls)
            k = {}
            if r.random() < 0.3:
                k["off"] = 100 * r.randint(1, tot // 1000)
            k["paid"] = r.choice([0, tot - k.get("off", 0), (tot - k.get("off", 0)) // 200 * 100])
            out.append(sell(*ls, shop=s, **k, **{"as": nm}))
            for j, l in enumerate(ls):
                held[s, l["item"]] -= l["qty"]
                if "off" not in k:
                    sales.append([nm, s, j, l["item"], l["qty"]])
        elif w < 0.86 and sales:
            x = r.choice(sales)
            if x[4] < 1:
                continue
            q = r.randint(1, x[4])
            x[4] -= q
            held[x[1], x[3]] += q
            out.append(dict(do="take_back", shop=x[1], of=x[0], line=x[2], qty=q))
        elif w < 0.92 and held[s, i] > 0:
            q = r.randint(1, held[s, i])
            held[s, i] -= q
            if move:
                t = "B" if s == "A" else "A"
                held[t, i] += q
                out.append(dict(do="send", shop=s, item=i, qty=q, to=t))
            else:
                out.append(dict(do="count", shop=s, item=i, change=-q))
        elif undo and buys and not any(e["do"] == "undo" for e in out[-3:]):
            x = r.choice(buys)
            v = x[0]
            out.append(dict(do="undo", of=v, shop=x[1]))
            for y in [y for y in buys if y[0] == v]:
                held[y[1], y[3]] -= y[4]
                buys.remove(y)
        elif back and buys:
            x = r.choice(buys)
            q = min(x[4], held[x[1], x[3]])
            if q < 1:
                continue
            q = r.randint(1, q)
            x[4] -= q
            held[x[1], x[3]] -= q
            out.append(dict(do="send_back", shop=x[1], of=x[0], line=x[2], qty=q))
    if below:
        out.append(N)
        for s in shops:
            ls = [L(i, 1 - held[s, i], 100 * r.randint(50, 150)) for i in "PQ" if held[s, i] < 1]
            if ls:
                out.append(buy(*ls, shop=s))
    return out


def money(seed):
    """What customers bring back, pay ahead and get back, and what was typed wrong."""
    r = random.Random(seed)
    out, sales, held, owes = [], [], {(s, i): 0 for s in "AB" for i in "PQ"}, dict(A=0, B=0)
    for s, i in held:
        for _ in range(2):
            q = r.randint(8, 20)
            held[s, i] += q
            out.append(buy(L(i, q, 100 * r.randint(50, 150)), shop=s))
    for n in range(22):
        s, i, w = r.choice("AB"), r.choice("PQ"), r.random()
        if w < 0.12:
            out.append(N)
        elif w < 0.45:
            q, price = r.randint(1, 5), 100 * r.randint(120, 300)
            if held[s, i] < q:
                continue
            paid = r.choice([0, q * price, q * price // 200 * 100])
            out.append(sell(L(i, q, price), shop=s, paid=paid, **{"as": f"v{n}"}))
            held[s, i] -= q
            owes[s] += q * price - paid
            sales.append([f"v{n}", s, i, q, price])
        elif w < 0.72 and sales:
            x = r.choice(sales)
            if x[3] < 1:
                continue
            q, s = r.randint(1, x[3]), x[1]
            x[3] -= q
            k = {}
            if r.random() < 0.4:
                k["broken"] = True
            else:
                held[s, x[2]] += q
            if r.random() < 0.4:
                k["keep"] = True
                owes[s] -= q * x[4]
            elif owes[s] > 0:
                owes[s] = max(0, owes[s] - q * x[4])
            out.append(dict(do="take_back", shop=s, of=x[0], qty=q, **k, **{"as": f"r{n}"}))
            if "broken" in k and r.random() < 0.5:
                if r.random() < 0.5:
                    out.append(N)
                to, q = r.choice("AB"), r.randint(1, q)
                held[to, x[2]] += q
                out.append(dict(do="found_good", shop=to, of=f"r{n}", item=x[2], qty=q))
        elif w < 0.9:
            much = 100 * r.randint(50, 900)
            owes[s] -= much
            out.append(dict(do="collect", shop=s, amount=much))
        elif owes[s] < 0:
            much = 100 * r.randint(1, -owes[s] // 100)
            owes[s] += much
            out.append(dict(do="pay_back", shop=s, amount=much))
    return out


def corrected(seed):
    """Sales that were typed wrong, each corrected once, with other vouchers between."""
    r = random.Random(seed)
    out, sales, held = [], [], dict(P=0, Q=0)
    for n in range(20):
        i, w = r.choice("PQ"), r.random()
        if w < 0.15:
            out.append(N)
        elif w < 0.4 or n < 3:
            q = r.randint(3, 9)
            held[i] += q
            out.append(buy(L(i, q, 100 * r.randint(50, 150))))
        elif w < 0.75:
            q, price = r.randint(1, 5), 100 * r.randint(120, 300)
            if held[i] < q:
                continue
            held[i] -= q
            paid = r.choice([0, q * price, q * price // 200 * 100])
            out.append(sell(L(i, q, price), paid=paid, **{"as": f"v{n}"}))
            sales.append((f"v{n}", i, q))
        elif sales:
            name, was, q = sales.pop(r.randrange(len(sales)))
            q = r.randint(1, q)
            held[was] += q
            k = {}
            m, price = r.randint(1, 4), 100 * r.randint(120, 300)
            if r.random() < 0.6 and held[i] >= m:
                held[i] -= m
                k["more"] = dict(lines=[L(i, m, price)], paid=r.choice([0, m * price]))
            out.append(dict(do="correct", of=name, less=dict(line=0, qty=q), **k))
    return out


KINDS = [
    ("enough goods", dict()),
    ("sold too early", dict(below=True)),
    ("sent between shops", dict(shops="AB", move=True)),
    ("sent back to the supplier", dict(back=True)),
    ("purchases undone", dict(undo=True, below=True)),
]


def stories(k, start=0):
    return [
        (f"random {kind} {s}", rnd(1000 * j + s + start, **o))
        for j, (kind, o) in enumerate(KINDS)
        for s in range(k)
    ] + [
        (f"random {kind} {s}", make(1000 * (len(KINDS) + j) + s + start))
        for j, (kind, make) in enumerate([("money and broken goods", money), ("corrected sales", corrected)])
        for s in range(k)
    ]


WHY = {
    "sent": "ERPNext turns what arrives in a shop into one lot at the average cost. Here each lot keeps its own.",
    "back": "ERPNext takes goods that were sold too early back at its guess. Here they come back at what they turned out to cost.",
    "early": "Both guess what goods cost that are sold before they are entered, and not always the same. Once they are entered, both have the same.",
    "undone": "ERPNext changes the profit of the day of the sale. Here the difference counts today.",
}
# How a story of our own may differ. Worked out by hand from docs/accounting.md, not taken from the program.
OURS = {
    "free goods with a purchase": (
        dict(goods={"A P": [9, 75000]}, profit={"A 0": 35000}),
        "ERPNext keeps the free pieces as a lot that cost nothing. Here free goods make the others cheaper, like a discount: 12 for 100,000, the newest 9 of them for 75,000.",
    ),
    "transport shared by value": (
        dict(goods={"A P": [5, 160000], "A Q": [5, 60000]}),
        "ERPNext shares transport by value, we by pieces. The standard leaves that open.",
    ),
    "sent to another shop": (
        dict(goods={"A P": [2, 24000], "B P": [1, 12000]}, profit={"A 0": 8000, "B 0": 58000}),
        WHY["sent"],
    ),
    "sent back to the supplier at a cost that does not divide": (
        dict(goods={"A P": [2, 20086]}, profit={"A 1": 41786}),
        "Both are right to the cent. Here two of the seven cost 20,085 of 70,300 and three of the other five 30,129 of 50,215, rounded down. The last ones have the rest.",
    ),
    "sold in one shop, and the goods only ever came to another": (
        dict(goods={"A P": [1, 12000], "B P": [2, 24000]}, profit={"B 1": 16000, "B 2": 4000}),
        WHY["early"] + " " + WHY["sent"],
    ),
    "a purchase that was undone after its goods were sold": (
        dict(profit={"A 0": 28000, "A 1": -4000}),
        WHY["undone"],
    ),
    "sold before it was entered, and it comes back after that": (
        dict(goods={"A P": [6, 70000]}, profit={"A 0": 30000, "A 1": -4000, "A 2": -26000}),
        "ERPNext takes them back at the cost it had guessed, 30,000. Here they come back at what they turned out to cost, 10,000 + 12,000 + 12,000.",
    ),
    "sold too early in a shop that only got older goods": (
        dict(goods={"A P": [2, 24000], "B P": [-1, -12000]}, profit={"B 0": 28000}),
        "ERPNext guesses from the goods that were last in that shop. Here the newest purchase of any shop counts.",
    ),
    "sold too early after older goods came back": (
        dict(goods={"A P": [-1, -12000]}, profit={"A 0": 26000}),
        "ERPNext guesses from the goods that came in last, also when a customer brought them. Here the newest purchase counts.",
    ),
    "goods without any cost, sold before they were entered": (
        dict(
            goods={"A P": [3, 33000]},
            money={},
            customers={"A": 40000},
            suppliers={"A": 55000},
            profit={"A 1": 18000},
        ),
        "ERPNext refuses to sell goods without a cost. Here nothing is like them, so they are taken to cost the 40,000 they were sold for and earn nothing yet. Entered at 11,000 each, they earned 18,000.",
    ),
    "goods without any cost, sold before they were entered, beside others of their group": (
        dict(
            goods={
                "A Paper/500": [1, 500],
                "A Paper/600": [1, 600],
                "A Paper/700": [1, 700],
                "A Paper/800": [1, 800],
                "A Paper/2000": [1, 2000],
                "A Paper/P": [3, 1950],
            },
            money={},
            customers={"A": 1800},
            suppliers={"A": 7850},
            profit={"A 0": 400, "A 1": 100},
        ),
        "ERPNext refuses to sell goods without a cost. Here the middle one of the five in the group costs 700 of its list price of 1,000, so two cost 1,400. Entered at 650 each, they cost 100 less.",
    ),
}
NO_COST = "Valuation Rate for the Item"
U = f"{time.time():.0f}"[4:]


def one(number, name, steps, published):
    answer = judge.case(f"{U}-{number}", steps)
    seen = answer.pop("other", [])
    k = dict(name=name, steps=steps, judge=answer)
    if published:
        k["published"] = published
    if name in OURS:
        k["ours"], k["why"] = OURS[name]
    elif seen and name.startswith("random"):
        k["not_compared"] = ["costs"] if {"sent", "back"} & {*seen} else ["days"]
        k["why"] = " ".join(WHY[w] for w in seen)
    return k


if __name__ == "__main__":
    judge.setup()
    extra = stories(int(sys.argv[1]), int((sys.argv + [0, 0])[3]))
    asked = [(n, s, None) for n, s in CASES] + PUBLISHED + [(n, s, None) for n, s in extra]
    keep, wrong = [], []
    for number, story in enumerate(asked):
        k = one(number, *story)
        error = k["judge"].get("error")
        if error and NO_COST in error and "without any cost" in k["name"]:
            k["judge"] = {"refused": "the cost of the goods is needed"}
        elif error:
            print("ERPNext stopped:", k["name"], error[:330])
            if not k["name"].startswith("random"):
                wrong.append(k["name"])
            continue
        for what, much in k.get("published", {}).items():
            if k["judge"][what] != much:
                wrong.append(k["name"])
                print("ERPNext differs from what is published:", k["name"], what, much, k["judge"][what])
        keep.append(k)
    if wrong:
        sys.exit(f"Nothing was written. Look at: {wrong}")
    open(sys.argv[2], "w").write("[\n" + ",\n".join(json.dumps(k) for k in keep) + "\n]\n")
    print(len(keep), "of", len(asked), "stories")
