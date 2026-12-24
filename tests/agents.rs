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

const HERE: &str = "https://shop.example.com";
const APP: &str = "https://claude.ai/oauth/some-app";
const BACK: &str = "https://claude.ai/api/mcp/auth_callback";
// RFC 7636, appendix B.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Trial {
    world: World,
    app: Router,
}

impl Trial {
    async fn open() -> Self {
        let world = World::open().await;
        let app = router(App::open(&world.db.address).unwrap().found_at(HERE));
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
        let body = json!({ "name": "Helper", "user_id": user, "shop_id": shop, "key": true,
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

    /// Sends a form, and gives the status, the address it leads to, and the text.
    async fn form(&self, path: &str, fields: &[(&str, &str)]) -> (u16, String, String) {
        let fields: Vec<String> = (fields.iter())
            .map(|(name, value)| {
                let value: String = value.bytes().map(|b| format!("%{b:02X}")).collect();
                format!("{name}={value}")
            })
            .collect();
        let request = Request::post(path)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(fields.join("&")))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let to = response.headers().get("location");
        let to = to.map_or(String::new(), |to| to.to_str().unwrap().to_owned());
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, to, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn sign_in(&self, name: &str, password: &str, shop: &str, back: &str) -> (u16, String) {
        let (status, to, _) = self
            .form(
                "/authorize",
                &[
                    ("response_type", "code"),
                    ("client_id", APP),
                    ("redirect_uri", back),
                    ("code_challenge", CHALLENGE),
                    ("code_challenge_method", "S256"),
                    ("state", "a&b"),
                    ("resource", "https://shop.example.com/mcp"),
                    ("username", name),
                    ("password", password),
                    ("shop", shop),
                ],
            )
            .await;
        (status, to)
    }

    async fn code(&self, name: &str) -> String {
        let (status, to) = self.sign_in(name, "long-password", "", BACK).await;
        assert_eq!(status, 303, "{to}");
        assert!(to.starts_with(BACK) && to.contains("&state=%61%26%62&iss="));
        let code = to.split("code=").nth(1).unwrap().split('&').next().unwrap();
        code.to_owned()
    }

    async fn exchange(&self, code: &str, verifier: &str, client: &str) -> (u16, Value) {
        let fields = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", verifier),
            ("client_id", client),
            ("redirect_uri", BACK),
        ];
        let (status, _, text) = self.form("/token", &fields).await;
        (status, serde_json::from_str(&text).unwrap())
    }

    async fn refresh(&self, token: &Value) -> (u16, Value) {
        let token = token["refresh_token"].as_str().unwrap();
        let fields = [
            ("grant_type", "refresh_token"),
            ("refresh_token", token),
            ("client_id", APP),
        ];
        let (status, _, text) = self.form("/token", &fields).await;
        (status, serde_json::from_str(&text).unwrap())
    }

    async fn opens(&self, token: &Value) -> bool {
        let token = token["access_token"].as_str().unwrap();
        self.mcp(token, "tools/list", json!({})).await.0 == 200
    }

    /// The owner lets the clerk have an assistant, with every switch on.
    async fn allow_clerk(&self) -> i64 {
        let user: i64 = self
            .world
            .db
            .query("SELECT id FROM users WHERE username = 'clerk'", |row| {
                row.get(0)
            })[0];
        let body = json!({ "name": "Clerk's phone", "user_id": user, "sees_vouchers": true,
                           "sees_money": true, "prepares": true });
        let (status, body) = self.app(0, "POST", "/agents", body).await;
        assert_eq!((status, &body["token"]), (200, &Value::Null));
        body["id"].as_i64().unwrap()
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
    let token = trial.connect(true, Some(2), [true; 3]).await;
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
    let token = trial.connect(true, Some(2), [false; 3]).await;
    let mut refused = 0;
    for _ in 0..62 {
        let (worked, text) = trial.call(&token, "shops", json!({})).await;
        refused += i32::from(!worked && text.contains("too_many_calls"));
    }
    assert_eq!(refused, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_whom_the_owner_allows_can_sign_in() {
    let trial = Trial::open().await;
    assert_eq!(
        trial.sign_in("clerk", "long-password", "", BACK).await.0,
        403
    );
    trial.allow_clerk().await;
    assert_eq!(
        trial.sign_in("clerk", "wrong-password", "", BACK).await.0,
        401
    );
    assert_eq!(
        trial.sign_in("owner", "long-password", "", BACK).await.0,
        403
    );
    // A shop they do not work in.
    assert_eq!(
        trial.sign_in("clerk", "long-password", "A", BACK).await.0,
        403
    );
    for elsewhere in ["https://example.com/x", "http://localhost:1/callback"] {
        let (status, to) = trial.sign_in("clerk", "long-password", "", elsewhere).await;
        assert_eq!((status, to.as_str()), (400, ""), "{elsewhere}");
    }

    let token = trial
        .exchange(&trial.code("clerk").await, VERIFIER, APP)
        .await;
    assert_eq!(token.0, 200);
    let token = token.1;
    let key = token["access_token"].as_str().unwrap();
    let (_, shops) = trial.call(key, "shops", json!({})).await;
    assert!(shops.contains("\"asks_for\":\"clerk\"") && shops.contains("\"usual_shop_id\":2"));
    // The clerk has no right to see profit, whatever the switch says.
    let (worked, _) = trial.call(key, "report", json!({ "kind": "profit" })).await;
    assert!(!worked);
    // A colleague's sale is not the clerk's, neither in the list nor by its number.
    let sale = trial.world.ids.credit_sale;
    let asked = json!({ "kind": "sales", "id": sale });
    let (worked, text) = trial.call(key, "show_voucher", asked).await;
    let (status, _) = trial
        .app(CLERK, "GET", &format!("/sales/{sale}"), Value::Null)
        .await;
    assert_eq!(worked, status == 200, "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stolen_code_or_token_is_worth_little() {
    let trial = Trial::open().await;
    trial.allow_clerk().await;
    // Without what only the app knows, the code is used up.
    let code = trial.code("clerk").await;
    assert_eq!(trial.exchange(&code, &"x".repeat(43), APP).await.0, 400);
    assert_eq!(trial.exchange(&code, VERIFIER, APP).await.0, 400);
    let code = trial.code("clerk").await;
    let other = "https://claude.ai/oauth/other";
    assert_eq!(trial.exchange(&code, VERIFIER, other).await.0, 400);
    let code = trial.code("clerk").await;
    trial.world.db.run("UPDATE agent_codes SET expires_at = 1");
    assert_eq!(trial.exchange(&code, VERIFIER, APP).await.0, 400);

    // A code that comes twice ends what came from it.
    let code = trial.code("clerk").await;
    let (_, token) = trial.exchange(&code, VERIFIER, APP).await;
    assert!(trial.opens(&token).await);
    assert_eq!(trial.exchange(&code, VERIFIER, APP).await.0, 400);
    assert!(!trial.opens(&token).await);

    // An answer that got lost can be asked for again. Later that ends the sign-in.
    let (_, token) = trial
        .exchange(&trial.code("clerk").await, VERIFIER, APP)
        .await;
    let (_, second) = trial.refresh(&token).await;
    let (status, third) = trial.refresh(&token).await;
    assert_eq!(status, 200);
    assert!(trial.opens(&second).await && trial.opens(&third).await);
    trial
        .world
        .db
        .run("UPDATE agent_tokens SET refreshed_at = refreshed_at - 100");
    assert_eq!(trial.refresh(&token).await.0, 400);
    assert!(!trial.opens(&second).await && !trial.opens(&third).await);
    assert_eq!(trial.refresh(&third).await.0, 400);
    // The refresh token itself opens nothing.
    let (_, token) = trial
        .exchange(&trial.code("clerk").await, VERIFIER, APP)
        .await;
    let wrong = json!({ "access_token": token["refresh_token"] });
    assert!(!trial.opens(&wrong).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_ends_at_once_with_the_permission() {
    let trial = Trial::open().await;
    let ends: [(&str, &str); 4] = [
        ("the owner ends it", ""),
        (
            "switched off",
            "UPDATE users SET active = false WHERE username = 'clerk'",
        ),
        (
            "no longer in this shop",
            "UPDATE user_shops SET shop_id = 1",
        ),
        ("ninety days", "UPDATE agents SET expires_at = 1"),
    ];
    for (why, sql) in ends {
        trial
            .world
            .db
            .run("UPDATE users SET active = true; UPDATE user_shops SET shop_id = 2");
        let id = trial.allow_clerk().await;
        let (_, token) = trial
            .exchange(&trial.code("clerk").await, VERIFIER, APP)
            .await;
        assert!(trial.opens(&token).await);
        match sql {
            "" => {
                let path = format!("/agents/{id}/end");
                assert_eq!(trial.app(0, "POST", &path, Value::Null).await.0, 204);
            }
            sql => trial.world.db.run(sql),
        }
        assert!(!trial.opens(&token).await, "{why}");
        assert_eq!(trial.refresh(&token).await.0, 400, "{why}");
    }
    // So does a new password, for the assistant that signed in with the old one.
    trial
        .world
        .db
        .run("UPDATE users SET active = true; UPDATE user_shops SET shop_id = 2");
    trial.allow_clerk().await;
    let (_, token) = trial
        .exchange(&trial.code("clerk").await, VERIFIER, APP)
        .await;
    let change = json!({ "current_password": "long-password", "password": "another-password" });
    let (status, _) = trial.app(CLERK, "PUT", "/password", change).await;
    assert!(status < 300);
    assert!(!trial.opens(&token).await);
    assert_eq!(trial.refresh(&token).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_page_repeats_nothing_as_code() {
    let trial = Trial::open().await;
    let page = async |state: &str| {
        let path = format!(
            "/authorize?response_type=code&client_id={APP}&redirect_uri={BACK}\
             &code_challenge={CHALLENGE}&code_challenge_method=S256&state={state}"
        );
        let request = Request::get(path).body(Body::empty()).unwrap();
        let response = trial.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    };
    assert!(page("plain").await.contains("value=\"plain\""));
    let bad = page("%22%3E%3Cscript%3E").await;
    assert!(!bad.contains("<script") && bad.contains("&#34;&#62;&#60;script&#62;"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_password_also_ends_a_token_given_out_at_that_moment() {
    let trial = Trial::open().await;
    let agent = trial.allow_clerk().await;
    let (_, token) = trial
        .exchange(&trial.code("clerk").await, VERIFIER, APP)
        .await;
    // Holds up the refresh in the middle.
    let address = trial.world.db.address.clone();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let (ready, is_ready) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let mut client = postgres::Client::connect(&address, postgres::NoTls).unwrap();
        let mut held = client.transaction().unwrap();
        let sql = "SELECT 1 FROM agents WHERE id = $1 FOR UPDATE";
        held.execute(sql, &[&agent]).unwrap();
        ready.send(()).unwrap();
        wait.recv().unwrap();
        held.commit().unwrap();
    });
    is_ready.recv().unwrap();
    let change = json!({ "current_password": "long-password", "password": "another-password" });
    let pause = |ms| tokio::time::sleep(std::time::Duration::from_millis(ms));
    let (new, changed, ()) = tokio::join!(
        trial.refresh(&token),
        async {
            pause(500).await;
            trial.app(CLERK, "PUT", "/password", change).await
        },
        async {
            pause(1500).await;
            go.send(()).unwrap();
        }
    );
    holder.join().unwrap();
    assert!(changed.0 < 300);
    assert!(new.0 == 400 || !trial.opens(&new.1).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_the_app_has_left_behind_ends_the_sign_in() {
    let trial = Trial::open().await;
    trial.allow_clerk().await;
    let (_, first) = trial
        .exchange(&trial.code("clerk").await, VERIFIER, APP)
        .await;
    let (_, second) = trial.refresh(&first).await;
    let (_, third) = trial.refresh(&second).await;
    assert!(trial.opens(&third).await);
    assert_eq!(trial.refresh(&first).await.0, 400);
    assert!(!trial.opens(&third).await);
    assert_eq!(trial.refresh(&third).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_is_too_long_says_so() {
    let trial = Trial::open().await;
    let token = trial.connect(true, Some(2), [true; 3]).await;
    let sale = trial.world.ids.credit_sale;
    let day = "(SELECT MAX(business_date) FROM sales)";
    let remark = "မနက်ဖြန် လာယူမည် ".repeat(20);
    trial.world.db.run(&format!(
        "UPDATE sales SET remark = '{remark}', business_date = {day}"
    ));
    let columns: Vec<String> = trial.world.db.query(
        "SELECT column_name::TEXT FROM information_schema.columns
         WHERE table_name = 'sales' AND is_generated = 'NEVER'
           AND column_name NOT IN ('id', 'number')",
        |row| row.get(0),
    );
    let columns = columns.join(", ");
    trial.world.db.run(&format!(
        "INSERT INTO sales (number, {columns})
         SELECT 'LONG-' || n, {columns} FROM sales, generate_series(1, 60) n WHERE id = {sale}"
    ));
    let (shop, date): (i64, String) = trial.world.db.query(
        &format!("SELECT shop_id, business_date::TEXT FROM sales WHERE id = {sale}"),
        |row| (row.get(0), row.get(1)),
    )[0]
    .clone();
    let asked = json!({ "kind": "sales", "shop_id": shop, "from": date, "to": date });
    let (worked, text) = trial.call(&token, "list_vouchers", asked).await;
    assert!(worked, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert!(text.len() <= 40_000 && answer["left_out"].as_i64().unwrap() > 0);
    let last = answer["rows"].as_array().unwrap().last().unwrap()["id"].clone();
    let next = json!({ "kind": "sales", "shop_id": shop, "from": date, "to": date,
                       "before_id": last });
    assert!(trial.call(&token, "list_vouchers", next).await.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_leaves_the_person_room_and_tells_no_address() {
    let trial = Trial::open().await;
    trial.world.db.run(
        "UPDATE users SET can_sell = true;
         UPDATE customers SET address = 'Secret Street';
         UPDATE orders SET customer_id = (SELECT MIN(id) FROM customers), destination = NULL",
    );
    let token = trial.connect(false, Some(2), [false, false, true]).await;
    let draft = |n: usize| {
        json!({ "kind": "sale", "why": "x", "ref": format!("r{n}"),
                "lines": [{ "product_id": PEN, "qty": 1 }] })
    };
    for n in 0..20 {
        assert!(trial.call(&token, "prepare_voucher", draft(n)).await.0);
    }
    let (worked, text) = trial.call(&token, "prepare_voucher", draft(20)).await;
    assert!(!worked && text.contains("too_many_parked"));
    let mine = json!({ "kind": "sale", "body": { "mine": 1 } });
    for _ in 0..90 {
        assert_eq!(
            trial.app(CLERK, "POST", "/parked", mine.clone()).await.0,
            200
        );
    }

    let owner = trial.connect(true, Some(2), [true, false, false]).await;
    let (_, text) = trial.call(&owner, "needs_attention", json!({})).await;
    assert!(text.contains("open_orders") && !text.contains("Secret Street"));
    let long = json!({ "junk": "x".repeat(50_000) });
    trial.call(&owner, "shops", long).await;
    let longest: i32 = trial
        .world
        .db
        .query("SELECT MAX(LENGTH(arguments)) FROM agent_calls", |row| {
            row.get(0)
        })[0];
    assert_eq!(longest, 2000);
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_is_read_after_the_question_has_arrived() {
    let trial = Trial::open().await;
    let id = trial.allow_clerk().await;
    let (_, token) = trial
        .exchange(&trial.code("clerk").await, VERIFIER, APP)
        .await;
    let token = token["access_token"].as_str().unwrap();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string();
    let (send, receive) = tokio::sync::oneshot::channel::<()>();
    let late = futures_util::stream::once(async move {
        receive.await.unwrap();
        Ok::<_, std::io::Error>(body)
    });
    let request = Request::post("/mcp")
        .header("authorization", format!("Bearer {token}"))
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from_stream(late))
        .unwrap();
    let (response, ()) = tokio::join!(trial.app.clone().oneshot(request), async {
        // Long enough to be let in, if that came first.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let path = format!("/agents/{id}/end");
        assert_eq!(trial.app(0, "POST", &path, Value::Null).await.0, 204);
        send.send(()).unwrap();
    });
    assert_eq!(response.unwrap().status(), 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_chooses_a_shop_unless_it_only_looks() {
    let trial = Trial::open().await;
    let owner: i64 = trial
        .world
        .db
        .query("SELECT id FROM users WHERE role = 'owner'", |row| {
            row.get(0)
        })[0];
    for (may, status) in [
        ([true, true, false], 303),
        ([true, true, true], 403),
        ([true, false, false], 403),
    ] {
        let body = json!({ "name": "Mine", "user_id": owner, "sees_vouchers": may[0],
                           "sees_money": may[1], "prepares": may[2] });
        assert_eq!(trial.app(0, "POST", "/agents", body).await.0, 200);
        let found = trial.sign_in("owner", "long-password", "", BACK).await;
        assert_eq!(found.0, status, "{may:?}");
        let found = trial.sign_in("owner", "long-password", "A", BACK).await;
        assert_eq!(found.0, 303, "{may:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_who_is_allowed_twice_at_once_has_one_permission() {
    let trial = Trial::open().await;
    let user: i64 = trial
        .world
        .db
        .query("SELECT id FROM users WHERE username = 'clerk'", |row| {
            row.get(0)
        })[0];
    let body = json!({ "name": "Phone", "user_id": user, "sees_vouchers": true });
    let allow = || trial.app(0, "POST", "/agents", body.clone());
    let all = tokio::join!(allow(), allow(), allow(), allow(), allow(), allow());
    for (status, body) in [all.0, all.1, all.2, all.3, all.4, all.5] {
        assert_eq!(status, 200, "{body}");
    }
    let open: i64 = trial.world.db.query(
        "SELECT COUNT(*) FROM agents WHERE ended_at IS NULL",
        |row| row.get(0),
    )[0];
    assert_eq!(open, 1);
}
