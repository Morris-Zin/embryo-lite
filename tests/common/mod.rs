//! A PostgreSQL database for each test, so that they can run at the same time.
//!
//! `EMBRYO_TEST_DB` is the address of a server where new databases may be created.

// No test needs all of it.
#![allow(dead_code)]

pub mod lab;
pub mod seen;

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
    pub fn disconnect(&self) {
        let client = self.client.lock().unwrap().take();
        apart(|| drop(client));
    }

    pub fn query<T: Send>(&self, sql: &str, read: impl Fn(&postgres::Row) -> T + Send) -> Vec<T> {
        self.with(|client| client.query(sql, &[]).unwrap().iter().map(read).collect())
    }

    /// Everything that happened so far was a day earlier.
    pub fn a_night_passes(&self) {
        let columns = self.query(
            "SELECT table_name::TEXT, column_name::TEXT FROM information_schema.columns
             JOIN information_schema.tables USING (table_schema, table_name)
             WHERE table_schema = 'public' AND table_type = 'BASE TABLE' AND data_type = 'date'",
            |row| (row.get::<_, String>(0), row.get::<_, String>(1)),
        );
        for (table, column) in columns {
            // Far away first, so that no day lands on the one before it.
            for days in ["- 100001", "+ 100000"] {
                self.run(&format!("UPDATE {table} SET {column} = {column} {days}"));
            }
        }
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
