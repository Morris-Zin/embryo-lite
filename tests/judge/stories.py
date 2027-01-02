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
]
# Worked answers that the makers of the standard publish: IFRS Foundation, Educational Module 13
# Inventories, IFRS for SMEs Accounting Standard, 2026. Amounts are as printed, times 100.
PUBLISHED = [
    (
        "published, example 13: duty and transport are part of the cost, selling is not",
        [buy(L("P", 1, 12000), freight=500), dict(do="spend", amount=500)],
        dict(stock=12500, profit=-500),
    ),
    (
        "published, example 14: a discount for a large order",
        [buy(L("P", 100, 50000, off=1000000))],
        dict(stock=4000000),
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
        dict(stock=850000, by_day={"1": 200000, "4": 850000}),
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
            stock=5550000,
            by_day={"2": 400000, "5": 1800000, "6": 700000, "9": 225000, "10": 350000, "12": 3600000},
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
    ]


LOTS = ["goods", "stock", "profit", "by_day"]
WHY = {
    "sent": "ERPNext turns what arrives in a shop into one lot at the average cost. Here each lot keeps its own.",
    "sent back": "ERPNext takes back the very goods of that purchase. Here the oldest goods leave. See docs/accounting.md.",
    "early": "Both guess what goods cost that are sold before they are entered, ERPNext from the same shop and we from the newest purchase. Once they are entered, both have the same.",
    "undone": "ERPNext changes the day of the purchase. Here the difference counts today.",
}
OURS = {  # worked out by hand from docs/accounting.md, not taken from the program
    "free goods with a purchase": (
        dict(stock=75000, profit=35000, by_day={"0": 35000}, goods={"A P": [9, 75000]}),
        "ERPNext keeps the free pieces as a lot that cost nothing. Here free goods make the others cheaper, like a discount: 12 for 100,000, the newest 9 of them for 75,000.",
    ),
    "transport shared by value": (
        dict(goods={"A P": [5, 160000], "A Q": [5, 60000]}),
        "ERPNext shares transport by value, we by pieces. The standard leaves that open.",
    ),
    "sent to another shop": (
        dict(stock=36000, profit=66000, by_day={"0": 66000}, goods={"A P": [2, 24000], "B P": [1, 12000]}),
        WHY["sent"],
    ),
    "sent back to the supplier": (
        dict(stock=70000, profit=16000, by_day={"1": 16000}, goods={"A P": [6, 70000]}),
        WHY["sent back"],
    ),
    "sold in one shop, and the goods only ever came to another": (
        dict(
            stock=36000,
            profit=20000,
            by_day={"1": 16000, "2": 4000},
            goods={"A P": [1, 12000], "B P": [2, 24000]},
        ),
        WHY["early"] + " " + WHY["sent"],
    ),
    "a purchase that was undone after its goods were sold": (
        dict(by_day={"0": 28000, "1": -4000}),
        WHY["undone"],
    ),
    "goods without any cost, sold before they were entered": (
        dict(
            stock=33000,
            profit=18000,
            by_day={"0": 40000, "1": -22000},
            money=0,
            customers=40000,
            suppliers=55000,
            goods={"A P": [3, 33000]},
        ),
        "ERPNext refuses to sell goods without a cost. Here they count as free until the purchase is entered, so the first day shows too much profit.",
    ),
}
U = f"{time.time():.0f}"[4:]


def one(x):
    j, n, s, pub = x
    a = judge.case(f"{U}-{j}", s)
    o = a.pop("other", [])
    if "undone" in n and n.startswith("random"):
        o += ["undone", "early"]
    elif "too early" in n and n.startswith("random"):
        o.append("early")
    k = dict(name=n, steps=s, judge=a)
    if pub:
        k["published"] = pub
    if n in OURS:
        k["ours"], k["why"] = OURS[n]
    elif o:
        k["not_compared"] = LOTS if {"sent", "sent back"} & {*o} else ["by_day"]
        k["why"] = " ".join(WHY[w] for w in o)
    return k


if __name__ == "__main__":
    judge.setup()
    allc = (
        [(n, s, None) for n, s in CASES]
        + PUBLISHED
        + [(n, s, None) for n, s in stories(int(sys.argv[1]), int((sys.argv + [0, 0])[3]))]
    )
    out = [one(x) for x in [(j, *x) for j, x in enumerate(allc)]]
    keep = []
    for k in out:
        if "error" in k["judge"]:
            print(k["name"], k["judge"]["error"][:330])
            if "ours" not in k:
                continue
            k["judge"] = {"refused": "the cost of the goods is needed"}
        keep.append(k)
        for w, v in k.get("published", {}).items():
            if k["judge"][w] != v:
                print("ERPNext differs from what is published:", k["name"], w, v, k["judge"][w])
    open(sys.argv[2], "w").write("[\n" + ",\n".join(json.dumps(k) for k in keep) + "\n]\n")
    print(len(keep), "cases")
