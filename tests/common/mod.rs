//! A PostgreSQL database for each test, so that they can run at the same time.
//!
//! `EMBRYO_TEST_DB` is the address of a server where new databases may be created.

// No test needs all of it.
#![allow(dead_code)]

pub mod lab;
pub mod seen;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::{env, process, thread};

use postgres::{Client, NoTls};

pub struct Database {
    name: String,
    pub address: String,
    client: Mutex<Option<Client>>,
}

impl Database {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("embryo_test_{}_{number}", process::id());
        run(&server(), &format!("DROP DATABASE IF EXISTS {name}"));
        run(&server(), &format!("CREATE DATABASE {name}"));
        let address = address_of(&name);
        let client = Mutex::new(Some(apart(|| connect(&address))));
        Self {
            name,
            address,
            client,
        }
    }

    fn with<T: Send>(&self, work: impl FnOnce(&mut Client) -> T + Send) -> T {
        apart(|| {
            let mut client = self.client.lock().unwrap();
            work(client.get_or_insert_with(|| connect(&self.address)))
        })
    }

    pub fn run(&self, statements: &str) {
        self.with(|client| client.batch_execute(statements).unwrap());
    }

    /// Lets go of the database, so that it can be copied. `query` works again afterwards.
    fn disconnect(&self) {
        let client = self.client.lock().unwrap().take();
        apart(|| drop(client));
    }

    pub fn query<T: Send>(&self, sql: &str, read: impl Fn(&postgres::Row) -> T + Send) -> Vec<T> {
        self.with(|client| client.query(sql, &[]).unwrap().iter().map(read).collect())
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let client = self
            .client
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        apart(|| drop(client));
        run(
            &server(),
            &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name),
        );
    }
}

fn server() -> String {
    env::var("EMBRYO_TEST_DB")
        .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned())
}

/// The address of another database on that server.
fn address_of(name: &str) -> String {
    let mut address = server();
    let end = address.rfind('/').unwrap();
    let options = address[end..]
        .find('?')
        .map_or(address.len(), |found| end + found);
    address.replace_range(end + 1..options, name);
    address
}

fn connect(address: &str) -> Client {
    Client::connect(address, NoTls).unwrap()
}

fn run(address: &str, statements: &str) {
    apart(|| connect(address).batch_execute(statements).unwrap());
}

/// On a thread of its own, because the driver cannot start inside an async test.
fn apart<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    thread::scope(|scope| scope.spawn(work).join().unwrap())
}

/// The routes that the program really has, read from its source.
pub fn real_routes() -> BTreeSet<(String, String)> {
    let source = include_str!("../../src/lib.rs");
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
