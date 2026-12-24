//! What an AI assistant may see and do.

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use common::Database;
use common::lab::{Ask, CLERK, PEN, World, send};
use embryo_lite::{App, router};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Trial {
    world: World,
    app: Router,
}

impl Trial {
    async fn open() -> Self {
        let world = World::open().await;
        let app = router(App::open(&world.db.address).unwrap());
        Self { world, app }
    }

    async fn app(&self, who: usize, method: &'static str, path: &str, body: Value) -> (u16, Value) {
        let key = NEXT.fetch_add(1, Ordering::Relaxed);
        let ask = Ask {
            name: "app",
            who,
            method,
            path: path.to_owned(),
            body,
        };
        let token = &self.world.tokens[who];
        let answer = send(&self.app, token, &format!("agents-{key}"), &ask).await;
        (answer.status, answer.body)
    }

    /// A connection for the owner, or for the clerk of shop B.
    async fn connect(&self, owner: bool, shop: Option<i64>, may: [bool; 3]) -> String {
        let user: i64 = self.world.db.query(
            &format!("SELECT id FROM users WHERE (role = 'owner') = {owner} ORDER BY id LIMIT 1"),
            |row| row.get(0),
        )[0];
        let body = json!({ "name": "Helper", "user_id": user, "shop_id": shop,
            "sees_vouchers": may[0], "sees_money": may[1], "prepares": may[2] });
        let (status, body) = self.app(0, "POST", "/agents", body).await;
        assert_eq!(status, 200, "{body}");
        body["token"].as_str().unwrap().to_owned()
    }

    async fn mcp(&self, token: &str, method: &str, params: Value) -> (u16, Value) {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let request = Request::post("/mcp")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2025-11-25")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn tools(&self, token: &str) -> Vec<String> {
        let (_, body) = self.mcp(token, "tools/list", json!({})).await;
        let tools = body["result"]["tools"].as_array().unwrap();
        let names = tools.iter().map(|tool| tool["name"].as_str().unwrap());
        names.map(str::to_owned).collect()
    }

    /// Whether the tool worked, and what it said.
    async fn call(&self, token: &str, tool: &str, arguments: Value) -> (bool, String) {
        let params = json!({ "name": tool, "arguments": arguments });
        let (status, body) = self.mcp(token, "tools/call", params).await;
        assert_eq!(status, 200, "{body}");
        let result = &body["result"];
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        (result["isError"] == json!(false), text.to_owned())
    }

    /// Everything there is to ask, with the kinds of each tool.
    async fn everything(&self, token: &str) -> Vec<(String, bool, String)> {
        let ids = &self.world.ids;
        let mut asks = vec![
            ("shops", json!({})),
            ("find_goods", json!({ "search": "Pen" })),
            ("needs_attention", json!({})),
        ];
        for shop in [None, Some(1), Some(2), Some(3)] {
            for kind in ["today", "profit", "customer_debts", "supplier_debts"] {
                asks.push(("report", json!({ "kind": kind, "shop_id": shop })));
            }
            for kind in ["sales", "returns", "purchases", "transfers", "expenses"] {
                asks.push(("list_vouchers", json!({ "kind": kind, "shop_id": shop })));
            }
        }
        for (kind, id) in [
            ("sales", ids.credit_sale),
            ("purchases", ids.purchase),
            ("transfers", ids.sent),
        ] {
            asks.push(("show_voucher", json!({ "kind": kind, "id": id })));
        }
        let mut answers = Vec::new();
        for (tool, arguments) in asks {
            let (worked, text) = self.call(token, tool, arguments.clone()).await;
            answers.push((format!("{tool} {arguments}"), worked, text));
        }
        answers
    }
}

/// Every table with a fingerprint of all its rows.
fn tables(db: &Database) -> BTreeMap<String, String> {
    let names: Vec<String> = db.query(
        "SELECT table_name::TEXT FROM information_schema.tables WHERE table_schema = 'public'",
        |row| row.get(0),
    );
    let mark = |name: &String| {
        let sql = format!(
            "SELECT COALESCE(MD5(STRING_AGG(t::TEXT, '|' ORDER BY t::TEXT)), '') FROM {name} t"
        );
        db.query(&sql, |row| row.get::<_, String>(0)).remove(0)
    };
    names
        .iter()
        .map(|name| (name.clone(), mark(name)))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn it_can_change_nothing_but_what_is_parked() {
    let trial = Trial::open().await;
    let token = trial.connect(true, Some(2), [true; 3]).await;
    let before = tables(&trial.world.db);
    let answers = trial.everything(&token).await;
    let failed: Vec<_> = answers.iter().filter(|(_, worked, _)| !worked).collect();
    assert!(failed.is_empty(), "the owner may see it all: {failed:?}");

    let draft = json!({ "kind": "sale", "why": "a message", "ref": "first",
                        "lines": [{ "product_id": PEN, "qty": 3, "price_level": 1 }] });
    let (worked, first) = trial.call(&token, "prepare_voucher", draft.clone()).await;
    assert!(worked, "{first}");
    let (_, again) = trial.call(&token, "prepare_voucher", draft).await;
    assert_eq!(first, again);

    let after = tables(&trial.world.db);
    let changed: Vec<&str> = after
        .iter()
        .filter(|(name, mark)| before[*name] != **mark)
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(changed, ["agent_calls", "parked", "requests"]);
    // The person finds it once, with the product's real name.
    let (_, parked) = trial.app(1, "GET", "/parked?kind=sale", Value::Null).await;
    let mine: Vec<&Value> = parked
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["body"]["prepared_by"] == "Helper")
        .collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0]["body"]["lines"][0]["name"], "Pen");
}

#[tokio::test(flavor = "multi_thread")]
async fn its_key_opens_nothing_else() {
    let mut trial = Trial::open().await;
    let token = trial.connect(true, Some(2), [true; 3]).await;
    let place = trial.world.tokens.len();
    trial.world.tokens.push(token);
    for (method, path) in [
        ("GET", "/me"),
        ("GET", "/staff"),
        ("GET", "/reports/today"),
        ("POST", "/sales"),
        ("POST", "/agents"),
    ] {
        let (status, _) = trial.app(place, method, path, json!({})).await;
        assert_eq!(status, 401, "{method} {path}");
    }
    // Nor does a person's own sign-in work as an assistant.
    let owner = trial.world.tokens[0].clone();
    assert_eq!(trial.mcp(&owner, "tools/list", json!({})).await.0, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_money_switch_no_answer_tells_costs_or_profit() {
    let trial = Trial::open().await;
    let token = trial.connect(true, Some(2), [true, false, true]).await;
    assert!(!trial.tools(&token).await.contains(&"report".to_owned()));
    for (asked, worked, text) in trial.everything(&token).await {
        let hidden = ["purchases", "expenses", "report"];
        assert!(
            !worked || !hidden.iter().any(|word| asked.contains(word)),
            "{asked}"
        );
        for word in ["cost", "profit", "expected_kyat"] {
            assert!(!text.contains(word), "{asked} tells {word}: {text}");
        }
    }
    let least = trial.connect(true, Some(2), [false; 3]).await;
    assert_eq!(trial.tools(&least).await, ["shops", "find_goods"]);
    let answers = trial.everything(&least).await;
    assert_eq!(answers.iter().filter(|(_, worked, _)| *worked).count(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_knows_no_more_than_the_person() {
    let trial = Trial::open().await;
    let token = trial.connect(false, Some(2), [true; 3]).await;
    // The clerk has no right to totals or profit, so the switch gives none.
    for kind in ["today", "profit", "customer_debts", "supplier_debts"] {
        let (worked, text) = trial.call(&token, "report", json!({ "kind": kind })).await;
        assert!(!worked && text.contains("forbidden"), "{kind}: {text}");
    }
    // Both lists are the same vouchers.
    for kind in ["sales", "purchases", "returns", "expenses", "transfers"] {
        let (status, own) = trial
            .app(CLERK, "GET", &format!("/{kind}"), Value::Null)
            .await;
        let (worked, text) = trial
            .call(&token, "list_vouchers", json!({ "kind": kind }))
            .await;
        assert_eq!(status == 200, worked);
        let told: Value = serde_json::from_str(&text).unwrap();
        let ids = |rows: &Value| -> Vec<i64> {
            let rows = rows.as_array().cloned().unwrap_or_default();
            rows.iter().map(|row| row["id"].as_i64().unwrap()).collect()
        };
        assert_eq!(ids(&own), ids(&told), "{kind}");
    }
    let (worked, _) = trial
        .call(
            &token,
            "list_vouchers",
            json!({ "kind": "sales", "shop_id": 1 }),
        )
        .await;
    assert!(!worked, "another shop");

    // It ends with the person's account, and when the owner ends it.
    trial
        .world
        .db
        .run("UPDATE users SET active = false WHERE role = 'staff'");
    assert_eq!(trial.mcp(&token, "tools/list", json!({})).await.0, 401);
    trial.world.db.run("UPDATE users SET active = true");
    assert_eq!(trial.mcp(&token, "tools/list", json!({})).await.0, 200);
    let (status, _) = trial.app(0, "POST", "/agents/1/end", Value::Null).await;
    assert_eq!(status, 204);
    assert_eq!(trial.mcp(&token, "tools/list", json!({})).await.0, 401);
    let (_, calls) = trial.app(0, "GET", "/agents/1/calls", Value::Null).await;
    assert_eq!(calls.as_array().unwrap().len(), 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_reads_kyat_and_no_phone_numbers() {
    let trial = Trial::open().await;
    let token = trial.connect(true, None, [true; 3]).await;
    let (_, goods) = trial
        .call(&token, "find_goods", json!({ "search": "PEN" }))
        .await;
    let goods: Value = serde_json::from_str(&goods).unwrap();
    let pen = &goods[0];
    assert_eq!(pen["prices_kyat"]["1"], 10, "{pen}");
    for (asked, _, text) in trial.everything(&token).await {
        for word in ["_cents", "phone", "\"address"] {
            assert!(!text.contains(word), "{asked} tells {word}: {text}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loop_is_stopped() {
    let trial = Trial::open().await;
    let token = trial.connect(true, None, [false; 3]).await;
    let mut refused = 0;
    for _ in 0..62 {
        let (worked, text) = trial.call(&token, "shops", json!({})).await;
        refused += i32::from(!worked && text.contains("too_many_calls"));
    }
    assert_eq!(refused, 2);
}
