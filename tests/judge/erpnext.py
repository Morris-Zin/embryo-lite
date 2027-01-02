"""Enters made-up events into ERPNext through its own interface and writes down what its books say.
Amounts here are in cents, in ERPNext in kyat."""

import json, subprocess, urllib.error, urllib.parse, urllib.request

B = "http://127.0.0.1:8090"


class E(Exception):
    pass


op = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor())


def call(m, p, b=None):
    r = urllib.request.Request(
        B + p,
        method=m,
        data=None if b is None else json.dumps(b).encode(),
        headers={"Content-Type": "application/json", "Host": "judge.local", "Accept": "application/json"},
    )
    try:
        return json.loads(op.open(r, timeout=300).read() or b"{}")
    except urllib.error.HTTPError as e:
        t = e.read().decode()
        try:
            j = json.loads(t)
            t = (j.get("exception") or "") + " " + str(j.get("_server_messages") or "")[:600]
        except Exception:
            pass
        raise E(f"{m} {p}: {e.code} {t[:900]}")


def login():
    call("POST", "/api/method/login", {"usr": "Administrator", "pwd": "admin"})


def make(dt, **k):
    return call("POST", "/api/resource/" + urllib.parse.quote(dt), k)["data"]


def put(dt, n, **k):
    return call("PUT", f"/api/resource/{urllib.parse.quote(dt)}/{urllib.parse.quote(n)}", k)["data"]


def get(dt, filters=None, fields=("name",), n=0, order="creation asc"):
    q = {
        "filters": json.dumps(filters or []),
        "fields": json.dumps(list(fields)),
        "limit_page_length": n,
        "order_by": order,
    }
    return call("GET", "/api/resource/" + urllib.parse.quote(dt) + "?" + urllib.parse.urlencode(q))["data"]


def meth(n, **k):
    return call("POST", "/api/method/" + n, k).get("message")


import datetime as D, collections as C

S = " - S"
DAY0 = D.date(2027, 1, 1)


def k(c):
    return round(c / 100, 2)


def setup():
    login()
    put(
        "Stock Settings",
        "Stock Settings",
        allow_negative_stock=1,
        valuation_method="FIFO",
        role_allowed_to_create_edit_back_dated_transactions="",
        stock_frozen_upto=None,
    )
    put("Global Defaults", "Global Defaults", disable_rounded_total=1, disable_in_words=1)
    put("System Settings", "System Settings", float_precision="6", currency_precision="2")
    put("Company", "Shops", enable_perpetual_inventory=1)
    have = {w["name"] for w in get("Warehouse")}
    for w in "ABC":
        for place in ("Shop", "Broken"):
            if f"{place} {w}" + S not in have:
                make("Warehouse", warehouse_name=f"{place} {w}", company="Shops")


class Run:
    def __init__(s, name):
        s.p = name
        s.v = []
        s.ref = {}
        s.items = {}
        s.day = 0
        s.at = {}
        s.other = set()
        s.back = []
        s.cust = make("Customer", customer_name=f"C {name}")["name"]
        s.supp = make("Supplier", supplier_name=f"V {name}")["name"]

    def item(s, c):
        if c not in s.items:
            it = make(
                "Item",
                item_code=f"{c} {s.p}",
                item_group="All Item Groups",
                stock_uom="Nos",
                valuation_method="FIFO",
                allow_negative_stock=1,
                uoms=[{"uom": "Nos", "conversion_factor": 1}, {"uom": "Box", "conversion_factor": 3}],
            )
            s.items[c] = it["name"]
        return s.items[c]

    def when(s):
        return dict(
            posting_date=str(DAY0 + D.timedelta(s.day)),
            posting_time=f"10:{len(s.v) // 60:02}:{len(s.v) % 60:02}",
            set_posting_time=1,
            company="Shops",
        )

    def sub(s, dt, **f):
        d = make(dt, docstatus=1, **f)
        s.v.append((dt, d["name"]))
        s.at[d["name"]] = s.w
        return d

    def je(s, *acc, note="", **kw):
        return s.sub(
            "Journal Entry",
            posting_date=s.when()["posting_date"],
            company="Shops",
            voucher_type="Journal Entry",
            user_remark=note or "x",
            accounts=[dict(a) for a in acc],
            **kw,
        )

    def dr(s, a, c, **k_):
        return dict(account=a + S, debit_in_account_currency=k(c), **k_)

    def cr(s, a, c, **k_):
        return dict(account=a + S, credit_in_account_currency=k(c), **k_)

    def lines(s, ls, sign=1, wh="A"):
        out = []
        for l in ls:
            price = 0 if l.get("free") else l["price"]
            net = (l["qty"] * price - l.get("off", 0)) / l["qty"] / 100
            r = dict(
                item_code=s.item(l["item"]),
                qty=sign * l["qty"],
                uom="Box" if l.get("box") else "Nos",
                conversion_factor=3 if l.get("box") else 1,
                rate=net,
                price_list_rate=net,
                warehouse=f"Shop {wh}" + S,
            )
            if l.get("free"):
                r["is_free_item"] = 1
                r["allow_zero_valuation_rate"] = 0
            out.append(r)
        return out

    def do(s, e):
        t = e["do"]
        w = s.w = e.get("shop", "A")
        r = None
        if t == "night":
            s.day += e.get("days", 1)
            return
        if t == "opening":
            r = s.sub(
                "Stock Entry",
                stock_entry_type="Material Receipt",
                items=[
                    dict(
                        item_code=s.item(e["item"]),
                        qty=e["qty"],
                        basic_rate=e["cost"] / 100,
                        t_warehouse=f"Shop {w}" + S,
                        expense_account="Opening Balance Equity" + S,
                    )
                ],
                **s.when(),
            )
        elif t == "buy":
            f = s.when()
            ls = s.lines(e["lines"], 1, w)
            f.update(
                supplier=s.supp,
                update_stock=1,
                items=ls,
                discount_amount=k(e.get("off", 0)),
                apply_discount_on="Net Total",
                bill_no=f"{s.p}-{len(s.v)}",
            )
            if e.get("freight"):
                f["taxes"] = [
                    dict(
                        charge_type="Actual",
                        category="Valuation",
                        add_deduct_tax="Add",
                        account_head="Expenses Included In Valuation" + S,
                        description="freight",
                        tax_amount=k(e["freight"]),
                    )
                ]
            r = s.sub("Purchase Invoice", **f)
            r["also"] = []
            if e.get("freight"):
                r["also"].append(
                    s.je(s.dr("Expenses Included In Valuation", e["freight"]), s.cr("Cash", e["freight"]))[
                        "name"
                    ]
                )
            if e.get("paid"):
                r["also"].append(s.pay_out(e["paid"], r["name"])["name"])
        elif t == "sell":
            f = s.when()
            f.update(
                customer=s.cust,
                update_stock=1,
                items=s.lines(e["lines"], 1, w),
                discount_amount=k(e.get("off", 0)),
                apply_discount_on="Net Total",
                debit_to="Debtors" + S,
            )
            r = s.sub("Sales Invoice", **f)
            r["also"] = []
            if e.get("paid"):
                r["also"].append(s.pay_in(e["paid"], r["name"])["name"])
        elif t == "take_back":
            before = s.ahead()
            o = s.ref[e["of"]]
            d = call("GET", "/api/resource/Sales%20Invoice/" + o["name"])["data"]
            row = d["items"][e.get("line", 0)]
            it = dict(
                item_code=row["item_code"],
                qty=-e["qty"],
                rate=row["rate"],
                price_list_rate=row["price_list_rate"],
                warehouse=f"{'Broken' if e.get('broken') else 'Shop'} {w}" + S,
                sales_invoice_item=row["name"],
                conversion_factor=1,
                uom="Nos",
            )
            f = s.when()
            f.update(
                customer=s.cust,
                update_stock=1,
                is_return=1,
                outstanding_amount=0,
                return_against=o["name"],
                items=[it],
                debit_to="Debtors" + S,
                update_outstanding_for_self=0,
            )
            if d.get("discount_amount"):
                f.update(
                    apply_discount_on="Net Total",
                    discount_amount=-round(
                        d["discount_amount"]
                        * row["amount"]
                        / sum(i["amount"] for i in d["items"])
                        * e["qty"]
                        / row["qty"],
                        2,
                    ),
                )
            r = s.sub("Sales Invoice", **f)
            r["also"] = []
            s.back.append((o["name"], row["item_code"], r["name"]))
            if e.get("broken"):
                s.lose(r, row["item_code"], e["qty"])
            if not e.get("keep"):
                s.hand_out(r, before)
        elif t == "take_back_loose":
            # Nobody has the voucher any more.
            before = s.ahead()
            it = s.lines([dict(item=e["item"], qty=e["qty"], price=e["price"])], -1, w)
            f = s.when()
            f.update(customer=s.cust, update_stock=1, is_return=1, items=it, debit_to="Debtors" + S)
            r = s.sub("Sales Invoice", **f)
            r["also"] = []
            if e.get("broken"):
                # It knows a cost only where the goods lie, so they pass through the shop.
                s.lose(r, it[0]["item_code"], e["qty"], "Shop")
            if not e.get("keep"):
                s.hand_out(r, before)
        elif t == "found_good":
            # It was not broken after all, so it is worth again what was lost.
            lost = s.ref[e["of"]]["lost"]
            r = s.sub(
                "Stock Entry",
                stock_entry_type="Material Receipt",
                items=[
                    dict(
                        item_code=lost["item"],
                        qty=e["qty"],
                        basic_rate=lost["cost"] / lost["qty"],
                        t_warehouse=f"Shop {w}" + S,
                        expense_account="Stock Adjustment" + S,
                    )
                ],
                **s.when(),
            )
        elif t == "correct":
            # Goods come off the sale, and what was paid for them goes back. Then the right ones are sold.
            o = s.ref[e["of"]]
            left = call("GET", "/api/resource/Sales%20Invoice/" + o["name"])["data"]["outstanding_amount"]
            s.do(dict(e["less"], do="take_back", shop=w, of=e["of"], keep=True, **{"as": "less"}))
            back = round((-s.ref["less"]["grand_total"] - left) * 100)
            if back > 0:
                s.pay_back(back)
            if e.get("more"):
                s.do(dict(e["more"], do="sell", shop=w))
            return
        elif t == "replace":
            s.do(dict(do="undo", shop=w, of=e["of"]))
            s.do(dict(e, do="buy"))
            return
        elif t == "pay_back":
            r = s.pay_back(e["amount"])
        elif t == "send":
            # What arrives is one lot at the average cost in ERPNext. Ours keeps each lot.
            if len({x[1] for x in s.first(s.item(e["item"]), w, e["qty"])}) > 1:
                s.other.add("sent")
            r = s.sub(
                "Stock Entry",
                stock_entry_type="Material Transfer",
                items=[
                    dict(
                        item_code=s.item(e["item"]),
                        qty=e["qty"],
                        s_warehouse=f"Shop {w}" + S,
                        t_warehouse=f"Shop {e['to']}" + S,
                    )
                ],
                **s.when(),
            )
        elif t == "count":
            r = s.sub(
                "Stock Entry",
                stock_entry_type="Material Issue" if e["change"] < 0 else "Material Receipt",
                items=[
                    dict(
                        item_code=s.item(e["item"]),
                        qty=abs(e["change"]),
                        **(
                            {"s_warehouse": f"Shop {w}" + S}
                            if e["change"] < 0
                            else {
                                "t_warehouse": f"Shop {w}" + S,
                                **({"basic_rate": e["cost"] / 100} if "cost" in e else {}),
                            }
                        ),
                        expense_account="Stock Adjustment" + S,
                    )
                ],
                **s.when(),
            )
        elif t == "send_back":
            o = s.ref[e["of"]]
            d = call("GET", "/api/resource/Purchase%20Invoice/" + o["name"])["data"]
            row = d["items"][e.get("line", 0)]
            f = s.when()
            f.update(
                supplier=s.supp,
                update_stock=1,
                is_return=1,
                outstanding_amount=0,
                return_against=o["name"],
                bill_no=f"{s.p}-{len(s.v)}",
                items=[
                    dict(
                        item_code=row["item_code"],
                        qty=-e["qty"],
                        rate=row["rate"],
                        price_list_rate=row["price_list_rate"],
                        warehouse=f"Shop {w}" + S,
                        purchase_invoice_item=row["name"],
                        conversion_factor=1,
                        uom="Nos",
                    )
                ],
            )
            if d.get("discount_amount"):
                f.update(
                    apply_discount_on="Net Total",
                    discount_amount=-round(
                        d["discount_amount"]
                        * row["amount"]
                        / sum(i["amount"] for i in d["items"])
                        * e["qty"]
                        / row["qty"],
                        2,
                    ),
                )
            r = s.sub("Purchase Invoice", **f)
        elif t == "spend":
            r = s.je(s.dr("Miscellaneous Expenses", e["amount"]), s.cr("Cash", e["amount"]))
        elif t == "owner_in":
            r = s.je(s.dr("Cash", e["amount"]), s.cr("Capital Stock", e["amount"]))
        elif t == "collect":
            r = s.pay_in(e["amount"], s.ref[e["of"]]["name"] if "of" in e else None)
        elif t == "pay":
            r = s.pay_out(e["amount"], s.ref[e["of"]]["name"] if "of" in e else None)
        elif t == "undo":
            o = s.ref[e["of"]]
            if o["doctype"] == "Purchase Invoice":
                s.other.add("undone")
            for n in reversed(o.get("also", [])):
                s.cancel(n)
            s.cancel(o["name"])
        else:
            raise SystemExit("unknown " + t)
        if "as" in e:
            s.ref[e["as"]] = r

    def ahead(s):
        """What the customer has with this shop, less what they owe it."""
        gl = [["party", "=", s.cust], ["is_cancelled", "=", 0]]
        gl = [g for g in get("GL Entry", gl, ["debit", "credit", "voucher_no"]) if s.at[g["voucher_no"]] == s.w]
        return max(0, round(sum(g["credit"] - g["debit"] for g in gl) * 100))

    def hand_out(s, r, before):
        """The customer gets in money what they do not owe, but what they had paid ahead stays."""
        much = s.ahead() - before
        if much > 0:
            r["also"].append(s.pay_back(much)["name"])

    def pay_back(s, much):
        return s.je(s.dr("Debtors", much, party_type="Customer", party=s.cust), s.cr("Cash", much))

    def lose(s, r, item, qty, place="Broken"):
        """Broken goods leave at once, for what they came back at."""
        out = s.sub(
            "Stock Entry",
            stock_entry_type="Material Issue",
            items=[
                dict(item_code=item, qty=qty, s_warehouse=f"{place} {s.w}" + S, expense_account="Stock Adjustment" + S)
            ],
            **s.when(),
        )
        r["also"].append(out["name"])
        gone = get("Stock Ledger Entry", [["voucher_no", "=", out["name"]]], ["stock_value_difference"])
        r["lost"] = dict(item=item, qty=qty, cost=-sum(g["stock_value_difference"] for g in gone))

    def first(s, item, w, qty):
        """The oldest lots that ERPNext itself has for these pieces."""
        q = get(
            "Stock Ledger Entry",
            [["item_code", "=", item], ["warehouse", "=", f"Shop {w}" + S], ["is_cancelled", "=", 0]],
            ["stock_queue"],
            1,
            "posting_datetime desc, creation desc",
        )
        out = []
        for n, rate in json.loads(q[0]["stock_queue"] or "[]") if q else []:
            if qty > 0:
                out.append([min(n, qty), rate])
                qty -= n
        return out

    def cancel(s, n):
        dt = next(d for d, x in s.v if x == n)
        call("PUT", f"/api/resource/{urllib.parse.quote(dt)}/{urllib.parse.quote(n)}", {"docstatus": 2})

    def pay_in(s, c, inv):
        x = {"reference_type": "Sales Invoice", "reference_name": inv} if inv else {}
        return s.je(s.dr("Cash", c), s.cr("Debtors", c, party_type="Customer", party=s.cust, **x))

    def pay_out(s, c, inv):
        x = {"reference_type": "Purchase Invoice", "reference_name": inv} if inv else {}
        return s.je(s.dr("Creditors", c, party_type="Supplier", party=s.supp, **x), s.cr("Cash", c))

    def answer(s):
        waiting = [["docstatus", "=", 1], ["status", "in", ["Queued", "In Progress"]]]
        if get("Repost Item Valuation", waiting):
            run_reposts()
        if get("Repost Item Valuation", waiting):
            raise SystemExit("ERPNext has not worked out all costs yet")
        names = [n for _, n in s.v]
        gl = get(
            "GL Entry",
            [["voucher_no", "in", names], ["is_cancelled", "=", 0]],
            ["account", "debit", "credit", "posting_date", "voucher_no"],
        )
        roots = s.roots()
        book = {"Cash": "money", "Debtors": "customers", "Creditors": "suppliers"}
        sums = {what: C.Counter() for what in ("money", "customers", "suppliers", "profit")}
        for g in gl:
            x = round((g["debit"] - g["credit"]) * 100)
            shop = s.at[g["voucher_no"]]
            what = book.get(g["account"].removesuffix(S))
            if what:
                sums[what][shop] += -x if what == "suppliers" else x
            if roots[g["account"]] in ("Income", "Expense"):
                day = (D.date.fromisoformat(g["posting_date"]) - DAY0).days
                sums["profit"][f"{shop} {day}"] -= x
        goods = {}
        for c, n in s.items.items():
            for b in get("Bin", [["item_code", "=", n]], ["warehouse", "actual_qty", "stock_value"]):
                if b["actual_qty"] or b["stock_value"]:
                    goods[f"{b['warehouse'][5]} {c}"] = [
                        round(b["actual_qty"]),
                        round(b["stock_value"] * 100),
                    ]
            below = [["item_code", "=", n], ["qty_after_transaction", "<", 0]]
            if get("Stock Ledger Entry", below, n=1):
                s.other.add("early")
        for sale, item, back in s.back:
            # Sold below zero, and after they came back some lay on the shelf.
            of = [["item_code", "=", item], ["is_cancelled", "=", 0]]
            early = of + [["voucher_no", "=", sale], ["qty_after_transaction", "<", 0]]
            there = of + [["voucher_no", "=", back], ["qty_after_transaction", ">", 0]]
            if get("Stock Ledger Entry", early, n=1) and get("Stock Ledger Entry", there, n=1):
                s.other.add("back")
        return dict(
            goods=dict(sorted(goods.items())),
            **{what: {k: v for k, v in sorted(sums[what].items()) if v} for what in sums},
        )

    _r = None

    def roots(s):
        if Run._r is None:
            Run._r = {a["name"]: a["root_type"] for a in get("Account", None, ["name", "root_type"])}
        return Run._r


def run_reposts():
    subprocess.run(
        [
            "docker",
            "exec",
            "judge",
            "bench",
            "--site",
            "judge.local",
            "execute",
            "erpnext.stock.doctype.repost_item_valuation.repost_item_valuation.repost_entries",
        ],
        capture_output=True,
        check=True,
    )


def case(name, steps):
    r = Run(name)
    for i, e in enumerate(steps):
        try:
            r.do(e)
        except E as x:
            return dict(error=f"step {i} {e}: {x}")
    a = r.answer()
    if r.other:
        a["other"] = sorted(r.other)
    return a
