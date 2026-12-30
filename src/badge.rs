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
    activity::{self, Did, Name},
    auth, clock,
    db::params,
    error::{ApiError, ApiResult},
    guesses::{Client, Guesses},
    photos::{self, Picture},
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
    // Only short-lived digests. Prevent reusing exactly the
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
    let accepted: ApiResult<(String, Picture)> = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        // Counted apart from the cards, so that scanning a good card again clears nothing.
        let who = format!("turn of {}", attempt.user);
        badges.badges.guesses.check(client, &who, || {
            pose::matches(&pictures.front, &pictures.turned, attempt.left)
        })?;
        let front = hex::decode(&pictures.front).map_err(|_| refused())?;
        let face = Picture::read(front.into()).map_err(|_| refused())?;
        Ok((auth::token_hash(&pictures.front.to_ascii_lowercase()), face))
    })
    .await
    .map_err(ApiError::internal)?;
    let (fingerprint, face) = accepted?;
    app.badges.remember(fingerprint)?;
    issue(&app, attempt, face).await
}

async fn issue(app: &App, attempt: Attempt, face: Picture) -> ApiResult<Json<Value>> {
    let token = auth::new_token()?;
    let hash = auth::token_hash(&token);
    let shops = app
        .db
        .write(move |db| {
            activity::told(db, || {
                // Account edits, including card replacement, bump the version. Hold it through
                // issuance so that a concurrent revocation also ends this session.
                let person: Option<i64> = db.query_opt(
                    "SELECT badge_person_id FROM users WHERE id = $1 AND version = $2 AND active AND NOT phone
                     AND role = 'staff' AND badge_person_id IS NOT NULL FOR SHARE",
                    params![attempt.user, attempt.version],
                    |row| row.get(0),
                )?;
                let person = person.ok_or_else(refused)?;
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
                let session = auth::Session::load(db, hash.clone())?;
                let did = Did::new("sign_in")
                    .about(Name::Person(person))
                    .with("how", "badge");
                photos::signed_in(db, &session, did, &face)?;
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
        assert!(issue(&app, expired, face(1)).await.is_err());
        let reply = issue(&app, attempt(), face(1)).await.unwrap().0;
        assert_eq!(reply["shop_id"], 2);
        assert_eq!(reply["shop_ids"], json!([2]));
        let hash = auth::token_hash(reply["token"].as_str().unwrap());
        db::apart(|| {
            let db = Connection::open(&address).unwrap();
            assert!(db.exists("SELECT 1 FROM sessions WHERE token_hash=$1 AND by_badge AND user_id=1 AND shop_id=2",[&hash]).unwrap());
            db.batch("UPDATE people SET active=false").unwrap();
            assert!(!db.exists("SELECT 1 FROM sessions", ()).unwrap());
        });
        assert!(issue(&app, attempt(), face(1)).await.is_err());
        drop(app);
        db::apart(|| {
            Connection::open(&base)
                .unwrap()
                .batch(&format!("DROP DATABASE {name} WITH (FORCE)"))
                .unwrap()
        });
    }

    fn face(shade: u8) -> Picture {
        let mut bytes = Vec::new();
        let picture = image::RgbImage::from_pixel(320, 240, image::Rgb([shade, 90, 90]));
        image::codecs::jpeg::JpegEncoder::new(&mut bytes)
            .encode_image(&picture)
            .unwrap();
        Picture::read(bytes.into()).unwrap()
    }

    async fn ask(app: &axum::Router, token: &str, method: &str, path: &str) -> (u16, Vec<u8>) {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "image/jpeg")
            .body(axum::body::Body::empty())
            .unwrap();
        let answer = tower::ServiceExt::oneshot(app.clone(), request)
            .await
            .unwrap();
        let status = answer.status().as_u16();
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
        (status, body.unwrap().to_vec())
    }

    #[tokio::test]
    async fn the_owner_alone_sees_the_face_of_each_sign_in() {
        let base = std::env::var("EMBRYO_TEST_DB")
            .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned());
        let name = format!("badge_face_{}", std::process::id());
        let address = format!("{}/{name}", base.rsplit_once('/').unwrap().0);
        let owner = "owner-token";
        db::apart(|| {
            Connection::open(&base)
                .unwrap()
                .batch(&format!("CREATE DATABASE {name}"))
                .unwrap();
            let db = db::prepare(&address, true).unwrap();
            db.batch("INSERT INTO shops(code,name) VALUES ('A','Shop A');
                INSERT INTO people(name,shop_id,joined,badge_hash) VALUES ('Person A',1,CURRENT_DATE,'example');
                INSERT INTO users(username,password_hash,role,badge_person_id) VALUES ('counter','','staff',1);
                INSERT INTO users(username,password_hash,role) VALUES ('owner','','owner');
                INSERT INTO user_shops(user_id,shop_id) VALUES (1,1)").unwrap();
            db.execute(
                "INSERT INTO sessions (token_hash, user_id, expires_at) VALUES ($1, 2, $2)",
                params![auth::token_hash(owner), clock::now() + 1000],
            )
            .unwrap();
        });
        let app = App::open_existing(&address).unwrap();
        let (one, two) = tokio::join!(
            issue(&app, attempt(), face(1)),
            issue(&app, attempt(), face(200))
        );
        let clerk = one.unwrap().0["token"].as_str().unwrap().to_owned();
        let _ = two.unwrap();
        let app = crate::router(app);
        let read = |(status, body): (u16, Vec<u8>)| -> Value {
            assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
            serde_json::from_slice(&body).unwrap()
        };
        let lines = read(ask(&app, owner, "GET", "/activity?kind=sign_in").await);
        let lines = lines.as_array().unwrap();
        assert_eq!(lines.len(), 2);
        assert_ne!(lines[0]["detail"]["photo"], lines[1]["detail"]["photo"]);
        for line in lines {
            assert_eq!(line["about"], "Person A");
            assert_eq!(line["detail"]["how"], "badge");
            let of = format!("for=sign_in&of={}", line["id"]);
            let shown = read(ask(&app, owner, "GET", &format!("/photos?{of}")).await);
            assert_eq!(shown.as_array().unwrap().len(), 1);
            assert_eq!(shown[0]["id"], line["detail"]["photo"]);
            assert_eq!(shown[0]["may_remove"], false);
            let photo = format!("/photos/{}", shown[0]["id"]);
            let (status, picture) = ask(&app, owner, "GET", &photo).await;
            assert_eq!((status, &picture[..2]), (200, &[0xff, 0xd8][..]));
            // Not even whoever is on it, and nobody takes it off.
            for path in [
                photo.clone(),
                format!("{photo}/small"),
                format!("/photos?{of}"),
            ] {
                let (status, _) = ask(&app, &clerk, "GET", &path).await;
                assert!([403, 404].contains(&status), "{path}: {status}");
            }
            for token in [owner, &clerk] {
                let (status, _) = ask(&app, token, "DELETE", &format!("{photo}?{of}")).await;
                assert!([403, 404].contains(&status), "{status}");
            }
        }
        // They would bury the photos of vouchers, so only who asks for them gets them.
        let all = read(ask(&app, owner, "GET", "/photos/recent").await);
        assert_eq!(all["photos"], json!([]));
        let faces = read(ask(&app, owner, "GET", "/photos/recent?for=sign_in").await);
        assert_eq!(faces["photos"].as_array().unwrap().len(), 2);
        assert_eq!(faces["photos"][0]["title"], "Person A");
        let of_clerk = read(ask(&app, &clerk, "GET", "/photos/recent?for=sign_in").await);
        assert_eq!(of_clerk["photos"], json!([]));
        drop(app);
        db::apart(|| {
            Connection::open(&base)
                .unwrap()
                .batch(&format!("DROP DATABASE {name} WITH (FORCE)"))
                .unwrap()
        });
    }
}
