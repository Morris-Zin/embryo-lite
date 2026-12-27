//! Reconcile two existing receipts without changing what either shop has sold or collected.
mod common;
use axum::Router;
use common::{
    Database,
    lab::{Answer, Ask, Setup, send},
};
use embryo_lite::{App, admin, ops, router};
use serde_json::{Value, json};

struct Pair {
    db: Database,
    app: Router,
    tokens: [String; 3],
}

fn ask() -> Value {
    json!({"source_receipt_id":1,"source_revision":1,"source_cents":4001,"total_cents":10000,"target_shop_id":2})
}
fn link() -> Value {
    json!({"version":1,"source_revision":1,"decision":"link","target_receipt_id":2,"target_revision":1,"target_cents":5999})
}
fn refuse() -> Value {
    json!({"version":1,"source_revision":1,"decision":"refuse","reason":"not ours"})
}
const GROUP: &str = "/payment-groups/1";
const ANSWER: &str = "/payment-groups/1/answer";

impl Pair {
    async fn new() -> Self {
        let db = Database::new();
        let state = App::open(&db.address).unwrap();
        admin::create_owner(&state, "owner", "long-password")
            .await
            .unwrap();
        let app = router(state);
        let t = Setup::new(&app, &db);
        let owner = t.login("owner", None).await;
        for code in ["A", "B", "C"] {
            t.ok(&owner, "POST", "/shops", json!({"code":code,"name":code}))
                .await;
        }
        t.ok(
            &owner,
            "POST",
            "/products",
            json!({"code":"P","name":"Pencil","sale_unit":"pcs","prices":{"1":3001}}),
        )
        .await;
        t.ok(
            &owner,
            "POST",
            "/parties/suppliers",
            json!({"name":"Supplier","phone":"11111111"}),
        )
        .await;
        t.ok(&owner, "POST", "/payment-methods", json!({"name":"Wallet"}))
            .await;
        t.ok(
            &owner,
            "POST",
            "/bank-accounts",
            json!({"method_id":2,"name":"Account","since":"2020-01-01"}),
        )
        .await;
        let tokens = [
            t.login("owner", Some(1)).await,
            t.login("owner", Some(2)).await,
            t.login("owner", Some(3)).await,
        ];
        for (i, token) in tokens.iter().enumerate() {
            t.ok(token,"POST","/purchases",json!({"supplier_id":1,"paid_cents":0,"lines":[{"product_id":1,"qty":10,"unit_price_cents":500}]})).await;
            if i == 2 {
                continue;
            }
            let customer = i + 1;
            t.ok(
                token,
                "POST",
                "/parties/customers",
                json!({"name":format!("Customer {customer}"),"phone":format!("2222222{customer}")}),
            )
            .await;
            for (qty, price) in if i == 0 {
                vec![(1, 3001), (1, 2499)]
            } else {
                vec![(3, 2333)]
            } {
                t.ok(token,"POST","/sales",json!({"customer_id":customer,"paid_cents":0,"due_cents":qty*price,"lines":[{"product_id":1,"qty":qty,"unit_price_cents":price}]})).await;
            }
            t.ok(
                token,
                "POST",
                &format!("/customers/{customer}/receipts"),
                json!({"method_id":2,"amount_cents":if i==0{4001}else{5999}}),
            )
            .await;
            t.ok(token, "POST", "/cash-counts", json!({"counted_cents":0}))
                .await;
        }
        let pair = Self { db, app, tokens };
        pair.books();
        pair
    }
    fn books(&self) {
        assert_eq!(
            self.db
                .query("SELECT qty,value_cents FROM stock ORDER BY shop_id", |r| (
                    r.get::<_, i64>(0),
                    r.get::<_, i64>(1)
                )),
            [(8, 4000), (7, 3500), (10, 5000)]
        );
        assert_eq!(
            self.db.query(
                "SELECT total_cents-paid_cents FROM sales ORDER BY id",
                |r| r.get::<_, i64>(0)
            ),
            [0, 1499, 1000]
        );
        assert_eq!(
            self.db.query(
                "SELECT amount_cents FROM receipts WHERE NOT voided ORDER BY id",
                |r| r.get::<_, i64>(0)
            ),
            [4001, 5999]
        );
        assert_eq!(
            self.db.query(
                "SELECT amount_cents FROM receipt_parts ORDER BY sale_id",
                |r| r.get::<_, i64>(0)
            ),
            [3001, 1000, 5999]
        );
        self.check();
    }
    fn check(&self) {
        assert_eq!(ops::check(&self.db.address).unwrap(), Vec::<String>::new());
    }
    async fn run(&self, who: usize, path: &str, key: &str, body: Value) -> Answer {
        send(
            &self.app,
            &self.tokens[who],
            key,
            &Ask {
                name: "group",
                who,
                method: if body.is_null() { "GET" } else { "POST" },
                path: path.into(),
                body,
            },
        )
        .await
    }
    async fn ok(&self, who: usize, path: &str, key: &str, body: Value) -> Value {
        let out = self.run(who, path, key, body).await;
        assert!(out.worked(), "{path} {out:?}");
        out.body
    }
    async fn get(&self, path: &str) -> Value {
        self.ok(0, path, "read", Value::Null).await
    }
    async fn start(&self) {
        let out = self.ok(0, "/payment-groups", "ask", ask()).await;
        assert_eq!(out, json!({"id":1,"version":1,"state":"asked"}));
    }
    async fn bank(&self, amounts: &[i64]) -> Value {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let lines = amounts
            .iter()
            .map(|a| json!({"at":at,"amount_cents":a,"sender":"S"}))
            .collect::<Vec<_>>();
        self.ok(
            0,
            "/bank-statements",
            "bank",
            json!({"account_id":1,"from_at":at-1,"to_at":at,"lines":lines}),
        )
        .await
    }
}

#[tokio::test]
async fn one_line_and_two_receipts() {
    let t = Pair::new().await;
    t.start().await;
    let linked = t.ok(1, ANSWER, "link", link()).await;
    assert_eq!(linked["state"], "linked");
    assert_eq!(t.bank(&[4001, 5999, 9999, 10000]).await["found"], 1);
    assert_eq!(linked, t.ok(1, ANSWER, "link", link()).await);
    assert_eq!(t.get(GROUP).await["version"], 3);
    let days = t.get("/bank-days?method_id=2").await;
    assert_eq!(days[0]["found"], 1);
    assert_eq!(days[0]["found_cents"], 10000);
    assert_eq!(days[0]["only_in_bank"], 3);
    assert_eq!(t.get("/bank-matches").await[0]["group_id"], 1);
    assert_eq!(t.get("/receipts/1/likely-lines").await, json!([]));
    t.books();
    t.ok(
        1,
        "/receipts/2/void",
        "void",
        json!({"reason":"wrong method"}),
    )
    .await;
    let group = t.get(GROUP).await;
    assert_eq!(group["state"], "broken");
    assert_eq!(group["events"][2]["match_id"], 1);
    assert_eq!(group["events"][2]["snapshot"]["state"], "linked");
    assert_eq!(group["events"][3]["snapshot"]["changed_receipt_id"], 2);
    assert_eq!(group["events"][3]["snapshot"]["changed_revision"], 2);
    assert_eq!(group["events"][3]["snapshot"]["reason"], "wrong method");
    assert_eq!(t.get("/bank-days?method_id=2").await[0]["only_in_bank"], 4);
    t.check();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_decision_wins() {
    let t = Pair::new().await;
    t.start().await;
    let (a, b, c) = tokio::join!(
        t.run(1, ANSWER, "link", link()),
        t.run(1, ANSWER, "refuse", refuse()),
        t.run(
            0,
            "/payment-groups/1/withdraw",
            "withdraw",
            json!({"version":1,"source_revision":1})
        )
    );
    let mut outcomes = [a.status, b.status, c.status];
    outcomes.sort();
    assert_eq!(outcomes, [200, 409, 409], "{a:?} {b:?} {c:?}");
    assert_eq!(t.get(GROUP).await["events"].as_array().unwrap().len(), 2);
    t.books();
}

#[tokio::test]
async fn refusal_holds_the_source_until_a_deliberate_resolution() {
    let t = Pair::new().await;
    t.start().await;
    assert_eq!(t.bank(&[4001, 10000, 9999]).await["found"], 0);
    let shown = t.get("/receipts/1/likely-lines").await;
    assert_eq!(shown.as_array().unwrap().len(), 1);
    assert_eq!(shown[0]["amount_cents"], 10000);
    let mut bad = refuse();
    bad["reason"] = json!(" ");
    assert_eq!(t.run(1, ANSWER, "no", bad).await.status, 422);
    assert_eq!(t.run(2, ANSWER, "outsider", refuse()).await.status, 409);
    let no = t.ok(1, ANSWER, "no", refuse()).await;
    assert_eq!(no["state"], "refused");
    let generic = json!({"receipt_ids":[1],"line_ids":[1],"reason":"partial"});
    assert_eq!(
        t.run(0, "/bank-matches", "generic", generic).await.status,
        409
    );
    let path = "/payment-groups/1/match";
    let mut explain = json!({"version":2,"source_revision":1,"line_id":1,"total_cents":10000,"reason":"open remainder"});
    assert_eq!(t.run(0, path, "explain", explain.clone()).await.status, 409);
    explain["line_id"] = shown[0]["id"].clone();
    t.ok(0, path, "explain", explain).await;
    let day = t.get("/bank-days?method_id=2").await;
    assert_eq!(day[0]["explained_cents"], 4001);
    let matched = t.get("/bank-matches").await;
    assert_eq!(matched[0]["paid_cents"], 4001);
    assert_eq!(matched[0]["came_cents"], 10000);
    assert_eq!(t.get(GROUP).await["state"], "explained");
    t.books();
    t.ok(
        0,
        "/bank-matches/1/undo",
        "undo",
        json!({"reason":"review"}),
    )
    .await;
    assert_eq!(t.get(GROUP).await["state"], "refused");
    t.ok(
        0,
        "/payment-groups/1/withdraw",
        "withdraw",
        json!({"version":4,"source_revision":1}),
    )
    .await;
    t.ok(0, "/bank-matches/find", "find", json!({})).await;
    assert_eq!(
        t.get("/bank-days?method_id=2").await[0]["found_cents"],
        4001
    );
    t.books();
}

#[tokio::test]
async fn pending_edit_rejects_stale_answers_and_void_hides_both_cards() {
    let t = Pair::new().await;
    t.start().await;
    let new = t
        .ok(0, "/payment-methods", "method", json!({"name":"Other"}))
        .await;
    // Simulate a neighboring correction. No route in this head changes a receipt method.
    t.db.run(&format!(
        "UPDATE receipts SET method_id={} WHERE id=1; UPDATE receipts SET method_id=2 WHERE id=1",
        new["id"]
    ));
    assert_eq!(t.run(1, ANSWER, "old", link()).await.status, 409);
    assert_eq!(t.get("/payment-groups").await[0]["needs_refresh"], true);
    let mut refresh = ask();
    refresh["version"] = json!(3);
    refresh["source_revision"] = json!(3);
    t.ok(0, "/payment-groups/1/ask", "refresh", refresh).await;
    t.ok(0, "/receipts/1/void", "void", json!({"reason":"incorrect"}))
        .await;
    assert_eq!(t.get("/payment-groups").await, json!([]));
    assert_eq!(t.get(GROUP).await["state"], "canceled");
    assert_eq!(t.get(GROUP).await["events"].as_array().unwrap().len(), 5);
    assert_eq!(t.get("/cash-day?shop_id=1").await["status"], "closed");
    t.check();
}

#[tokio::test]
async fn corrections_release_whole_line_then_require_manual_review() {
    let t = Pair::new().await;
    t.start().await;
    t.ok(1, ANSWER, "link", link()).await;
    t.bank(&[10000]).await;
    let new = t
        .ok(0, "/payment-methods", "method", json!({"name":"Other"}))
        .await;
    t.db.run(&format!(
        "UPDATE receipts SET method_id={} WHERE id=2; UPDATE receipts SET method_id=2 WHERE id=2",
        new["id"]
    ));
    assert_eq!(t.get(GROUP).await["state"], "broken");
    assert_eq!(t.get("/bank-days?method_id=2").await[0]["only_in_bank"], 1);
    assert_eq!(t.run(0, "/payment-groups", "new", ask()).await.status, 409);
    let release = "/payment-groups/1/release";
    let mut seen = json!({"version":5,"source_revision":1,"target_revision":2,"reason":"checked"});
    assert_eq!(t.run(0, release, "release", seen.clone()).await.status, 409);
    seen["target_revision"] = json!(3);
    t.ok(0, release, "release", seen).await;
    let next = t.ok(0, "/payment-groups", "new", ask()).await;
    let mut yes = link();
    yes["target_revision"] = json!(3);
    t.ok(
        1,
        &format!("/payment-groups/{}/answer", next["id"]),
        "relink",
        yes,
    )
    .await;
    t.ok(1, "/bank-matches/find", "refind", json!({})).await;
    assert_eq!(t.get(GROUP).await["state"], "released");
    assert_eq!(
        t.get("/bank-days?method_id=2").await[0]["found_cents"],
        10000
    );
    t.books();
    t.db.run("UPDATE bank_match_items SET active=false WHERE active AND receipt_id=2");
    assert!(
        ops::check(&t.db.address)
            .unwrap()
            .iter()
            .any(|x| x.contains("payment group"))
    );
}

#[tokio::test]
async fn two_identical_answers_and_a_rollback() {
    let t = Pair::new().await;
    t.start().await;
    // Inject a failed insert after UPDATE and after its audit event, before commit.
    t.db.run("ALTER TABLE payment_group_holds ADD CONSTRAINT test_cut CHECK(receipt_id<>2)");
    assert!(!t.run(1, ANSWER, "same", link()).await.worked());
    assert_eq!(t.get(GROUP).await["version"], 1);
    t.books();
    t.db.run("ALTER TABLE payment_group_holds DROP CONSTRAINT test_cut");
    let (one, two) = tokio::join!(
        t.run(1, ANSWER, "same", link()),
        t.run(1, ANSWER, "same", link())
    );
    assert!(one.worked());
    assert_eq!(one, two);
    assert_eq!(
        t.run(1, ANSWER, "same", refuse()).await.body["error"],
        "idempotency_key_reused"
    );
    assert_eq!(t.get(GROUP).await["events"].as_array().unwrap().len(), 2);
    t.books();
}

#[tokio::test]
async fn current_shop_and_permission_on_replay() {
    let mut t = Pair::new().await;
    t.start().await;
    let setup = Setup::new(&t.app, &t.db);
    // A separate key prefix for these staff setup actions.
    for (i, shop) in [2, 3].iter().enumerate() {
        let name = format!("collector-{shop}");
        t.ok(
            0,
            "/staff",
            &name,
            json!({"username":name,"shop_ids":[shop],"password":"long-password",
             "can_collect_debts":true,"can_see_all_vouchers":true}),
        )
        .await;
        t.tokens[i + 1] = setup.login(&name, None).await;
    }
    let card = t.ok(1, GROUP, "read", Value::Null).await;
    assert!(card["source_receipt_id"].is_null() && card["events"].is_null());
    assert_eq!(t.run(2, GROUP, "read", Value::Null).await.status, 404);
    t.ok(1, ANSWER, "same", link()).await;
    t.db.run("UPDATE users SET can_collect_debts=false WHERE username='collector-2'");
    let denied = t.run(1, ANSWER, "same", link()).await;
    assert_eq!(denied.status, 403);
    assert_eq!(denied.body["detail"], json!({"already_saved":true}));
    assert_eq!(t.run(1, GROUP, "read", Value::Null).await.status, 403);
    t.books();
}

#[tokio::test]
async fn independent_target_match_must_be_undone_before_linking() {
    let t = Pair::new().await;
    t.start().await;
    assert_eq!(t.bank(&[4001, 5999, 10000]).await["found"], 1);
    assert_eq!(t.run(1, ANSWER, "link", link()).await.status, 409);
    assert_eq!(t.get("/bank-matches").await[0]["paid_cents"], 5999);
    t.ok(
        0,
        "/bank-matches/1/undo",
        "undo",
        json!({"reason":"wrong line"}),
    )
    .await;
    t.ok(1, ANSWER, "link", link()).await;
    assert_eq!(
        t.ok(0, "/bank-matches/find", "find", json!({})).await["found"],
        1
    );
    t.ok(
        0,
        "/bank-matches/2/undo",
        "undo2",
        json!({"reason":"check again"}),
    )
    .await;
    assert_eq!(
        t.ok(0, "/bank-matches/find", "again", json!({})).await["found"],
        0
    );
    let group = t.get(GROUP).await;
    assert_eq!(group["state"], "linked");
    let whole = t.get("/receipts/2/likely-lines").await;
    assert_eq!(whole[0]["amount_cents"], 10000);
    let manual = json!({"version":group["version"],"source_revision":1,"target_revision":1,
                       "line_id":whole[0]["id"],"total_cents":10000});
    t.ok(0, "/payment-groups/1/match", "manual", manual).await;
    t.ok(
        0,
        "/bank-statements/1/undo",
        "unimport",
        json!({"reason":"wrong account"}),
    )
    .await;
    assert_eq!(t.get(GROUP).await["state"], "linked");
    assert!(t.get(GROUP).await["match_id"].is_null());
    assert_eq!(
        t.get("/bank-days?method_id=2").await[0]["not_in_bank_cents"],
        10000
    );
    t.books();
}

#[tokio::test]
async fn a_reallocation_invalidates_the_group_even_if_the_total_returns() {
    let t = Pair::new().await;
    t.start().await;
    t.ok(1, ANSWER, "link", link()).await;
    t.bank(&[10000]).await;
    // A future reallocation command must take the bank lock first. Simulate only
    // its receipt updates and reverse them within one transaction.
    t.db.run(
        "BEGIN;
        UPDATE receipt_shares SET amount_cents=amount_cents-1 WHERE sale_id=1;
        UPDATE receipt_shares SET amount_cents=amount_cents+1 WHERE sale_id=1;
        COMMIT",
    );
    let g = t.get(GROUP).await;
    assert_eq!(g["state"], "broken");
    assert_eq!(g["source_revision"], 3);
    assert_eq!(g["events"][3]["snapshot"]["changed_receipt_id"], 1);
    assert_eq!(t.get("/bank-matches").await[0]["paid_cents"], 10000);
    assert_eq!(t.get("/bank-days?method_id=2").await[0]["only_in_bank"], 1);
    t.books();
}

#[tokio::test]
async fn same_amounts_are_ambiguous_and_held_parts_are_never_matched() {
    let t = Pair::new().await;
    t.start().await;
    let mut bad = link();
    bad["target_cents"] = json!(5998);
    assert_eq!(t.run(1, ANSWER, "bad", bad).await.status, 409);
    assert_eq!(
        t.run(0, "/payment-groups", "duplicate", ask()).await.status,
        409
    );
    t.ok(1, ANSWER, "link", link()).await;
    assert_eq!(t.bank(&[10000, 10000, 5999, 4001]).await["found"], 0);
    assert_eq!(
        t.get("/receipts/2/likely-lines")
            .await
            .as_array()
            .unwrap()
            .len(),
        2
    );
    t.books();
    for id in [1, 2] {
        t.ok(
            0,
            &format!("/receipts/{id}/void"),
            &format!("void{id}"),
            json!({"reason":"incorrect"}),
        )
        .await;
        assert_eq!(t.get(GROUP).await["state"], "broken");
        t.check();
    }
    assert_eq!(
        t.db.query("SELECT COUNT(*) FROM payment_group_holds", |r| r
            .get::<_, i64>(0)),
        [0]
    );
    assert_eq!(
        t.db.query(
            "SELECT total_cents-paid_cents FROM sales ORDER BY id",
            |r| r.get::<_, i64>(0)
        ),
        [3001, 2499, 6999]
    );
}

impl Pair {
    // The third shop has stock but has not begun selling.
    async fn note(&self, amount: i64) {
        self.db.run(
            "INSERT INTO photos (id,shop_id,user_id,created_at,width,height,bytes,hash)
            VALUES (88,3,1,EXTRACT(EPOCH FROM now())::bigint,1,1,1,'image');
            INSERT INTO photo_files VALUES (88,'x','x')",
        );
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let result = self
            .ok(
                2,
                "/noted-payments",
                "note",
                json!({"method_id":2,"amount_cents":amount,
            "paid_at":at,"reference":"bank-1","photo_id":88,"sender":"Sender"}),
            )
            .await;
        assert_eq!(result["id"], 1);
        self.books();
    }
    async fn find(&self, key: &str) -> Value {
        self.ok(0, "/bank-matches/find", key, json!({})).await["found"].clone()
    }
    async fn void_note(&self) {
        self.ok(
            2,
            "/noted-payments/1/void",
            "void-note",
            json!({"version":1,"reason":"entered twice"}),
        )
        .await;
        self.books();
    }
}

#[tokio::test]
async fn note_and_group_compete_for_one_line() {
    let t = Pair::new().await;
    t.start().await;
    t.ok(1, ANSWER, "link", link()).await;
    t.note(10000).await;
    assert_eq!(t.bank(&[10000, 9999]).await["found"], 0);
    let day = t.get("/bank-days?method_id=2").await;
    assert_eq!(day[0]["not_in_bank"], 2);
    assert_eq!(day[0]["not_in_bank_cents"], 20000);
    let note = t.get("/bank-day?method_id=2&shop_id=3").await;
    assert_eq!(note["noted_payments"][0]["noted_payment_id"], 1);
    assert_eq!(note["payments"], json!([]));
    let path = "/bank-matches";
    let wrong = json!({"noted_payment_id":1,"line_id":2});
    assert_eq!(t.run(0, path, "manual", wrong).await.status, 422);
    let body = json!({"noted_payment_id":1,"line_id":1});
    let mixed = json!({"noted_payment_id":1,"line_id":1,"receipt_ids":[1]});
    assert_eq!(t.run(0, path, "mixed", mixed).await.status, 422);
    let result = t.ok(0, path, "manual", body.clone()).await;
    assert_eq!(result, t.ok(0, path, "manual", body.clone()).await);
    assert_eq!(t.run(0, path, "more", body).await.status, 409);
    assert_eq!(t.find("while-taken").await, 0);
    let history = t.get("/bank-matches").await;
    assert_eq!(history[0]["noted_payment_id"], 1);
    assert_eq!(history[0]["paid_cents"], 10000);
    assert!(history[0]["group_id"].is_null());
    assert_eq!(t.get(GROUP).await["match_id"], Value::Null);
    t.books();
    t.void_note().await;
    assert_eq!(
        t.get("/bank-matches").await[0]["undone_reason"],
        "entered twice"
    );
    assert_eq!(t.find("now-free").await, 1);
    let history = t.get("/bank-matches").await;
    assert_eq!(history[0]["group_id"], 1);
    assert_eq!(history[1]["noted_payment_id"], 1);
    t.books();
}

#[tokio::test]
async fn note_can_be_found_then_undone_without_moving_money() {
    let t = Pair::new().await;
    t.note(1500).await;
    assert_eq!(t.bank(&[1500]).await["found"], 1);
    assert_eq!(t.find("again").await, 0);
    let row = t.get("/bank-day?method_id=2").await;
    assert_eq!(row["noted_payments"][0]["match"], "exact");
    assert_eq!(row["only_in_bank"], json!([]));
    assert_eq!(
        t.get("/bank-days?method_id=2").await[0]["found_cents"],
        1500
    );
    assert_eq!(t.get("/cash-day?shop_id=3").await["expected_cents"], 0);
    t.books();
    t.ok(
        0,
        "/bank-matches/1/undo",
        "undo-note",
        json!({"reason":"check"}),
    )
    .await;
    assert_eq!(t.find("after-undo").await, 0);
    t.ok(
        0,
        "/bank-matches",
        "keep",
        json!({"noted_payment_id":1,"line_id":1}),
    )
    .await;
    t.ok(
        0,
        "/bank-statements/1/undo",
        "statement",
        json!({"reason":"wrong file"}),
    )
    .await;
    let row = t.get("/bank-day?method_id=2").await;
    assert!(row["noted_payments"][0]["match_id"].is_null());
    assert_eq!(row["only_in_bank"], json!([]));
    t.books();
}

#[tokio::test]
async fn later_note_reopens_automatic_pair_but_does_not_claim_a_receipt() {
    let t = Pair::new().await;
    assert_eq!(t.bank(&[4001]).await["found"], 1);
    t.note(4001).await;
    assert_eq!(t.find("reconsider").await, 0);
    assert_eq!(t.get("/bank-days?method_id=2").await[0]["only_in_bank"], 1);
    assert_eq!(
        t.get("/bank-matches").await[0]["undone_reason"],
        "looked_again"
    );
    let (a, b) = tokio::join!(
        t.run(
            0,
            "/bank-matches",
            "note-hand",
            json!({"noted_payment_id":1,"line_id":1})
        ),
        t.run(
            0,
            "/bank-matches",
            "receipt-hand",
            json!({"receipt_ids":[1],"line_ids":[1]})
        )
    );
    let mut codes = [a.status, b.status];
    codes.sort();
    assert_eq!(codes, [200, 409], "{a:?} {b:?}");
    t.books();
    t.void_note().await;
    if a.worked() {
        assert_eq!(t.find("ordinary").await, 1);
    }
    let day = t.get("/bank-days?method_id=2").await;
    assert_eq!(day[0]["found_cents"], 4001);
    t.books();
}

#[tokio::test]
async fn a_colleague_voids_a_matched_note_once_or_keeps_the_match_on_failure() {
    let t = Pair::new().await;
    t.note(1500).await;
    assert_eq!(t.bank(&[1500]).await["found"], 1);
    let staff = Setup::new(&t.app, &t.db);
    staff.ok(&t.tokens[2],"POST","/staff",json!({"username":"colleague","password":"long-password","shop_ids":[3],"can_collect_debts":true})).await;
    let colleague = staff.login("colleague", None).await;
    let mut void = Ask {
        name: "void note",
        who: 2,
        method: "POST",
        path: "/noted-payments/1/void".into(),
        body: json!({"version":2,"reason":"misread amount"}),
    };
    assert_eq!(send(&t.app, &colleague, "void", &void).await.status, 409);
    let day = "/bank-day?method_id=2&shop_id=3";
    let before = t.get(day).await;
    assert_eq!(before["noted_payments"][0]["match"], "exact");
    assert_eq!(before["only_in_bank"], json!([]));
    assert_eq!(
        t.run(2, "/noted-payments/1", "view", Value::Null)
            .await
            .body["version"],
        1
    );
    void.body["version"] = json!(1);
    // Fail the UPDATE after unmatching and then retry the very same key.
    t.db.run("ALTER TABLE noted_payments ADD CONSTRAINT test_cut CHECK(NOT voided)");
    assert!(!send(&t.app, &colleague, "void", &void).await.worked());
    assert_eq!(before, t.get(day).await);
    t.books();
    t.db.run("ALTER TABLE noted_payments DROP CONSTRAINT test_cut");
    let ok = send(&t.app, &colleague, "void", &void).await;
    assert!(ok.worked(), "{ok:?}");
    assert_eq!(ok, send(&t.app, &colleague, "void", &void).await);
    let after = t.get(day).await;
    assert_eq!(after["noted_payments"], json!([]));
    assert_eq!(after["only_in_bank"][0]["amount_cents"], 1500);
    assert_eq!(
        t.db.query("SELECT count(*) FROM bank_match_items WHERE active", |r| {
            r.get::<_, i64>(0)
        }),
        [0]
    );
    assert_eq!(
        t.db.query(
            "SELECT count(*) FROM noted_payments WHERE voided AND voided_by<>user_id AND version=2",
            |r| r.get::<_, i64>(0)
        ),
        [1]
    );
    assert_eq!(
        t.get("/bank-matches").await[0]["undone_reason"],
        "misread amount"
    );
    t.books();
}

#[tokio::test]
async fn equal_counts_use_both_id_spaces_and_one_undo_does_not_free_the_other_line() {
    let t = Pair::new().await;
    t.note(4001).await;
    assert_eq!(t.bank(&[4001, 4001]).await["found"], 2);
    let history = t.get("/bank-matches").await;
    assert_eq!(history.as_array().unwrap().len(), 2);
    assert_eq!(
        history
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["noted_payment_id"] == 1)
            .count(),
        1
    );
    assert_eq!(
        t.get("/bank-days?method_id=2").await[0]["found_cents"],
        8002
    );
    t.books();
    t.db.run("UPDATE bank_match_items SET active=false WHERE noted_payment_id=1");
    assert!(!ops::check(&t.db.address).unwrap().is_empty());
    t.db.run("UPDATE bank_match_items SET active=true WHERE noted_payment_id=1");
    t.void_note().await;
    assert_eq!(t.find("left").await, 0);
    let day = t.get("/bank-days?method_id=2").await;
    assert_eq!(day[0]["found_cents"], 4001);
    assert_eq!(day[0]["only_in_bank_cents"], 4001);
    t.books();
}
