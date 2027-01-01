//! Whole stories from the shops, step after step: a customer buys on credit, pays a part, brings
//! goods back, the drawer is counted. At every step of every story something goes wrong, and in the
//! end the books must be those of the same story on a day when nothing did.
//!
//! `faults.rs` and `overlap.rs` take one change, or two, in fresh shops. Here each change finds
//! what the ones before it left behind.
//!
//! What goes wrong at a step:
//!
//! - the connection to the database breaks before or after any message, and the till sends again,
//! - the answer is lost and the voucher is sent once more, at once or after other people's work,
//! - the server stops and starts,
//! - somebody else does the next step of another story in the middle of this one.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `JOURNEYS_RUNS` | How many mixed stories, 12. Each is lived again several times with faults |
//! | `JOURNEYS_SEED` | Another run. A failure names the seed that repeats it |
//! | `JOURNEYS_PLANT` | `twice`, `lost` or `half`: a made-up fault that this test has to notice |

mod common;
#[path = "busy/dice.rs"]
#[allow(dead_code)]
mod dice;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use common::lab::{Answer, Ask, CLERK, Copy, OWNER_IN, Plan, World, difference, until};
use dice::Dice;
use embryo_lite::ops;
use postgres::{Client, NoTls};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    SellCash,
    SellCredit,
    SellTwoWays,
    SellPack,
    SellOrder,
    PayOneSale,
    PayOldest,
    PayAhead,
    HandBackAhead,
    VoidReceipt,
    TakeBack,
    TakeBackBroken,
    MendSale,
    TakeBackWithoutVoucher,
    CheckBroken,
    AskCorrection,
    ApproveCorrection,
    RefuseCorrection,
    Buy,
    BuyOnCredit,
    PaySupplier,
    VoidSupplierPayment,
    ReplacePurchase,
    VoidPurchase,
    SendBack,
    ReceiveFromSupplier,
    VoidSendBack,
    Send,
    CountRight,
    CountShort,
    CorrectTransfer,
    SettleTransfer,
    CountShelf,
    CorrectShelf,
    AcceptShelf,
    AdjustStock,
    Spend,
    VoidExpense,
    MoveCash,
    VoidCashMove,
    CountDrawer,
    CountDrawerWrong,
    AcceptDrawer,
    WriteOrder,
    BeginOrder,
    FinishOrder,
    SendOrderBack,
    Deliver,
    Delivered,
    CancelDelivery,
    CancelOrder,
    ChangePrice,
}

use Kind::*;

/// The stories, as the map of journeys tells them.
const STORIES: &[(&str, &[Kind])] = &[
    (
        "an ordinary cash day",
        &[
            SellCash,
            SellTwoWays,
            SellPack,
            Spend,
            CountDrawer,
            SellCash,
            CountDrawer,
        ],
    ),
    (
        "credit, paid off in parts",
        &[
            SellCredit,
            SellCredit,
            PayOneSale,
            PayOldest,
            VoidReceipt,
            PayOldest,
            PayAhead,
            SellCredit,
        ],
    ),
    (
        "money left with the shop",
        &[
            PayAhead,
            SellCredit,
            HandBackAhead,
            TakeBack,
            VoidReceipt,
            SellCredit,
        ],
    ),
    (
        "the customer comes back",
        &[
            SellCredit,
            TakeBack,
            TakeBackBroken,
            CheckBroken,
            PayOldest,
            TakeBackWithoutVoucher,
            SellCash,
        ],
    ),
    (
        "a sale was typed wrong",
        &[
            SellCredit,
            AskCorrection,
            ApproveCorrection,
            SellCash,
            MendSale,
            SellCredit,
            AskCorrection,
            RefuseCorrection,
        ],
    ),
    (
        "goods from a supplier",
        &[
            BuyOnCredit,
            SellCash,
            PaySupplier,
            VoidSupplierPayment,
            SendBack,
            ReceiveFromSupplier,
            VoidSendBack,
            PaySupplier,
        ],
    ),
    (
        "a purchase was typed wrong",
        &[
            Buy,
            SellPack,
            ReplacePurchase,
            SellCash,
            TakeBack,
            VoidPurchase,
            Buy,
        ],
    ),
    (
        "sold before it was entered",
        &[SellCash, SellPack, SellCredit, Buy, TakeBack, CountShelf],
    ),
    (
        "goods to another shop, all there",
        &[Buy, Send, SellCash, CountRight, SellCash],
    ),
    (
        "goods to another shop, one short",
        &[
            Send,
            CountShort,
            CorrectTransfer,
            Send,
            CountShort,
            SettleTransfer,
        ],
    ),
    (
        "the shelf is counted",
        &[
            CountShelf,
            SellCash,
            CorrectShelf,
            CountShelf,
            AcceptShelf,
            AdjustStock,
        ],
    ),
    (
        "the drawer does not fit",
        &[
            SellCash,
            CountDrawerWrong,
            MoveCash,
            CountDrawerWrong,
            AcceptDrawer,
            VoidCashMove,
            Spend,
            VoidExpense,
            CountDrawer,
        ],
    ),
    (
        "from order to door",
        &[
            WriteOrder,
            BeginOrder,
            FinishOrder,
            BeginOrder,
            SendOrderBack,
            BeginOrder,
            FinishOrder,
            SellOrder,
            BeginOrder,
            FinishOrder,
            BeginOrder,
            FinishOrder,
            Deliver,
            CancelDelivery,
            Deliver,
            Delivered,
            PayOldest,
        ],
    ),
    (
        "an order that nobody wants",
        &[
            WriteOrder,
            BeginOrder,
            FinishOrder,
            SellOrder,
            CancelOrder,
            MendSale,
        ],
    ),
    (
        "prices change in the middle",
        &[
            SellCredit,
            ChangePrice,
            AskCorrection,
            SellCash,
            ApproveCorrection,
            TakeBack,
        ],
    ),
];

/// One step: what is done, and the luck that decides with what.
#[derive(Clone, Copy, Debug)]
struct Step {
    kind: Kind,
    luck: u64,
}

const PRODUCTS: [i64; 3] = [1, 2, 3];
const PEN_BOX: i64 = 3;

/// Somebody who looks at the shops as they are now and decides what to send.
struct Eyes {
    book: Client,
}

impl Eyes {
    fn number(&mut self, sql: &str) -> Option<i64> {
        let rows = self
            .book
            .query(sql, &[])
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        rows.first().and_then(|row| row.get(0))
    }

    /// One of the rows that fit, mostly among the newest. By place, because numbers that were
    /// used up by a broken try differ.
    fn one(&mut self, dice: &mut Dice, from: &str) -> Option<i64> {
        let rows = self
            .book
            .query(
                &format!("SELECT x.id FROM {from} ORDER BY x.id DESC LIMIT 4"),
                &[],
            )
            .unwrap_or_else(|error| panic!("{from}: {error}"));
        let at = dice.small(rows.len() as i64);
        rows.get(usize::try_from(at).unwrap()).map(|row| row.get(0))
    }

    fn sum(&mut self, sql: &str) -> i64 {
        self.number(&format!("SELECT COALESCE(({sql}), 0)::BIGINT"))
            .unwrap()
    }

    fn price(&mut self, product: i64) -> i64 {
        self.sum(&format!(
            "SELECT COALESCE(
                (SELECT price_cents FROM prices WHERE product_id = {product} AND level = 1),
                (SELECT r.price_cents * p.base_units FROM products p JOIN prices r
                 ON r.product_id = p.base_product_id AND r.level = 1 WHERE p.id = {product}))"
        ))
    }

    fn held(&mut self, shop: i64, product: i64) -> i64 {
        self.sum(&format!(
            "SELECT s.qty FROM stock s JOIN products p
             ON s.product_id = COALESCE(p.base_product_id, p.id)
             WHERE p.id = {product} AND s.shop_id = {shop}"
        ))
    }

    /// The goods of a sale with their total.
    fn goods(&mut self, dice: &mut Dice, products: &[i64]) -> (Vec<Value>, i64) {
        let mut lines = Vec::new();
        let mut total = 0;
        for &product in products {
            let qty = 1 + dice.small(9);
            let whole = qty * self.price(product);
            let (off, foc) = match dice.below(8) {
                0 => (whole / 7, false),
                1 => (0, true),
                _ => (0, false),
            };
            total += if foc { 0 } else { whole - off };
            lines.push(
                json!({ "product_id": product, "qty": qty, "discount_cents": off, "foc": foc }),
            );
        }
        (lines, total)
    }

    fn some(dice: &mut Dice) -> Vec<i64> {
        (0..=dice.below(3))
            .map(|_| PRODUCTS[dice.pick(2)])
            .collect()
    }

    fn part(dice: &mut Dice, whole: i64) -> i64 {
        match dice.below(4) {
            0 => whole,
            1 => 1,
            _ => 1 + dice.small(whole),
        }
    }

    fn decide(&mut self, step: Step) -> Option<Ask> {
        let mut dice = Dice::new(step.luck);
        let dice = &mut dice;
        // Most of it happens in the second shop, by the owner or by staff.
        let (shop, who) = match dice.below(6) {
            0 => (1, OWNER_IN[0]),
            1 | 2 => (2, CLERK),
            _ => (2, OWNER_IN[1]),
        };
        let owner = OWNER_IN[usize::try_from(shop - 1).unwrap()];
        let post = |who: usize, path: String, body: Value| {
            Some(Ask {
                name: "step",
                who,
                method: "POST",
                path,
                body,
            })
        };
        let why = json!({ "reason": "typed wrong" });
        let customer = 1 + i64::from(dice.chance(40));
        let method = 1 + i64::from(dice.chance(40));
        match step.kind {
            SellCash | SellPack => {
                let products = match step.kind {
                    SellPack => vec![PEN_BOX, 1],
                    _ => Self::some(dice),
                };
                let (lines, total) = self.goods(dice, &products);
                let off = if dice.chance(20) { total / 11 } else { 0 };
                post(
                    who,
                    "/sales".into(),
                    json!({
                    "price_level": 1, "paid_cents": total - off, "discount_cents": off, "lines": lines }),
                )
            }
            SellTwoWays => {
                let (lines, total) = self.goods(dice, &[1, 2]);
                let first = dice.small(total + 1);
                let parts = [(1, first), (2, total - first)];
                let parts: Vec<Value> = parts
                    .iter()
                    .filter(|part| part.1 > 0)
                    .map(|part| json!({ "method_id": part.0, "amount_cents": part.1 }))
                    .collect();
                post(
                    who,
                    "/sales".into(),
                    json!({ "price_level": 1, "payments": parts, "lines": lines }),
                )
            }
            SellCredit => {
                let products = Self::some(dice);
                let (lines, total) = self.goods(dice, &products);
                let paid = if dice.chance(50) {
                    0
                } else {
                    dice.small(total + 1)
                };
                post(
                    who,
                    "/sales".into(),
                    json!({ "customer_id": customer, "price_level": 1,
                    "paid_cents": paid, "due_cents": total - paid, "lines": lines }),
                )
            }
            SellOrder => {
                let order = self.one(dice, &format!(
                    "orders x WHERE shop_id = {shop} AND closed_on IS NULL AND customer_id IS NOT NULL"))?;
                let customer = self.number(&format!(
                    "SELECT customer_id FROM orders WHERE id = {order}"
                ))?;
                let seen = self.sum(&format!("SELECT sales FROM orders WHERE id = {order}"));
                let (lines, total) = self.goods(dice, &[1]);
                post(
                    owner,
                    "/sales".into(),
                    json!({ "customer_id": customer, "price_level": 1,
                    "paid_cents": 0, "due_cents": total, "order_id": order, "seen_sales": seen, "lines": lines }),
                )
            }
            PayOneSale => {
                let due = "total_cents - paid_cents - credited_cents";
                let sale = self.one(
                    dice,
                    &format!("sales x WHERE shop_id = {shop} AND {due} > 0"),
                )?;
                let due = self.sum(&format!("SELECT {due} FROM sales WHERE id = {sale}"));
                post(
                    owner,
                    format!("/sales/{sale}/receipts"),
                    json!({
                    "amount_cents": Self::part(dice, due), "method_id": method, "seen_due_cents": due }),
                )
            }
            PayOldest | PayAhead => {
                let due = self.sum(&format!(
                    "SELECT SUM(total_cents - paid_cents - credited_cents) FROM sales
                     WHERE shop_id = {shop} AND customer_id = {customer}"
                ));
                let keep = step.kind == PayAhead;
                if due == 0 && !keep {
                    return None;
                }
                let amount = if keep {
                    due + 1 + dice.small(5_000)
                } else {
                    Self::part(dice, due)
                };
                post(
                    owner,
                    format!("/customers/{customer}/receipts"),
                    json!({ "amount_cents": amount,
                    "method_id": method, "seen_due_cents": due, "keep_rest": keep }),
                )
            }
            HandBackAhead => {
                let ahead = self.sum(&format!(
                    "SELECT amount_cents FROM customer_ahead
                    WHERE customer_id = {customer} AND shop_id = {shop}"
                ));
                if ahead == 0 {
                    return None;
                }
                post(
                    owner,
                    format!("/customers/{customer}/paybacks"),
                    json!({
                    "amount_cents": Self::part(dice, ahead), "seen_ahead_cents": ahead, "method_id": method }),
                )
            }
            VoidReceipt => {
                let one = self.one(
                    dice,
                    &format!("receipts x WHERE shop_id = {shop} AND NOT voided"),
                )?;
                post(owner, format!("/receipts/{one}/void"), why)
            }
            TakeBack | TakeBackBroken | MendSale => {
                let today = "business_date = (now() AT TIME ZONE 'Asia/Yangon')::DATE";
                let sale = self.one(
                    dice,
                    &format!(
                        "sales x WHERE shop_id = {shop} AND {today} AND EXISTS
                     (SELECT 1 FROM sale_lines WHERE sale_id = x.id AND returned_qty < qty)"
                    ),
                )?;
                let rows = self
                    .book
                    .query(
                        &format!(
                            "SELECT id, qty - returned_qty, returned_qty FROM sale_lines
                     WHERE sale_id = {sale} AND returned_qty < qty ORDER BY id"
                        ),
                        &[],
                    )
                    .unwrap();
                let mut lines = Vec::new();
                for row in &rows {
                    let (line, left, seen): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
                    if step.kind == MendSale || lines.is_empty() || dice.chance(50) {
                        let qty = if step.kind == MendSale {
                            left
                        } else {
                            Self::part(dice, left)
                        };
                        lines.push(
                            json!({ "sale_line_id": line, "qty": qty, "seen_returned_qty": seen,
                                           "broken": step.kind == TakeBackBroken }),
                        );
                    }
                }
                post(
                    who,
                    "/returns".into(),
                    json!({ "sale_id": sale, "lines": lines,
                    "only_this_sale": step.kind == MendSale }),
                )
            }
            TakeBackWithoutVoucher => {
                let (product, qty) = (PRODUCTS[dice.pick(3)], 1 + dice.small(3));
                let price = self.price(product);
                post(
                    owner,
                    "/returns".into(),
                    json!({ "customer_id": customer, "lines": [
                    { "product_id": product, "qty": qty, "unit_price_cents": price }] }),
                )
            }
            CheckBroken => {
                let listed = self.number(&format!(
                    "SELECT id FROM sale_return_lines WHERE broken_left > 0 ORDER BY id DESC OFFSET {} LIMIT 1",
                    dice.below(2)
                ))?;
                let outcome = ["damaged", "good", "missing"][dice.pick(3)];
                post(
                    owner,
                    format!("/broken/{listed}/check"),
                    json!({ "qty": 1, "outcome": outcome }),
                )
            }
            AskCorrection => {
                let sale = self.one(dice, &format!(
                    "sales x WHERE shop_id = {shop} AND NOT old_debt AND NOT EXISTS
                     (SELECT 1 FROM corrections WHERE sale_id = x.id AND status = 'open')
                     AND EXISTS (SELECT 1 FROM sale_lines WHERE sale_id = x.id AND returned_qty < qty)"))?;
                let row = self
                    .book
                    .query_one(
                        &format!(
                            "SELECT id, qty - returned_qty, returned_qty FROM sale_lines
                     WHERE sale_id = {sale} AND returned_qty < qty ORDER BY id LIMIT 1"
                        ),
                        &[],
                    )
                    .unwrap();
                let (line, left, seen): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
                let mut body = json!({ "sale_id": sale, "reason": "typed_wrong", "less": [
                    { "sale_line_id": line, "qty": Self::part(dice, left), "seen_returned_qty": seen }] });
                if dice.chance(50) {
                    let (lines, total) = self.goods(dice, &[2]);
                    body["more"] = json!({ "customer_id": customer, "price_level": 1, "paid_cents": 0,
                                           "due_cents": total, "lines": lines });
                }
                post(owner, "/corrections".into(), body)
            }
            ApproveCorrection | RefuseCorrection => {
                let one = self.one(dice, "corrections x WHERE status = 'open'")?;
                if step.kind == RefuseCorrection {
                    return post(OWNER_IN[1], format!("/corrections/{one}/refuse"), why);
                }
                // What would be handed back comes from the page of the correction, see `live`.
                post(
                    OWNER_IN[1],
                    format!("/corrections/{one}/approve"),
                    json!({ "seen_refund_cents": null }),
                )
            }
            Buy | BuyOnCredit | ReplacePurchase => {
                let mut lines = Vec::new();
                let mut total = 0;
                for &product in &PRODUCTS[..=dice.pick(3)] {
                    let (qty, price) = (1 + dice.small(40), 100 + dice.small(900));
                    total += qty * price;
                    lines.push(
                        json!({ "product_id": product, "qty": qty, "unit_price_cents": price }),
                    );
                }
                let mut body = json!({ "supplier_id": 1 + dice.small(2), "lines": lines,
                                       "freight_cents": dice.small(300) });
                if step.kind == BuyOnCredit {
                    body["paid_cents"] = json!(dice.small(total));
                }
                if step.kind == ReplacePurchase {
                    let old = self.one(
                        dice,
                        &format!(
                            "purchases x WHERE shop_id = {shop} AND NOT voided AND NOT old_debt"
                        ),
                    )?;
                    body["replaces_id"] = json!(old);
                    body["reason"] = json!("typed wrong");
                }
                post(owner, "/purchases".into(), body)
            }
            PaySupplier => {
                let due = "goods_cents - paid_cents - credited_cents";
                let one = self.one(
                    dice,
                    &format!("purchases x WHERE shop_id = {shop} AND NOT voided AND {due} > 0"),
                )?;
                let due = self.sum(&format!("SELECT {due} FROM purchases WHERE id = {one}"));
                post(
                    owner,
                    format!("/purchases/{one}/payments"),
                    json!({
                    "amount_cents": Self::part(dice, due), "method_id": method, "seen_due_cents": due }),
                )
            }
            VoidSupplierPayment => {
                let one = self.one(
                    dice,
                    &format!("supplier_payments x WHERE shop_id = {shop} AND NOT voided"),
                )?;
                post(owner, format!("/supplier-payments/{one}/void"), why)
            }
            VoidPurchase => {
                let one = self.one(
                    dice,
                    &format!("purchases x WHERE shop_id = {shop} AND NOT voided AND NOT old_debt"),
                )?;
                post(owner, format!("/purchases/{one}/void"), why)
            }
            SendBack => {
                let one = self.one(dice, &format!(
                    "purchases x WHERE shop_id = {shop} AND NOT voided AND NOT old_debt AND EXISTS
                     (SELECT 1 FROM purchase_lines WHERE purchase_id = x.id AND returned_stock_qty < stock_qty)"))?;
                let row = self.book.query_one(&format!(
                    "SELECT id, stock_qty - returned_stock_qty, returned_stock_qty FROM purchase_lines
                     WHERE purchase_id = {one} AND returned_stock_qty < stock_qty ORDER BY id LIMIT 1"), &[]).unwrap();
                let (line, left, seen): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
                post(
                    owner,
                    "/purchase-returns".into(),
                    json!({ "purchase_id": one, "lines": [
                    { "purchase_line_id": line, "qty": 1 + dice.small(left), "unit": "sale",
                      "seen_returned_stock_qty": seen }] }),
                )
            }
            ReceiveFromSupplier => {
                let open = "total_cents - received_cents - credited_cents";
                let one = self.one(
                    dice,
                    &format!(
                        "purchase_returns x WHERE shop_id = {shop} AND NOT voided AND {open} > 0"
                    ),
                )?;
                let open = self.sum(&format!(
                    "SELECT {open} FROM purchase_returns WHERE id = {one}"
                ));
                post(
                    owner,
                    format!("/purchase-returns/{one}/receive"),
                    json!({
                    "amount_cents": Self::part(dice, open), "seen_open_cents": open, "method_id": method }),
                )
            }
            VoidSendBack => {
                let one = self.one(
                    dice,
                    &format!("purchase_returns x WHERE shop_id = {shop} AND NOT voided"),
                )?;
                post(owner, format!("/purchase-returns/{one}/void"), why)
            }
            Send => {
                let lines: Vec<Value> = [1, 2]
                    .iter()
                    .map(|product| json!({ "product_id": product, "qty": 1 + dice.small(6) }))
                    .collect();
                post(
                    owner,
                    "/transfers".into(),
                    json!({ "to_shop_id": 3 - shop, "lines": lines }),
                )
            }
            CountRight | CountShort => {
                let one = self.one(dice, "transfers x WHERE to_shop_id < 3 AND NOT EXISTS
                    (SELECT 1 FROM transfer_lines WHERE transfer_id = x.id AND counted_qty IS NOT NULL)")?;
                let to = self.number(&format!(
                    "SELECT to_shop_id FROM transfers WHERE id = {one}"
                ))?;
                let rows = self.book.query(&format!(
                    "SELECT product_id, qty FROM transfer_lines WHERE transfer_id = {one} ORDER BY id"), &[]).unwrap();
                let lines: Vec<Value> = rows
                    .iter()
                    .map(|row| {
                        let (product, qty): (i64, i64) = (row.get(0), row.get(1));
                        let off = if step.kind == CountShort {
                            dice.below(3) as i64 - 1
                        } else {
                            0
                        };
                        json!({ "product_id": product, "qty": (qty + off).max(0) })
                    })
                    .collect();
                let who = OWNER_IN[usize::try_from(to - 1).unwrap()];
                post(
                    who,
                    format!("/transfers/{one}/count"),
                    json!({ "lines": lines }),
                )
            }
            CorrectTransfer => {
                let one = self.one(dice, "transfers x WHERE to_shop_id < 3")?;
                let from =
                    self.number(&format!("SELECT shop_id FROM transfers WHERE id = {one}"))?;
                let who = OWNER_IN[usize::try_from(from - 1).unwrap()];
                post(
                    who,
                    format!("/transfers/{one}/correct"),
                    json!({ "lines": [
                    { "product_id": 1, "qty": dice.small(7) }, { "product_id": 2, "qty": dice.small(7) }] }),
                )
            }
            SettleTransfer => {
                let row = self.book.query_opt(
                    "SELECT t.id, t.shop_id, l.product_id, l.qty - l.counted_qty FROM transfers t
                     JOIN transfer_lines l ON l.transfer_id = t.id
                     WHERE l.counted_qty IS NOT NULL AND l.counted_qty <> l.qty
                     ORDER BY t.id DESC, l.id LIMIT 1", &[]).unwrap()?;
                let (one, from, product, missing): (i64, i64, i64, i64) =
                    (row.get(0), row.get(1), row.get(2), row.get(3));
                let outcome = match missing > 0 {
                    true => ["back_to_sender", "lost_by_sender", "lost_by_receiver"][dice.pick(3)],
                    false => "also_sent",
                };
                let who = OWNER_IN[usize::try_from(from - 1).unwrap()];
                post(
                    who,
                    format!("/transfers/{one}/settle"),
                    json!({ "reason": "looked for",
                    "lines": [{ "product_id": product, "qty": missing.abs(), "outcome": outcome }] }),
                )
            }
            CountShelf => {
                let mut lines = Vec::new();
                for product in [1, 2] {
                    let held = self.held(shop, product);
                    let seen = self.sum(&format!(
                        "SELECT GREATEST(m.last_move, p.count_from) FROM products p
                         LEFT JOIN stock m ON m.shop_id = {shop} AND m.product_id = COALESCE(p.base_product_id, p.id)
                         WHERE p.id = {product}"));
                    lines.push(json!({ "product_id": product, "last_move": seen,
                                       "qty": (held + dice.below(5) as i64 - 2).max(0) }));
                }
                post(owner, "/stock-checks".into(), json!({ "lines": lines }))
            }
            CorrectShelf | AcceptShelf => {
                let one = self.one(
                    dice,
                    &format!("stock_check_lines x WHERE status = 'open' AND shop_id = {shop}"),
                )?;
                if step.kind == AcceptShelf {
                    return post(
                        owner,
                        format!("/stock-check-lines/{one}/accept"),
                        json!({ "note": "entered twice" }),
                    );
                }
                // What came and went since is filled in from the page, see `live`.
                post(
                    owner,
                    format!("/stock-check-lines/{one}/correct"),
                    json!({ "note": "gone",
                    "came_since_qty": null, "went_since_qty": null, "unit_cost_cents": 200 }),
                )
            }
            AdjustStock => {
                let product = 1 + dice.small(2);
                let held = self.held(shop, product);
                post(
                    owner,
                    "/stock-adjustments".into(),
                    json!({ "shop_id": shop, "product_id": product,
                    "reason": "count", "qty_change": 1 + dice.small(9), "unit_cost_cents": 150, "seen_qty": held }),
                )
            }
            Spend => post(
                owner,
                "/expenses".into(),
                json!({ "category": "Tea",
                "amount_cents": 1 + dice.small(900), "method_id": method }),
            ),
            VoidExpense => {
                let one = self.one(
                    dice,
                    &format!("expenses x WHERE shop_id = {shop} AND NOT voided"),
                )?;
                post(owner, format!("/expenses/{one}/void"), why)
            }
            MoveCash => post(
                owner,
                "/cash-moves".into(),
                json!({
                "direction": (["in", "out"][dice.pick(2)]), "amount_cents": 1 + dice.small(900),
                "other_shop_id": 3 - shop }),
            ),
            VoidCashMove => {
                let one = self.one(
                    dice,
                    &format!("cash_moves x WHERE shop_id = {shop} AND NOT voided"),
                )?;
                post(owner, format!("/cash-moves/{one}/void"), why)
            }
            // The amounts come from the page of the day, see `live`.
            CountDrawer | CountDrawerWrong => post(
                owner,
                "/cash-counts".into(),
                json!({
                "counted_cents": null, "off": if step.kind == CountDrawer { 0 } else { 1 + dice.small(700) } }),
            ),
            AcceptDrawer => post(
                owner,
                "/cash-counts/accept".into(),
                json!({ "shop_id": shop,
                "reason": "looked for", "count_id": null, "expected_cents": null, "date": null }),
            ),
            WriteOrder => post(
                owner,
                "/orders".into(),
                json!({ "customer_id": customer, "urgent": dice.chance(30),
                "lines": [{ "product_id": 1, "qty": 1 + dice.small(9) }, { "product_id": 2, "qty": 1 }] }),
            ),
            BeginOrder | FinishOrder | SendOrderBack | CancelOrder => {
                let one = self.one(dice, &format!("orders x WHERE shop_id = {shop} AND closed_on IS NULL AND delivery_id IS NULL"))?;
                let status: String = self
                    .book
                    .query_one(&format!("SELECT status FROM orders WHERE id = {one}"), &[])
                    .unwrap()
                    .get(0);
                let (path, body) = match step.kind {
                    BeginOrder => ("start", json!({ "status": status, "person_id": 1 })),
                    FinishOrder => ("finish", json!({ "status": status, "person_id": 1 })),
                    SendOrderBack => ("back", json!({ "status": status, "reason": "missing" })),
                    _ => ("cancel", json!({ "reason": "not wanted" })),
                };
                post(owner, format!("/orders/{one}/{path}"), body)
            }
            Deliver => {
                let one = self.one(
                    dice,
                    &format!(
                        "orders x WHERE shop_id = {shop} AND status = 'packed'
                    AND closed_on IS NULL AND delivery_id IS NULL"
                    ),
                )?;
                post(
                    owner,
                    "/deliveries".into(),
                    json!({ "order_ids": [one], "person_id": 1 }),
                )
            }
            Delivered | CancelDelivery => {
                let one = self.one(
                    dice,
                    &format!(
                        "deliveries x WHERE shop_id = {shop}
                    AND delivered_at IS NULL AND cancelled_reason IS NULL"
                    ),
                )?;
                match step.kind {
                    Delivered => post(
                        owner,
                        format!("/deliveries/{one}/deliver"),
                        json!({ "photos": [] }),
                    ),
                    _ => post(
                        owner,
                        format!("/deliveries/{one}/cancel"),
                        json!({ "reason": "no car" }),
                    ),
                }
            }
            ChangePrice => Some(Ask {
                name: "step",
                who: owner,
                method: "PUT",
                path: "/products/2/prices".into(),
                body: json!({ "1": 500 + 50 * dice.small(20) }),
            }),
        }
    }
}

/// What somebody reads on the page before they press the button.
async fn live(shops: &Copy, ask: &mut Ask) {
    let look = |path: String| {
        let look = Ask {
            name: "look",
            who: ask.who,
            method: "GET",
            path,
            body: Value::Null,
        };
        shops.send("", &look)
    };
    if ask.path.ends_with("/approve") {
        let page = look(ask.path.trim_end_matches("/approve").to_owned()).await;
        ask.body["seen_refund_cents"] = page.body["now"]["refund_cents"].clone();
    } else if ask.path.ends_with("/correct") && ask.path.starts_with("/stock-check-lines") {
        let id: i64 = ask.path.split('/').nth(2).unwrap().parse().unwrap();
        let list = look("/stock-checks?open=true".into()).await;
        let checks = list.body.as_array().cloned().unwrap_or_default();
        let mut lines = checks
            .iter()
            .flat_map(|check| check["lines"].as_array().into_iter().flatten());
        let line = lines
            .find(|line| line["id"] == id)
            .cloned()
            .unwrap_or_default();
        for field in ["came_since_qty", "went_since_qty"] {
            ask.body[field] = line[field].as_i64().unwrap_or(0).into();
        }
    } else if ask.path == "/cash-counts" || ask.path == "/cash-counts/accept" {
        let day = look("/cash-day".into()).await.body;
        let expected = day["expected_cents"].as_i64().unwrap_or(0);
        if ask.path == "/cash-counts" {
            let off = ask.body["off"].as_i64().unwrap();
            ask.body = json!({ "counted_cents": (expected + off).max(0) });
        } else {
            ask.body["expected_cents"] = json!(expected);
            ask.body["date"] = day["date"].clone();
            ask.body["count_id"] = day["counts"]
                .as_array()
                .and_then(|counts| counts.last())
                .map_or(json!(0), |count| count["id"].clone());
        }
    }
}

/// What goes wrong at a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trouble {
    None,
    Cut(Plan),
    /// The answer is lost, and the same voucher is sent again at once.
    Again,
    /// The same voucher is on its way twice at the same moment.
    TwiceAtOnce,
    /// It is sent again only after the next step.
    AgainLater,
    Restart,
}

struct Lived {
    /// The status of each step, 0 where there was nothing to do.
    statuses: Vec<u16>,
    steps: Vec<u64>,
    content: String,
    story: String,
}

fn has_key(path: &str) -> bool {
    !(path.ends_with("/cancel")
        || path.ends_with("/deliver")
        || path.ends_with("/prices")
        || path.ends_with("/accept") && path.starts_with("/stock-check-lines"))
}

async fn insist(shops: &Copy, key: &str, ask: &Ask) -> Answer {
    for _ in 0..200 {
        let answer = shops.send(key, ask).await;
        if answer.status != 503 {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no answer to {ask:?}");
}

struct Seat<'a> {
    world: &'a World,
    runtime: tokio::runtime::Runtime,
    plant: String,
}

impl Seat<'_> {
    fn live(&self, script: &[Step], troubles: &[Trouble]) -> Result<Lived, String> {
        let mut shops = self.world.copy();
        let mut eyes = Eyes {
            book: Client::connect(&shops.address, NoTls).unwrap(),
        };
        let mut lived = Lived {
            statuses: Vec::new(),
            steps: Vec::new(),
            content: String::new(),
            story: String::new(),
        };
        let mut later: Option<(String, Ask, Answer)> = None;
        for (at, step) in script.iter().enumerate() {
            let trouble = troubles.get(at).copied().unwrap_or(Trouble::None);
            let Some(mut ask) = eyes.decide(*step) else {
                lived.statuses.push(0);
                lived.steps.push(0);
                continue;
            };
            let key = format!("step-{at}");
            if trouble == Trouble::Restart {
                shops.restart();
            }
            let answer = self.runtime.block_on(async {
                live(&shops, &mut ask).await;
                shops.gate.set(match trouble {
                    Trouble::Cut(plan) => plan,
                    _ => Plan::StopBefore(u64::MAX),
                });
                match trouble {
                    Trouble::TwiceAtOnce if has_key(&ask.path) => {
                        let (one, two) =
                            tokio::join!(insist(&shops, &key, &ask), insist(&shops, &key, &ask));
                        if one.status != two.status {
                            return Err(format!("two answers: {one:?} and {two:?}"));
                        }
                        Ok(one)
                    }
                    _ => Ok(insist(&shops, &key, &ask).await),
                }
            });
            lived.steps.push(shops.gate.steps());
            shops.gate.set(Plan::Pass);
            let told = answer.as_ref().map_or_else(Clone::clone, |answer| {
                format!("{} {}", answer.status, answer.body)
            });
            writeln!(
                lived.story,
                "{at}. {:?} [{trouble:?}] {} {} {} -> {told}",
                step.kind, ask.who, ask.path, ask.body
            )
            .unwrap();
            let fault = |what: String| Err(format!("{what} at step {at}\n{}", lived.story));
            let answer = match answer {
                Ok(answer) => answer,
                Err(what) => return fault(what),
            };
            if answer.status >= 500 {
                return fault("a fault of the server".into());
            }
            if let Some((key, ask, before)) = later.take() {
                let again = self.runtime.block_on(insist(&shops, &key, &ask));
                if before.worked() && again.status != before.status {
                    return fault(format!("sent again later: {again:?}, before {before:?}"));
                }
            }
            if has_key(&ask.path) && answer.worked() {
                match trouble {
                    Trouble::Again => {
                        let again = self.runtime.block_on(insist(&shops, &key, &ask));
                        // The day's answer shows the day as it is by then.
                        if again != answer && !ask.path.starts_with("/cash-counts") {
                            return fault(format!("another answer the second time: {again:?}"));
                        }
                    }
                    Trouble::AgainLater => later = Some((key.clone(), ask.clone(), answer.clone())),
                    _ => {}
                }
            }
            let hurt = trouble != Trouble::None && answer.worked();
            match self.plant.as_str() {
                "twice" if hurt && ask.path == "/expenses" => {
                    drop(self.runtime.block_on(insist(&shops, "another key", &ask)));
                }
                "lost" if hurt && ask.path == "/sales" => {
                    eyes.book
                        .batch_execute(
                            "UPDATE sales SET remark = 'x' WHERE id = (SELECT MAX(id) FROM sales)",
                        )
                        .unwrap();
                }
                "half" if hurt => {
                    eyes.book.batch_execute("UPDATE stock SET value_cents = value_cents + 1 WHERE qty > 0 AND value_cents > 0").unwrap();
                }
                _ => {}
            }
            // A cut after the saving makes the second try of a change without a key a refusal.
            let cut = matches!(trouble, Trouble::Cut(_)) && !has_key(&ask.path);
            lived.statuses.push(if cut { 0 } else { answer.status });
        }
        if let Some((key, ask, before)) = later {
            let again = self.runtime.block_on(insist(&shops, &key, &ask));
            if before.worked() && again.status != before.status {
                return Err(format!("sent again at the end: {again:?}\n{}", lived.story));
            }
        }
        lived.content = books(&shops);
        let problems = ops::check(&shops.address)
            .unwrap_or_else(|error| vec![format!("check failed: {error}")]);
        match problems.is_empty() {
            true => Ok(lived),
            false => Err(format!("does not add up: {problems:?}\n{}", lived.story)),
        }
    }

    fn compare(&self, script: &[Step], calm: &Lived, troubles: &[Trouble]) -> Result<(), String> {
        let rough = self.live(script, troubles)?;
        let pairs = calm.statuses.iter().zip(&rough.statuses);
        if let Some(at) = pairs
            .clone()
            .position(|(calm, rough)| *rough != 0 && calm != rough)
        {
            return Err(format!(
                "step {at} ended in another way\ncalm:\n{}\nrough:\n{}",
                calm.story, rough.story
            ));
        }
        if calm.content != rough.content {
            return Err(format!(
                "other books\n{}\ncalm:\n{}\nrough:\n{}",
                difference(&calm.content, &rough.content),
                calm.story,
                rough.story
            ));
        }
        Ok(())
    }

    /// Two people at once: the first one's step is stopped before one of its messages, and the
    /// second one's whole step runs in between. It must be as if one had come after the other.
    fn overlap(
        &self,
        before: &[Step],
        first: Step,
        second: Step,
        stop: u64,
    ) -> Result<bool, String> {
        let mut ends = Vec::new();
        let mut told = String::new();
        for order in 0..3 {
            let mut shops = self.world.copy();
            let mut eyes = Eyes {
                book: Client::connect(&shops.address, NoTls).unwrap(),
            };
            for (at, step) in before.iter().enumerate() {
                if let Some(mut ask) = eyes.decide(*step) {
                    self.runtime.block_on(async {
                        live(&shops, &mut ask).await;
                        insist(&shops, &format!("step-{at}"), &ask).await
                    });
                }
            }
            let (Some(mut one), Some(mut two)) = (eyes.decide(first), eyes.decide(second)) else {
                return Ok(false);
            };
            let answers = self.runtime.block_on(async {
                live(&shops, &mut one).await;
                live(&shops, &mut two).await;
                match order {
                    0 => {
                        let a = insist(&shops, "one-key", &one).await;
                        (a, insist(&shops, "two-key", &two).await)
                    }
                    1 => {
                        let b = insist(&shops, "two-key", &two).await;
                        (insist(&shops, "one-key", &one).await, b)
                    }
                    _ => {
                        shops.gate.set(Plan::StopBefore(stop));
                        let a = tokio::spawn(shops.send("one-key", &one));
                        until("the first to stop", || {
                            shops.gate.was_reached() || a.is_finished()
                        })
                        .await;
                        let b = tokio::spawn(shops.send("two-key", &two));
                        let began = std::time::Instant::now();
                        until("the second", || {
                            b.is_finished()
                                || shops.someone_waits()
                                || began.elapsed() > Duration::from_millis(300)
                        })
                        .await;
                        shops.gate.release();
                        let (mut a, mut b) = (a.await.unwrap(), b.await.unwrap());
                        // Busy means send it again, as the app does.
                        if a.status == 503 {
                            a = insist(&shops, "one-key", &one).await;
                        }
                        if b.status == 503 {
                            b = insist(&shops, "two-key", &two).await;
                        }
                        (a, b)
                    }
                }
            });
            writeln!(
                told,
                "{order}: {} {} -> {:?}\n   {} {} -> {:?}",
                one.path, one.body, answers.0, two.path, two.body, answers.1
            )
            .unwrap();
            if answers.0.status >= 500 || answers.1.status >= 500 {
                return Err(format!("a fault of the server, stopped at {stop}\n{told}"));
            }
            let problems = ops::check(&shops.address).unwrap_or_else(|error| vec![error]);
            if !problems.is_empty() {
                return Err(format!(
                    "does not add up, stopped at {stop}: {problems:?}\n{told}"
                ));
            }
            ends.push((answers.0.status, answers.1.status, books(&shops)));
        }
        let met = ends.pop().unwrap();
        match ends.contains(&met) {
            true => Ok(true),
            false => Err(format!(
                "neither order gives these books, stopped at {stop}\nagainst the first order:\n{}\nagainst the second:\n{}\n{told}",
                difference(&ends[0].2, &met.2),
                difference(&ends[1].2, &met.2)
            )),
        }
    }
}

/// Everything in the database. The fingerprint of a request holds internal numbers of the vouchers it
/// names, which broken tries use up, so only its key is kept.
fn books(shops: &Copy) -> String {
    let lines = shops.content();
    let lines = lines
        .lines()
        .map(|line| match line.strip_prefix("requests ") {
            Some(rest) => format!("requests {}\n", rest.split(',').next().unwrap()),
            None => format!("{line}\n"),
        });
    let mut lines: Vec<String> = lines.collect();
    lines.sort();
    lines.concat()
}

fn set(name: &str, usual: u64) -> u64 {
    std::env::var(name).map_or(usual, |value| value.parse().unwrap())
}

fn script(dice: &mut Dice, kinds: &[Kind]) -> Vec<Step> {
    kinds
        .iter()
        .map(|&kind| Step {
            kind,
            luck: dice.next(),
        })
        .collect()
}

/// Several people live their stories at the same time in the same shops, each in its own order.
fn mixed(dice: &mut Dice) -> Vec<Step> {
    let many = 2 + dice.pick(3);
    let mut people: Vec<&[Kind]> = (0..many)
        .map(|_| STORIES[dice.pick(STORIES.len())].1)
        .collect();
    let mut kinds = Vec::new();
    while !people.is_empty() {
        let who = dice.pick(people.len());
        let (first, rest) = people[who].split_first().unwrap();
        kinds.push(*first);
        people[who] = rest;
        people.retain(|rest| !rest.is_empty());
    }
    script(dice, &kinds)
}

fn work<T: Sync>(
    world: &World,
    jobs: &[T],
    each: impl Fn(&Seat<'_>, &T) -> Result<(), String> + Sync,
) {
    let (next, faults) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..common::lab::at_a_time().min(jobs.len()) {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap();
                let plant = std::env::var("JOURNEYS_PLANT").unwrap_or_default();
                let seat = Seat {
                    world,
                    runtime,
                    plant,
                };
                while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if let Err(fault) = each(&seat, job) {
                        let mut faults = faults.lock().unwrap();
                        faults.push(fault);
                        if faults.len() >= 8 {
                            return;
                        }
                    }
                }
            });
        }
    });
    let faults = faults.into_inner().unwrap();
    for fault in &faults {
        println!("\n=====\n{fault}");
    }
    assert!(faults.is_empty(), "{} faults", faults.len());
}

/// Every story by itself, with a cut before and after every message of every step.
#[tokio::test]
#[ignore = "takes long: cargo test --test journeys -- --ignored"]
async fn every_story_survives_a_cut_at_every_step() {
    let world = World::open().await;
    world.close();
    let first = set("JOURNEYS_SEED", 1);
    let jobs: Vec<(u64, usize)> = (first..first + set("JOURNEYS_LUCK", 1))
        .flat_map(|seed| (0..STORIES.len()).map(move |story| (seed, story)))
        .collect();
    let cuts = AtomicU64::new(0);
    let jobs = common::lab::share(jobs, "JOURNEYS_PART");
    work(&world, &jobs, |seat, &(seed, story)| {
        let (name, kinds) = STORIES[story];
        let script = script(&mut Dice::new(seed * 1_000 + story as u64), kinds);
        let place = |fault| format!("{name}, seed {seed}: {fault}");
        let calm = seat.live(&script, &[]).map_err(place)?;
        for (at, &steps) in calm.steps.iter().enumerate() {
            for message in 0..steps {
                for plan in [Plan::CutBefore(message), Plan::CutAfter(message)] {
                    let mut troubles = vec![Trouble::None; script.len()];
                    troubles[at] = Trouble::Cut(plan);
                    seat.compare(&script, &calm, &troubles).map_err(place)?;
                    cuts.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    });
    println!("{} cuts in {} stories", cuts.into_inner(), jobs.len());
}

#[tokio::test]
async fn mixed_stories_end_the_same_whatever_goes_wrong() {
    let world = World::open().await;
    world.close();
    let first = set("JOURNEYS_SEED", 1);
    let jobs: Vec<u64> = (first..first + set("JOURNEYS_RUNS", 12)).collect();
    let done = Mutex::new(BTreeMap::<String, [u64; 3]>::new());
    let (lives, met) = (AtomicU64::new(0), AtomicU64::new(0));
    work(&world, &jobs, |seat, &seed| {
        let mut dice = Dice::new(seed);
        let script = mixed(&mut dice);
        let place = |fault| format!("seed {seed}: {fault}");
        let calm = seat.live(&script, &[]).map_err(place)?;
        {
            let mut done = done.lock().unwrap();
            for (step, status) in script.iter().zip(&calm.statuses) {
                let place = usize::from(*status == 200) + 2 * usize::from(*status == 0);
                done.entry(format!("{:?}", step.kind)).or_default()[place] += 1;
            }
        }
        for _ in 0..set("JOURNEYS_LIVES", 4) {
            let troubles: Vec<Trouble> = calm
                .steps
                .iter()
                .map(|&steps| match dice.below(10) {
                    0..=2 if steps > 0 => Trouble::Cut(Plan::CutBefore(dice.below(steps))),
                    3..=4 if steps > 0 => Trouble::Cut(Plan::CutAfter(dice.below(steps))),
                    5 => Trouble::Again,
                    6 => Trouble::TwiceAtOnce,
                    7 => Trouble::AgainLater,
                    8 => Trouble::Restart,
                    _ => Trouble::None,
                })
                .collect();
            seat.compare(&script, &calm, &troubles).map_err(place)?;
            lives.fetch_add(1, Ordering::Relaxed);
        }
        for _ in 0..set("JOURNEYS_MEETINGS", 2) {
            let at = dice.pick(script.len() - 1);
            let stop = dice.below(calm.steps[at].max(1));
            if seat
                .overlap(&script[..at], script[at], script[at + 1], stop)
                .map_err(place)?
            {
                met.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    });
    println!(
        "{} stories lived again with faults, {} meetings",
        lives.into_inner(),
        met.into_inner()
    );
    println!(
        "kind: [refused, done, nothing to do] {:?}",
        done.into_inner().unwrap()
    );
}
