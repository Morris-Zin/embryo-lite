//! Two servers must never serve the shops at the same time. A database that takes no changes
//! stands in for a copy here. `docs/standby.md` tells how the real thing was rehearsed.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::Duration;

use common::Database;
use embryo_lite::App;

const SERVER: &str = env!("CARGO_BIN_EXE_embryo-lite");
const SOON: Duration = Duration::from_secs(20);

struct Server {
    process: Child,
    lines: Receiver<String>,
}

impl Server {
    fn start(db: &Database) -> Self {
        let mut process = Command::new(SERVER)
            .arg("serve")
            .env("EMBRYO_DB", &db.address)
            .env("EMBRYO_BIND", "127.0.0.1:0")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = read_lines(process.stdout.take().unwrap());
        Self { process, lines }
    }

    fn says(&self) -> String {
        self.lines
            .recv_timeout(SOON)
            .expect("the server said nothing")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn read_lines(output: ChildStdout) -> Receiver<String> {
    let (send, lines) = channel();
    thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    lines
}

fn health(address: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "GET /health HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

fn copies_another(db: &Database, yes: bool) {
    let name = db.query("SELECT current_database()::TEXT", |row| {
        row.get::<_, String>(0)
    });
    // The other connections of this test keep the setting they began with.
    db.run(&format!(
        "SET default_transaction_read_only = off;
         ALTER DATABASE {} SET default_transaction_read_only = {yes}",
        name[0]
    ));
}

#[test]
fn a_server_only_serves_while_its_database_is_the_main_one() {
    let db = Database::new();
    drop(App::open(&db.address).unwrap());
    copies_another(&db, true);

    let mut server = Server::start(&db);
    assert!(server.says().contains("is a copy"));
    thread::sleep(Duration::from_secs(3));
    assert!(server.lines.try_recv().is_err(), "it serves from a copy");

    copies_another(&db, false);
    let said = server.says();
    let address = said.strip_prefix("listening on ").unwrap();
    let reply = health(address);
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    // Tills compare this number when two servers both say that they are the main one.
    assert!(reply.contains("\r\nreign: "), "{reply}");

    // Another server took over. This one must stop by itself.
    copies_another(&db, true);
    assert!(server.says().contains("taken over"));
    assert!(server.process.wait().unwrap().success());
    TcpStream::connect(address).unwrap_err();
}
