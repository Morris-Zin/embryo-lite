//! Kills the real server in the middle of posting sales, then checks that every sale
//! a till was told about is still there, exactly once.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use embryo_lite::ops;
use serde_json::{Value, json};

const SERVER: &str = env!("CARGO_BIN_EXE_embryo-lite");
const ROUNDS: usize = 5;
const TILLS: usize = 6;

struct Server {
    process: Child,
    address: String,
}

impl Server {
    fn start(db: &Path) -> Self {
        let mut process = Command::new(SERVER)
            .arg("serve")
            .env("EMBRYO_DB", db)
            .env("EMBRYO_BIND", "127.0.0.1:0")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(process.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let address = line
            .trim()
            .strip_prefix("listening on ")
            .unwrap()
            .to_owned();
        Self { process, address }
    }

    fn kill(mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

/// Sends one request. `None` means the server died before answering in full.
fn post(address: &str, path: &str, token: &str, key: &str, body: &Value) -> Option<Value> {
    let body = body.to_string();
    let mut stream = TcpStream::connect(address).ok()?;
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\ncontent-type: application/json\r\n\
         authorization: Bearer {token}\r\nidempotency-key: {key}\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    let (head, body) = reply.split_once("\r\n\r\n")?;
    let body = serde_json::from_str(body).ok()?;
    assert!(head.starts_with("HTTP/1.1 200"), "{path}: {head} {body}");
    Some(body)
}

fn create_owner(db: &Path) {
    let mut owner = Command::new(SERVER)
        .args(["create-owner", "owner"])
        .env("EMBRYO_DB", db)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    owner
        .stdin
        .take()
        .unwrap()
        .write_all(b"owner-password\n")
        .unwrap();
    assert!(owner.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn a_stalled_client_cannot_hold_up_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("stop.db");
    create_owner(&db);
    let mut server = Server::start(&db);
    let mut stalled = TcpStream::connect(&server.address).unwrap();
    stalled.write_all(b"POST /login HTTP/1.1\r\nhost:").unwrap();
    thread::sleep(Duration::from_millis(200));

    let asked = Instant::now();
    let pid = server.process.id().to_string();
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    assert!(server.process.wait().unwrap().success());
    assert!(asked.elapsed() < Duration::from_secs(10));
    // Everything is in the one file, so copying it after a stop is safe.
    assert!(!dir.path().join("stop.db-wal").exists());
}

#[test]
fn confirmed_sales_survive_a_killed_server() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("crash.db");
    create_owner(&db);

    let server = Server::start(&db);
    let login = |shop: Value| {
        let body = json!({ "username": "owner", "password": "owner-password", "shop_id": shop });
        let answer = post(&server.address, "/login", "", "", &body).unwrap();
        answer["token"].as_str().unwrap().to_owned()
    };
    let setup = login(Value::Null);
    let send = |path, key, body| post(&server.address, path, &setup, key, &body).unwrap();
    send("/shops", "", json!({ "code": "A", "name": "Shop A" }));
    let pen = json!({ "code": "PEN", "name": "Pen", "sale_unit": "pcs", "prices": { "1": 100 } });
    send("/products", "", pen);
    let opening = json!({ "shop_id": 1, "product_id": 1, "reason": "opening",
                          "qty_change": 1_000_000, "unit_cost_cents": 37 });
    send("/stock-adjustments", "opening-stock", opening);
    let token = login(json!(1));
    server.kill();

    let sale = json!({ "lines": [{ "product_id": 1, "qty": 3 }], "paid_cents": 300 });
    let next = AtomicU64::new(0);
    let mut confirmed = BTreeSet::new();
    let mut unanswered: Vec<String> = Vec::new();
    for round in 0..ROUNDS {
        let server = Server::start(&db);
        let address = server.address.clone();
        // Tills first resend whatever got no answer before the last crash.
        for key in unanswered.drain(..) {
            let answer = post(&address, "/sales", &token, &key, &sale).unwrap();
            assert!(confirmed.insert(answer["number"].as_str().unwrap().to_owned()));
        }
        let (answers, lost): (Vec<_>, Vec<_>) = thread::scope(|scope| {
            let tills: Vec<_> = (0..TILLS)
                .map(|_| {
                    scope.spawn(|| {
                        let mut numbers = Vec::new();
                        loop {
                            let key = format!("sale-key-{}", next.fetch_add(1, Ordering::Relaxed));
                            match post(&address, "/sales", &token, &key, &sale) {
                                Some(answer) => {
                                    numbers.push(answer["number"].as_str().unwrap().to_owned());
                                }
                                None => return (numbers, key),
                            }
                        }
                    })
                })
                .collect();
            thread::sleep(Duration::from_millis(150 + 37 * round as u64));
            server.kill();
            tills.into_iter().map(|till| till.join().unwrap()).unzip()
        });
        for number in answers.into_iter().flatten() {
            assert!(
                confirmed.insert(number),
                "one number was given to two sales"
            );
        }
        unanswered = lost;
        assert_eq!(ops::check(&db).unwrap(), Vec::<String>::new());
    }

    let server = Server::start(&db);
    for key in unanswered {
        let answer = post(&server.address, "/sales", &token, &key, &sale).unwrap();
        assert!(confirmed.insert(answer["number"].as_str().unwrap().to_owned()));
    }
    server.kill();
    let stored: BTreeSet<String> = rusqlite::Connection::open(&db)
        .unwrap()
        .prepare("SELECT number FROM sales")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        confirmed.len() > ROUNDS * TILLS,
        "too few sales to prove anything"
    );
    assert_eq!(stored, confirmed);
}
