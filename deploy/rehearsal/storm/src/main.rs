//! storm <addr> <tokens file> <seconds> <kind:clients[:requests a second]> ...
//!
//! Sends made-up work to the server with far more clients than a shop could have, and says how
//! long each kind waited and what came back. With `STORM_KEYS=1` it prints the key of every sale
//! the moment it is confirmed, so that the books can be compared with what clients were told.
//!
//! A client that gets 503 waits as the answer asks and sends the same voucher with the same key.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

static KEY: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Seen {
    times: Vec<f32>,
    codes: BTreeMap<String, u64>,
}

type All = Arc<Mutex<HashMap<String, Seen>>>;

struct Client {
    addr: String,
    stream: Option<BufReader<TcpStream>>,
}

impl Client {
    async fn send(&mut self, text: &str) -> std::io::Result<(u16, u64, String)> {
        if self.stream.is_none() {
            let stream = TcpStream::connect(&self.addr).await?;
            stream.set_nodelay(true)?;
            self.stream = Some(BufReader::new(stream));
        }
        let result = exchange(self.stream.as_mut().unwrap(), text).await;
        if !matches!(result, Ok((.., false))) {
            self.stream = None;
        }
        result.map(|(status, wait, body, _)| (status, wait, body))
    }
}

async fn exchange(
    stream: &mut BufReader<TcpStream>,
    text: &str,
) -> std::io::Result<(u16, u64, String, bool)> {
    stream.get_mut().write_all(text.as_bytes()).await?;
    let gone = || std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
    let mut line = String::new();
    if stream.read_line(&mut line).await? == 0 {
        return Err(gone());
    }
    let status = line
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(gone)?;
    let (mut length, mut wait, mut close) = (0, 0, false);
    loop {
        line.clear();
        if stream.read_line(&mut line).await? == 0 {
            return Err(gone());
        }
        if line == "\r\n" {
            break;
        }
        let lower = line.to_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        } else if let Some(value) = lower.strip_prefix("retry-after:") {
            wait = value.trim().parse().unwrap_or(1);
        } else if lower.starts_with("connection: close") {
            close = true;
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await?;
    Ok((status, wait, String::from_utf8_lossy(&body).into(), close))
}

fn cost(product: u64) -> u64 {
    100 * (5 + (product * 7919) % 300) * 125 / 100
}

/// Method, path and body of one request, and the key if it is a voucher.
fn request(kind: &str, r: u64) -> (&'static str, String, String) {
    let product = r % 20000 + 1;
    let month = |days: i64| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let day = (now.as_secs() as i64 + 23400) / 86400 - days;
        // Civil date from a day number (Howard Hinnant's method).
        let z = day + 719468;
        let era = z.div_euclid(146097);
        let doe = z.rem_euclid(146097);
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let (d, m) = (
            doy - (153 * mp + 2) / 5 + 1,
            if mp < 10 { mp + 3 } else { mp - 9 },
        );
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!("{y:04}-{m:02}-{d:02}")
    };
    let sale = |products: Vec<u64>, qty: u64| {
        let total: u64 = products.iter().map(|p| cost(*p) * qty).sum();
        let lines: Vec<String> = products
            .iter()
            .map(|p| format!("{{\"product_id\":{p},\"qty\":{qty}}}"))
            .collect();
        let body = format!("{{\"lines\":[{}],\"paid_cents\":{total}}}", lines.join(","));
        ("POST", "/sales".to_owned(), body)
    };
    let get = |path: String| ("GET", path, String::new());
    match kind {
        "sale" => sale((0..10).map(|j| (product + j * 37) % 20000 + 1).collect(), 2),
        // The products everyone buys: a tenth of the sales touch each of them.
        "busy" => sale(
            (0..10).map(|j| (r >> (j * 5)) % 32 + 1 + j * 32).collect(),
            1,
        ),
        // Everyone sells the same product at the same moment.
        "hot" => sale(vec![7], 1),
        // One voucher as long as the server allows.
        "huge" => sale(
            (0..500).map(|j| (product + j * 37) % 20000 + 1).collect(),
            1,
        ),
        "scan" => get(format!("/products?q=885{product:010}")),
        "name" => get(format!("/products?q=Pen%20{}", product % 1000)),
        "stock" => get(format!("/products?stock=all&q=Pen%20{}", product % 1000)),
        "cust" => get(format!(
            "/parties/customers?q=Customer%20{}",
            product % 5000
        )),
        "today" => get("/reports/today".into()),
        "list" => get("/sales".into()),
        "past" => get("/sales?from=2000-01-01".into()),
        "me" => get("/me".into()),
        "health" => get("/health".into()),
        "profit" => get(format!("/reports/profit?from={}", month(30))),
        "year" => get(format!("/reports/profit?from={}", month(365))),
        "vyear" => get(format!("/reports/sales-profit?from={}", month(365))),
        "vall" => get(format!("/reports/sales-profit?from={}", month(1095))),
        "debts" => get("/reports/debts".into()),
        other => panic!("unknown kind {other}"),
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let addr = args[1].clone();
    let tokens: Arc<Vec<String>> = Arc::new(
        std::fs::read_to_string(&args[2])
            .unwrap()
            .lines()
            .map(Into::into)
            .collect(),
    );
    let length = Duration::from_secs_f64(args[3].parse().unwrap());
    // How long the app waits before it gives up on an answer.
    let patience = Duration::from_secs(
        std::env::var("PATIENCE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(30),
    );
    // Not the process number, which can come again after a restart. The server would then answer
    // with the sales of the run before.
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let all: All = All::default();
    let show = std::env::var_os("STORM_KEYS").is_some();
    let start = Instant::now();
    let mut jobs = Vec::new();
    for (group, spec) in args[4..].iter().enumerate() {
        let parts: Vec<&str> = spec.split(':').collect();
        let kind = parts[0].to_owned();
        let clients: u64 = parts[1].parse().unwrap();
        let rate: f64 = parts.get(2).map_or(0.0, |r| r.parse().unwrap());
        for number in 0..clients {
            let (addr, tokens, kind) = (addr.clone(), tokens.clone(), kind.clone());
            let all = all.clone();
            jobs.push(tokio::spawn(async move {
                let mut client = Client { addr, stream: None };
                let mut r = (number + 1 + group as u64 * 7919).wrapping_mul(0x9E3779B97F4A7C15);
                let token = &tokens[number as usize % tokens.len()];
                let mut seen = Seen::default();
                let mut turn = 0u64;
                while start.elapsed() < length {
                    let mut due = Instant::now();
                    if rate > 0.0 {
                        let at = Duration::from_secs_f64(
                            (turn as f64 * clients as f64 + number as f64) / rate,
                        );
                        if at >= length {
                            break;
                        }
                        due = start + at;
                        tokio::time::sleep_until(due.into()).await;
                    }
                    turn += 1;
                    r ^= r << 13;
                    r ^= r >> 7;
                    r ^= r << 17;
                    let (method, path, body) = request(&kind, r);
                    let key = KEY.fetch_add(1, Relaxed);
                    let text = format!(
                        "{method} {path} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {token}\r\nidempotency-key: storm-{run}-{key}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    loop {
                        let (code, wait) = match timeout(patience, client.send(&text)).await {
                            Ok(Ok((status, wait, answer))) => {
                                if show && status == 200 && method == "POST" { println!("storm-{run}-{key}"); }
                                let code = match status {
                                    200 => "200".to_owned(),
                                    _ => format!("{status} {}", &answer[..answer.len().min(60)]),
                                };
                                (code, wait)
                            }
                            Ok(Err(error)) => {
                                client.stream = None;
                                (format!("{:?}", error.kind()), 1)
                            }
                            Err(_) => {
                                client.stream = None;
                                ("gave up waiting".to_owned(), 0)
                            }
                        };
                        let again = code.starts_with("503") || code.starts_with(char::is_alphabetic);
                        *seen.codes.entry(code).or_default() += 1;
                        if !again || start.elapsed() > length {
                            break;
                        }
                        let pause = Duration::from_millis(wait * 1000 / 2 + r % (wait * 1000 + 100));
                        tokio::time::sleep(pause).await;
                    }
                    seen.times.push(due.elapsed().as_secs_f32() * 1e3);
                }
                let mut all = all.lock().unwrap();
                let entry = all.entry(kind).or_default();
                entry.times.append(&mut seen.times);
                for (code, count) in seen.codes {
                    *entry.codes.entry(code).or_default() += count;
                }
            }));
        }
    }
    for job in jobs {
        job.await.unwrap();
    }
    let took = start.elapsed().as_secs_f64();
    let mut all: Vec<_> = Arc::into_inner(all)
        .unwrap()
        .into_inner()
        .unwrap()
        .into_iter()
        .collect();
    all.sort_by(|a, b| a.0.cmp(&b.0));
    for (kind, mut seen) in all {
        seen.times.sort_by(f32::total_cmp);
        let at = |part: f64| seen.times[((seen.times.len() - 1) as f64 * part) as usize];
        let ok = seen.codes.get("200").copied().unwrap_or(0);
        println!(
            "{kind:7}{:8.0}/s  p50 {:8.1}  p95 {:8.1}  p99 {:8.1}  max {:8.1} ms  {:?}",
            ok as f64 / took,
            at(0.5),
            at(0.95),
            at(0.99),
            at(1.0),
            seen.codes
        );
    }
}
