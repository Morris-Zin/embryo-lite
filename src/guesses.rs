//! Slows down password guessing without letting a stranger lock out a real user.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::StatusCode;
use axum::http::request::Parts;

use crate::App;
use crate::clock;
use crate::error::{ApiError, ApiResult};

const PER_PERSON: u32 = 5;
/// Staff in one shop share an address, so this is higher.
const PER_ADDRESS: u32 = 50;
const WINDOW_SECONDS: i64 = 60;
const MAX_TRACKED: usize = 10_000;

/// Address of whoever is signing in. Behind a proxy on this machine, the last
/// `X-Forwarded-For` entry is the one that proxy wrote.
pub struct Client(pub IpAddr);

impl FromRequestParts<App> for Client {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &App) -> Result<Self, Infallible> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |info| info.0.ip());
        let forwarded = parts
            .headers
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.rsplit(',').next())
            .and_then(|value| value.trim().parse().ok())
            .filter(|_| peer.is_loopback());
        Ok(Self(network(forwarded.unwrap_or(peer))))
    }
}

/// One IPv6 customer controls a whole /64, so it counts as one address.
fn network(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(_) => address,
        IpAddr::V6(v6) => {
            let mut parts = v6.segments();
            parts[4..].fill(0);
            v6.to_ipv4_mapped()
                .map_or(IpAddr::V6(parts.into()), IpAddr::V4)
        }
    }
}

#[derive(Clone, Copy)]
struct Failures {
    count: u32,
    until: i64,
}

#[derive(Default)]
pub struct Guesses {
    failures: Mutex<HashMap<(IpAddr, Option<String>), Failures>>,
}

impl Guesses {
    /// Runs `matches` unless this address has failed too often in the last minute.
    pub fn check(
        &self,
        client: IpAddr,
        username: &str,
        matches: impl FnOnce() -> bool,
    ) -> ApiResult<()> {
        // Longer names cannot exist, and must not fill memory.
        let name: String = username.chars().take(200).collect();
        let person = (client, Some(name));
        let address = (client, None);
        {
            let mut failures = self.failures.lock().map_err(ApiError::internal)?;
            let now = clock::now();
            if failures.len() >= MAX_TRACKED {
                failures.retain(|_, entry| entry.until > now);
            }
            // A flood of made-up names must not shut everyone else out.
            if failures.len() >= MAX_TRACKED {
                failures.clear();
            }
            let blocked = |key, limit| {
                failures
                    .get(key)
                    .is_some_and(|entry| entry.until > now && entry.count >= limit)
            };
            if blocked(&person, PER_PERSON) || blocked(&address, PER_ADDRESS) {
                return Err(ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "try_again_later",
                ));
            }
        }
        let correct = matches();
        let mut failures = self.failures.lock().map_err(ApiError::internal)?;
        if correct {
            failures.remove(&person);
            return Ok(());
        }
        let now = clock::now();
        for key in [person, address] {
            let entry = failures
                .entry(key)
                .or_insert(Failures { count: 0, until: 0 });
            if entry.until <= now {
                entry.count = 0;
            }
            entry.count += 1;
            entry.until = now + WINDOW_SECONDS;
        }
        Err(ApiError::new(StatusCode::UNAUTHORIZED, "wrong_login"))
    }
}

/// How often each person looked up a sale that someone else made.
#[derive(Default)]
pub struct Lookups {
    recent: Mutex<HashMap<i64, Failures>>,
}

impl Lookups {
    const PER_HOUR: u32 = 30;

    /// Counts one lookup, or refuses it when there were too many.
    pub fn count(&self, user: i64) -> ApiResult<()> {
        self.add(user, 1)
    }

    /// Refuses when there were too many lookups, without counting one.
    pub fn check(&self, user: i64) -> ApiResult<()> {
        self.add(user, 0)
    }

    fn add(&self, user: i64, lookups: u32) -> ApiResult<()> {
        let now = clock::now();
        let mut recent = self.recent.lock().map_err(ApiError::internal)?;
        let entry = recent
            .entry(user)
            .or_insert(Failures { count: 0, until: 0 });
        if entry.until <= now {
            *entry = Failures {
                count: 0,
                until: now + 60 * 60,
            };
        }
        if entry.count >= Self::PER_HOUR {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_lookups",
            ));
        }
        entry.count += lookups;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flood_of_names_never_blocks_someone_else() {
        let guesses = Guesses::default();
        for index in 0..12_000_u32 {
            let stranger = IpAddr::V4(Ipv4Addr::from(index));
            assert!(
                guesses
                    .check(stranger, &index.to_string(), || false)
                    .is_err()
            );
        }
        let owner = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        assert!(guesses.check(owner, "owner", || true).is_ok());
        assert!(guesses.failures.lock().unwrap().len() <= MAX_TRACKED + 2);
    }
}
