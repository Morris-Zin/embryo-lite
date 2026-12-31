//! A card opens only the staff account explicitly linked by the owner. One photo is taken with
//! every sign-in, for the owner to look at afterwards. Nothing judges it, so whoever holds the
//! card, or a copy of it, gets in.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

use axum::http::StatusCode;
use axum::{Json, extract::State};
use image::{ImageDecoder, codecs::jpeg::JpegDecoder};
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
/// Reading a photo takes memory, so one at a time.
static READER: Semaphore = Semaphore::const_new(1);

struct Attempt {
    /// Of `user_badges`. A card that is taken off and linked again gets another one.
    link: i64,
    started: Instant,
}

#[derive(Default)]
pub(super) struct Challenges {
    pending: Mutex<HashMap<String, Attempt>>,
    guesses: Guesses,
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
    let link: Option<i64> = app
        .db
        .read(move |db| {
            Ok(db.query_opt(
                "SELECT b.id FROM user_badges b JOIN users u ON u.id = b.user_id
                     JOIN people p ON p.id = b.person_id
                 WHERE p.active AND p.badge_hash = $1 AND u.active AND NOT u.phone AND u.role = 'staff'
                 AND EXISTS (SELECT 1 FROM user_shops WHERE user_id = u.id)",
                [&hash],
                |row| row.get(0),
            )?)
        })
        .await?;
    app.badges.guesses.check(client, &key, || link.is_some())?;
    let link = link.ok_or_else(refused)?;
    let challenge = auth::new_token()?;
    let mut pending = app.badges.pending.lock().map_err(ApiError::internal)?;
    pending.retain(|_, attempt| attempt.started.elapsed() < LIFETIME);
    if pending.len() >= LIMIT || pending.values().filter(|a| a.link == link).count() >= 5 {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "try_again_later",
        ));
    }
    pending.insert(
        challenge.clone(),
        Attempt {
            link,
            started: Instant::now(),
        },
    );
    // Apps from before api 46 ask for a turned head and need to hear a side.
    Ok(Json(json!({"challenge": challenge, "left": true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pictures {
    challenge: String,
    front: String,
    /// Sent by apps from before api 46. Not looked at.
    #[serde(rename = "turned")]
    _turned: Option<String>,
}

pub(super) async fn verify(
    State(app): State<App>,
    Client(client): Client,
    Json(pictures): Json<Pictures>,
) -> ApiResult<Json<Value>> {
    // Consume before doing any work. Two requests cannot use the same challenge.
    let attempt = app.badges.take(&pictures.challenge)?;
    let turn = tokio::time::timeout(Duration::from_secs(3), READER.acquire())
        .await
        .map_err(|_| ApiError::busy())?
        .map_err(ApiError::internal)?;
    let badges = app.clone();
    let face = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        let mut face = None;
        // Counted apart from the cards, so that scanning a good card again clears nothing.
        let who = format!("photo of {}", attempt.link);
        badges.badges.guesses.check(client, &who, || {
            face = read(&pictures.front);
            face.is_some()
        })?;
        face.ok_or_else(refused)
    })
    .await
    .map_err(ApiError::internal)??;
    issue(&app, attempt, face).await
}

/// The apps send 320 by 240. Anything much larger would only cost memory, so it is not opened.
fn read(photo: &str) -> Option<Picture> {
    let photo = hex::decode(photo).ok()?;
    let (width, height) = JpegDecoder::new(Cursor::new(&photo)).ok()?.dimensions();
    if width > 640 || height > 640 {
        return None;
    }
    Picture::read(photo.into()).ok()
}

async fn issue(app: &App, attempt: Attempt, face: Picture) -> ApiResult<Json<Value>> {
    let token = auth::new_token()?;
    let hash = auth::token_hash(&token);
    let shops = app
        .db
        .write(move |db| {
            activity::told(db, || {
                // Taking a card off, replacing it and switching off its worker or the account all
                // delete this row. Held through issuance, so that whoever does it meanwhile also
                // ends this session.
                let link: Option<(i64, i64)> = db.query_opt(
                    "SELECT user_id, person_id FROM user_badges WHERE id = $1 FOR SHARE",
                    [attempt.link],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let (user, person) = link.ok_or_else(refused)?;
                let shops: Vec<i64> = db.query(
                    "SELECT shop_id FROM user_shops WHERE user_id = $1 ORDER BY shop_id",
                    [user],
                    |row| row.get(0),
                )?;
                let shop = *shops.first().ok_or_else(refused)?;
                if attempt.started.elapsed() >= LIFETIME {
                    return Err(refused());
                }
                let now = clock::now();
                db.execute("DELETE FROM sessions WHERE expires_at <= $1", [now])?;
                db.execute(
                    "INSERT INTO sessions (token_hash, user_id, shop_id, expires_at, badge_id)
                     VALUES ($1, $2, $3, $4, $5)",
                    params![hash, user, shop, now + auth::SESSION_SECONDS, attempt.link],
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
    // Whoever signs in is in already, so trouble here is no reason to refuse them.
    let _ = app.db.write(photos::forget_faces).await;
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
            link: 1,
            started: Instant::now(),
        }
    }

    #[test]
    fn a_challenge_expires_and_is_used_once() {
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
    }

    #[test]
    fn only_a_small_photo_is_opened() {
        let photo = |width, height| {
            let mut bytes = Vec::new();
            image::codecs::jpeg::JpegEncoder::new(&mut bytes)
                .encode_image(&image::RgbImage::new(width, height))
                .unwrap();
            hex::encode(bytes)
        };
        assert!(read(&photo(320, 240)).is_some());
        assert!(read(&photo(1000, 200)).is_none());
        assert!(read("0102").is_none() && read("no hex").is_none());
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
                INSERT INTO users(username,password_hash,role) VALUES ('counter','','staff');
                INSERT INTO user_badges(user_id,person_id) VALUES (1,1);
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
            assert!(db.exists("SELECT 1 FROM sessions WHERE token_hash=$1 AND badge_id=1 AND user_id=1 AND shop_id=2",[&hash]).unwrap());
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

    const OWNER: &str = "owner-token";

    /// A shop whose clerk has a card, and the address of its database.
    fn shop(name: &str) -> (String, String) {
        let base = std::env::var("EMBRYO_TEST_DB")
            .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned());
        let name = format!("{name}_{}", std::process::id());
        let address = format!("{}/{name}", base.rsplit_once('/').unwrap().0);
        db::apart(|| {
            Connection::open(&base)
                .unwrap()
                .batch(&format!("CREATE DATABASE {name}"))
                .unwrap();
            let db = db::prepare(&address, true).unwrap();
            db.batch("INSERT INTO shops(code,name) VALUES ('A','Shop A');
                INSERT INTO people(name,shop_id,joined,badge_hash) VALUES ('Person A',1,CURRENT_DATE,'example');
                INSERT INTO users(username,password_hash,role) VALUES ('counter','','staff');
                INSERT INTO user_badges(user_id,person_id) VALUES (1,1);
                INSERT INTO users(username,password_hash,role) VALUES ('owner','','owner');
                INSERT INTO user_shops(user_id,shop_id) VALUES (1,1)").unwrap();
            db.execute(
                "INSERT INTO sessions (token_hash, user_id, expires_at) VALUES ($1, 2, $2)",
                params![auth::token_hash(OWNER), clock::now() + 1000],
            )
            .unwrap();
        });
        (address, format!("DROP DATABASE {name} WITH (FORCE)"))
    }

    fn drop_shop(drop: &str) {
        let base = std::env::var("EMBRYO_TEST_DB")
            .unwrap_or_else(|_| "postgresql://embryo@localhost/postgres".to_owned());
        db::apart(|| Connection::open(&base).unwrap().batch(drop).unwrap());
    }

    #[tokio::test]
    async fn the_owner_alone_sees_the_face_of_each_sign_in() {
        let (address, gone) = shop("badge_face");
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
        let lines = read(ask(&app, OWNER, "GET", "/activity?kind=sign_in").await);
        let lines = lines.as_array().unwrap();
        assert_eq!(lines.len(), 2);
        assert_ne!(lines[0]["detail"]["photo"], lines[1]["detail"]["photo"]);
        for line in lines {
            assert_eq!(line["about"], "Person A");
            assert_eq!(line["detail"]["how"], "badge");
            let of = format!("for=sign_in&of={}", line["id"]);
            let shown = read(ask(&app, OWNER, "GET", &format!("/photos?{of}")).await);
            assert_eq!(shown.as_array().unwrap().len(), 1);
            assert_eq!(shown[0]["id"], line["detail"]["photo"]);
            assert_eq!(shown[0]["may_remove"], false);
            let photo = format!("/photos/{}", shown[0]["id"]);
            let (status, picture) = ask(&app, OWNER, "GET", &photo).await;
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
            for token in [OWNER, &clerk] {
                let (status, _) = ask(&app, token, "DELETE", &format!("{photo}?{of}")).await;
                assert!([403, 404].contains(&status), "{status}");
            }
        }
        // They would bury the photos of vouchers, so only who asks for them gets them.
        let all = read(ask(&app, OWNER, "GET", "/photos/recent").await);
        assert_eq!(all["photos"], json!([]));
        let faces = read(ask(&app, OWNER, "GET", "/photos/recent?for=sign_in").await);
        assert_eq!(faces["photos"].as_array().unwrap().len(), 2);
        assert_eq!(faces["photos"][0]["title"], "Person A");
        let of_clerk = read(ask(&app, &clerk, "GET", "/photos/recent?for=sign_in").await);
        assert_eq!(of_clerk["photos"], json!([]));
        drop(app);
        drop_shop(&gone);
    }

    #[tokio::test]
    async fn a_face_is_deleted_after_three_months_and_never_copied() {
        let (address, gone) = shop("badge_old_face");
        let app = App::open_existing(&address).unwrap();
        for shade in [1, 100, 200] {
            let _ = issue(&app, attempt(), face(shade)).await.unwrap();
        }
        let sql = |text: &str| {
            db::apart(|| Connection::open(&address).unwrap().batch(text).unwrap());
        };
        let numbers = |text: &str| -> Vec<i64> {
            db::apart(|| {
                let db = Connection::open(&address).unwrap();
                db.query(text, (), |row| row.get(0)).unwrap()
            })
        };
        let photos = "SELECT photo_id FROM photo_links WHERE kind = 'sign_in' ORDER BY id";
        let of = numbers(photos);
        // The first two are a day too old, the third one has a day left. The second picture is
        // also the photo of a product.
        sql(
            "UPDATE photo_links SET added_at = EXTRACT(EPOCH FROM now() - INTERVAL '3 months'
                 + CASE WHEN of_id = (SELECT MAX(of_id) FROM photo_links) THEN 1 ELSE -1 END
                 * INTERVAL '1 day')",
        );
        sql(&format!(
            "INSERT INTO products(code, name, sale_unit, purchase_unit, search_text)
             VALUES ('1', 'Goods', 'pc', 'pc', '');
             INSERT INTO photo_links (photo_id, kind, of_id, business_date, added_at, added_by)
             VALUES ({}, 'product', 1, CURRENT_DATE, 0, 1)",
            of[1]
        ));
        let folder = tempfile::tempdir().unwrap();
        // Only what is also something else is copied, and none is called missing.
        let save = || crate::photo_copies::save(&address, folder.path()).unwrap();
        assert_eq!([save(), save()], [(1, 0), (0, 0)]);
        assert_eq!(numbers(photos), [of[2]]);
        let mut left = vec![of[1], of[2]];
        left.sort_unstable();
        assert_eq!(numbers("SELECT id FROM photos ORDER BY id"), left);
        assert_eq!(
            numbers("SELECT photo_id FROM photo_files ORDER BY photo_id"),
            left
        );
        // The next one who signs in finds it too, and the lines of the history stay.
        sql("UPDATE photo_links SET added_at = 0 WHERE kind = 'sign_in'");
        let _ = issue(&app, attempt(), face(50)).await.unwrap();
        let now = numbers(photos);
        assert!(now.len() == 1 && !of.contains(&now[0]));
        assert_eq!(
            numbers("SELECT COUNT(*) FROM activity WHERE kind = 'sign_in'"),
            [4]
        );
        // The history of one without its face still opens.
        let line = numbers("SELECT MIN(id) FROM activity WHERE kind = 'sign_in'")[0];
        let web = crate::router(app);
        let path = format!("/photos?for=sign_in&of={line}");
        assert_eq!(ask(&web, OWNER, "GET", &path).await, (200, b"[]".to_vec()));
        // A restored database has no faces, and that is nothing to complain about.
        sql("DELETE FROM photo_files");
        let restore = || crate::photo_copies::restore(&address, folder.path()).unwrap();
        assert_eq!([restore(), restore()], [(1, 0), (0, 0)]);
        assert!(numbers(photos).is_empty());
        assert_eq!(numbers("SELECT id FROM photos"), [of[1]]);
        drop(web);
        drop_shop(&gone);
    }
}
