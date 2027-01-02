//! What an AI assistant may see and do.

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use common::Database;
use common::lab::{Ask, CLERK, OWNER_IN, PEN, World, send};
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

    fn clerk(&self) -> i64 {
        let sql = "SELECT id FROM users WHERE username = 'clerk'";
        self.world.db.query(sql, |row| row.get(0))[0]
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

    async fn owner_signs_in(&self) -> String {
        let body = json!({ "name": "Helper", "user_id": 1, "sees_vouchers": true,
                           "sees_money": true, "prepares": true });
        assert_eq!(self.app(0, "POST", "/agents", body).await.0, 200);
        let (status, to) = self.sign_in("owner", "long-password", "B", BACK).await;
        assert_eq!(status, 303);
        let code = to.split("code=").nth(1).unwrap().split('&').next().unwrap();
        let (_, token) = self.exchange(code, VERIFIER, APP).await;
        token["access_token"].as_str().unwrap().to_owned()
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
    // Signed in, not with a key, so it may look at every shop as the owner does.
    let token = trial.owner_signs_in().await;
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
    assert_eq!(changed, ["activity", "agent_calls", "parked", "requests"]);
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
        ("POST", "/together"),
    ] {
        let body = match path {
            "/together" => json!({ "paths": ["/me", "/reports/today"] }),
            _ => json!({}),
        };
        let (status, _) = trial.app(place, method, path, body).await;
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
    let change = json!({ "user_id": trial.clerk(), "password": "another-password" });
    let (status, _) = trial.app(OWNER_IN[0], "PUT", "/password", change).await;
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
    trial.allow_clerk().await;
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
        // The new token refers to the shop, so it waits here, just before it is saved.
        held.execute("SELECT 1 FROM shops FOR UPDATE", &[]).unwrap();
        ready.send(()).unwrap();
        wait.recv().unwrap();
        held.commit().unwrap();
    });
    is_ready.recv().unwrap();
    let change = json!({ "user_id": trial.clerk(), "password": "another-password" });
    let pause = |ms| tokio::time::sleep(std::time::Duration::from_millis(ms));
    let (new, changed, ()) = tokio::join!(
        trial.refresh(&token),
        async {
            pause(500).await;
            trial.app(OWNER_IN[0], "PUT", "/password", change).await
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

/// A body that notices when somebody begins to read it.
fn watched(size: usize) -> (Body, std::sync::Arc<AtomicU64>) {
    let read = std::sync::Arc::new(AtomicU64::new(0));
    let seen = read.clone();
    let body = futures_util::stream::once(async move {
        seen.fetch_add(1, Ordering::Relaxed);
        Ok::<_, std::io::Error>("x".repeat(size))
    });
    (Body::from_stream(body), read)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_cannot_make_it_read_much() {
    let trial = Trial::open().await;
    let without_address = router(App::open(&trial.world.db.address).unwrap());
    for (app, path, size, status, reads) in [
        (&trial.app, "/mcp", 10, 401, 0),
        (&without_address, "/mcp", 10, 401, 0),
        (&without_address, "/authorize", 10, 404, 0),
        (&without_address, "/token", 10, 404, 0),
        (&trial.app, "/authorize", 9000, 413, 1),
        (&trial.app, "/token", 9000, 413, 1),
    ] {
        let (body, read) = watched(size);
        let request = Request::post(path)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("authorization", "Bearer wrong")
            .body(body)
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(read.load(Ordering::Relaxed), reads, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn assistants_leave_the_tills_their_connections() {
    let trial = Trial::open().await;
    let token = trial.connect(true, Some(2), [true; 3]).await;
    // Every question about sales waits, as if each took very long.
    let address = trial.world.db.address.clone();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let (ready, is_ready) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let mut client = postgres::Client::connect(&address, postgres::NoTls).unwrap();
        let mut held = client.transaction().unwrap();
        held.batch_execute("LOCK TABLE sales IN ACCESS EXCLUSIVE MODE")
            .unwrap();
        ready.send(()).unwrap();
        wait.recv().unwrap();
        held.commit().unwrap();
    });
    is_ready.recv().unwrap();
    let ask = || trial.call(&token, "list_vouchers", json!({ "kind": "sales" }));
    let ((), ..) = tokio::join!(
        async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let till = trial.app(CLERK, "GET", "/parked?kind=sale", Value::Null);
            let answer = tokio::time::timeout(std::time::Duration::from_secs(2), till).await;
            go.send(()).unwrap();
            assert_eq!(answer.expect("the till had to wait").0, 200);
        },
        ask(),
        ask(),
        ask(),
        ask(),
        ask(),
        ask()
    );
    holder.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_for_one_shop_stays_there() {
    let trial = Trial::open().await;
    let token = trial.connect(true, Some(2), [true; 3]).await;
    let shops_with_stock = async |token: &str| {
        let (_, text) = trial
            .call(token, "find_goods", json!({ "search": "Pen" }))
            .await;
        let goods: Value = serde_json::from_str(&text).unwrap();
        let stock = goods[0]["stock"].as_array().unwrap();
        stock
            .iter()
            .map(|row| row["shop_id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(shops_with_stock(&token).await, [2]);
    // Whoever signs in sees what they see in the shop app.
    let signed_in = trial.owner_signs_in().await;
    assert_eq!(shops_with_stock(&signed_in).await.len(), 3);
    let there = json!({ "kind": "sales", "shop_id": 2 });
    assert!(trial.call(&token, "list_vouchers", there).await.0);
    for (tool, asked) in [
        ("list_vouchers", json!({ "kind": "sales", "shop_id": 1 })),
        (
            "list_vouchers",
            json!({ "kind": "purchases", "shop_id": 1 }),
        ),
        ("report", json!({ "kind": "today", "shop_id": 1 })),
        ("report", json!({ "kind": "profit", "shop_id": 1 })),
    ] {
        let (worked, text) = trial.call(&token, tool, asked.clone()).await;
        assert!(!worked, "{tool} {asked}: {text}");
    }
    let id: i64 = trial
        .world
        .db
        .query("SELECT id FROM sales ORDER BY id LIMIT 1", |row| row.get(0))[0];
    let show = json!({ "kind": "sales", "id": id });
    for (shop, seen) in [(1, false), (2, true)] {
        trial.world.db.run(&format!(
            "UPDATE sale_returns SET shop_id = {shop}; UPDATE sales SET shop_id = {shop} WHERE id = {id}"
        ));
        let (_, text) = trial.call(&token, "needs_attention", json!({})).await;
        let answer: Value = serde_json::from_str(&text).unwrap();
        let broken = answer["broken_goods"]["how_many"].as_i64().unwrap();
        assert_eq!(broken > 0, seen, "{answer}");
        let (worked, text) = trial.call(&token, "show_voucher", show.clone()).await;
        assert_eq!(worked, seen, "{text}");
        for kind in ["profit", "customer_debts", "supplier_debts"] {
            let (worked, text) = trial.call(&token, "report", json!({ "kind": kind })).await;
            assert!(!worked || !text.contains("\"shop_id\":1"), "{kind} {text}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn somebody_who_was_switched_off_starts_anew() {
    let trial = Trial::open().await;
    trial.allow_clerk().await;
    let (_, token) = trial
        .exchange(&trial.code("clerk").await, VERIFIER, APP)
        .await;
    let key = trial.connect(false, Some(2), [true; 3]).await;
    let code = trial.code("clerk").await;
    for active in [false, true] {
        let (_, staff) = trial.app(0, "GET", "/staff", Value::Null).await;
        let mut clerk = staff[0].clone();
        clerk["user_id"] = clerk["id"].clone();
        clerk["active"] = json!(active);
        for field in ["id", "username"] {
            clerk.as_object_mut().unwrap().remove(field);
        }
        let (status, answer) = trial.app(0, "PUT", "/staff", clerk).await;
        assert_eq!(status, 200, "{answer}");
        assert!(!trial.opens(&token).await && !trial.opens(&json!({ "access_token": key })).await);
    }
    assert_eq!(trial.refresh(&token).await.0, 400);
    assert_eq!(trial.exchange(&code, VERIFIER, APP).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_that_go_on_from_one_token_are_found_out() {
    let trial = Trial::open().await;
    trial.allow_clerk().await;
    let (_, token) = trial
        .exchange(&trial.code("clerk").await, VERIFIER, APP)
        .await;
    let (_, one) = trial.refresh(&token).await;
    let (_, other) = trial.refresh(&token).await;
    let (status, next) = trial.refresh(&one).await;
    assert_eq!(status, 200);
    assert_eq!(trial.refresh(&other).await.0, 400);
    assert!(!trial.opens(&next).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_can_be_asked_for_again_for_half_a_minute() {
    let trial = Trial::open().await;
    for (seconds, status) in [(25, 200), (35, 400)] {
        trial.allow_clerk().await;
        let (_, token) = trial
            .exchange(&trial.code("clerk").await, VERIFIER, APP)
            .await;
        assert_eq!(trial.refresh(&token).await.0, 200);
        trial.world.db.run(&format!(
            "UPDATE agent_tokens SET refreshed_at = refreshed_at - {seconds}"
        ));
        assert_eq!(trial.refresh(&token).await.0, status, "{seconds}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_nobody_needs_is_deleted() {
    let trial = Trial::open().await;
    let count = |table: &str| -> i64 {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        trial.world.db.query(&sql, |row| row.get(0))[0]
    };
    let ended = trial.connect(true, Some(2), [true; 3]).await;
    trial.call(&ended, "shops", json!({})).await;
    trial.app(0, "POST", "/agents/1/end", Value::Null).await;
    let open = trial.connect(true, Some(2), [true; 3]).await;
    trial.call(&open, "shops", json!({})).await;
    let lasts: i64 = trial
        .world
        .db
        .query("SELECT MIN(expires_at - created_at) FROM agents", |row| {
            row.get(0)
        })[0];
    assert_eq!(lasts, 90 * 24 * 60 * 60);

    let login = json!({ "username": "clerk", "password": "long-password" });
    trial
        .world
        .db
        .run("UPDATE agent_calls SET at = at - 89 * 86400");
    assert_eq!(trial.app(0, "POST", "/login", login.clone()).await.0, 200);
    assert_eq!((count("agent_calls"), count("agent_tokens")), (2, 1));
    trial
        .world
        .db
        .run("UPDATE agent_calls SET at = at - 2 * 86400 WHERE agent_id = 1");
    assert_eq!(trial.app(0, "POST", "/login", login).await.0, 200);
    assert_eq!((count("agent_calls"), count("agent_tokens")), (1, 1));
    assert!(trial.opens(&json!({ "access_token": open })).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_has_lines_that_a_person_could_save() {
    let trial = Trial::open().await;
    let token = trial.connect(true, Some(2), [true; 3]).await;
    let line = json!({ "product_id": PEN, "qty": 1 });
    let mut wrong_level = line.clone();
    wrong_level["price_level"] = json!(9);
    let mut level = line.clone();
    level["price_level"] = json!(1);
    for (n, (lines, good)) in [
        (vec![], false),
        (vec![line.clone(); 201], false),
        (vec![wrong_level], false),
        (vec![line; 200], true),
        (vec![level], true),
    ]
    .into_iter()
    .enumerate()
    {
        let draft = json!({ "kind": "sale", "why": "x", "ref": format!("d{n}"), "lines": lines });
        let (worked, text) = trial.call(&token, "prepare_voucher", draft).await;
        assert_eq!(worked, good, "{n} {text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_page_cannot_be_framed_and_leads_back_anywhere_the_app_goes_on_to() {
    let trial = Trial::open().await;
    let path = format!(
        "/authorize?response_type=code&client_id={APP}&redirect_uri={BACK}\
         &code_challenge={CHALLENGE}&code_challenge_method=S256"
    );
    let request = Request::get(path).body(Body::empty()).unwrap();
    let response = trial.app.clone().oneshot(request).await.unwrap();
    let policy = response.headers()["content-security-policy"]
        .to_str()
        .unwrap();
    assert!(policy.contains("default-src 'none'") && policy.contains("frame-ancestors 'none'"));
    // Browsers hold it against every step of the way back.
    assert!(!policy.contains("form-action"));
}

/// Only the profit is for other days. The others must not pass for the day that was asked about.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_of_today_is_not_given_for_another_day() {
    let trial = Trial::open().await;
    let token = trial.connect(true, Some(1), [true; 3]).await;
    for kind in ["today", "profit", "customer_debts", "supplier_debts"] {
        let now = json!({ "kind": kind, "shop_id": 1 });
        assert!(trial.call(&token, "report", now).await.0, "{kind}");
        let asked = json!({ "kind": kind, "shop_id": 1, "from": "2026-01-01", "to": "2026-01-02" });
        let (worked, text) = trial.call(&token, "report", asked).await;
        assert_eq!(worked, kind == "profit", "{kind}: {text}");
    }
}
