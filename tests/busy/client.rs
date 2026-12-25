//! What every person's computer does: ask, wait, and ask again with the same key when no answer comes.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

/// How long an app waits for an answer.
const PATIENCE: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
}

impl Answer {
    pub fn worked(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn code(&self) -> &str {
        self.body["error"].as_str().unwrap_or("")
    }
}

pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub token: &'a str,
    pub key: &'a str,
    pub content: &'a str,
    pub body: &'a [u8],
}

/// One connection, opened again whenever it breaks.
pub struct Line {
    address: SocketAddr,
    stream: Option<BufReader<TcpStream>>,
}

impl Line {
    pub fn new(address: SocketAddr) -> Self {
        let stream = None;
        Self { address, stream }
    }

    /// `None` when the answer did not arrive in full.
    pub fn ask(&mut self, request: &Request) -> Option<Answer> {
        // The server may have closed a connection that was idle.
        let reused = self.stream.is_some();
        let answer = self.try_ask(request);
        if answer.is_some() {
            return answer;
        }
        self.stream = None;
        if reused { self.try_ask(request) } else { None }
    }

    fn try_ask(&mut self, request: &Request) -> Option<Answer> {
        self.send(request)?;
        let answer = read(self.stream.as_mut()?);
        if answer.is_none() {
            self.stream = None;
        }
        answer
    }

    fn send(&mut self, request: &Request) -> Option<()> {
        if self.stream.is_none() {
            let stream = TcpStream::connect_timeout(&self.address, Duration::from_secs(5)).ok()?;
            stream.set_nodelay(true).ok()?;
            stream.set_read_timeout(Some(PATIENCE)).ok()?;
            self.stream = Some(BufReader::new(stream));
        }
        let stream = self.stream.as_mut()?.get_mut();
        stream.write_all(&bytes(request)).ok()
    }

    /// Sends it and goes away after a moment, without looking at the answer.
    pub fn send_and_leave(&mut self, request: &Request, after: Duration) {
        self.stream = None;
        if self.send(request).is_some() {
            std::thread::sleep(after);
        }
        self.stream = None;
    }

    /// Stops in the middle of the request.
    pub fn send_a_part(&mut self, request: &Request, part: usize) {
        self.stream = None;
        let whole = bytes(request);
        if let Ok(mut stream) = TcpStream::connect_timeout(&self.address, Duration::from_secs(5)) {
            let _ = stream.write_all(&whole[..part.min(whole.len())]);
        }
    }

    /// Sends anything at all. Whatever comes back is thrown away.
    pub fn send_rubbish(&mut self, rubbish: &[u8]) {
        if let Ok(mut stream) = TcpStream::connect_timeout(&self.address, Duration::from_secs(5)) {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
            let _ = stream.write_all(rubbish);
            let _ = stream.read(&mut [0; 512]);
        }
    }
}

fn bytes(request: &Request) -> Vec<u8> {
    let mut whole = format!(
        "{} {} HTTP/1.1\r\nhost: shop\r\ncontent-type: {}\r\nauthorization: Bearer {}\r\n\
         idempotency-key: {}\r\ncontent-length: {}\r\n\r\n",
        request.method,
        request.path,
        request.content,
        request.token,
        request.key,
        request.body.len()
    )
    .into_bytes();
    whole.extend_from_slice(request.body);
    whole
}

fn read(stream: &mut BufReader<TcpStream>) -> Option<Answer> {
    let mut line = String::new();
    stream.read_line(&mut line).ok()?;
    let status = line.split(' ').nth(1)?.parse().ok()?;
    let mut length = 0;
    loop {
        line.clear();
        if stream.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).ok()?;
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Some(Answer { status, body })
}

// ------------------------------------------------------------------ how long it all took

#[derive(Default)]
struct Route {
    micros: Vec<u32>,
    refused: BTreeMap<String, u32>,
}

#[derive(Default)]
pub struct Clock {
    routes: Mutex<BTreeMap<String, Route>>,
}

impl Clock {
    pub fn forget(&self) {
        self.routes.lock().unwrap().clear();
    }

    pub fn note(&self, method: &str, path: &str, began: Instant, answer: Option<&Answer>) {
        let micros = u32::try_from(began.elapsed().as_micros()).unwrap_or(u32::MAX);
        let mut routes = self.routes.lock().unwrap();
        let route = routes.entry(name(method, path)).or_default();
        route.micros.push(micros);
        let refused = match answer {
            None => "no answer".to_owned(),
            Some(answer) if answer.worked() => return,
            Some(answer) => format!("{} {}", answer.status, answer.code()),
        };
        *route.refused.entry(refused).or_default() += 1;
    }

    pub fn show(&self, seconds: f64) {
        let mut routes = self.routes.lock().unwrap();
        let mut all: Vec<u32> = Vec::new();
        println!(
            "{:<46}{:>8}{:>8}{:>9}{:>9}{:>9}  refused",
            "request", "count", "a sec", "half ms", "99% ms", "worst ms"
        );
        let mut rows: Vec<(u64, String)> = Vec::new();
        let mut row = |name: &str, micros: &mut Vec<u32>, refused: &BTreeMap<String, u32>| {
            micros.sort_unstable();
            let at = |part: usize| f64::from(micros[(micros.len() - 1) * part / 100]) / 1000.0;
            #[allow(clippy::cast_precision_loss)]
            let rate = micros.len() as f64 / seconds;
            let refused: Vec<String> = refused.iter().map(|(c, n)| format!("{c}: {n}")).collect();
            let text = format!(
                "{name:<46}{:>8}{rate:>8.1}{:>9.1}{:>9.1}{:>9.1}  {}",
                micros.len(),
                at(50),
                at(99),
                at(100),
                refused.join(", ")
            );
            rows.push((micros.iter().map(|m| u64::from(*m)).sum(), text));
        };
        for (name, route) in routes.iter_mut() {
            all.extend(&route.micros);
            row(name, &mut route.micros, &route.refused);
        }
        if !all.is_empty() {
            row("all together", &mut all, &BTreeMap::new());
        }
        // What people waited for the most comes first.
        rows.sort_by_key(|(waited, _)| std::cmp::Reverse(*waited));
        for (_, text) in rows {
            println!("{text}");
        }
    }
}

/// The same name for all requests of one kind.
fn name(method: &str, path: &str) -> String {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let parts: Vec<&str> = path
        .split('/')
        .map(|part| match part.bytes().next() {
            Some(first) if first.is_ascii_digit() => "#",
            _ if part.contains("-S-") => "#",
            _ => part,
        })
        .collect();
    let keys: Vec<&str> = query
        .split('&')
        .filter_map(|pair| pair.split('=').next())
        .filter(|key| !key.is_empty() && *key != "shop_id")
        .collect();
    let mut name = format!("{method} {}", parts.join("/"));
    if !keys.is_empty() {
        name = format!("{name}?{}", keys.join("&"));
    }
    name
}
