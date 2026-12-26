//! Two people who work at the same time. Each does something that is allowed, but one of them
//! acts on what was true a moment ago. The program has to notice, save nothing and say what is
//! true now. With that, the same person can go on.

mod common;

use common::lab::{Ask, CLERK, CUP, Copy, OWNER_IN, PEN, World, id};
use embryo_lite::ops;
use serde_json::{Value, json};

/// The owner, signed in to shop B in one window and to shop A in another.
const HERE: usize = OWNER_IN[1];
const THERE: usize = OWNER_IN[0];

struct Shops {
    copy: Copy,
    asked: usize,
}

impl Shops {
    fn of(world: &World) -> Self {
        Self {
            copy: world.copy(),
            asked: 0,
        }
    }

    /// Every request has a key of its own, as when different people press Save.
    async fn ask(
        &mut self,
        who: usize,
        method: &'static str,
        path: &str,
        body: &Value,
    ) -> (u16, Value) {
        let ask = Ask {
            name: "people",
            who,
            method,
            path: path.to_owned(),
            body: body.clone(),
        };
        self.asked += 1;
        let answer = self
            .copy
            .send(&format!("people-{}", self.asked), &ask)
            .await;
        assert!(answer.status < 500, "{ask:?}: {answer:?}");
        (answer.status, answer.body)
    }

    async fn look(&mut self, path: &str) -> Value {
        let (status, answer) = self.ask(HERE, "GET", path, &Value::Null).await;
        assert_eq!(status, 200, "{path}: {answer}");
        answer
    }

    async fn ok(&mut self, who: usize, method: &'static str, path: &str, body: &Value) -> Value {
        let (status, answer) = self.ask(who, method, path, body).await;
        assert_eq!(status, 200, "{method} {path} {body}: {answer}");
        answer
    }

    /// It is refused, nothing at all is saved, and the answer says what is true now.
    async fn refused(
        &mut self,
        who: usize,
        (method, path, body): (&'static str, &str, &Value),
        code: &str,
    ) -> Value {
        let before = self.copy.content();
        let (status, answer) = self.ask(who, method, path, body).await;
        assert_eq!(
            (status, answer["error"].as_str()),
            (409, Some(code)),
            "{method} {path} {body}: {answer}"
        );
        assert_eq!(before, self.copy.content(), "{method} {path} was refused");
        answer["detail"].clone()
    }

    async fn stock(&mut self, product: i64, shop: i64) -> i64 {
        let everywhere = self.look(&format!("/products/{product}/stock")).await;
        let mut rows = everywhere.as_array().unwrap().iter();
        rows.find(|row| row["shop_id"] == shop)
            .map_or(0, |row| row["qty"].as_i64().unwrap())
    }

    fn close(self) {
        let wrong = ops::check(&self.copy.address).unwrap();
        assert!(wrong.is_empty(), "{wrong:?}");
    }
}

async fn world() -> World {
    let world = World::open().await;
    world.close();
    world
}

fn with(mut body: Value, field: &str, value: Value) -> Value {
    body[field] = value;
    body
}

/// Both read, one saves, the other is refused. After reading again the other one can save too.
async fn second_must_look_again(
    shops: &mut Shops,
    (method, path): (&'static str, &str),
    body: Value,
    field: &str,
    code: &str,
) {
    shops.ok(HERE, method, path, &body).await;
    let now = shops.refused(HERE, (method, path, &body), code).await;
    assert_ne!(now[field], body[field], "{path}");
    let again = with(body, field, now[field].clone());
    shops.ok(HERE, method, path, &again).await;
}

#[tokio::test]
async fn one_payment_is_not_written_down_by_two_people() {
    let world = world().await;
    let ids = &world.ids;
    let mut shops = Shops::of(&world);
    let sale = shops.look(&format!("/sales/{}", ids.credit_sale)).await;
    let body = json!({ "amount_cents": 1_000, "seen_due_cents": sale["due_cents"] });
    let path = format!("/sales/{}/receipts", ids.credit_sale);
    second_must_look_again(
        &mut shops,
        ("POST", &path),
        body,
        "seen_due_cents",
        "due_changed",
    )
    .await;

    let due = shops.look("/customers/2/due").await["due_cents"].clone();
    let body = json!({ "amount_cents": 700, "seen_due_cents": due });
    second_must_look_again(
        &mut shops,
        ("POST", "/customers/2/receipts"),
        body,
        "seen_due_cents",
        "due_changed",
    )
    .await;

    let unpaid = shops.look("/suppliers/1/unpaid").await;
    let purchase = unpaid.as_array().unwrap().iter();
    let mut purchase = purchase.filter(|row| row["id"] == ids.debt_purchase);
    let due = purchase.next().unwrap()["due_cents"].clone();
    let body = json!({ "amount_cents": 600, "seen_due_cents": due });
    let path = format!("/purchases/{}/payments", ids.debt_purchase);
    second_must_look_again(
        &mut shops,
        ("POST", &path),
        body,
        "seen_due_cents",
        "due_changed",
    )
    .await;

    let open = shops.look("/suppliers/2/open-returns").await;
    let body = json!({ "amount_cents": 50, "seen_open_cents": open[0]["open_cents"] });
    let path = format!("/purchase-returns/{}/receive", ids.open_return);
    second_must_look_again(
        &mut shops,
        ("POST", &path),
        body,
        "seen_open_cents",
        "due_changed",
    )
    .await;
    shops.close();
}

#[tokio::test]
async fn the_same_goods_are_not_taken_back_by_two_people() {
    let world = world().await;
    let ids = &world.ids;
    let mut shops = Shops::of(&world);
    let sale = shops.look(&format!("/sales/{}", ids.paid_sale)).await;
    let back = |seen: &Value| {
        json!({ "sale_id": ids.paid_sale, "lines": [
            { "sale_line_id": ids.paid_line, "qty": 1, "seen_returned_qty": seen }] })
    };
    let first = back(&sale["lines"][0]["returned_qty"]);
    shops.ok(HERE, "POST", "/returns", &first).await;
    // Someone who may not see this sale only learns that it is no longer so.
    let nothing = shops
        .refused(CLERK, ("POST", "/returns", &first), "returned_changed")
        .await;
    assert_eq!(nothing, Value::Null);
    let now = shops
        .refused(HERE, ("POST", "/returns", &first), "returned_changed")
        .await;
    assert_eq!(now["sale_line_id"], ids.paid_line);
    shops
        .ok(CLERK, "POST", "/returns", &back(&now["seen_returned_qty"]))
        .await;

    let purchase = shops.look(&format!("/purchases/{}", ids.purchase)).await;
    let line = purchase["lines"].as_array().unwrap().iter();
    let line = line.clone().find(|line| line["id"] == ids.purchase_line);
    let back = |seen: &Value| {
        json!({ "purchase_id": ids.purchase, "lines": [
            { "purchase_line_id": ids.purchase_line, "qty": 1, "seen_returned_stock_qty": seen }] })
    };
    let first = back(&line.unwrap()["returned_stock_qty"]);
    shops.ok(HERE, "POST", "/purchase-returns", &first).await;
    let refused = ("POST", "/purchase-returns", &first);
    let now = shops.refused(HERE, refused, "returned_changed").await;
    assert_eq!(now["purchase_line_id"], ids.purchase_line);
    let again = back(&now["seen_returned_stock_qty"]);
    shops.ok(HERE, "POST", "/purchase-returns", &again).await;
    shops.close();
}

#[tokio::test]
async fn stock_is_not_corrected_by_two_people() {
    let world = world().await;
    let mut shops = Shops::of(&world);
    let have = shops.stock(PEN, 1).await;
    let body = json!({ "shop_id": 1, "product_id": PEN, "reason": "count", "qty_change": -2,
                       "seen_qty": have });
    second_must_look_again(
        &mut shops,
        ("POST", "/stock-adjustments"),
        body,
        "seen_qty",
        "stock_changed",
    )
    .await;
    shops.close();
}

#[tokio::test]
async fn many_goods_are_not_corrected_by_two_people() {
    let world = world().await;
    let mut shops = Shops::of(&world);
    let line = |product: i64, seen: i64| json!({ "product_id": product, "qty_change": 2, "unit_cost_cents": 300, "seen_qty": seen });
    let body = |lines: Value| json!({ "shop_id": 1, "reason": "count", "lines": lines });
    let (pens, cups) = (shops.stock(PEN, 1).await, shops.stock(CUP, 1).await);
    let one = body(json!([line(PEN, pens)]));
    shops.ok(HERE, "POST", "/stock-adjustments", &one).await;
    let both = body(json!([line(CUP, cups), line(PEN, pens)]));
    let refused = ("POST", "/stock-adjustments", &both);
    let now = shops.refused(HERE, refused, "stock_changed").await;
    // Only the pens have to be looked at again.
    let expected = json!([{ "product_id": PEN, "seen_qty": pens + 2 }]);
    assert_eq!(now["lines"], expected);
    let both = body(json!([line(CUP, cups), line(PEN, pens + 2)]));
    shops.ok(HERE, "POST", "/stock-adjustments", &both).await;
    shops.close();
}

#[tokio::test]
async fn nobody_takes_back_a_step_that_they_have_not_seen() {
    let world = world().await;
    let mut shops = Shops::of(&world);
    let sale = format!("/sales/{}", world.ids.credit_sale);
    let (steps, gate) = (format!("{sale}/steps"), json!({ "step": "at_gate" }));
    let first = id(&shops.ok(HERE, "POST", &steps, &gate).await);
    // Two people who both mark it make one mark.
    let same = id(&shops.ok(HERE, "POST", &steps, &gate).await);
    assert_eq!(first, same);
    let back = format!("/sale-steps/{first}/take-back");
    shops.ok(HERE, "POST", &back, &Value::Null).await;
    assert_eq!(
        shops.look(&sale).await["steps"].as_array().unwrap().len(),
        1
    );
    // Now it really is there. Whoever still sees the first mark leaves the new one alone.
    let second = id(&shops.ok(HERE, "POST", &steps, &gate).await);
    shops.ok(HERE, "POST", &back, &Value::Null).await;
    assert_eq!(shops.look(&sale).await["steps"][1]["id"], second);
    shops.close();
}

#[tokio::test]
async fn goods_sold_while_they_are_counted_are_counted_again() {
    let world = world().await;
    let mut shops = Shops::of(&world);
    let goods = json!({ "shop_id": 2, "product_id": CUP, "reason": "opening", "qty_change": 20,
                        "unit_cost_cents": 200, "seen_qty": shops.stock(CUP, 2).await });
    shops.ok(HERE, "POST", "/stock-adjustments", &goods).await;
    let marks = format!("/products?ids={CUP},{PEN}&counting=true");
    let seen = shops.look(&marks).await;
    let shelf = shops.stock(CUP, 2).await;
    let pens = shops.stock(PEN, 2).await.max(0);
    let count = |cups: i64, marks: &Value| {
        json!({ "lines": [
            { "product_id": CUP, "qty": cups, "last_move": marks[0]["last_move"] },
            { "product_id": PEN, "qty": pens, "last_move": marks[1]["last_move"] }] })
    };
    let sale = json!({ "paid_cents": 2_000, "lines": [{ "product_id": CUP, "qty": 2 }] });
    shops.ok(CLERK, "POST", "/sales", &sale).await;
    let late = count(shelf, &seen);
    let now = shops
        .refused(HERE, ("POST", "/stock-checks", &late), "moved_since")
        .await;
    // Only the cups have to be counted again.
    assert_eq!(now["product_ids"], json!([CUP]));
    let seen = shops.look(&marks).await;
    let right = count(shelf - 2, &seen);
    shops.ok(HERE, "POST", "/stock-checks", &right).await;
    // A sale in another shop is no reason to count again.
    let seen = shops.look(&marks).await;
    shops.ok(THERE, "POST", "/sales", &sale).await;
    let right = count(shelf - 2, &seen);
    shops.ok(HERE, "POST", "/stock-checks", &right).await;
    shops.close();
}

#[tokio::test]
async fn one_delivery_is_not_bought_twice_and_one_order_not_sold_twice() {
    let world = world().await;
    let ids = &world.ids;
    let mut shops = Shops::of(&world);
    let line = json!([{ "product_id": CUP, "qty": 5, "unit_price_cents": 200 }]);
    let bought = json!({ "supplier_id": 1, "paid_cents": 0, "lines": line,
                         "arrival_id": ids.other_arrival });
    let first = id(&shops.ok(HERE, "POST", "/purchases", &bought).await);
    let refused = ("POST", "/purchases", &bought);
    let now = shops.refused(HERE, refused, "already_entered").await;
    assert_eq!(now["purchase_id"], first);
    let sold = json!({ "customer_id": 1, "paid_cents": 2_000, "order_id": ids.order,
                       "lines": [{ "product_id": PEN, "qty": 2 }] });
    let first = id(&shops.ok(HERE, "POST", "/sales", &sold).await);
    let refused = ("POST", "/sales", &sold);
    let now = shops.refused(HERE, refused, "already_sold").await;
    assert_eq!(now["sale_id"], first);
    // Whoever knows of the first sale can send the rest.
    let mut rest = sold.clone();
    rest["seen_sales"] = now["seen_sales"].clone();
    let rest = id(&shops.ok(HERE, "POST", "/sales", &rest).await);

    // Joining them afterwards does not take the place of the first one either.
    let path = format!("/arrivals/{}/purchase", ids.other_arrival);
    let other = json!({ "purchase_id": ids.debt_purchase });
    shops
        .refused(HERE, ("PUT", &path, &other), "already_entered")
        .await;
    let nothing = json!({ "purchase_id": null });
    shops.ok(HERE, "PUT", &path, &nothing).await;
    shops.ok(HERE, "PUT", &path, &other).await;
    let path = format!("/orders/{}", ids.order);
    let order = shops.look(&path).await;
    let sales = order["sales"].as_array().unwrap().iter().map(id);
    assert_eq!(sales.collect::<Vec<_>>(), [first, rest]);
    let join = |sale: i64| {
        json!({ "destination": null, "note": "", "photo": null, "urgent": false,
                "sale_ids": [first, rest, sale], "version": order["version"] })
    };
    let one = ("PUT", path.as_str(), &join(ids.paid_sale));
    shops.ok(HERE, one.0, one.1, one.2).await;
    let other = ("PUT", path.as_str(), &join(ids.credit_sale));
    shops.refused(HERE, other, "changed_since").await;
    shops.close();
}

#[tokio::test]
async fn an_old_price_does_not_come_back() {
    let world = world().await;
    let mut shops = Shops::of(&world);
    let path = format!("/products/{PEN}");
    let shown = shops.look(&path).await;
    let window = form(
        &shown,
        &[
            "code",
            "barcode",
            "name",
            "brand",
            "group",
            "subgroup",
            "sale_unit",
            "purchase_unit",
            "units_per_purchase_unit",
            "photo_url",
            "active",
            "prices",
            "version",
        ],
    );
    // A colleague changes only a price, and then the other window saves all it shows.
    let price = json!({ "1": 777 });
    shops
        .ok(HERE, "PUT", &format!("{path}/prices"), &price)
        .await;
    let old = with(window, "name", json!("Blue pen"));
    shops
        .refused(HERE, ("PUT", &path, &old), "changed_since")
        .await;
    assert_eq!(shops.look(&path).await["prices"]["1"], 777);
    shops.close();
}

#[tokio::test]
async fn a_shop_that_was_taken_away_does_not_come_back() {
    let world = world().await;
    let mut shops = Shops::of(&world);
    let mut clerk = shops.look("/staff").await[0].clone();
    clerk["user_id"] = clerk["id"].clone();
    for field in ["id", "username"] {
        clerk.as_object_mut().unwrap().remove(field);
    }
    let fewer = with(clerk.clone(), "shop_ids", json!([1]));
    shops.ok(HERE, "PUT", "/staff", &fewer).await;
    let old = with(clerk, "can_discount", json!(false));
    shops
        .refused(HERE, ("PUT", "/staff", &old), "changed_since")
        .await;
    assert_eq!(shops.look("/staff").await[0]["shop_ids"], json!([1]));
    shops.close();
}

/// What a window sends back: what it was shown, without what cannot be changed there.
fn form(shown: &Value, fields: &[&str]) -> Value {
    fields
        .iter()
        .map(|field| ((*field).to_owned(), shown[*field].clone()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

#[tokio::test]
async fn a_window_that_was_open_too_long_undoes_nobodys_change() {
    let world = world().await;
    let ids = &world.ids;
    let mut shops = Shops::of(&world);
    let path = format!("/products/{PEN}");
    let shown = shops.look(&path).await;
    let pen = form(
        &shown,
        &[
            "code",
            "barcode",
            "name",
            "brand",
            "group",
            "subgroup",
            "sale_unit",
            "purchase_unit",
            "units_per_purchase_unit",
            "photo_url",
            "active",
            "version",
        ],
    );
    changed_twice(
        &mut shops,
        &path,
        pen,
        ("active", json!(false)),
        ("name", json!("Blue")),
    )
    .await;

    let shown = shops.look("/parties/customers?q=Someone").await;
    let person = form(&shown[0], &["name", "phone", "address", "version"]);
    let path = format!("/parties/customers/{}", id(&shown[0]));
    let (one, other) = (("address", json!("Here")), ("name", json!("Somebody")));
    changed_twice(&mut shops, &path, person, one, other).await;

    let shown = shops.look("/shops").await;
    let shop = shown
        .as_array()
        .unwrap()
        .iter()
        .find(|shop| shop["id"] == 2);
    let shop = form(
        shop.unwrap(),
        &[
            "code",
            "name",
            "history_days",
            "default_price_level",
            "scan_asks_qty",
            "sell_without_stock",
            "takes_all_payments",
            "uses_customer_prices",
            "version",
        ],
    );
    let (one, other) = (
        ("sell_without_stock", json!(false)),
        ("name", json!("Big shop")),
    );
    changed_twice(&mut shops, "/shops/2", shop, one, other).await;

    let shown = shops.look("/shops").await;
    let shown = shown.as_array().unwrap().iter().find(|it| it["id"] == 2);
    let mut slip = shown.unwrap()["slip"].clone();
    slip["version"] = shown.unwrap()["version"].clone();
    let (one, other) = (
        ("phones", json!("09 000 000 001")),
        ("footer", json!("Thank you")),
    );
    changed_twice(&mut shops, "/shops/2/slip", slip, one, other).await;

    // A right that was taken away does not come back.
    let mut clerk = shops.look("/staff").await[0].clone();
    clerk["user_id"] = clerk["id"].clone();
    for field in ["id", "username"] {
        clerk.as_object_mut().unwrap().remove(field);
    }
    let (one, other) = (
        ("can_fix_recent_vouchers", json!(false)),
        ("can_discount", json!(false)),
    );
    changed_twice(&mut shops, "/staff", clerk, one, other).await;

    let shown = shops.look("/people").await;
    let worker = form(
        &shown[0],
        &[
            "name",
            "shop_id",
            "joined",
            "monthly_pay_cents",
            "active",
            "version",
        ],
    );
    let path = format!("/people/{}", id(&shown[0]));
    let (one, other) = (("monthly_pay_cents", json!(5)), ("name", json!("Other")));
    changed_twice(&mut shops, &path, worker, one, other).await;

    let path = format!("/orders/{}", ids.order);
    let shown = shops.look(&path).await;
    let mut order = form(
        &shown,
        &["destination", "note", "photo", "urgent", "version"],
    );
    order["sale_ids"] = shown["sales"].as_array().unwrap().iter().map(id).collect();
    let (one, other) = (("urgent", json!(true)), ("note", json!("call first")));
    changed_twice(&mut shops, &path, order, one, other).await;

    let shown = shops.look("/owed-goods?open=true").await;
    let owed = form(&shown[0], &["note", "photo", "receipt_back", "version"]);
    let path = format!("/owed-goods/{}", ids.owed);
    let (one, other) = (
        ("photo", json!("https://a.example/1")),
        ("note", json!("Two chairs")),
    );
    changed_twice(&mut shops, &path, owed, one, other).await;

    let shown = shops.look("/parked?kind=sale").await;
    let parked = form(&shown[0], &["body", "version"]);
    let path = format!("/parked/{}", ids.parked);
    let (one, other) = (("body", json!({ "a": 1 })), ("body", json!({ "b": 1 })));
    changed_twice(&mut shops, &path, parked, one, other).await;
    shops.close();
}

/// Two windows show the same. The second one to save is refused, and what it left out keeps
/// the change of the first one.
async fn changed_twice(
    shops: &mut Shops,
    path: &str,
    shown: Value,
    one: (&str, Value),
    other: (&str, Value),
) {
    assert!(shown["version"].is_i64(), "{path}: {shown}");
    let first = with(shown.clone(), one.0, one.1);
    shops.ok(HERE, "PUT", path, &first).await;
    let old = with(shown.clone(), other.0, other.1);
    let now = shops
        .refused(HERE, ("PUT", path, &old), "changed_since")
        .await;
    let again = with(first, "version", now["version"].clone());
    shops.ok(HERE, "PUT", path, &again).await;
    let mut without = shown;
    without.as_object_mut().unwrap().remove("version");
    let (status, answer) = shops.ask(HERE, "PUT", path, &without).await;
    assert!(
        (400..=422).contains(&status) && status != 409,
        "{path} without a version: {answer}"
    );
}

#[tokio::test]
async fn one_wish_is_not_answered_by_two_people() {
    let world = world().await;
    let ids = &world.ids;
    let mut shops = Shops::of(&world);
    let sale = shops.look(&format!("/sales/{}", ids.paid_sale)).await;
    let line = |seen: &Value| json!({ "sale_line_id": ids.paid_line, "qty": 1, "seen_returned_qty": seen });
    let first = line(&sale["lines"][0]["returned_qty"]);
    let back = |line: &Value| json!({ "sale_id": ids.paid_sale, "lines": [line] });
    let wish = |line: &Value| json!({ "sale_id": ids.paid_sale, "reason": "changed_mind", "less": [line] });
    // Goods came back while somebody wrote down what to change.
    shops.ok(HERE, "POST", "/returns", &back(&first)).await;
    let now = shops
        .refused(
            HERE,
            ("POST", "/corrections", &wish(&first)),
            "returned_changed",
        )
        .await;
    let second = line(&now["seen_returned_qty"]);
    let asked = shops.ok(HERE, "POST", "/corrections", &wish(&second)).await;
    let path = format!("/corrections/{}", id(&asked));
    let approve = format!("{path}/approve");
    let refund = shops.look(&path).await["now"]["refund_cents"].clone();

    let body = json!({ "seen_refund_cents": refund.as_i64().unwrap() + 1 });
    let told = shops
        .refused(HERE, ("POST", &approve, &body), "refund_changed")
        .await;
    assert_eq!(told["seen_refund_cents"], refund);

    let body = json!({ "seen_refund_cents": refund });
    shops.ok(HERE, "POST", &approve, &body).await;
    let no = json!({ "reason": "Too late" });
    let refuse = format!("{path}/refuse");
    for (path, body) in [(&approve, &body), (&refuse, &no)] {
        let told = shops
            .refused(THERE, ("POST", path, body), "already_answered")
            .await;
        assert_eq!(told["status"], "approved");
    }
    shops.close();
}
