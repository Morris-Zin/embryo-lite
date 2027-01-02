//! What every account may do and see.
//!
//! The first test tries every route with every right missing in turn. A new route needs a line
//! in `routes`, or it fails. The others compare two groups of shops that are the same except
//! for something a person may not know. Whatever that person asks, both have to give the same
//! answer. So nothing can leak through a total, an order or a refusal either.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use common::lab::{
    Answer, Ask, CLERK_OFFLINE, PEN, Setup, World, before, id, old_records, rights, send,
};
use common::{Database, seen};
use embryo_lite::{App, admin, router};
use serde_json::{Value, json};
use tower::ServiceExt;

/// Who may use a route.
#[derive(Clone, Debug)]
enum For {
    Everyone,
    SignedIn,
    /// Staff with all of these rights, and the owner.
    Staff(&'static [&'static str]),
    /// Staff with any one of these rights, and the owner.
    AnyOf(&'static [&'static str]),
    Owner,
    /// Nobody who is signed in. tests/offline.rs looks at the passes that open it.
    PassOnly,
}
use For::{AnyOf, Everyone, Owner, PassOnly, SignedIn, Staff};

type Line = (&'static str, &'static str, For, &'static str, Value);

/// The routes of the everyday work beside vouchers.
fn work_routes() -> Vec<Line> {
    let null = Value::Null;
    let reason = json!({ "reason": "typed wrong" });
    vec![
        ("GET", "/agents", Owner, "", null.clone()),
        (
            "GET",
            "/noted-payments",
            Staff(&["can_collect_debts"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/noted-payments/{id}",
            Staff(&["can_collect_debts"]),
            "/noted-payments/1",
            null.clone(),
        ),
        (
            "POST",
            "/noted-payments",
            Staff(&["can_collect_debts"]),
            "",
            json!({"paid_at": std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(), "method_id": 2,
            "amount_cents": 900, "photo_id": 71, "reference": "P-3"}),
        ),
        (
            "POST",
            "/noted-payments/{id}/void",
            Staff(&["can_collect_debts"]),
            "/noted-payments/1/void",
            json!({ "reason": "typed wrong", "version": 1 }),
        ),
        // Every question in it is asked with the rights of whoever sends it. See below.
        (
            "POST",
            "/together",
            SignedIn,
            "",
            json!({ "paths": ["/me"] }),
        ),
        // Who sees which photo is in tests/photos.rs.
        (
            "GET",
            "/photos",
            SignedIn,
            "/photos?for=product&of=1",
            null.clone(),
        ),
        ("POST", "/photos", SignedIn, "", null.clone()),
        ("GET", "/photos/recent", SignedIn, "", null.clone()),
        (
            "GET",
            "/photos/counts",
            SignedIn,
            "/photos/counts?for=product&of=1",
            null.clone(),
        ),
        ("GET", "/photos/{id}", SignedIn, "/photos/72", null.clone()),
        (
            "GET",
            "/photos/{id}/small",
            SignedIn,
            "/photos/72/small",
            null.clone(),
        ),
        (
            "PUT",
            "/products/{id}/photos/{photo}/first",
            Staff(&["can_change_prices"]),
            "/products/1/photos/73/first",
            null.clone(),
        ),
        (
            "DELETE",
            "/photos/{id}",
            Staff(&["can_change_prices"]),
            "/photos/72?for=product&of=1",
            null.clone(),
        ),
        (
            "POST",
            "/agents",
            Owner,
            "",
            json!({ "name": "N", "user_id": 2, "shop_id": 2 }),
        ),
        (
            "POST",
            "/agents/{id}/end",
            Owner,
            "/agents/1/end",
            null.clone(),
        ),
        (
            "GET",
            "/agents/{id}/calls",
            Owner,
            "/agents/1/calls",
            null.clone(),
        ),
        // What stands by is in tests/beside.rs.
        ("GET", "/sides", SignedIn, "", null.clone()),
        (
            "PUT",
            "/sides",
            PassOnly,
            "",
            json!({ "asked": 1, "sides": [] }),
        ),
        (
            "POST",
            "/sides/stop",
            Owner,
            "",
            json!({ "shop_id": 2, "kind": "arrivals", "turn": 2 }),
        ),
        (
            "POST",
            "/sides/heard",
            SignedIn,
            "",
            json!({ "kind": "arrivals", "turn": 2 }),
        ),
        ("POST", "/copied", SignedIn, "", json!({ "keys": [] })),
        ("GET", "/outbox", PassOnly, "", null.clone()),
        ("POST", "/outbox/told", PassOnly, "", json!({ "told": [] })),
        (
            "GET",
            "/outbox/photos/{id}",
            PassOnly,
            "/outbox/photos/72",
            null.clone(),
        ),
        ("POST", "/outbox/again", Owner, "", null.clone()),
        // The phones themselves are in tests/phones.rs.
        (
            "GET",
            "/phones",
            Staff(&["can_manage_people"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/phones",
            Staff(&[
                "can_manage_people",
                "can_record_attendance",
                "can_receive_goods",
                "can_enter_expenses",
                "can_add_customers",
                "can_collect_debts",
            ]),
            "",
            json!({ "name": "Phone N" }),
        ),
        (
            "POST",
            "/phones/{id}/code",
            Staff(&["can_manage_people"]),
            "/phones/2/code",
            null.clone(),
        ),
        (
            "POST",
            "/phones/{id}/end",
            Staff(&["can_manage_people"]),
            "/phones/2/end",
            null.clone(),
        ),
        (
            "POST",
            "/phones/enroll",
            Everyone,
            "",
            json!({ "code": "unknown", "key": "0".repeat(64) }),
        ),
        // Opened only by an assistant's own key. See tests/agents.rs.
        ("POST", "/mcp", PassOnly, "", json!({})),
        // Without an address of its own, the server has none of these.
        ("GET", "/authorize", Everyone, "", null.clone()),
        ("POST", "/authorize", Everyone, "", null.clone()),
        ("POST", "/token", Everyone, "", null.clone()),
        (
            "GET",
            "/.well-known/oauth-protected-resource",
            Everyone,
            "",
            null.clone(),
        ),
        (
            "GET",
            "/.well-known/oauth-protected-resource/mcp",
            Everyone,
            "",
            null.clone(),
        ),
        (
            "GET",
            "/.well-known/oauth-authorization-server",
            Everyone,
            "",
            null.clone(),
        ),
        (
            "GET",
            "/box",
            Staff(&["can_enter_expenses"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/salespeople",
            Staff(&["can_sell"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/people",
            Staff(&["can_manage_people"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/people",
            Owner,
            "",
            json!({ "name": "N", "shop_id": 2, "joined": "2026-01-01", "monthly_pay_cents": null, "active": true }),
        ),
        (
            "PUT",
            "/people/{id}",
            Owner,
            "/people/1",
            json!({ "name": "N", "shop_id": 2, "joined": "2026-01-01", "monthly_pay_cents": null, "active": true }),
        ),
        (
            "POST",
            "/people/{id}/badge",
            Staff(&["can_manage_people"]),
            "/people/1/badge",
            null.clone(),
        ),
        (
            "PUT",
            "/people/{id}/badge",
            Staff(&["can_manage_people"]),
            "/people/1/badge",
            json!({ "card": "a card from before, 1" }),
        ),
        (
            "GET",
            "/people/{id}/attendance",
            Staff(&["can_manage_people"]),
            "/people/1/attendance",
            null.clone(),
        ),
        (
            "GET",
            "/shops/{id}/hours",
            Staff(&["can_manage_people"]),
            "/shops/2/hours",
            null.clone(),
        ),
        (
            "PUT",
            "/shops/{id}/hours",
            Owner,
            "/shops/2/hours",
            json!({ "start": null, "end": null }),
        ),
        (
            "GET",
            "/attendance",
            Staff(&["can_manage_people"]),
            "",
            null.clone(),
        ),
        (
            "PUT",
            "/attendance",
            Staff(&["can_manage_people"]),
            "",
            json!({ "person_id": 1, "date": "2026-01-01", "shop_id": 2, "came_at": null, "left_at": null, "reason": "ill" }),
        ),
        (
            "POST",
            "/attendance/scan",
            Staff(&["can_record_attendance"]),
            "",
            json!({ "action": "come", "badge": "x" }),
        ),
        (
            "POST",
            "/attendance/look",
            Staff(&["can_record_attendance"]),
            "",
            json!({ "badge": "x" }),
        ),
        (
            "POST",
            "/attendance/late",
            Staff(&["can_record_attendance"]),
            "",
            json!({ "action": "come", "badge": "x", "at": 1, "clock_sure": true }),
        ),
        (
            "GET",
            "/attendance/late",
            Staff(&["can_manage_people"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/attendance/late/{id}/answer",
            Staff(&["can_manage_people"]),
            "/attendance/late/1/answer",
            json!({ "allow": false }),
        ),
        (
            "GET",
            "/attendance/today",
            Staff(&["can_record_attendance"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/attendance/days",
            Staff(&["can_manage_people"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/attendance/waiting",
            Staff(&["can_manage_people"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/attendance/absences",
            Staff(&["can_manage_people"]),
            "",
            json!({ "absences": [] }),
        ),
        (
            "GET",
            "/attendance/summary",
            Staff(&["can_manage_people"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/attendance/{id}/answer",
            Staff(&["can_manage_people"]),
            "/attendance/1/answer",
            json!({ "allow": true }),
        ),
        (
            "GET",
            "/arrivals",
            Staff(&["can_receive_goods"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/arrivals",
            Staff(&["can_receive_goods"]),
            "",
            json!({ "supplier_name": "Someone" }),
        ),
        (
            "PUT",
            "/arrivals/{id}/purchase",
            Staff(&["can_purchase"]),
            "/arrivals/1/purchase",
            json!({ "purchase_id": 1 }),
        ),
        (
            "POST",
            "/arrivals/{id}/cancel",
            Staff(&["can_receive_goods"]),
            "/arrivals/1/cancel",
            reason.clone(),
        ),
        (
            "GET",
            "/owed-goods",
            Staff(&["can_receive_goods"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/owed-goods",
            Staff(&["can_receive_goods"]),
            "",
            json!({ "customer_id": 1, "note": "Chairs" }),
        ),
        (
            "PUT",
            "/owed-goods/{id}",
            Staff(&["can_receive_goods"]),
            "/owed-goods/1",
            json!({ "note": "Chairs", "photo": null, "receipt_back": false }),
        ),
        (
            "POST",
            "/owed-goods/{id}/deliver",
            Staff(&["can_receive_goods"]),
            "/owed-goods/1/deliver",
            json!({ "photo": null }),
        ),
        (
            "POST",
            "/owed-goods/{id}/cancel",
            Staff(&["can_receive_goods"]),
            "/owed-goods/1/cancel",
            reason.clone(),
        ),
        (
            "GET",
            "/payment-groups",
            Staff(&["can_collect_debts"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/payment-groups/{id}",
            Staff(&["can_collect_debts"]),
            "/payment-groups/1",
            null.clone(),
        ),
        (
            "POST",
            "/payment-groups",
            Staff(&["can_collect_debts"]),
            "",
            json!({"source_receipt_id":1,"source_revision":1,"source_cents":1,"total_cents":5,"target_shop_id":1}),
        ),
        (
            "POST",
            "/payment-groups/{id}/ask",
            Staff(&["can_collect_debts"]),
            "/payment-groups/1/ask",
            json!({"version":1,"source_receipt_id":1,"source_revision":1,"source_cents":1,"total_cents":5,"target_shop_id":1}),
        ),
        (
            "POST",
            "/payment-groups/{id}/answer",
            Staff(&["can_collect_debts"]),
            "/payment-groups/1/answer",
            json!({"version":1,"source_revision":1,"decision":"refuse","reason":"not ours"}),
        ),
        (
            "POST",
            "/payment-groups/{id}/withdraw",
            Staff(&["can_collect_debts"]),
            "/payment-groups/1/withdraw",
            json!({"version":1,"source_revision":1}),
        ),
        (
            "POST",
            "/payment-groups/{id}/release",
            Owner,
            "/payment-groups/1/release",
            json!({"version":1,"source_revision":1,"reason":"reviewed"}),
        ),
        (
            "POST",
            "/payment-groups/{id}/match",
            Owner,
            "/payment-groups/1/match",
            json!({"version":1,"source_revision":1,"total_cents":5,"line_id":1}),
        ),
        (
            "GET",
            "/bank-accounts",
            Staff(&["can_check_bank"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/bank-accounts",
            Owner,
            "",
            json!({ "method_id": 2, "name": "Account", "since": "2026-01-01" }),
        ),
        (
            "PUT",
            "/bank-accounts/{id}",
            Owner,
            "/bank-accounts/1",
            json!({ "name": "Account", "since": "2026-01-01", "until": null }),
        ),
        (
            "GET",
            "/bank-statements",
            Staff(&["can_check_bank"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/bank-statements",
            Staff(&["can_check_bank"]),
            "",
            json!({ "account_id": 1, "from_at": 0, "to_at": 1, "lines": [] }),
        ),
        (
            "POST",
            "/bank-statements/{id}/undo",
            Owner,
            "/bank-statements/1/undo",
            reason.clone(),
        ),
        (
            "GET",
            "/bank-days",
            Staff(&["can_check_bank"]),
            "/bank-days?method_id=2",
            null.clone(),
        ),
        (
            "GET",
            "/bank-day",
            Staff(&["can_check_bank"]),
            "/bank-day?method_id=2",
            null.clone(),
        ),
        (
            "GET",
            "/receipts/{id}/likely-lines",
            Staff(&["can_check_bank"]),
            "/receipts/1/likely-lines",
            null.clone(),
        ),
        (
            "GET",
            "/bank-matches",
            Staff(&["can_check_bank"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/bank-matches",
            Owner,
            "",
            json!({ "receipt_ids": [1], "line_ids": [], "reason": "seen" }),
        ),
        (
            "POST",
            "/bank-matches/find",
            Staff(&["can_check_bank"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/bank-matches/{id}/undo",
            Owner,
            "/bank-matches/1/undo",
            reason.clone(),
        ),
    ]
}

/// The routes of counting goods on the shelf.
fn stock_check_routes() -> Vec<Line> {
    let counted = json!({ "lines": [{ "product_id": 1, "qty": 1 }] });
    vec![
        (
            "GET",
            "/stock-checks",
            Staff(&["can_check_stock"]),
            "",
            Value::Null,
        ),
        (
            "POST",
            "/stock-checks",
            Staff(&["can_check_stock"]),
            "",
            counted,
        ),
        (
            "POST",
            "/stock-check-lines/{id}/correct",
            Owner,
            "/stock-check-lines/999/correct",
            json!({ "came_since_qty": 0, "went_since_qty": 0 }),
        ),
        (
            "POST",
            "/stock-check-lines/{id}/accept",
            Owner,
            "/stock-check-lines/999/accept",
            json!({ "note": "fine" }),
        ),
    ]
}

/// The routes of orders and deliveries.
fn order_routes() -> Vec<Line> {
    let null = Value::Null;
    let reason = json!({ "reason": "typed wrong" });
    let who = json!({ "status": "ordered", "badge": "unknown" });
    vec![
        (
            "GET",
            "/orders",
            Staff(&["can_handle_orders"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/orders",
            Staff(&["can_handle_orders"]),
            "",
            json!({ "destination": "Market", "note": "Pens" }),
        ),
        (
            "GET",
            "/orders/{id}",
            Staff(&["can_handle_orders"]),
            "/orders/1",
            null.clone(),
        ),
        (
            "PUT",
            "/orders/{id}",
            Staff(&["can_handle_orders"]),
            "/orders/1",
            json!({ "destination": "Market", "note": "Pens", "photo": null, "urgent": true, "sale_ids": [] }),
        ),
        (
            "POST",
            "/orders/{id}/start",
            Staff(&["can_handle_orders"]),
            "/orders/1/start",
            who.clone(),
        ),
        (
            "POST",
            "/orders/{id}/finish",
            Staff(&["can_handle_orders"]),
            "/orders/1/finish",
            who,
        ),
        (
            "POST",
            "/orders/{id}/back",
            Staff(&["can_handle_orders"]),
            "/orders/1/back",
            json!({ "status": "ordered", "reason": "missing" }),
        ),
        (
            "POST",
            "/orders/{id}/collected",
            Staff(&["can_handle_orders"]),
            "/orders/1/collected",
            null.clone(),
        ),
        (
            "POST",
            "/orders/{id}/settled",
            Staff(&["can_handle_orders"]),
            "/orders/1/settled",
            json!({ "settled": true }),
        ),
        (
            "GET",
            "/customers/{id}/missed",
            Staff(&["can_handle_orders"]),
            "/customers/1/missed",
            null.clone(),
        ),
        (
            "POST",
            "/orders/{id}/cancel",
            Staff(&["can_handle_orders"]),
            "/orders/1/cancel",
            reason.clone(),
        ),
        (
            "GET",
            "/customer-groups",
            Staff(&["can_handle_orders"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/customer-groups",
            Staff(&["can_handle_orders", "can_add_customers"]),
            "",
            json!({ "name": "Poems" }),
        ),
        (
            "GET",
            "/customer-groups/{id}",
            Staff(&["can_handle_orders"]),
            "/customer-groups/1",
            null.clone(),
        ),
        (
            "PUT",
            "/customer-groups/{id}",
            Staff(&["can_handle_orders", "can_add_customers"]),
            "/customer-groups/1",
            json!({ "name": "Schools", "active": true }),
        ),
        (
            "POST",
            "/customer-groups/{id}/members",
            Staff(&["can_handle_orders", "can_add_customers"]),
            "/customer-groups/1/members",
            json!({ "add": [2] }),
        ),
        (
            "GET",
            "/new-books",
            AnyOf(&["can_handle_orders", "can_change_prices"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/new-books",
            AnyOf(&["can_handle_orders", "can_change_prices"]),
            "",
            json!({ "name": "Grade 7" }),
        ),
        (
            "GET",
            "/new-books/{id}",
            AnyOf(&["can_handle_orders", "can_change_prices"]),
            "/new-books/1",
            null.clone(),
        ),
        (
            "PUT",
            "/new-books/{id}",
            AnyOf(&["can_handle_orders", "can_change_prices"]),
            "/new-books/1",
            json!({ "name": "Grade 5", "about": "", "message": "", "price_cents": null, "expected_on": null, "product_id": PEN }),
        ),
        (
            "POST",
            "/new-books/{id}/customers",
            Staff(&["can_handle_orders"]),
            "/new-books/1/customers",
            json!({ "group_ids": [1] }),
        ),
        (
            "POST",
            "/new-books/{id}/customers/remove",
            Staff(&["can_handle_orders"]),
            "/new-books/1/customers/remove",
            json!({ "customer_ids": [] }),
        ),
        (
            "POST",
            "/new-books/{id}/told",
            Staff(&["can_handle_orders"]),
            "/new-books/1/told",
            json!({ "customer_ids": [1], "told": true }),
        ),
        (
            "POST",
            "/new-books/{id}/customers/{customer_id}/answer",
            Staff(&["can_handle_orders"]),
            "/new-books/1/customers/2/answer",
            json!({ "answer": "later", "qty": null, "note": "", "seen_answers": 0 }),
        ),
        (
            "POST",
            "/new-books/{id}/orders",
            Staff(&["can_handle_orders"]),
            "/new-books/1/orders",
            json!({ "product_id": 1, "customers": [{ "customer_id": 1, "qty": 2 }] }),
        ),
        (
            "POST",
            "/new-books/{id}/close",
            Staff(&["can_handle_orders"]),
            "/new-books/1/close",
            json!({ "closed": false }),
        ),
        (
            "GET",
            "/assorted",
            Staff(&["can_handle_orders"]),
            "/assorted?q=pen",
            null.clone(),
        ),
        (
            "GET",
            "/order-work",
            Staff(&["can_manage_people"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/deliveries",
            Staff(&["can_handle_orders"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/deliveries",
            Staff(&["can_handle_orders"]),
            "",
            json!({ "order_ids": [1], "badge": "unknown" }),
        ),
        (
            "POST",
            "/deliveries/{id}/deliver",
            Staff(&["can_handle_orders"]),
            "/deliveries/1/deliver",
            json!({}),
        ),
        (
            "POST",
            "/deliveries/{id}/cancel",
            Staff(&["can_handle_orders"]),
            "/deliveries/1/cancel",
            reason,
        ),
        (
            "POST",
            "/sales/{id}/steps",
            Staff(&["can_handle_orders"]),
            "/sales/1/steps",
            json!({ "step": "at_gate" }),
        ),
        (
            "POST",
            "/sale-steps/{id}/take-back",
            Staff(&["can_handle_orders"]),
            "/sale-steps/1/take-back",
            null.clone(),
        ),
    ]
}

/// Every route, who may use it, and a request that is right in the shops of `World`.
fn routes(world: &World) -> Vec<Line> {
    let ids = &world.ids;
    let path = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    let reason = json!({ "reason": "typed wrong" });
    let line = |product: i64, qty: i64| json!([{ "product_id": product, "qty": qty }]);
    let person =
        json!({ "name": "N", "phone": "0933333333", "address": "", "allow_duplicate": true });
    let changed = json!({ "name": "N", "phone": "0933333333", "address": "" });
    let sale = json!({ "paid_cents": 1_000, "lines": line(1, 1) });
    let purchase = json!({ "supplier_id": 1,
        "lines": [{ "product_id": 1, "qty": 1, "unit_price_cents": 60 }] });
    let product = json!({ "code": "NEW", "name": "New", "sale_unit": "pcs", "prices": { "1": 5 } });
    let product_change = json!({ "code": "CUP", "barcode": null, "name": "Cup", "brand": null,
        "group": null, "subgroup": null, "sale_unit": "pcs", "purchase_unit": "pcs",
        "units_per_purchase_unit": 1, "photo_url": null, "active": true });
    let raise = json!({ "all": true, "levels": [1], "add_cents": 100, "seen": "an old mark" });
    let shop = json!({ "code": "D", "name": "Shop D" });
    let shop_change = json!({ "code": "C", "name": "Shop C", "history_days": 4,
        "default_price_level": 1, "scan_asks_qty": true, "sell_without_stock": false,
        "takes_all_payments": false });
    let staff = json!({ "username": "new", "password": "long-password", "shop_ids": [1] });
    let mut staff_change = json!({ "user_id": 2, "shop_ids": [2], "active": true });
    for right in rights(&world.db) {
        staff_change[right] = json!(false);
    }
    let accept = json!({ "shop_id": 2, "date": "2000-01-01", "reason": "fine", "count_id": 1,
                         "expected_cents": 1 });
    let settle = json!({ "reason": "gone",
        "lines": [{ "product_id": 1, "qty": 1, "outcome": "back_to_sender" }] });
    let null = Value::Null;
    vec![
        ("GET", "/health", Everyone, "", null.clone()),
        (
            "POST",
            "/login",
            Everyone,
            "",
            json!({ "username": "x", "password": "long-password" }),
        ),
        (
            "POST",
            "/badge-login/begin",
            Everyone,
            "",
            json!({"badge":"example"}),
        ),
        (
            "POST",
            "/badge-login/verify",
            Everyone,
            "",
            json!({"challenge":"example","front":"","turned":""}),
        ),
        ("POST", "/logout", Everyone, "", null.clone()),
        (
            "POST",
            "/switch-shop",
            SignedIn,
            "",
            json!({ "shop_id": 2 }),
        ),
        ("GET", "/me", SignedIn, "", null.clone()),
        (
            "PUT",
            "/password",
            Owner,
            "",
            json!({ "current_password": "wrong", "password": "x" }),
        ),
        ("GET", "/copy", SignedIn, "", null.clone()),
        ("GET", "/shops", SignedIn, "", null.clone()),
        ("POST", "/shops", Owner, "", shop),
        ("PUT", "/shops/{id}", Owner, "/shops/3", shop_change),
        (
            "PUT",
            "/shops/{id}/slip",
            Staff(&["can_change_slip"]),
            "/shops/2/slip",
            json!({ "name": "Shop B", "address": "", "phones": "", "footer": "", "version": 1 }),
        ),
        ("GET", "/staff", Owner, "", null.clone()),
        ("POST", "/staff", Owner, "", staff),
        ("PUT", "/staff", Owner, "", staff_change),
        (
            "GET",
            "/parties/{kind}",
            SignedIn,
            "/parties/customers?q=some",
            null.clone(),
        ),
        (
            "GET",
            "/parties/{kind}",
            AnyOf(&["can_purchase", "can_pay_suppliers"]),
            "/parties/suppliers?q=some",
            null.clone(),
        ),
        (
            "POST",
            "/parties/{kind}",
            Staff(&["can_add_customers"]),
            "/parties/customers",
            person.clone(),
        ),
        (
            "POST",
            "/parties/{kind}",
            Staff(&["can_purchase"]),
            "/parties/suppliers",
            person,
        ),
        (
            "PUT",
            "/parties/{kind}/{id}",
            Staff(&["can_add_customers"]),
            "/parties/customers/1",
            changed.clone(),
        ),
        (
            "PUT",
            "/parties/{kind}/{id}",
            Staff(&["can_purchase"]),
            "/parties/suppliers/1",
            changed,
        ),
        (
            "GET",
            "/products",
            SignedIn,
            "/products?q=pen",
            null.clone(),
        ),
        (
            "POST",
            "/products",
            Staff(&["can_change_prices"]),
            "",
            product,
        ),
        ("GET", "/products/choices", SignedIn, "", null.clone()),
        (
            "POST",
            "/products/likely",
            SignedIn,
            "",
            json!({ "texts": ["pen"], "most": 5 }),
        ),
        (
            "GET",
            "/products/lately",
            Staff(&["can_handle_orders"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/products/{id}",
            SignedIn,
            "/products/1",
            null.clone(),
        ),
        (
            "PUT",
            "/products/{id}",
            Staff(&["can_change_prices"]),
            "/products/2",
            product_change,
        ),
        (
            "GET",
            "/products/{id}/prices",
            Owner,
            "/products/1/prices",
            null.clone(),
        ),
        (
            "PUT",
            "/products/{id}/prices",
            Staff(&["can_change_prices"]),
            "/products/1/prices",
            json!({ "2": 901 }),
        ),
        (
            "GET",
            "/price-list",
            Staff(&["can_change_prices"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/price-list/typed",
            Staff(&["can_change_prices"]),
            "",
            json!({ "prices": [{ "product_id": 1, "level": 4, "seen_cents": null,
                                 "price_cents": null }] }),
        ),
        (
            "POST",
            "/price-list/preview",
            Staff(&["can_change_prices", "can_change_many_prices"]),
            "",
            raise.clone(),
        ),
        (
            "POST",
            "/price-list/changes",
            Staff(&["can_change_prices", "can_change_many_prices"]),
            "",
            raise,
        ),
        (
            "GET",
            "/price-list/copies",
            Staff(&["can_change_prices", "can_change_many_prices"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/price-list/copies",
            Staff(&["can_change_prices", "can_change_many_prices"]),
            "",
            json!({ "name": "Before the new year" }),
        ),
        (
            "GET",
            "/price-list/suppliers",
            Staff(&[
                "can_change_prices",
                "can_change_many_prices",
                "can_purchase",
            ]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/price-list?sold_by=nobody",
            Staff(&[
                "can_change_prices",
                "can_change_many_prices",
                "can_purchase",
            ]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/price-list/sellers",
            Staff(&[
                "can_change_prices",
                "can_change_many_prices",
                "can_purchase",
            ]),
            "",
            json!({ "supplier_id": 1, "products": [1], "sells": true }),
        ),
        (
            "PUT",
            "/products/{id}/link",
            Staff(&["can_change_prices"]),
            "/products/4/link",
            null.clone(),
        ),
        (
            "GET",
            "/products/{id}/cost",
            Staff(&["can_see_costs"]),
            "/products/1/cost",
            null.clone(),
        ),
        (
            "GET",
            "/products/{id}/moves",
            Owner,
            "/products/1/moves?shop_id=1",
            null.clone(),
        ),
        (
            "GET",
            "/products/{id}/ledger",
            Staff(&["can_see_ledger"]),
            "/products/1/ledger",
            null.clone(),
        ),
        (
            "GET",
            "/stock-ledger",
            Staff(&["can_see_ledger"]),
            "/stock-ledger?ids=1",
            null.clone(),
        ),
        (
            "GET",
            "/products/{id}/recent-purchases",
            Staff(&["can_purchase"]),
            "/products/1/recent-purchases",
            null.clone(),
        ),
        ("GET", "/stock-adjustments", Owner, "", null.clone()),
        (
            "GET",
            "/products/{id}/recent-sales",
            SignedIn,
            "/products/1/recent-sales",
            null.clone(),
        ),
        (
            "GET",
            "/products/{id}/stock",
            SignedIn,
            "/products/1/stock",
            null.clone(),
        ),
        ("GET", "/stock-below-zero", Owner, "", null.clone()),
        (
            "POST",
            "/stock-adjustments",
            Owner,
            "",
            json!({ "shop_id": 1, "product_id": 1,
            "reason": "count", "qty_change": -1 }),
        ),
        ("GET", "/next-numbers", SignedIn, "", null.clone()),
        (
            "GET",
            "/transfers",
            Staff(&["can_transfer"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/transfers",
            Staff(&["can_transfer"]),
            "",
            json!({ "to_shop_id": 1, "lines": line(1, 1) }),
        ),
        (
            "GET",
            "/transfers/{id}",
            Staff(&["can_transfer"]),
            path(format!("/transfers/{}", ids.sent)),
            null.clone(),
        ),
        (
            "POST",
            "/transfers/{id}/count",
            Staff(&["can_transfer"]),
            path(format!("/transfers/{}/count", ids.sent)),
            json!({ "lines": [{ "product_id": 1, "qty": 2 }, { "product_id": 2, "qty": 1 }] }),
        ),
        (
            "POST",
            "/transfers/{id}/correct",
            Staff(&["can_transfer"]),
            path(format!("/transfers/{}/correct", ids.sent)),
            json!({ "lines": line(1, 1) }),
        ),
        (
            "POST",
            "/transfers/{id}/settle",
            Owner,
            path(format!("/transfers/{}/settle", ids.different)),
            settle,
        ),
        ("GET", "/sales", SignedIn, "", null.clone()),
        ("POST", "/sales", Staff(&["can_sell"]), "", sale),
        (
            "POST",
            "/sales",
            Staff(&["can_sell", "can_discount"]),
            "/sales",
            json!({ "paid_cents": 0, "lines": [{ "product_id": 1, "qty": 1, "foc": true }] }),
        ),
        (
            "GET",
            "/sales/{id}",
            SignedIn,
            path(format!("/sales/{}", ids.paid_sale)),
            null.clone(),
        ),
        (
            "GET",
            "/sales/by-number/{number}",
            Staff(&["can_take_returns"]),
            "/sales/by-number/B-S-000001",
            null.clone(),
        ),
        (
            "POST",
            "/sales/{id}/receipts",
            Staff(&["can_collect_debts"]),
            path(format!("/sales/{}/receipts", ids.credit_sale)),
            json!({ "amount_cents": 1 }),
        ),
        (
            "GET",
            "/customers/{id}/unpaid",
            Staff(&["can_collect_debts"]),
            "/customers/1/unpaid",
            null.clone(),
        ),
        (
            "GET",
            "/customers/{id}/ahead",
            Staff(&["can_collect_debts"]),
            "/customers/1/ahead",
            null.clone(),
        ),
        (
            "POST",
            "/customers/{id}/paybacks",
            Staff(&["can_collect_debts"]),
            path(format!("/customers/{}/paybacks", ids.ahead_customer)),
            json!({ "amount_cents": 1 }),
        ),
        (
            "POST",
            "/old-ahead",
            Owner,
            "",
            json!({ "shop_id": 1, "customer_id": 1, "amount_cents": 100 }),
        ),
        ("GET", "/old-debts", Owner, "", null.clone()),
        (
            "GET",
            "/old-records",
            Staff(&["can_see_all_vouchers"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/old-records/{id}",
            Staff(&["can_see_all_vouchers"]),
            path(format!("/old-records/{}", ids.old[2])),
            null.clone(),
        ),
        (
            "GET",
            "/old-records/totals",
            Staff(&["can_see_profit", "can_see_all_vouchers"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/old-purchases",
            Staff(&["can_see_all_vouchers", "can_see_costs"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/old-purchases/{id}",
            Staff(&["can_see_all_vouchers", "can_see_costs"]),
            path(format!("/old-purchases/{}", ids.old[1])),
            null.clone(),
        ),
        (
            "GET",
            "/old-purchases/totals",
            Staff(&["can_see_all_vouchers", "can_see_costs"]),
            "/old-purchases/totals?by=shop",
            null.clone(),
        ),
        (
            "GET",
            "/old-sales",
            Staff(&["can_see_all_vouchers"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/old-sales/{id}",
            Staff(&["can_see_all_vouchers"]),
            path(format!("/old-sales/{}", ids.old[0])),
            null.clone(),
        ),
        (
            "GET",
            "/old-sales/totals",
            Staff(&["can_see_profit"]),
            "/old-sales/totals?by=shop",
            null.clone(),
        ),
        (
            "POST",
            "/old-debts",
            Owner,
            "",
            json!({ "shop_id": 1, "debts": [{ "customer_id": 1, "number": "X1",
                                              "date": "2020-01-02", "due_cents": 100 }] }),
        ),
        (
            "POST",
            "/old-debts/{id}/correct",
            Owner,
            path(format!("/old-debts/{}/correct", ids.old_debt)),
            json!({ "due_cents": 900, "seen_due_cents": 1_000 }),
        ),
        ("GET", "/old-supplier-debts", Owner, "", null.clone()),
        (
            "POST",
            "/old-supplier-debts",
            Owner,
            "",
            json!({ "shop_id": 1, "debts": [{ "supplier_id": 1, "number": "X1",
                                              "date": "2020-01-02", "due_cents": 100 }] }),
        ),
        (
            "POST",
            "/old-supplier-debts/{id}/correct",
            Owner,
            path(format!(
                "/old-supplier-debts/{}/correct",
                ids.old_supplier_debt
            )),
            json!({ "goods_cents": 900 }),
        ),
        (
            "POST",
            "/customers/{id}/receipts",
            Staff(&["can_collect_debts"]),
            "/customers/1/receipts",
            json!({ "amount_cents": 1 }),
        ),
        (
            "GET",
            "/customers/{id}/due",
            Staff(&["can_take_returns"]),
            "/customers/1/due",
            null.clone(),
        ),
        (
            "GET",
            "/customers/{id}/products/{product}",
            Staff(&["can_take_returns"]),
            "/customers/1/products/1",
            null.clone(),
        ),
        (
            "POST",
            "/offline-pass",
            Staff(&["can_sell"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/offline-sales",
            PassOnly,
            "",
            json!({ "place": 1, "sold_at": 0, "paid_cents": 1_000, "lines": [{ "product_id": 1,
                    "qty": 1, "price_level": 1, "unit_price_cents": 1_000 }] }),
        ),
        ("GET", "/offline-sales", Owner, "", null.clone()),
        (
            "POST",
            "/offline-sales/{id}/seen",
            Owner,
            "/offline-sales/1/seen",
            null.clone(),
        ),
        ("GET", "/offline-missing", Owner, "", null.clone()),
        (
            "POST",
            "/offline-missing/{pass_id}/seen",
            Owner,
            "/offline-missing/1/seen",
            json!({ "last": 1 }),
        ),
        ("GET", "/receipts", SignedIn, "", null.clone()),
        (
            "POST",
            "/receipts/{id}/void",
            Staff(&["can_fix_recent_vouchers"]),
            path(format!("/receipts/{}/void", ids.receipt)),
            reason.clone(),
        ),
        ("GET", "/returns", SignedIn, "", null.clone()),
        (
            "POST",
            "/returns",
            Staff(&["can_take_returns"]),
            "",
            json!({ "sale_id": ids.paid_sale,
            "lines": [{ "sale_line_id": ids.paid_line, "qty": 1 }] }),
        ),
        (
            "POST",
            "/returns",
            Staff(&["can_take_old_returns"]),
            "/returns",
            json!({ "customer_id": 1,
            "lines": [{ "product_id": 1, "qty": 1, "unit_price_cents": 5 }] }),
        ),
        ("GET", "/returns/{id}", SignedIn, "/returns/1", null.clone()),
        (
            "GET",
            "/broken",
            AnyOf(&["can_take_returns", "can_check_broken"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/broken/checked",
            Staff(&["can_check_broken"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/broken/{id}/check",
            Staff(&["can_check_broken"]),
            path(format!("/broken/{}/check", ids.broken_line)),
            json!({ "qty": 1, "outcome": "damaged" }),
        ),
        (
            "GET",
            "/parked",
            SignedIn,
            "/parked?kind=sale",
            null.clone(),
        ),
        (
            "POST",
            "/parked",
            Staff(&["can_sell"]),
            "/parked",
            json!({ "kind": "sale", "body": {} }),
        ),
        (
            "POST",
            "/parked",
            Staff(&["can_purchase"]),
            "/parked",
            json!({ "kind": "purchase", "body": {} }),
        ),
        (
            "PUT",
            "/parked/{id}",
            SignedIn,
            "/parked/1",
            json!({ "body": {} }),
        ),
        (
            "DELETE",
            "/parked/{id}",
            SignedIn,
            "/parked/1",
            null.clone(),
        ),
        (
            "GET",
            "/corrections",
            AnyOf(&["can_sell", "can_fix_recent_vouchers"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/corrections/{id}",
            AnyOf(&["can_sell", "can_fix_recent_vouchers"]),
            path(format!("/corrections/{}", ids.correction)),
            null.clone(),
        ),
        (
            "POST",
            "/corrections",
            Staff(&["can_sell"]),
            "",
            json!({ "sale_id": ids.paid_sale, "reason": "not_found",
                    "less": [{ "sale_line_id": ids.paid_line, "qty": 1 }] }),
        ),
        (
            "POST",
            "/corrections/{id}/approve",
            Staff(&["can_fix_recent_vouchers"]),
            path(format!("/corrections/{}/approve", ids.correction)),
            json!({ "seen_refund_cents": 0 }),
        ),
        (
            "POST",
            "/corrections/{id}/refuse",
            Staff(&["can_fix_recent_vouchers"]),
            path(format!("/corrections/{}/refuse", ids.correction)),
            reason.clone(),
        ),
        (
            "POST",
            "/corrections/{id}/withdraw",
            Staff(&["can_sell"]),
            path(format!("/corrections/{}/withdraw", ids.correction)),
            null.clone(),
        ),
        (
            "GET",
            "/not-found-goods",
            Staff(&["can_check_stock"]),
            "",
            null.clone(),
        ),
        ("GET", "/purchases", SignedIn, "", null.clone()),
        (
            "POST",
            "/purchases",
            Staff(&["can_purchase"]),
            "",
            purchase.clone(),
        ),
        (
            "POST",
            "/purchases/preview",
            Staff(&["can_purchase"]),
            "",
            purchase,
        ),
        (
            "GET",
            "/purchases/{id}",
            SignedIn,
            path(format!("/purchases/{}", ids.purchase)),
            null.clone(),
        ),
        (
            "POST",
            "/purchases/{id}/void",
            Staff(&["can_fix_recent_vouchers"]),
            path(format!("/purchases/{}/void", ids.purchase)),
            reason.clone(),
        ),
        (
            "POST",
            "/purchases/{id}/payments",
            Staff(&["can_pay_suppliers"]),
            path(format!("/purchases/{}/payments", ids.debt_purchase)),
            json!({ "amount_cents": 1 }),
        ),
        (
            "GET",
            "/suppliers/{id}/unpaid",
            Staff(&["can_pay_suppliers"]),
            "/suppliers/1/unpaid",
            null.clone(),
        ),
        ("GET", "/supplier-payments", SignedIn, "", null.clone()),
        (
            "GET",
            "/suppliers/{id}/open-returns",
            Staff(&["can_pay_suppliers"]),
            "/suppliers/1/open-returns",
            null.clone(),
        ),
        ("GET", "/purchase-returns", SignedIn, "", null.clone()),
        (
            "POST",
            "/purchase-returns",
            Staff(&["can_purchase"]),
            "",
            json!({ "supplier_id": 1,
                    "lines": [{ "product_id": 1, "qty": 1, "unit_price_cents": 1 }] }),
        ),
        (
            "GET",
            "/purchase-returns/{id}",
            SignedIn,
            path(format!("/purchase-returns/{}", ids.purchase_return)),
            null.clone(),
        ),
        (
            "POST",
            "/purchase-returns/{id}/receive",
            Staff(&["can_pay_suppliers"]),
            path(format!("/purchase-returns/{}/receive", ids.open_return)),
            json!({ "amount_cents": 1 }),
        ),
        (
            "POST",
            "/purchase-returns/{id}/void",
            Staff(&["can_fix_recent_vouchers"]),
            path(format!("/purchase-returns/{}/void", ids.purchase_return)),
            reason.clone(),
        ),
        (
            "POST",
            "/supplier-refunds/{id}/void",
            Staff(&["can_fix_recent_vouchers"]),
            path(format!("/supplier-refunds/{}/void", ids.supplier_refund)),
            reason.clone(),
        ),
        (
            "POST",
            "/supplier-payments/{id}/void",
            Staff(&["can_fix_recent_vouchers"]),
            path(format!("/supplier-payments/{}/void", ids.supplier_payment)),
            reason.clone(),
        ),
        ("GET", "/product-groups", SignedIn, "", null.clone()),
        (
            "POST",
            "/product-groups",
            Staff(&["can_change_prices"]),
            "",
            json!({ "name": "Rulers" }),
        ),
        (
            "PUT",
            "/product-groups/{id}",
            Staff(&["can_change_prices"]),
            path(format!("/product-groups/{}", ids.product_group)),
            json!({ "name": "Maps", "code": "7", "remark": "" }),
        ),
        (
            "DELETE",
            "/product-groups/{id}",
            Staff(&["can_change_prices"]),
            path(format!(
                "/product-groups/{}?version=1",
                ids.empty_product_group
            )),
            null.clone(),
        ),
        (
            "POST",
            "/product-subgroups",
            Staff(&["can_change_prices"]),
            "",
            json!({ "group_id": ids.product_group, "name": "Round" }),
        ),
        (
            "PUT",
            "/product-subgroups/{id}",
            Staff(&["can_change_prices"]),
            path(format!("/product-subgroups/{}", ids.product_subgroup)),
            json!({ "name": "Tiny" }),
        ),
        (
            "DELETE",
            "/product-subgroups/{id}",
            Staff(&["can_change_prices"]),
            path(format!(
                "/product-subgroups/{}?version=1",
                ids.other_product_subgroup
            )),
            null.clone(),
        ),
        ("GET", "/short-names", SignedIn, "", null.clone()),
        (
            "POST",
            "/short-names",
            Owner,
            "",
            json!({ "short": "SM", "means": "Some Maker" }),
        ),
        (
            "PUT",
            "/short-names/{id}",
            Owner,
            "/short-names/1",
            json!({ "short": "SM", "means": "Same Maker" }),
        ),
        ("GET", "/payment-methods", SignedIn, "", null.clone()),
        (
            "POST",
            "/payment-methods",
            Owner,
            "",
            json!({ "name": "Wallet" }),
        ),
        (
            "PUT",
            "/payment-methods/{id}",
            Owner,
            "/payment-methods/2",
            json!({ "name": "Bank" }),
        ),
        (
            "GET",
            "/cash-moves",
            Staff(&["can_move_cash"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/cash-moves",
            Staff(&["can_move_cash"]),
            "",
            json!({ "direction": "in", "amount_cents": 1 }),
        ),
        (
            "POST",
            "/cash-moves/{id}/void",
            Staff(&["can_fix_recent_vouchers"]),
            path(format!("/cash-moves/{}/void", ids.cash_move)),
            reason.clone(),
        ),
        (
            "POST",
            "/cash-counts",
            Staff(&["can_close_day"]),
            "",
            json!({ "counted_cents": 1 }),
        ),
        ("POST", "/cash-counts/accept", Owner, "", accept),
        (
            "GET",
            "/cash-day",
            Staff(&["can_close_day"]),
            "",
            null.clone(),
        ),
        ("GET", "/cash-days", Owner, "", null.clone()),
        ("GET", "/late-entries", Owner, "", null.clone()),
        (
            "POST",
            "/late-entries/{id}/answer",
            Owner,
            "/late-entries/1/answer",
            json!({"version":1,"allow":false,"reason":"Duplicate"}),
        ),
        ("GET", "/expenses", SignedIn, "", null.clone()),
        (
            "POST",
            "/expenses",
            Staff(&["can_enter_expenses"]),
            "",
            json!({ "category": "Tea", "amount_cents": 1 }),
        ),
        (
            "GET",
            "/expenses/categories",
            Staff(&["can_enter_expenses"]),
            "",
            null.clone(),
        ),
        (
            "POST",
            "/expenses/{id}/void",
            Staff(&["can_fix_recent_vouchers"]),
            path(format!("/expenses/{}/void", ids.expense)),
            reason,
        ),
        ("GET", "/voids", Owner, "", null.clone()),
        (
            "GET",
            "/parties/{kind}/{id}",
            Owner,
            "/parties/customers/1",
            null.clone(),
        ),
        (
            "GET",
            "/parties/{kind}/{id}",
            Owner,
            "/parties/suppliers/1",
            null.clone(),
        ),
        ("GET", "/activity", Owner, "", null.clone()),
        ("GET", "/activity/accounts", Owner, "", null.clone()),
        (
            "GET",
            "/reports/today",
            Staff(&["can_see_totals"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/reports/profit",
            Staff(&["can_see_profit"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/reports/sales-profit",
            Staff(&["can_see_profit", "can_see_all_vouchers", "can_see_costs"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/reports/ahead",
            Staff(&["can_see_profit"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/reports/debts",
            Staff(&["can_see_profit"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/reports/running-out",
            Staff(&["can_see_totals", "can_see_all_vouchers"]),
            "",
            null.clone(),
        ),
        (
            "GET",
            "/reports/supplier-debts",
            Staff(&["can_pay_suppliers"]),
            "",
            null,
        ),
    ]
}

/// The routes that the program really has, read from its source.
fn real_routes() -> BTreeSet<(String, String)> {
    let source = include_str!("../src/lib.rs");
    let mut found = BTreeSet::new();
    for piece in source.split(".route(").skip(1) {
        let path = piece.split('"').nth(1).unwrap();
        let mut depth = 1;
        let end = piece
            .find(|c| {
                depth += i32::from(c == '(') - i32::from(c == ')');
                depth == 0
            })
            .unwrap();
        for method in ["get", "post", "put", "delete"] {
            for before in [" ", ".", "\n"] {
                if piece[..end].contains(&format!("{before}{method}(")) {
                    found.insert((method.to_uppercase(), path.to_owned()));
                }
            }
        }
    }
    found
}

/// "/sales/{id}/void" and "/sales/{sale}/void" are the same, whatever the guide calls it.
fn unnamed(text: &str) -> String {
    let mut pieces = text.split('{');
    let mut plain = pieces.next().unwrap().to_owned();
    for piece in pieces {
        plain.push_str("{}");
        plain.push_str(piece.split_once('}').map_or(piece, |(_, rest)| rest));
    }
    plain
}

/// Whoever writes an app or an assistant sees only the guide, not the program.
#[test]
fn the_guide_names_every_route() {
    // Named behind the route that they belong to.
    let in_short = [
        "/orders/{id}/finish",
        "/.well-known/oauth-protected-resource/mcp",
    ];
    let guide = unnamed(include_str!("../docs/api.md"));
    let mut missing = Vec::new();
    for (method, route) in real_routes() {
        if in_short.contains(&route.as_str()) {
            continue;
        }
        // The guide explains customers, and says that suppliers are the same.
        let name = unnamed(&route.replace("{kind}", "customers"));
        let name = format!("`{method} {name}");
        let named = guide
            .match_indices(&name)
            .any(|(at, _)| guide[at + name.len()..].starts_with(['`', '?', ' ', '[']));
        if !named {
            missing.push(format!("`{method} {route}`"));
        }
    }
    assert!(
        missing.is_empty(),
        "docs/api.md says nothing about {}. Add a line to the table where it belongs",
        missing.join(", ")
    );
}

/// The Worker checks membership in web/test/channel.test.ts. Even an owner cannot
/// bypass it by asking the sales server for a conversation or grant directly.
#[tokio::test]
async fn shop_channels_only_open_through_the_web_worker() {
    let world = World::open().await;
    let app = router(App::open(&world.db.address).unwrap());
    let setup = Setup::new(&app, &world.db);
    let guide = include_str!("../docs/api.md");
    let web_only = [
        ("POST", "open/{shop_id}/{revision}"),
        ("POST", "leave"),
        ("GET", "messages"),
        ("GET", "socket"),
        ("POST", "messages"),
        ("POST", "uploads"),
        ("PUT", "uploads/{id}/{part}"),
        ("POST", "uploads/{id}/complete"),
        ("GET", "media/{id}"),
        ("HEAD", "media/{id}"),
    ];
    for who in [common::lab::OWNER_IN[1], common::lab::CLERK] {
        let token = &world.tokens[who];
        let me = setup.ok(token, "GET", "/me", Value::Null).await;
        assert_eq!(me["shop_id"], 2);
        assert!(me.get("channels").is_none());
        for (method, action) in web_only {
            let route = format!("/channel/{{visit}}/{action}");
            assert!(guide.contains(&format!("`{method} /api{route}`")));
            let path = route
                .replace("{visit}", "00000000-0000-4000-8000-000000000001")
                .replace("{shop_id}", "2")
                .replace("{revision}", &"a".repeat(43))
                .replace("{id}", "00000000-0000-4000-8000-000000000002")
                .replace("{part}", "1");
            for prefix in ["", "/api"] {
                let ask = Ask {
                    name: "web conversation",
                    who,
                    method,
                    path: format!("{prefix}{path}"),
                    body: Value::Null,
                };
                let answer = send(&app, token, "", &ask).await;
                assert_eq!(answer.status, 404, "{method} {}: {answer:?}", ask.path);
            }
        }
    }
}

/// A 409 comes from what the shops hold, not from a mistake in the app, so staff can meet it.
#[test]
fn the_guide_explains_every_conflict() {
    // Only commands on the server say these, never a route.
    let of_commands = ["owner_exists", "this is not a shop database"];
    let guide = include_str!("../docs/api.md");
    let (mut found, mut missing) = (0, BTreeSet::new());
    for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap() {
        let file = file.unwrap().path();
        if file.extension().is_none_or(|kind| kind != "rs") {
            continue;
        }
        let source = std::fs::read_to_string(file).unwrap();
        // `still` answers with the code that it is given.
        for call in ["ApiError::conflict(", "still("] {
            for given in source.split(call).skip(1) {
                let Some(given) = given.trim_start().strip_prefix('"') else {
                    continue;
                };
                let code = given.split('"').next().unwrap();
                found += 1;
                if !guide.contains(&format!("`{code}`")) && !of_commands.contains(&code) {
                    missing.insert(code.to_owned());
                }
            }
        }
    }
    assert!(found > 40, "only {found} conflicts read from src/");
    assert!(
        missing.is_empty(),
        "docs/api.md does not explain these codes. Add them to the table under Errors: {missing:?}"
    );
}

async fn staff_with(
    setup: &Setup<'_>,
    owner: &str,
    name: &str,
    shop: i64,
    given: &BTreeSet<&str>,
    all: &[String],
) -> String {
    let mut body = json!({ "username": name, "password": "long-password", "shop_ids": [shop] });
    for right in all {
        body[right] = json!(given.contains(right.as_str()));
    }
    setup.ok(owner, "POST", "/staff", body).await;
    setup.login(name, None).await
}

fn is_refused(answer: &Answer) -> bool {
    answer.status == 403
}

#[tokio::test(flavor = "multi_thread")]
async fn every_route_asks_for_its_rights_and_no_others() {
    let world = World::open().await;
    world.db.run("UPDATE shops SET sells_offline = true");
    let mut table = routes(&world);
    table.extend(work_routes());
    table.extend(order_routes());
    table.extend(stock_check_routes());
    for (method, path, _, real, body) in &mut table {
        let path = if real.is_empty() { *path } else { *real };
        seen::look(&world.db, method, path, body);
        if path == "/stock-checks" {
            seen::look_at_shelf(&world.db, 2, body);
        }
    }
    let listed: BTreeSet<(String, String)> = table
        .iter()
        .map(|(method, path, ..)| ((*method).to_owned(), (*path).to_owned()))
        .collect();
    let real = real_routes();
    assert!(real.len() > 60);
    let missing: Vec<_> = real.difference(&listed).collect();
    assert!(
        missing.is_empty(),
        "say in `routes` who may use {missing:?}"
    );

    let all = rights(&world.db);
    let app = router(App::open(&world.db.address).unwrap());
    let setup = Setup::new(&app, &world.db);
    let owner = &world.tokens[1];
    let everything: BTreeSet<&str> = all.iter().map(String::as_str).collect();
    // One person who lacks each right, one with each set of rights a route needs, and one
    // with none at all.
    let mut lacks = BTreeMap::new();
    for right in &everything {
        let mut given = everything.clone();
        given.remove(right);
        let name = format!("lacks {right}");
        lacks.insert(
            *right,
            staff_with(&setup, owner, &name, 2, &given, &all).await,
        );
    }
    let mut only = BTreeMap::new();
    only.insert(
        Vec::new(),
        staff_with(&setup, owner, "nothing", 2, &BTreeSet::new(), &all).await,
    );
    let trusted = staff_with(&setup, owner, "everything", 2, &everything, &all).await;
    let sets = table.iter().flat_map(|(.., who, _, _)| match who {
        Staff(needed) => vec![needed.to_vec()],
        AnyOf(needed) => needed.iter().map(|right| vec![*right]).collect(),
        _ => Vec::new(),
    });
    for set in sets.collect::<BTreeSet<_>>() {
        let given = set.iter().copied().collect();
        let name = format!("only {}", set.join(" "));
        only.insert(set, staff_with(&setup, owner, &name, 2, &given, &all).await);
    }

    let mut asked = 0;
    let mut wrong = Vec::new();
    for (method, route, who, path, body) in table {
        if !real.contains(&(method.to_owned(), route.to_owned())) {
            continue;
        }
        let ask = Ask {
            name: "route",
            who: 0,
            method,
            path: if path.is_empty() {
                route.to_owned()
            } else {
                path.to_owned()
            },
            body,
        };
        let mut check = async |token: &str, name: &str, allowed: bool, right: Option<&str>| {
            asked += 1;
            let answer = send(&app, token, &format!("rights-{asked}"), &ask).await;
            // The owner's own things say only that they are forbidden.
            let named = answer.body["detail"]["right"].as_str();
            let as_expected = is_refused(&answer) != allowed && (allowed || named == right);
            if !as_expected || answer.status >= 500 {
                wrong.push(format!("{method} {} as {name}: {answer:?}", ask.path));
            }
        };
        // They would sign out the one who asks. tests/api.rs looks at them.
        let leaves = ["/logout", "/switch-shop"].contains(&route);
        let needed = match &who {
            Staff(needed) => *needed,
            _ => &[],
        };
        // First those who may not, so that the request is still a right one.
        for right in needed {
            check(
                &lacks[right],
                &format!("staff without {right}"),
                false,
                Some(right),
            )
            .await;
        }
        if matches!(who, PassOnly) {
            for token in [owner, &trusted] {
                let answer = send(&app, token, "no-pass", &ask).await;
                if answer.status != 401 {
                    wrong.push(format!("{method} {} without a pass: {answer:?}", ask.path));
                }
            }
            continue;
        }
        match who {
            PassOnly => {}
            Owner => check(&trusted, "staff with every right", false, None).await,
            Staff(_) => {
                check(
                    &only[&Vec::new()],
                    "staff without rights",
                    false,
                    Some(needed[0]),
                )
                .await;
                check(
                    &only[&needed.to_vec()],
                    "staff with just these rights",
                    true,
                    None,
                )
                .await;
            }
            AnyOf(enough) => {
                check(
                    &only[&Vec::new()],
                    "staff without rights",
                    false,
                    Some(enough[0]),
                )
                .await;
                for right in enough {
                    check(
                        &only[&vec![*right]],
                        &format!("staff with just {right}"),
                        true,
                        None,
                    )
                    .await;
                }
            }
            Everyone | SignedIn if leaves => {}
            Everyone | SignedIn => {
                check(&only[&Vec::new()], "staff without rights", true, None).await;
            }
        }
        if !matches!(who, Owner) && !leaves {
            for (right, token) in &lacks {
                if !needed.contains(right) {
                    check(token, &format!("staff without {right}"), true, None).await;
                }
            }
        }
        if !leaves {
            check(owner, "the owner", true, None).await;
        }
        if !matches!(who, Everyone) {
            let answer = send(&app, "nobody", "stranger-key", &ask).await;
            if answer.status != 401 {
                wrong.push(format!("{method} {} as a stranger: {answer:?}", ask.path));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    assert!(asked > 1_000, "{asked}");
}

/// Whoever asks several questions in one trip gets for each what they get for it alone, and is
/// refused what they are refused alone.
#[tokio::test(flavor = "multi_thread")]
async fn questions_asked_together_are_answered_as_if_asked_alone() {
    let world = World::open().await;
    let mut table = routes(&world);
    table.extend(work_routes());
    table.extend(order_routes());
    table.extend(stock_check_routes());
    let paths: Vec<&str> = table
        .iter()
        .filter(|(method, ..)| *method == "GET")
        .map(|(_, route, _, path, _)| if path.is_empty() { *route } else { *path })
        .collect();
    assert!(paths.len() >= 60, "{}", paths.len());
    let app = router(App::open(&world.db.address).unwrap());
    let setup = Setup::new(&app, &world.db);
    let all = rights(&world.db);
    let every: BTreeSet<&str> = all.iter().map(String::as_str).collect();
    let owner = &world.tokens[0];
    let trusted = staff_with(&setup, owner, "everything", 2, &every, &all).await;
    let plain = staff_with(&setup, owner, "nothing", 2, &BTreeSet::new(), &all).await;

    let mut outcomes = BTreeMap::new();
    // One trip takes up to 100 questions.
    let trips = [owner, &trusted, &plain]
        .into_iter()
        .flat_map(|token| paths.chunks(100).map(move |paths| (token, paths)));
    for (token, paths) in trips {
        let ask = |method, path: &str, body| Ask {
            name: "question",
            who: 0,
            method,
            path: path.to_owned(),
            body,
        };
        let mut answers = vec![];
        // No more fit into one trip.
        for part in paths.chunks(100) {
            let body = json!({ "paths": part });
            let together = send(&app, token, "", &ask("POST", "/together", body)).await;
            assert_eq!(together.status, 200, "{together:?}");
            answers.extend(together.body["answers"].as_array().unwrap().clone());
        }
        assert_eq!(answers.len(), paths.len());
        for (path, answer) in paths.iter().zip(&answers) {
            // Photos, what assistants may do, what is not JSON, and what only the courier asks.
            let elsewhere = [
                "/photos",
                "/agents",
                "/authorize",
                "/.well-known",
                "/health",
                "/outbox",
            ];
            let elsewhere = elsewhere.iter().any(|start| path.starts_with(start));
            assert_eq!(answer.is_null(), elsewhere, "{path}: {answer}");
            if elsewhere {
                continue;
            }
            let mut alone = send(&app, token, "", &ask("GET", path, Value::Null)).await;
            let mut body = answer["body"].clone();
            without_times(&mut alone.body);
            without_times(&mut body);
            assert_eq!(answer["status"], alone.status, "{path}");
            assert_eq!(body, alone.body, "{path}");
            *outcomes.entry(alone.status).or_insert(0) += 1;
        }
    }
    assert!(outcomes[&200] > 100 && outcomes[&403] > 20, "{outcomes:?}");
}

// ------------------------------------------------------------------ what nobody may learn

/// What differs between two groups of shops that are the same otherwise.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Secret {
    /// What another shop sold for, spent, counted, paid and wrote down, and when its people
    /// came to work.
    OtherShop,
    /// What goods cost.
    Costs,
    /// What a colleague in the same shop sold for, spent and wrote down.
    Colleague,
    /// What should be in the drawer, and how far off a count may be before anybody asks.
    Drawer,
    /// What people are paid.
    Pay,
}

/// Three shops of which the second one is where the curious person works.
struct Twin {
    db: Database,
    app: axum::Router,
    curious: String,
}

impl Twin {
    /// `more` is 0 in one group and something else in the other.
    async fn open(secret: Secret, without: &[&str], more: i64) -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        let app = router(state);
        let setup = Setup::new(&app, &db);
        let when = |which: Secret| if secret == which { more } else { 0 };
        let (other, cost) = (when(Secret::OtherShop), when(Secret::Costs));
        let (colleague, drawer) = (when(Secret::Colleague), when(Secret::Drawer));
        let owner = setup.login("owner", None).await;
        for code in ["A", "B", "C"] {
            let body = json!({ "code": code, "name": format!("Shop {code}"), "history_days": 4 });
            setup.ok(&owner, "POST", "/shops", body).await;
        }
        for code in ["PEN", "CUP"] {
            let body = json!({ "code": code, "name": format!("Thing {code}"), "sale_unit": "pcs",
                               "prices": { "1": 1_000, "2": 900 } });
            setup.ok(&owner, "POST", "/products", body).await;
        }
        for kind in ["customers", "suppliers"] {
            for phone in ["0912345678", "0987654321"] {
                let body = json!({ "name": "Someone", "phone": phone });
                setup
                    .ok(&owner, "POST", &format!("/parties/{kind}"), body)
                    .await;
            }
        }
        setup
            .ok(
                &owner,
                "POST",
                "/payment-methods",
                json!({ "name": "Bank" }),
            )
            .await;
        let all = rights(&db);
        let every: BTreeSet<&str> = all.iter().map(String::as_str).collect();
        let curious = every
            .iter()
            .copied()
            .filter(|right| !without.contains(right))
            .collect();
        let curious = staff_with(&setup, &owner, "curious", 2, &curious, &all).await;
        let ann = staff_with(&setup, &owner, "ann", 2, &every, &all).await;
        let far = staff_with(&setup, &owner, "far", 1, &every, &all).await;

        // Every shop starts with goods. Their cost is a secret in one test.
        for shop in 1..=3 {
            for product in [1, 2] {
                let body = json!({ "shop_id": shop, "product_id": product, "reason": "opening",
                                   "qty_change": 50, "unit_cost_cents": 300 + cost });
                setup.ok(&owner, "POST", "/stock-adjustments", body).await;
            }
        }
        // The same things happen in the other shop, at a colleague's till and at the curious
        // person's own. Only the first two hold secrets.
        for (token, secret, cost) in [
            (&far, other, cost),
            (&ann, colleague, cost),
            (&curious, 0, 0),
        ] {
            Self::a_day(&setup, token, secret, cost).await;
        }
        for (shop, secret) in [(1, other), (2, 0)] {
            old_records(&db, shop, 5_000 + secret, 3_000 + cost);
            before(&db, shop, 5_000 + secret, 3_000 + secret + cost);
        }
        let tea = json!({ "category": "Tea", "amount_cents": 40 + drawer });
        let there = setup.login("owner", Some(2)).await;
        setup.ok(&there, "POST", "/expenses", tea).await;
        if other != 0 || secret == Secret::OtherShop {
            let body = json!({ "counted_cents": 5 + other });
            setup.ok(&far, "POST", "/cash-counts", body).await;
        }
        Self::a_day_of_work(&setup, [&owner, &far, &curious], other, when(Secret::Pay)).await;
        if secret == Secret::Drawer {
            let mut shop = setup.ok(&owner, "GET", "/shops", Value::Null).await[1].clone();
            shop.as_object_mut().unwrap().remove("id");
            shop["cash_difference_cents"] = json!(100 + drawer);
            setup.ok(&owner, "PUT", "/shops/2", shop).await;
            // Much less than there should be, in both groups.
            setup
                .ok(
                    &curious,
                    "POST",
                    "/cash-counts",
                    json!({ "counted_cents": 1 }),
                )
                .await;
        }
        Self { db, app, curious }
    }

    /// One person who usually works in each of two shops, and goods that came to the first.
    async fn a_day_of_work(
        setup: &Setup<'_>,
        [owner, far, curious]: [&str; 3],
        secret: i64,
        pay: i64,
    ) {
        for (person, shop, token, secret) in [(1, 1, far, secret), (2, 2, curious, 0)] {
            let body = json!({ "name": format!("Person {person}"), "shop_id": shop,
                               "joined": "2020-01-01", "monthly_pay_cents": 1_000 + pay,
                               "active": true });
            setup.ok(owner, "POST", "/people", body).await;
            // A Monday in 2026, from 09:00 in the shops.
            let came = 1_767_580_200 + 60 * secret;
            let day = json!({ "person_id": person, "date": "2026-01-05", "shop_id": shop,
                              "came_at": came, "left_at": came + 3_600,
                              "reason": format!("note {secret}") });
            setup.ok(owner, "PUT", "/attendance", day).await;
            let goods = json!({ "supplier_name": format!("note {secret}") });
            setup.ok(token, "POST", "/arrivals", goods).await;
            let owed = json!({ "customer_id": 1, "note": format!("note {secret}") });
            setup.ok(token, "POST", "/owed-goods", owed).await;
        }
    }

    /// One of everything. Quantities are never secret, because staff may see all stock.
    async fn a_day(setup: &Setup<'_>, token: &str, secret: i64, cost: i64) {
        let sale = |customer: i64, paid: i64| {
            json!({ "customer_id": customer, "remark": format!("note {secret}"),
                    "lines": [{ "product_id": 1, "qty": 3, "unit_price_cents": 1_010 + secret }],
                    "paid_cents": paid, "due_cents": 3 * (1_010 + secret) - paid })
        };
        let sold = id(&setup
            .ok(token, "POST", "/sales", sale(1, 3 * (1_010 + secret)))
            .await);
        setup
            .ok(token, "POST", "/sales", sale(2, 100 + secret))
            .await;
        let line = &setup
            .ok(token, "GET", &format!("/sales/{sold}"), Value::Null)
            .await["lines"][0];
        let back = json!({ "sale_id": sold, "lines": [{ "sale_line_id": line["id"], "qty": 1 }] });
        setup.ok(token, "POST", "/returns", back).await;
        // Paid by bank, so that costs do not change what is in the drawer.
        let buy = json!({ "supplier_id": 1, "method_id": 2, "remark": format!("note {secret}"),
                          "lines": [{ "product_id": 2, "qty": 5, "unit_price_cents": 300 + cost }] });
        setup.ok(token, "POST", "/purchases", buy).await;
        let rent = json!({ "category": "Rent", "note": format!("note {secret}"),
                           "amount_cents": 90 + secret });
        setup.ok(token, "POST", "/expenses", rent).await;
        let cash = json!({ "direction": "in", "amount_cents": 50 + secret,
                           "note": format!("note {secret}") });
        setup.ok(token, "POST", "/cash-moves", cash).await;
        let body = json!({ "kind": "sale", "body": { "note": secret } });
        setup.ok(token, "POST", "/parked", body).await;
    }

    async fn ask(
        &self,
        number: usize,
        (method, path, body): &(&'static str, String, Value),
    ) -> Answer {
        let ask = Ask {
            name: "curious",
            who: 0,
            method,
            path: path.clone(),
            body: body.clone(),
        };
        let mut answer = send(&self.app, &self.curious, &format!("curious-{number}"), &ask).await;
        without_times(&mut answer.body);
        answer
    }
}

/// The two groups are made a moment apart.
fn without_times(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.remove("created_at");
            fields.remove("as_of");
            // Begins with a random word that every start of a server chooses anew.
            if let Some(Value::String(after)) = fields.get_mut("after") {
                *after = after.split_once('-').map_or("", |(_, rest)| rest).into();
            }
            fields.values_mut().for_each(without_times);
        }
        Value::Array(values) => values.iter_mut().for_each(without_times),
        _ => {}
    }
}

/// Everything a person could look at, with every filter there is.
fn questions() -> Vec<(&'static str, String, Value)> {
    let filters = [
        "",
        "?shop_id=1",
        "?shop_id=2",
        "?from=2000-01-01&to=2100-01-01",
        "?from=2000-01-01&to=2100-01-01&shop_id=1",
        "?from=2000-01-01&shop_id=2&unpaid=true",
        "?open=true",
        "?all_shops=true",
        "?owing=true",
        "?q=note",
        "?q=A-",
        "?q=1",
        "?before_id=3",
        "?ids=1,2",
        "?q=thing&stock=all",
        "?by=shop",
        "?by=customer",
        "?by=month&shop_id=1",
        "?by=month&kind=purchase",
        "?by=day&from=2026-01-05&to=2026-12-31",
        "?kind=sale",
        "?kind=purchase",
        "?customer_id=1",
        "?method_id=1&date=2026-01-05",
        "?method_id=2",
        "?date=2026-01-05&shop_id=1",
        "?date=2026-01-05",
    ];
    let mut asked = Vec::new();
    for (method, route) in real_routes() {
        // Looking for a sale by its number, and at what a customer owes or bought, may show a
        // little of what others sold. tests/api.rs checks how much, and that it is limited.
        let limited = [
            "/sales/by-number/{number}",
            "/customers/{id}/unpaid",
            "/customers/{id}/due",
            "/customers/{id}/products/{product}",
        ];
        if method != "GET" || limited.contains(&route.as_str()) {
            continue;
        }
        let kinds = match route.contains("{kind}") {
            true => vec![
                route.replace("{kind}", "customers"),
                route.replace("{kind}", "suppliers"),
            ],
            false => vec![route],
        };
        for path in kinds {
            let numbers = if path.contains("{id}") { 1..=12 } else { 1..=1 };
            for number in numbers {
                let path = path.replace("{id}", &number.to_string());
                asked.extend(filters.map(|filter| ("GET", format!("{path}{filter}"), Value::Null)));
            }
        }
    }
    asked
}

/// Changes that a person could try, to learn something from the answer or the refusal.
fn attempts() -> Vec<(&'static str, String, Value)> {
    let mut asked = Vec::new();
    let mut post = |path: String, body: Value| asked.push(("POST", path, body));
    let line = |product: i64, qty: i64, price: i64| json!([{ "product_id": product, "qty": qty, "unit_price_cents": price }]);
    let reason = json!({ "reason": "curious" });
    for kind in [
        "receipts",
        "expenses",
        "cash-moves",
        "supplier-payments",
        "purchases",
        "purchase-returns",
        "supplier-refunds",
    ] {
        // The first ones belong to the other shop.
        post(format!("/{kind}/1/void"), reason.clone());
    }
    let far_sale = json!({ "sale_id": 1, "lines": [{ "sale_line_id": 1, "qty": 9 }] });
    post("/returns".into(), far_sale);
    post(
        "/sales/1/receipts".into(),
        json!({ "amount_cents": 999_999 }),
    );
    post(
        "/purchases/1/payments".into(),
        json!({ "amount_cents": 999_999 }),
    );
    post(
        "/sales".into(),
        json!({ "paid_cents": 1, "lines": line(1, 1, 1_000) }),
    );
    post(
        "/sales".into(),
        json!({ "paid_cents": 1_000, "lines": line(1, 1, 1_000) }),
    );
    post(
        "/sales".into(),
        json!({ "paid_cents": 90_000, "lines": line(1, 90, 1_000) }),
    );
    post(
        "/purchase-returns".into(),
        json!({ "purchase_id": 1, "lines": [{ "purchase_line_id": 1, "qty": 1 }] }),
    );
    post(
        "/purchase-returns".into(),
        json!({ "supplier_id": 1, "lines": line(1, 1, 9_000) }),
    );
    post(
        "/purchase-returns/1/receive".into(),
        json!({ "amount_cents": 999_999 }),
    );
    post(
        "/purchases/preview".into(),
        json!({ "supplier_id": 1, "lines": line(1, 5, 77) }),
    );
    post(
        "/transfers".into(),
        json!({ "to_shop_id": 1, "lines": [{ "product_id": 1, "qty": 1 }] }),
    );
    post(
        "/returns".into(),
        json!({ "customer_id": 1, "lines": line(1, 1, 500) }),
    );
    asked
}

/// Asks everything in two groups of shops that differ only in the secret.
async fn cannot_learn(secret: Secret, without: &[&str]) {
    let (one, other) = tokio::join!(
        Twin::open(secret, without, 0),
        Twin::open(secret, without, 7)
    );
    let (mut told, mut compared) = (Vec::new(), 0);
    for (number, question) in questions().into_iter().chain(attempts()).enumerate() {
        let (first, second) =
            tokio::join!(one.ask(number, &question), other.ask(number, &question));
        assert!(first.status < 500, "{question:?}: {first:?}");
        compared += usize::from(first.worked());
        if first != second {
            told.push(format!(
                "{} {}\n  {} {}\n  {} {}",
                question.0, question.1, first.status, first.body, second.status, second.body
            ));
        }
    }
    assert!(compared > 200, "only {compared} answers");
    // The secret is really there: the owner sees two different groups of shops.
    let content = |twin: &Twin| {
        twin.db.query(
            "SELECT (SELECT SUM(sales_cents + 7 * expenses_cents + 11 * sold_cost_cents)
                     FROM day_totals)::BIGINT + (SELECT SUM(monthly_pay_cents) FROM people)::BIGINT",
            |row| row.get::<_, i64>(0),
        )
    };
    assert_ne!(content(&one), content(&other));
    assert!(
        told.is_empty(),
        "{secret:?}: {} answers differ\n{}",
        told.len(),
        told.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_learns_what_another_shop_earns_even_with_every_right() {
    cannot_learn(Secret::OtherShop, &[]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_learns_what_goods_cost_without_the_right() {
    // Profit is what is left after the cost, and who pays suppliers knows what they get, so
    // the owner gives those rights knowingly.
    let without = ["can_see_costs", "can_see_profit", "can_pay_suppliers"];
    cannot_learn(Secret::Costs, &without).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_learns_what_a_colleague_sold_without_the_right() {
    let without = [
        "can_see_all_vouchers",
        "can_see_ledger",
        "can_see_totals",
        "can_see_profit",
    ];
    cannot_learn(Secret::Colleague, &without).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_learns_what_people_are_paid() {
    cannot_learn(Secret::Pay, &[]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_counts_the_drawer_never_learns_what_should_be_in_it() {
    let without = [
        "can_see_all_vouchers",
        "can_see_ledger",
        "can_see_totals",
        "can_see_profit",
    ];
    cannot_learn(Secret::Drawer, &without).await;
}

/// Does the same as `send`, but as a program that forgot the key.
async fn send_without_key(app: &Router, token: &str, ask: &Ask) -> Answer {
    let request = Request::builder()
        .method(ask.method)
        .uri(&ask.path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(ask.body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Answer { status, body }
}

fn fits(route: &str, path: &str) -> bool {
    let (route, path) = (route.split('/'), path.split('/'));
    route.clone().count() == path.clone().count()
        && (route.zip(path)).all(|(one, other)| one == other || one.starts_with('{'))
}

/// Two people who change the same record: the second one has to look again.
const VERSION: &str = "version";
/// The second time it is refused, because it is done already.
const ONCE: &str = "once";
/// The second time comes to the same. When two people disagree, the later one counts, and what
/// it was before is kept or can be seen at once.
const SAME: &str = "same";
/// The code, name or phone number is taken after the first time.
const UNIQUE: &str = "unique";
const ONE_PHOTO: &str = "the same photo from the same person is kept once, see tests/photos.rs";
const NEWEST: &str = "only the newest badge works, and the old one says so at the door";
const NEWEST_CODE: &str = "only the newest code works";
const REPLACED: &str =
    "allowing a person again replaces the first time, and a key nobody received can be ended";
const DRAFTS: &str = "it only parks, with the name of the draft as the key";
const NO_RECORD: &str = "signs in or calculates, and changes nothing that anyone works with. Signing in leaves a line in the activity each time";
const QUESTIONS: &str = "it only asks";
const STANDS_BY: &str = "nothing stands by in the lab, see tests/beside.rs";
const ONE_ROW: &str = "saves one row that no voucher counts with";

/// Every changing route needs an `Idempotency-Key`, or it is here with what else keeps it safe.
const WITHOUT_KEY: &[(&str, &str, &str)] = &[
    ("DELETE", "/parked/{id}", ONCE),
    ("DELETE", "/photos/{id}", SAME),
    ("DELETE", "/product-groups/{id}", ONCE),
    ("DELETE", "/product-subgroups/{id}", ONCE),
    ("POST", "/copied", QUESTIONS),
    ("POST", "/outbox/again", SAME),
    ("POST", "/outbox/told", SAME),
    ("POST", "/sides/heard", SAME),
    ("POST", "/sides/stop", SAME),
    ("PUT", "/sides", SAME),
    ("POST", "/phones", UNIQUE),
    ("POST", "/phones/enroll", ONCE),
    ("POST", "/phones/{id}/code", NEWEST_CODE),
    ("POST", "/phones/{id}/end", SAME),
    ("POST", "/photos", ONE_PHOTO),
    ("PUT", "/products/{id}/photos/{photo}/first", SAME),
    ("POST", "/agents", REPLACED),
    ("POST", "/agents/{id}/end", SAME),
    ("POST", "/arrivals/{id}/cancel", ONCE),
    ("POST", "/attendance/{id}/answer", ONCE),
    ("POST", "/attendance/late/{id}/answer", ONCE),
    ("POST", "/attendance/look", NO_RECORD),
    ("POST", "/authorize", NO_RECORD),
    ("POST", "/bank-matches/find", SAME),
    ("POST", "/bank-matches/{id}/undo", ONCE),
    ("POST", "/bank-statements/{id}/undo", ONCE),
    ("POST", "/customer-groups/{id}/members", SAME),
    ("POST", "/deliveries/{id}/cancel", ONCE),
    ("POST", "/deliveries/{id}/deliver", ONCE),
    ("POST", "/login", NO_RECORD),
    ("POST", "/badge-login/begin", NO_RECORD),
    ("POST", "/badge-login/verify", NO_RECORD),
    ("POST", "/logout", NO_RECORD),
    ("POST", "/mcp", DRAFTS),
    ("POST", "/new-books/{id}/close", SAME),
    ("POST", "/new-books/{id}/customers", SAME),
    ("POST", "/new-books/{id}/customers/remove", SAME),
    (
        "POST",
        "/new-books/{id}/customers/{customer_id}/answer",
        SAME,
    ),
    ("POST", "/new-books/{id}/told", SAME),
    ("POST", "/offline-missing/{pass_id}/seen", SAME),
    ("POST", "/offline-pass", NO_RECORD),
    ("POST", "/offline-sales/{id}/seen", SAME),
    ("POST", "/orders/{id}/cancel", ONCE),
    ("POST", "/orders/{id}/collected", ONCE),
    ("POST", "/orders/{id}/settled", SAME),
    ("POST", "/owed-goods/{id}/cancel", ONCE),
    ("POST", "/owed-goods/{id}/deliver", ONCE),
    ("POST", "/parties/{kind}", UNIQUE),
    ("POST", "/payment-methods", UNIQUE),
    ("POST", "/people/{id}/badge", NEWEST),
    ("POST", "/price-list/preview", NO_RECORD),
    ("POST", "/price-list/sellers", SAME),
    ("POST", "/price-list/typed", SAME),
    ("POST", "/products", UNIQUE),
    ("POST", "/products/likely", NO_RECORD),
    ("POST", "/purchases/preview", NO_RECORD),
    ("POST", "/shops", UNIQUE),
    ("POST", "/sale-steps/{id}/take-back", SAME),
    ("POST", "/short-names", UNIQUE),
    ("POST", "/staff", UNIQUE),
    ("POST", "/stock-check-lines/{id}/accept", ONCE),
    ("POST", "/switch-shop", NO_RECORD),
    ("POST", "/together", QUESTIONS),
    ("POST", "/token", NO_RECORD),
    ("PUT", "/arrivals/{id}/purchase", ONCE),
    ("PUT", "/attendance", SAME),
    ("PUT", "/bank-accounts/{id}", VERSION),
    ("PUT", "/customer-groups/{id}", VERSION),
    ("PUT", "/new-books/{id}", VERSION),
    ("PUT", "/orders/{id}", VERSION),
    ("PUT", "/owed-goods/{id}", VERSION),
    ("PUT", "/parked/{id}", VERSION),
    ("PUT", "/parties/{kind}/{id}", VERSION),
    ("PUT", "/password", NO_RECORD),
    ("PUT", "/payment-methods/{id}", VERSION),
    ("PUT", "/people/{id}", VERSION),
    ("PUT", "/people/{id}/badge", SAME),
    ("PUT", "/product-groups/{id}", VERSION),
    ("PUT", "/product-subgroups/{id}", VERSION),
    ("PUT", "/products/{id}", VERSION),
    ("PUT", "/products/{id}/link", SAME),
    ("PUT", "/products/{id}/prices", SAME),
    ("PUT", "/shops/{id}", VERSION),
    ("PUT", "/shops/{id}/hours", SAME),
    ("PUT", "/shops/{id}/slip", VERSION),
    ("PUT", "/short-names/{id}", VERSION),
    ("PUT", "/staff", VERSION),
];

/// tests/overlap.rs and tests/faults.rs try every changing route that `World::changes` has. The
/// others are here, with the reason.
const NOT_IN_THE_LAB: &[(&str, &str, &str)] = &[
    ("POST", "/photos", ONE_PHOTO),
    ("POST", "/copied", QUESTIONS),
    ("POST", "/outbox/again", STANDS_BY),
    ("POST", "/outbox/told", STANDS_BY),
    ("POST", "/sides/heard", STANDS_BY),
    ("POST", "/sides/stop", STANDS_BY),
    ("PUT", "/sides", STANDS_BY),
    ("POST", "/phones", ONE_ROW),
    ("POST", "/phones/enroll", ONE_ROW),
    ("POST", "/phones/{id}/code", ONE_ROW),
    ("POST", "/phones/{id}/end", ONE_ROW),
    ("POST", "/agents", ONE_ROW),
    ("POST", "/agents/{id}/end", ONE_ROW),
    ("POST", "/attendance/look", NO_RECORD),
    ("POST", "/authorize", NO_RECORD),
    ("POST", "/mcp", DRAFTS),
    ("POST", "/token", NO_RECORD),
    ("POST", "/bank-accounts", ONE_ROW),
    ("POST", "/orders", ONE_ROW),
    ("POST", "/parked", ONE_ROW),
    ("POST", "/people", ONE_ROW),
    ("POST", "/parties/{kind}", ONE_ROW),
    ("POST", "/payment-methods", ONE_ROW),
    ("POST", "/price-list/copies", ONE_ROW),
    ("POST", "/price-list/preview", NO_RECORD),
    ("POST", "/products", ONE_ROW),
    ("POST", "/products/likely", NO_RECORD),
    ("POST", "/shops", ONE_ROW),
    ("POST", "/short-names", ONE_ROW),
    ("PUT", "/short-names/{id}", ONE_ROW),
    ("POST", "/staff", ONE_ROW),
    ("POST", "/login", NO_RECORD),
    ("POST", "/badge-login/begin", NO_RECORD),
    ("POST", "/badge-login/verify", NO_RECORD),
    ("POST", "/logout", NO_RECORD),
    ("POST", "/offline-pass", NO_RECORD),
    ("POST", "/purchases/preview", NO_RECORD),
    ("POST", "/switch-shop", NO_RECORD),
    ("POST", "/together", QUESTIONS),
    ("PUT", "/password", NO_RECORD),
    ("POST", "/offline-missing/{pass_id}/seen", ONE_ROW),
    ("POST", "/people/{id}/badge", ONE_ROW),
    ("PUT", "/payment-methods/{id}", ONE_ROW),
    ("PUT", "/bank-accounts/{id}", ONE_ROW),
    ("PUT", "/shops/{id}/hours", ONE_ROW),
];

#[tokio::test(flavor = "multi_thread")]
async fn every_change_is_safe_to_send_twice_and_by_two_people() {
    let world = World::open().await;
    let app = router(App::open(&world.db.address).unwrap());
    let mut table = routes(&world);
    table.extend(work_routes());
    table.extend(order_routes());
    table.extend(stock_check_routes());
    let changes = world.changes();
    let reason = |list: &[(&str, &str, &'static str)], method: &str, route: &str| {
        let mut found = list
            .iter()
            .filter(|line| (line.0, line.1) == (method, route));
        found.next().map(|line| line.2)
    };
    let mut wrong = Vec::new();
    for (method, route, who, path, body) in table {
        if method == "GET" {
            continue;
        }
        let tried = (changes.iter()).any(|ask| ask.method == method && fits(route, &ask.path));
        if tried == reason(NOT_IN_THE_LAB, method, route).is_some() {
            wrong.push(format!("{method} {route}: in `World::changes` {tried}"));
        }
        let excuse = reason(WITHOUT_KEY, method, route);
        let mut ask = Ask {
            name: "route",
            who: 0,
            method,
            path: if path.is_empty() { route } else { path }.to_owned(),
            body,
        };
        seen::look(&world.db, method, &ask.path, &mut ask.body);
        if route == "/stock-checks" {
            seen::look_at_shelf(&world.db, 2, &mut ask.body);
        }
        // They would sign out the one who asks.
        if ["/logout", "/switch-shop"].contains(&route) {
            continue;
        }
        let token = match who {
            PassOnly => &world.tokens[CLERK_OFFLINE],
            _ => &world.tokens[1],
        };
        if excuse == Some(VERSION) {
            ask.body.as_object_mut().unwrap().remove("version");
            let answer = send(&app, token, "no-version", &ask).await;
            let missing = answer.body["detail"]["missing"].as_array();
            if missing.is_none_or(|fields| !fields.contains(&json!("version"))) {
                wrong.push(format!("{method} {route} without a version: {answer:?}"));
            }
            continue;
        }
        let answer = send_without_key(&app, token, &ask).await;
        let needs_key = answer.body["error"] == "idempotency_key_required";
        if needs_key == excuse.is_some() {
            wrong.push(format!("{method} {route} without a key: {answer:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "docs/safe-changes.md says how to make a change safe:\n{}",
        wrong.join("\n")
    );
}
