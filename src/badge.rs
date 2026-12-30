//! A card opens only the staff account explicitly linked by the owner. The camera
//! challenge deters a still photo, not a different person with a copy of the card.
mod pose;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

use axum::http::StatusCode;
use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    App,
    activity::{self, Did},
    auth, clock,
    db::params,
    error::{ApiError, ApiResult},
    guesses::{Client, Guesses},
};

const LIFETIME: Duration = Duration::from_secs(60);
const LIMIT: usize = 1024;
static DETECTOR: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));

struct Attempt {
    user: i64,
    version: i64,
    left: bool,
    started: Instant,
}

#[derive(Default)]
pub(super) struct Challenges {
    pending: Mutex<HashMap<String, Attempt>>,
    guesses: Guesses,
    // Only short-lived digests, never the images. Prevent reusing exactly the
    // same approved front frame with another challenge on this server.
    used: Mutex<HashMap<String, Instant>>,
}

impl Challenges {
    fn take(&self, challenge: &str) -> ApiResult<Attempt> {
        self.pending
            .lock()
            .map_err(ApiError::internal)?
            .remove(challenge)
            .filter(|a| a.started.elapsed() < LIFETIME)
            .ok_or_else(refused)
    }

    fn remember(&self, fingerprint: String) -> ApiResult<()> {
        let mut used = self.used.lock().map_err(ApiError::internal)?;
        used.retain(|_, time| time.elapsed() < Duration::from_secs(300));
        if used.contains_key(&fingerprint) {
            return Err(refused());
        }
        if used.len() >= LIMIT {
            return Err(ApiError::busy());
        }
        used.insert(fingerprint, Instant::now());
        Ok(())
    }
}

fn refused() -> ApiError {
    ApiError::new(StatusCode::UNAUTHORIZED, "wrong_login")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scan {
    badge: String,
}

pub(super) async fn begin(
    State(app): State<App>,
    Client(client): Client,
    Json(scan): Json<Scan>,
) -> ApiResult<Json<Value>> {
    let hash = auth::badge_hash(&scan.badge);
    let key = hash.clone();
    let account = app
        .db
        .read(move |db| {
            Ok(db.query_opt(
                "SELECT u.id, u.version FROM users u JOIN people p ON p.id = u.badge_person_id
                 WHERE p.active AND p.badge_hash = $1 AND u.active AND NOT u.phone AND u.role = 'staff'
                 AND EXISTS (SELECT 1 FROM user_shops WHERE user_id = u.id)",
                [&hash],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await?;
    app.badges
        .guesses
        .check(client, &key, || account.is_some())?;
    let (user, version) = account.ok_or_else(refused)?;
    let challenge = auth::new_token()?;
    let mut random = [0];
    getrandom::fill(&mut random).map_err(ApiError::internal)?;
    let left = random[0] & 1 == 0;
    let mut pending = app.badges.pending.lock().map_err(ApiError::internal)?;
    pending.retain(|_, attempt| attempt.started.elapsed() < LIFETIME);
    if pending.len() >= LIMIT || pending.values().filter(|a| a.user == user).count() >= 5 {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "try_again_later",
        ));
    }
    pending.insert(
        challenge.clone(),
        Attempt {
            user,
            version,
            left,
            started: Instant::now(),
        },
    );
    Ok(Json(json!({"challenge": challenge, "left": left})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pictures {
    challenge: String,
    front: String,
    turned: String,
}

pub(super) async fn verify(
    State(app): State<App>,
    Client(client): Client,
    Json(pictures): Json<Pictures>,
) -> ApiResult<Json<Value>> {
    // Consume before doing any work. Two requests cannot use the same challenge.
    let attempt = app.badges.take(&pictures.challenge)?;
    let turn = tokio::time::timeout(Duration::from_secs(3), DETECTOR.clone().acquire_owned())
        .await
        .map_err(|_| ApiError::busy())?
        .map_err(ApiError::internal)?;
    let badges = app.clone();
    let accepted: ApiResult<String> = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        // Counted apart from the cards, so that scanning a good card again clears nothing.
        let who = format!("turn of {}", attempt.user);
        badges.badges.guesses.check(client, &who, || {
            pose::matches(&pictures.front, &pictures.turned, attempt.left)
        })?;
        Ok(auth::token_hash(&pictures.front.to_ascii_lowercase()))
    })
    .await
    .map_err(ApiError::internal)?;
    app.badges.remember(accepted?)?;
    issue(&app, attempt).await
}

async fn issue(app: &App, attempt: Attempt) -> ApiResult<Json<Value>> {
    let token = auth::new_token()?;
    let hash = auth::token_hash(&token);
    let shops = app
        .db
        .write(move |db| {
            activity::told(db, || {
                // Account edits, including card replacement, bump the version. Hold it through
                // issuance so that a concurrent revocation also ends this session.
                if !db.exists(
                    "SELECT 1 FROM users WHERE id = $1 AND version = $2 AND active AND NOT phone
                     AND role = 'staff' AND badge_person_id IS NOT NULL FOR SHARE",
                    params![attempt.user, attempt.version],
                )? {
                    return Err(refused());
                }
                let shops: Vec<i64> = db.query(
                    "SELECT shop_id FROM user_shops WHERE user_id = $1 ORDER BY shop_id",
                    [attempt.user],
                    |row| row.get(0),
                )?;
                let shop = *shops.first().ok_or_else(refused)?;
                if attempt.started.elapsed() >= LIFETIME {
                    return Err(refused());
                }
                let now = clock::now();
                db.execute("DELETE FROM sessions WHERE expires_at <= $1", [now])?;
                db.execute(
                    "INSERT INTO sessions (token_hash, user_id, shop_id, expires_at, by_badge)
                     VALUES ($1, $2, $3, $4, true)",
                    params![hash, attempt.user, shop, now + auth::SESSION_SECONDS],
                )?;
                Did::new("sign_in").save_for(db, attempt.user, Some(shop))?;
                Ok(shops)
            })
        })
        .await?;
    Ok(Json(
        json!({"token": token, "shop_id": shops[0], "shop_ids": shops}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, Connection};

    fn attempt() -> Attempt {
        Attempt {
            user: 1,
            version: 1,
            left: true,
            started: Instant::now(),
        }
    }

    #[test]
    fn the_challenge_expires_and_neither_it_nor_a_front_frame_can_be_used_twice() {
        let checks = Challenges::default();
        let mut old = attempt();
        old.started -= LIFETIME;
        let mut pending = checks.pending.lock().unwrap();
        pending.insert("new".into(), attempt());
        pending.insert("old".into(), old);
        drop(pending);
        assert!(checks.take("old").is_err());
        assert!(checks.take("new").is_ok());
        assert!(checks.take("new").is_err());
        assert!(checks.remember("first".into()).is_ok());
        assert!(checks.remember("first".into()).is_err());
    }

    #[tokio::test]
    async fn only_the_original_active_staff_link_can_receive_a_session() {
        let base = std::env::var("EMBRYO_TEST_DB")
            .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned());
        let name = format!("badge_test_{}", std::process::id());
        let address = format!("{}/{name}", base.rsplit_once('/').unwrap().0);
        db::apart(|| {
            Connection::open(&base)
                .unwrap()
                .batch(&format!("CREATE DATABASE {name}"))
                .unwrap();
            let db = db::prepare(&address, true).unwrap();
            db.batch("INSERT INTO shops(code,name) VALUES ('A','Shop A'),('B','Shop B');
                INSERT INTO people(name,shop_id,joined,badge_hash) VALUES ('Person A',1,CURRENT_DATE,'example');
                INSERT INTO users(username,password_hash,role,badge_person_id) VALUES ('counter','','staff',1);
                INSERT INTO user_shops(user_id,shop_id) VALUES (1,2)").unwrap();
        });
        let app = App::open_existing(&address).unwrap();
        let mut expired = attempt();
        expired.started -= LIFETIME;
        assert!(issue(&app, expired).await.is_err());
        let reply = issue(&app, attempt()).await.unwrap().0;
        assert_eq!(reply["shop_id"], 2);
        assert_eq!(reply["shop_ids"], json!([2]));
        let hash = auth::token_hash(reply["token"].as_str().unwrap());
        db::apart(|| {
            let db = Connection::open(&address).unwrap();
            assert!(db.exists("SELECT 1 FROM sessions WHERE token_hash=$1 AND by_badge AND user_id=1 AND shop_id=2",[&hash]).unwrap());
            db.batch("UPDATE people SET active=false").unwrap();
            assert!(!db.exists("SELECT 1 FROM sessions", ()).unwrap());
        });
        assert!(issue(&app, attempt()).await.is_err());
        drop(app);
        db::apart(|| {
            Connection::open(&base)
                .unwrap()
                .batch(&format!("DROP DATABASE {name} WITH (FORCE)"))
                .unwrap()
        });
    }
}
