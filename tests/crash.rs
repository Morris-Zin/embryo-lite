//! Kills the real server in the middle of posting sales, then checks that every sale
//! a till was told about is still there, exactly once.

mod common;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::Database;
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
    fn start(db: &str) -> Self {
        Self::run(Command::new(SERVER).arg("serve"), db)
    }

    /// As systemd starts it, with a folder of its own.
    fn start_in(folder: &Path, db: &str) -> Self {
        let mut server = Command::new(SERVER);
        Self::run(server.arg("serve").env("STATE_DIRECTORY", folder), db)
    }

    fn run(server: &mut Command, db: &str) -> Self {
        let mut process = server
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

    fn kill(self) {
        drop(self);
    }

    #[cfg(unix)]
    fn stop(mut self) {
        let pid = self.process.id().to_string();
        assert!(Command::new("kill").arg(pid).status().unwrap().success());
        assert!(self.process.wait().unwrap().success());
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Sends one request. `None` means the server died before answering in full.
fn post(address: &str, path: &str, token: &str, key: &str, body: &Value) -> Option<Value> {
    let (status, body) = ask(address, "POST", path, token, key, body)?;
    assert!(status == "200", "{path}: {status} {body}");
    Some(body)
}

fn ask(
    address: &str,
    method: &str,
    path: &str,
    token: &str,
    key: &str,
    body: &Value,
) -> Option<(String, Value)> {
    let body = body.to_string();
    let mut stream = TcpStream::connect(address).ok()?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\ncontent-type: application/json\r\n\
         authorization: Bearer {token}\r\nidempotency-key: {key}\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    let (head, body) = reply.split_once("\r\n\r\n")?;
    let status = head.split(' ').nth(1)?.to_owned();
    Some((status, serde_json::from_str(body).ok()?))
}

fn create_owner(db: &str) {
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

/// One shop with a lot of pens. Returns the owner's token there.
fn open_a_shop(address: &str) -> String {
    let login = |shop: Value| {
        let body = json!({ "username": "owner", "password": "owner-password", "shop_id": shop });
        let answer = post(address, "/login", "", "", &body).unwrap();
        answer["token"].as_str().unwrap().to_owned()
    };
    let setup = login(Value::Null);
    let send = |path, key, body| post(address, path, &setup, key, &body).unwrap();
    send("/shops", "", json!({ "code": "A", "name": "Shop A" }));
    let pen = json!({ "code": "PEN", "name": "Pen", "sale_unit": "pcs", "prices": { "1": 100 } });
    send("/products", "", pen);
    let opening = json!({ "shop_id": 1, "product_id": 1, "reason": "opening",
                          "qty_change": 1_000_000, "unit_cost_cents": 37, "seen_qty": 0 });
    send("/stock-adjustments", "opening-stock", opening);
    login(json!(1))
}

#[cfg(unix)]
#[test]
fn a_stalled_client_cannot_hold_up_a_restart() {
    let db = Database::new();
    create_owner(&db.address);
    let server = Server::start(&db.address);
    let mut stalled = TcpStream::connect(&server.address).unwrap();
    stalled.write_all(b"POST /login HTTP/1.1\r\nhost:").unwrap();
    thread::sleep(Duration::from_millis(200));

    let asked = Instant::now();
    server.stop();
    assert!(asked.elapsed() < Duration::from_secs(10));
}

/// `/copy` after a restart brings only what changed, if the server could leave its file, and
/// everything if not. `src/copies.rs` tries many more orders of this without a real server.
#[cfg(unix)]
#[test]
fn a_restart_does_not_send_every_product_again() {
    let (db, folder) = (Database::new(), tempfile::tempdir().unwrap());
    let file = folder.path().join("copies");
    create_owner(&db.address);
    let server = Server::start_in(folder.path(), &db.address);
    let token = open_a_shop(&server.address);
    let ink = json!({ "code": "INK", "name": "Ink", "sale_unit": "pcs", "prices": { "1": 200 } });
    post(&server.address, "/products", &token, "", &ink).unwrap();
    let copy = |server: &Server, after: &Value| {
        let path = format!("/copy?after={}", after.as_str().unwrap());
        let (status, page) = ask(&server.address, "GET", &path, &token, "", &Value::Null).unwrap();
        assert_eq!(status, "200");
        page
    };
    let anew = json!("");
    let first = copy(&server, &anew);
    assert_eq!(first["products"].as_array().unwrap().len(), 2);
    server.stop();
    let mode = std::os::unix::fs::PermissionsExt::mode(&file.metadata().unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600, "others can read the price list");

    // Meanwhile a server without a folder sells and changes a price. It knows no number.
    let server = Server::start(&db.address);
    assert_eq!(copy(&server, &first["after"])["anew"], true);
    let sale = json!({ "lines": [{ "product_id": 1, "qty": 3 }], "paid_cents": 300 });
    post(
        &server.address,
        "/sales",
        &token,
        "a-sale-of-three-pens",
        &sale,
    )
    .unwrap();
    let (path, price) = ("/products/2/prices", json!({ "1": 250 }));
    let (status, _) = ask(&server.address, "PUT", path, &token, "", &price).unwrap();
    assert_eq!(status, "200");
    server.stop();

    let only_news = |news: &Value, whole: &Value| {
        assert_eq!(news["anew"], false);
        assert_eq!(news["stock"], whole["stock"]);
        assert_eq!(news["products"], json!([whole["products"][1]]));
    };
    let server = Server::start_in(folder.path(), &db.address);
    let news = copy(&server, &first["after"]);
    only_news(&news, &copy(&server, &anew));
    assert_eq!(copy(&server, &news["after"])["products"], json!([]));
    server.kill();
    // It left no file, so only the numbers from before are known.
    let server = Server::start_in(folder.path(), &db.address);
    only_news(&copy(&server, &first["after"]), &copy(&server, &anew));
    let whole = copy(&server, &news["after"]);
    assert_eq!(whole["anew"], true);
    server.stop();

    let bytes = std::fs::read(&file).unwrap();
    std::fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
    let server = Server::start_in(folder.path(), &db.address);
    assert_eq!(copy(&server, &whole["after"])["anew"], true);
    server.kill();

    // The file of a database that had more products. What is gone cannot be taken back.
    std::fs::write(&file, &bytes).unwrap();
    let other = Database::new();
    create_owner(&other.address);
    let server = Server::start_in(folder.path(), &other.address);
    let own = open_a_shop(&server.address);
    let path = format!("/copy?after={}", whole["after"].as_str().unwrap());
    let (_, page) = ask(&server.address, "GET", &path, &own, "", &Value::Null).unwrap();
    assert_eq!(page["anew"], true);
    assert_eq!(page["products"].as_array().unwrap().len(), 1);
    // A folder that cannot be written is no reason to fail.
    folder.close().unwrap();
    server.stop();
}

// Keep the first four cuts at their original times. On a slow machine let the last
// rush run longer if we still need sales. Always make the cut, even if a till stalls.
fn wait_for_cut(round: usize, millis: u64, answers: &AtomicUsize, minimum: usize) {
    thread::sleep(Duration::from_millis(millis + 37 * round as u64));
    if round + 1 == ROUNDS {
        let start = Instant::now();
        while answers.load(Ordering::Relaxed) < minimum && start.elapsed() < Duration::from_secs(10)
        {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn confirmed_sales_survive_a_killed_server() {
    let db = Database::new();
    create_owner(&db.address);

    let server = Server::start(&db.address);
    let token = open_a_shop(&server.address);
    server.kill();

    let sale = json!({ "lines": [{ "product_id": 1, "qty": 3 }], "paid_cents": 300 });
    let next = AtomicU64::new(0);
    let mut confirmed = BTreeSet::new();
    let answers_seen = AtomicUsize::new(0);
    let mut unanswered: Vec<String> = Vec::new();
    let mut first_time = 0;
    for round in 0..ROUNDS {
        let server = Server::start(&db.address);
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
                                    answers_seen.fetch_add(1, Ordering::Relaxed);
                                }
                                None => return (numbers, key),
                            }
                        }
                    })
                })
                .collect();
            wait_for_cut(round, 150, &answers_seen, ROUNDS * TILLS + 1);
            server.kill();
            tills.into_iter().map(|till| till.join().unwrap()).unzip()
        });
        for number in answers.into_iter().flatten() {
            first_time += 1;
            assert!(
                confirmed.insert(number),
                "one number was given to two sales"
            );
        }
        unanswered = lost;
        assert_eq!(ops::check(&db.address).unwrap(), Vec::<String>::new());
    }

    let server = Server::start(&db.address);
    for key in unanswered {
        let answer = post(&server.address, "/sales", &token, &key, &sale).unwrap();
        assert!(confirmed.insert(answer["number"].as_str().unwrap().to_owned()));
    }
    server.kill();
    let stored: BTreeSet<String> = db
        .query("SELECT number FROM sales", |row| row.get(0))
        .into_iter()
        .collect();
    assert_eq!(stored, confirmed);
    eprintln!(
        "{first_time} sales confirmed on the first try, {} after retries",
        confirmed.len()
    );
    assert!(
        first_time > ROUNDS * TILLS,
        "too few sales to prove anything"
    );
}

/// A database of its own that can be killed like a computer that loses its power: what it had
/// only in memory is gone.
struct Killable {
    name: String,
    address: String,
}

fn docker(arguments: &[&str]) {
    let done = Command::new("docker")
        .args(arguments)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(done.success(), "docker {arguments:?}");
}

impl Killable {
    fn new() -> Self {
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let name = format!("embryo-killed-{port}");
        #[rustfmt::skip]
        docker(&[
            "run", "--detach", "--network=host", "--name", &name,
            "--env=POSTGRES_USER=embryo", "--env=POSTGRES_HOST_AUTH_METHOD=trust",
            "postgres:18", "-c", "listen_addresses=127.0.0.1", "-c", &format!("port={port}"),
            // It writes to the disk by itself as seldom as it can. So a voucher that was
            // confirmed too early is really lost, and not saved by luck.
            "-c", "wal_writer_delay=10s", "-c", "wal_writer_flush_after=1GB",
            "-c", "wal_buffers=64MB",
        ]);
        let killable = Self {
            name,
            address: format!("postgresql://embryo@127.0.0.1:{port}/postgres"),
        };
        killable.wait();
        killable
    }

    fn connect(&self) -> Result<postgres::Client, postgres::Error> {
        postgres::Client::connect(&self.address, postgres::NoTls)
    }

    fn wait(&self) {
        let asked = Instant::now();
        while self.connect().is_err() {
            assert!(asked.elapsed() < Duration::from_secs(60));
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn kill(&self) {
        docker(&["kill", "--signal=KILL", &self.name]);
    }

    fn start(&self) {
        docker(&["start", &self.name]);
        self.wait();
    }
}

impl Drop for Killable {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "--force", "--volumes", &self.name])
            .stdout(Stdio::null())
            .status();
    }
}

/// The server goes on while its database is killed in the middle of a rush. Every sale that a
/// till was told about, or that anybody saw in a list, is still there, exactly once.
#[test]
#[ignore = "needs docker: cargo test --test crash -- --ignored"]
fn confirmed_and_seen_sales_survive_a_killed_database() {
    let db = Killable::new();
    create_owner(&db.address);
    let server = Server::start(&db.address);
    let address = server.address.as_str();
    let token = open_a_shop(address);
    let sale = json!({ "lines": [{ "product_id": 1, "qty": 3 }], "paid_cents": 300 });
    let sell = |key: &str| match ask(address, "POST", "/sales", &token, key, &sale) {
        Some((status, body)) if status == "200" => Some(body["number"].as_str()?.to_owned()),
        // Nobody can say whether it was saved, so the till asks again later.
        Some((status, body)) => {
            assert!(status.starts_with('5'), "{status} {body}");
            None
        }
        None => None,
    };
    let next = AtomicU64::new(0);
    let mut confirmed = BTreeSet::new();
    let answers_seen = AtomicUsize::new(0);
    let (mut first_time, mut seen) = (0, 0);
    let stored = || -> BTreeSet<String> {
        let rows = db.connect().unwrap().query("SELECT number FROM sales", &[]);
        rows.unwrap().iter().map(|row| row.get(0)).collect()
    };
    for round in 0..ROUNDS {
        let over = AtomicBool::new(false);
        let (told, mut lost, looked) = thread::scope(|scope| {
            let tills: Vec<_> = (0..TILLS)
                .map(|_| {
                    scope.spawn(|| {
                        let (mut numbers, mut lost) = (Vec::new(), Vec::new());
                        while !over.load(Ordering::Relaxed) {
                            let key = format!("sale-key-{}", next.fetch_add(1, Ordering::Relaxed));
                            match sell(&key) {
                                Some(number) => {
                                    numbers.push(number);
                                    answers_seen.fetch_add(1, Ordering::Relaxed);
                                }
                                None => lost.push(key),
                            }
                        }
                        (numbers, lost)
                    })
                })
                .collect();
            let looker = scope.spawn(|| {
                let mut looked = BTreeSet::new();
                while !over.load(Ordering::Relaxed) {
                    let list = ask(address, "GET", "/sales", &token, "", &Value::Null);
                    if let Some((_, Value::Array(rows))) = list {
                        let numbers = rows.iter().filter_map(|row| row["number"].as_str());
                        looked.extend(numbers.map(str::to_owned));
                    }
                }
                looked
            });
            wait_for_cut(round, 400, &answers_seen, 50 * ROUNDS + 1);
            db.kill();
            thread::sleep(Duration::from_millis(100));
            over.store(true, Ordering::Relaxed);
            let (mut told, mut lost) = (Vec::new(), Vec::new());
            for till in tills {
                let (numbers, keys) = till.join().unwrap();
                told.extend(numbers);
                lost.extend(keys);
            }
            (told, lost, looker.join().unwrap())
        });
        first_time += told.len();
        for number in told {
            assert!(
                confirmed.insert(number),
                "one number was given to two sales"
            );
        }
        assert!(!lost.is_empty(), "the database was not killed in a rush");
        db.start();
        // Before anything is sent again: the number of a lost sale would go to another one.
        let kept = stored();
        let gone: Vec<_> = confirmed
            .union(&looked)
            .filter(|it| !kept.contains(*it))
            .collect();
        assert!(gone.is_empty(), "lost: {gone:?}");
        seen += looked.len();
        let asked = Instant::now();
        while let Some(key) = lost.pop() {
            match sell(&key) {
                Some(number) => assert!(confirmed.insert(number)),
                None => lost.push(key),
            }
            assert!(
                asked.elapsed() < Duration::from_secs(60),
                "the server did not find its database again"
            );
        }
        assert_eq!(ops::check(&db.address).unwrap(), Vec::<String>::new());
    }
    server.kill();
    assert_eq!(stored(), confirmed);
    eprintln!(
        "{first_time} sales confirmed on the first try, {} after retries, {seen} seen across rounds",
        confirmed.len()
    );
    assert!(first_time > 50 * ROUNDS, "too few sales");
    assert!(seen > 5 * ROUNDS, "too few sales were seen");
}
