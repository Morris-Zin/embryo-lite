//! Several questions in one request: what is left out, and what happens when something changes in
//! the middle. That every question meets its own rights is in tests/rights.rs.

mod common;

use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::Request;
use common::lab::{Answer, Ask, CLERK, World, send};
use embryo_lite::{App, router};
use postgres::{Client, NoTls};
use serde_json::{Value, json};
use tokio::time::sleep;
use tower::ServiceExt;

struct Shops {
    world: World,
    app: Router,
}

impl Shops {
    async fn open() -> Self {
        let world = World::open().await;
        let app = router(App::open(&world.db.address).unwrap());
        Self { world, app }
    }

    async fn ask(&self, who: usize, method: &'static str, path: &str, body: Value) -> Answer {
        let ask = Ask {
            name: "one trip",
            who,
            method,
            path: path.to_owned(),
            body,
        };
        send(&self.app, &self.world.tokens[who], "one-trip", &ask).await
    }

    async fn together(&self, who: usize, paths: &[&str]) -> Answer {
        let body = json!({ "paths": paths });
        self.ask(who, "POST", "/together", body).await
    }

    /// What became of each question. 0 stands for one that has to be asked alone.
    async fn outcomes(&self, who: usize, paths: &[&str]) -> Vec<u64> {
        let answer = self.together(who, paths).await;
        assert_eq!(answer.status, 200, "{answer:?}");
        let answers = answer.body["answers"].as_array().unwrap();
        let outcomes = answers.iter().map(|one| match one {
            Value::Null => 0,
            one => one["status"].as_u64().unwrap(),
        });
        outcomes.collect()
    }

    /// Every question about sales waits until the answer to this is used.
    fn hold_sales(&self) -> (mpsc::Sender<()>, JoinHandle<()>) {
        let address = self.world.db.address.clone();
        let (go, wait) = mpsc::channel::<()>();
        let (ready, is_ready) = mpsc::channel::<()>();
        let holder = thread::spawn(move || {
            let mut client = Client::connect(&address, NoTls).unwrap();
            let mut held = client.transaction().unwrap();
            held.batch_execute("LOCK TABLE sales IN ACCESS EXCLUSIVE MODE")
                .unwrap();
            ready.send(()).unwrap();
            wait.recv().unwrap();
            held.commit().unwrap();
        });
        is_ready.recv().unwrap();
        (go, holder)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_only_asks_and_never_itself() {
    let shops = Shops::open().await;
    let paths = [
        "/me",
        // The clerk may not see what goods cost.
        "/products/1/cost",
        "/together",
        "/mcp",
        "/photos/71",
        "/no-such-route",
        // These need another method.
        "/logout",
        "/offline-pass",
        "//elsewhere.example/me",
        "/sales/999999",
        "/sales?from=nonsense",
        "/me",
    ];
    let outcomes = shops.outcomes(CLERK, &paths).await;
    assert_eq!(outcomes, [200, 403, 0, 0, 0, 0, 405, 405, 0, 404, 422, 200]);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_has_limits() {
    let shops = Shops::open().await;
    for paths in [
        vec!["/me"; 101],
        vec!["/me", "http://elsewhere.example/me"],
        vec!["me"],
        vec![""],
        vec!["/me\r\nx: y"],
    ] {
        assert_eq!(shops.together(CLERK, &paths).await.status, 422, "{paths:?}");
    }
    let long = "/me?".to_owned() + &"x".repeat(64 * 1024);
    assert_eq!(shops.together(CLERK, &[&long]).await.status, 413);
    assert_eq!(shops.outcomes(CLERK, &[]).await.len(), 0);
    let request = Request::get("/together").body(axum::body::Body::empty());
    let answer = shops.app.clone().oneshot(request.unwrap()).await.unwrap();
    assert_eq!(answer.status(), 405);

    // Two answers of 400 kB are enough. A short one after them would not matter, but then the
    // rest would depend on what happens to come first.
    shops.world.db.run(
        "INSERT INTO parked (kind, shop_id, user_id, created_at, body)
         SELECT 'sale', 2, id, 0, to_json(repeat('x', 400000))::TEXT FROM users WHERE username = 'clerk'",
    );
    let parked = "/parked?kind=sale";
    let outcomes = shops
        .outcomes(CLERK, &["/me", parked, "/me", parked, "/me", parked])
        .await;
    assert_eq!(outcomes, [200, 200, 200, 200, 0, 0]);
}

/// A page whose questions take long must not keep a till waiting, and gets what is known.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_question_holds_up_neither_the_others_nor_a_till() {
    let shops = Shops::open().await;
    let (go, holder) = shops.hold_sales();
    let mut paths = vec!["/me"];
    paths.extend(["/sales"; 20]);
    let began = Instant::now();
    let (outcomes, till) = tokio::join!(shops.outcomes(CLERK, &paths), async {
        sleep(Duration::from_millis(500)).await;
        let asked = Instant::now();
        let answer = shops
            .ask(CLERK, "GET", "/parked?kind=sale", Value::Null)
            .await;
        assert_eq!(answer.status, 200);
        asked.elapsed()
    });
    let took = began.elapsed();
    go.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!(outcomes[..3], [200, 0, 0]);
    assert!(outcomes[1..].iter().all(|outcome| *outcome == 0));
    assert!(took < Duration::from_secs(7), "{took:?}");
    assert!(till < Duration::from_secs(2), "{till:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_is_signed_out_in_the_middle_gets_no_more() {
    let shops = Shops::open().await;
    let (go, holder) = shops.hold_sales();
    let (outcomes, ()) = tokio::join!(
        shops.outcomes(CLERK, &["/me", "/sales", "/me", "/shops"]),
        async {
            sleep(Duration::from_millis(500)).await;
            let left = shops.ask(CLERK, "POST", "/logout", Value::Null).await;
            assert_eq!(left.status, 204);
            go.send(()).unwrap();
        }
    );
    holder.join().unwrap();
    // The one that had begun is answered, as it would be alone.
    assert_eq!(outcomes, [200, 200, 401, 401]);
    assert_eq!(shops.together(CLERK, &["/me"]).await.status, 401);
}

/// Looking up other people's sales is counted, however they are asked for.
#[tokio::test(flavor = "multi_thread")]
async fn lookups_are_counted_one_by_one() {
    let shops = Shops::open().await;
    let db = &shops.world.db;
    db.run("UPDATE users SET can_take_returns = true");
    let sold = db.query(
        "SELECT number FROM sales WHERE user_id = 1 AND shop_id = 2",
        |row| row.get::<_, String>(0),
    );
    let path = format!("/sales/by-number/{}", sold[0]);
    let outcomes = shops.outcomes(CLERK, &[path.as_str(); 40]).await;
    assert_eq!(outcomes[..30], [200; 30]);
    assert_eq!(outcomes[30..], [429; 10]);
}
