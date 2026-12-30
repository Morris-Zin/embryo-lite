//! Photos of goods, vouchers and payments.
//!
//! A photo can show a customer's name, so knowing its number is not enough: whoever asks must
//! be allowed to see something that it belongs to. Every photo is sent once and never changes.
//! It waits until a voucher names it, and one that nothing names is deleted after a month.
//! The face of a sign-in is deleted after three months.
//!
//! The pictures are in the database, so a standby has them too. Backups copy them as files,
//! because writing all of them into every backup would take longer each night. See `ops`.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, VARY, X_CONTENT_TYPE_OPTIONS};
use axum::response::{IntoResponse, Response};
use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::{DynamicImage, ImageDecoder};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, Params, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::new_books;
use crate::old_records;
use crate::rights::Right;
use crate::sales::checked_date;

/// Bytes of one photo. An app makes photos smaller before it sends them.
pub const MAX_PHOTO: usize = 1_536 * 1024;
/// Photos that arrive at the same time. They stay in memory until they are complete.
pub const ARRIVING: usize = 12;
/// Of these, how many one person may send. A bad line must not hold up the other shops.
const FROM_ONE: usize = 4;
/// Reading a photo needs three bytes for each of these.
const MOST_PIXELS: u64 = 8_400_000;
const LONGEST_SIDE: u32 = 4096;
/// The longest side of the small one, for lists.
const SMALL: u32 = 360;
/// Photos of one voucher.
const MOST: usize = 20;
/// Things in one question about how many photos they have.
const COUNTED: usize = 200;
const WAITING_DAYS: i64 = 30;
/// How long the face of a sign-in is kept.
const FACES_KEPT: &str = "3 months";
/// Photos in one part of the list of all of them, and how many are looked at for it.
const PAGE: usize = 60;
const LOOKED_AT: i64 = 400;

/// Photos do not change.
const KEEP: &str = "private, max-age=86400, immutable";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Product,
    Sale,
    Receipt,
    Return,
    Purchase,
    PurchaseReturn,
    SupplierPayment,
    Expense,
    CashMove,
    Transfer,
    Arrival,
    Owed,
    Order,
    NewBook,
    Delivery,
    StockCheck,
    Attendance,
    LateScan,
    LateEntry,
    Person,
    OldRecord,
    NotedPayment,
    SignIn,
}

/// Whose vouchers somebody sees.
enum Whose {
    /// Everyone's.
    All,
    /// Their own, or everyone's with the right to see all vouchers.
    Own,
    /// The same, but everyone's also shows costs.
    OwnCosts,
}

struct Rule {
    kind: Kind,
    name: &'static str,
    table: &'static str,
    /// Needed to see it. Any one of these.
    rights: &'static [Right],
    whose: Whose,
    /// The day that has to be within the shop's history, or NULL for things that do not age.
    day: &'static str,
    /// Another shop that sees it, whoever made it.
    other_shop: &'static str,
    /// What the list of all photos calls it.
    title: &'static str,
}

const fn voucher(kind: Kind, name: &'static str, table: &'static str, whose: Whose) -> Rule {
    Rule {
        kind,
        name,
        table,
        rights: &[],
        whose,
        day: "v.business_date",
        other_shop: "NULL",
        title: "v.number",
    }
}

const fn work(
    kind: Kind,
    name: &'static str,
    table: &'static str,
    right: &'static [Right],
) -> Rule {
    Rule {
        kind,
        name,
        table,
        rights: right,
        whose: Whose::All,
        day: "v.business_date",
        other_shop: "NULL",
        title: "v.note",
    }
}

/// Every kind in the order of `Kind`.
const RULES: &[Rule] = &[
    Rule {
        kind: Kind::Product,
        name: "product",
        table: "products",
        rights: &[],
        whose: Whose::All,
        day: "NULL",
        other_shop: "NULL",
        title: "v.name",
    },
    voucher(Kind::Sale, "sale", "sales", Whose::Own),
    voucher(Kind::Receipt, "receipt", "receipts", Whose::Own),
    voucher(Kind::Return, "return", "sale_returns", Whose::Own),
    voucher(Kind::Purchase, "purchase", "purchases", Whose::OwnCosts),
    voucher(
        Kind::PurchaseReturn,
        "purchase_return",
        "purchase_returns",
        Whose::OwnCosts,
    ),
    voucher(
        Kind::SupplierPayment,
        "supplier_payment",
        "supplier_payments",
        Whose::OwnCosts,
    ),
    voucher(Kind::Expense, "expense", "expenses", Whose::Own),
    Rule {
        rights: &[Right::MoveCash],
        other_shop: "CASE WHEN v.from_shop_id IS NOT NULL THEN v.to_shop_id END",
        ..voucher(Kind::CashMove, "cash_move", "cash_moves", Whose::Own)
    },
    Rule {
        rights: &[Right::Transfer],
        // It does not age while something is still done with it.
        day: "CASE WHEN NOT EXISTS (SELECT 1 FROM transfer_lines l WHERE l.transfer_id = v.id
                       AND (l.left_qty > 0 OR l.counted_qty > l.received_qty + l.ignored_qty))
                   THEN GREATEST(v.business_date, v.last_date) END",
        other_shop: "v.to_shop_id",
        ..voucher(Kind::Transfer, "transfer", "transfers", Whose::All)
    },
    Rule {
        day: "CASE WHEN v.purchase_id IS NOT NULL OR v.cancelled_reason IS NOT NULL
                   THEN v.business_date END",
        ..work(Kind::Arrival, "arrival", "arrivals", &[Right::ReceiveGoods])
    },
    Rule {
        day: "CASE WHEN v.delivered_at IS NOT NULL OR v.cancelled_reason IS NOT NULL
                   THEN v.business_date END",
        ..work(Kind::Owed, "owed", "owed_goods", &[Right::ReceiveGoods])
    },
    Rule {
        // While it is open, nobody has finished with it.
        day: "v.closed_on",
        ..work(Kind::Order, "order", "orders", &[Right::HandleOrders])
    },
    Rule {
        // As long as the book is shown.
        day: "v.closed_on",
        title: "v.name",
        ..work(
            Kind::NewBook,
            "new_book",
            "new_books",
            &new_books::SEEN_WITH,
        )
    },
    Rule {
        day: "CASE WHEN v.delivered_at IS NOT NULL OR v.cancelled_reason IS NOT NULL
                   THEN v.business_date END",
        ..work(
            Kind::Delivery,
            "delivery",
            "deliveries",
            &[Right::HandleOrders],
        )
    },
    work(
        Kind::StockCheck,
        "stock_check",
        "stock_checks",
        &[Right::CheckStock],
    ),
    Rule {
        day: "(SELECT a.business_date FROM attendance a WHERE a.id = v.attendance_id)",
        // They may leave in another shop than the one where they came.
        other_shop: "(SELECT a.shop_id FROM attendance a WHERE a.id = v.attendance_id)",
        title: "(SELECT p.name FROM people p JOIN attendance a ON a.person_id = p.id
                 WHERE a.id = v.attendance_id)",
        ..work(
            Kind::Attendance,
            "attendance",
            "attendance_events",
            &[Right::ManagePeople],
        )
    },
    Rule {
        // The day it arrived here.
        day: "(to_timestamp(v.created_at) AT TIME ZONE 'Asia/Yangon')::DATE",
        title: "(SELECT p.name FROM people p WHERE p.id = v.person_id)",
        ..work(
            Kind::LateScan,
            "late_scan",
            "late_scans",
            &[Right::ManagePeople],
        )
    },
    work(Kind::LateEntry, "late_entry", "late_entries", &[]),
    Rule {
        kind: Kind::Person,
        name: "person",
        table: "people",
        // Whoever scans a badge compares the face. People come to work in any shop.
        rights: &[Right::RecordAttendance, Right::ManagePeople],
        whose: Whose::All,
        day: "NULL",
        other_shop: "NULL",
        title: "v.name",
    },
    // Whoever may see the record, which its kind decides. See `old_records`.
    Rule {
        title: "v.title",
        ..work(
            Kind::OldRecord,
            "old_record",
            "old_records",
            &[Right::SeeAllVouchers],
        )
    },
    work(
        Kind::NotedPayment,
        "noted_payment",
        "noted_payments",
        &[Right::CollectDebts],
    ),
    // The face of whoever signed in with a card, by the line of the history. Only the owner.
    Rule {
        day: "NULL",
        title: "v.about",
        ..work(Kind::SignIn, "sign_in", "activity", &[])
    },
];

/// Something that has photos, as far as this person may see it.
struct Thing {
    kind: Kind,
    id: i64,
    /// Empty for what all shops share.
    shop: Option<i64>,
    day: Option<String>,
    title: String,
}

impl Kind {
    fn named(name: &str) -> ApiResult<Self> {
        (RULES.iter().find(|rule| rule.name == name))
            .map(|rule| rule.kind)
            .ok_or_else(|| ApiError::invalid("unknown_kind"))
    }

    fn rule(self) -> &'static Rule {
        &RULES[self as usize]
    }

    fn everywhere(self) -> bool {
        matches!(self, Self::Product | Self::Person)
    }

    fn load(self, db: &Connection, id: i64) -> ApiResult<(Thing, Option<i64>, Option<i64>)> {
        let rule = self.rule();
        let maker = match self {
            Self::Product | Self::Person | Self::OldRecord => "NULL",
            _ => "v.user_id",
        };
        let shop = match self {
            Self::Product => "NULL",
            _ => "v.shop_id",
        };
        let sql = format!(
            "SELECT {shop}::BIGINT, ({})::BIGINT, {maker}::BIGINT, ({})::DATE, {}
             FROM {} v WHERE v.id = $1",
            rule.other_shop, rule.day, rule.title, rule.table
        );
        db.query_opt(&sql, [id], |row| {
            let thing = Thing {
                kind: self,
                id,
                shop: row.get(0)?,
                day: row.get(3)?,
                title: row.get::<Option<String>>(4)?.unwrap_or_default(),
            };
            Ok((thing, row.get(1)?, row.get(2)?))
        })?
        .ok_or_else(ApiError::not_found)
    }

    /// The thing, if this person may see it. Otherwise it is "not found", as in its own list.
    fn seen(self, db: &Connection, session: &Session, id: i64) -> ApiResult<Thing> {
        if self == Self::LateEntry {
            session.require_owner()?;
        }
        if self == Self::NotedPayment && session.agent.is_some() {
            return Err(ApiError::forbidden());
        }
        if self == Self::SignIn {
            session.require_owner()?;
            if session.agent.is_some() {
                return Err(ApiError::forbidden());
            }
        }
        let rule = self.rule();
        if let [first, ..] = rule.rights
            && !rule.rights.iter().any(|right| session.may(*right))
        {
            return Err(ApiError::missing_right(first.name()));
        }
        // Several people use the shop's phones, and see what was spent and came in today.
        let todays = session.phone && matches!(self, Self::Expense | Self::NotedPayment);
        if session.phone && self == Self::Expense {
            session.require(Right::EnterExpenses)?;
        }
        let (thing, other_shop, maker) = self.load(db, id)?;
        if self == Self::OldRecord {
            old_records::check_seen(db, session, id)?;
            return Ok(thing);
        }
        if self.everywhere() {
            return Ok(thing);
        }
        let shop = [thing.shop, other_shop]
            .into_iter()
            .flatten()
            .find(|shop| session.readable_shop(Some(*shop)).is_ok())
            .ok_or_else(ApiError::not_found)?;
        let everyones = match rule.whose {
            _ if other_shop == Some(shop) || todays => true,
            Whose::All => true,
            Whose::Own => session.may(Right::SeeAllVouchers),
            Whose::OwnCosts => session.may(Right::SeeAllVouchers) && session.may(Right::SeeCosts),
        };
        if !everyones && maker != Some(session.user_id) {
            return Err(ApiError::not_found());
        }
        let from = match todays {
            true => clock::text(clock::today()),
            false => session.earliest_visible(db, shop)?,
        };
        if let Some(day) = &thing.day
            && *day < from
        {
            return Err(ApiError::not_found());
        }
        Ok(thing)
    }

    /// The thing, if this person may add a photo to it later.
    fn open_to(self, db: &Connection, session: &Session, id: i64) -> ApiResult<Thing> {
        match self {
            Self::LateEntry => return Err(ApiError::not_found()),
            Self::NotedPayment => return Err(ApiError::forbidden()),
            Self::Product => session.require(Right::ChangePrices)?,
            Self::Person => session.require(Right::ManagePeople)?,
            Self::NewBook => new_books::require_any(session)?,
            // Nobody changes what the program before said.
            Self::OldRecord => return Err(ApiError::not_found()),
            // Taken by the sign-in itself, or not at all.
            Self::SignIn => return Err(ApiError::not_found()),
            // Whoever scans may not see the list of who came when, but the camera belongs to
            // the scan.
            Self::Attendance | Self::LateScan if !session.may(Right::ManagePeople) => {
                session.require(Right::RecordAttendance)?;
                let (thing, _, maker) = self.load(db, id)?;
                let now = thing.day.as_deref() >= Some(&*clock::window_start(2));
                return match now
                    && maker == Some(session.user_id)
                    && thing.shop == session.shop().ok()
                {
                    true => Ok(thing),
                    false => Err(ApiError::not_found()),
                };
            }
            // Its phone sees what others spent, and adds nothing to it.
            Self::Expense if session.phone => {
                let (_, _, maker) = self.load(db, id)?;
                if maker != Some(session.user_id) {
                    return Err(ApiError::not_found());
                }
            }
            _ => {}
        }
        self.seen(db, session, id)
    }
}

/// How many photos each person is sending now.
#[derive(Clone, Default)]
pub struct Senders(Arc<Mutex<HashMap<i64, usize>>>);

struct Sending {
    senders: Senders,
    user: i64,
}

impl Senders {
    fn enter(&self, user: i64) -> Option<Sending> {
        let mut now = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let sending = now.entry(user).or_default();
        if *sending >= FROM_ONE {
            return None;
        }
        *sending += 1;
        Some(Sending {
            senders: self.clone(),
            user,
        })
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        let mut now = (self.senders.0.lock()).unwrap_or_else(PoisonError::into_inner);
        if let Some(sending) = now.get_mut(&self.user) {
            *sending -= 1;
            if *sending == 0 {
                now.remove(&self.user);
            }
        }
    }
}

/// Which thing a request is about.
#[derive(Deserialize)]
pub struct Of {
    r#for: Option<String>,
    of: Option<i64>,
}

impl Of {
    fn thing(&self) -> ApiResult<Option<(Kind, i64)>> {
        match (&self.r#for, self.of) {
            (Some(kind), Some(id)) => Ok(Some((Kind::named(kind)?, id))),
            (None, None) => Ok(None),
            _ => Err(ApiError::invalid("invalid_request")),
        }
    }

    fn required(&self) -> ApiResult<(Kind, i64)> {
        self.thing()?
            .ok_or_else(|| ApiError::invalid("invalid_request"))
    }
}

/// A photo that has been looked at.
pub struct Picture {
    whole: Bytes,
    small: Vec<u8>,
    width: i64,
    height: i64,
    hash: String,
}

impl Picture {
    pub fn read(whole: Bytes) -> ApiResult<Self> {
        let (width, height, small) =
            shrink(&whole).ok_or_else(|| ApiError::invalid("invalid_photo"))?;
        Ok(Self {
            hash: hex::encode(Sha256::digest(&whole)),
            whole,
            small,
            width: width.into(),
            height: height.into(),
        })
    }
}

/// Every JPEG ends with these. One that was cut off would still be read, and be grey below.
const END: [u8; 2] = [0xff, 0xd9];

/// The size of a JPEG and a small copy of it. `None` for anything else, for a part of one, and
/// for one that would need too much memory.
pub fn shrink(whole: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if !whole.ends_with(&END) {
        return None;
    }
    let decoder = JpegDecoder::new(Cursor::new(whole)).ok()?;
    let (width, height) = decoder.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 || pixels > MOST_PIXELS || width.max(height) > LONGEST_SIDE {
        return None;
    }
    let photo = DynamicImage::from_decoder(decoder).ok()?;
    let small = match width.max(height) > SMALL {
        true => photo.thumbnail(SMALL, SMALL).into_rgb8(),
        false => photo.into_rgb8(),
    };
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 78);
    encoder.encode_image(&small).ok()?;
    Some((width, height, bytes))
}

/// Takes a photo in. With `for` and `of` it belongs to that thing at once, otherwise it waits
/// for a voucher that names it. Sent again after a lost answer, it is still there once.
pub async fn add(
    State(app): State<App>,
    session: Session,
    Query(of): Query<Of>,
    request: Request,
) -> ApiResult<Json<Value>> {
    let thing = of.thing()?;
    let of_picture = (request.headers().get(CONTENT_TYPE)).is_some_and(|kind| kind == "image/jpeg");
    if !of_picture {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "jpeg_only",
        ));
    }
    let picture = {
        let _from = app
            .photos_from
            .enter(session.user_id)
            .ok_or_else(ApiError::busy)?;
        let _place = app
            .photos_arriving
            .try_acquire()
            .map_err(|_| ApiError::busy())?;
        let whole =
            Bytes::from_request(request, &())
                .await
                .map_err(|error| match error.status() {
                    StatusCode::PAYLOAD_TOO_LARGE => {
                        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large")
                    }
                    _ => ApiError::invalid("invalid_request"),
                })?;
        // One at a time, so that photos never take more than one core and little memory.
        let turn = (app.photo_turn.clone().acquire_owned().await).map_err(ApiError::internal)?;
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            Picture::read(whole)
        })
        .await
        .map_err(ApiError::internal)??
    };
    let id = new_number()?;
    let shown = app
        .write_as(session, move |db, session| {
            let id = keep(db, session, id, &picture)?;
            // One that waits is told of with the voucher that it is for.
            let (mut new, mut shop) = (0, None);
            if let Some((kind, of)) = thing {
                let mut thing = kind.open_to(db, session, of)?;
                // A manager may have agreed before the photo came.
                if kind == Kind::LateScan
                    && let Some(event) = db.query_one(
                        "SELECT event_id FROM late_scans WHERE id = $1 FOR UPDATE",
                        [of],
                        |row| row.get::<Option<i64>>(0),
                    )?
                {
                    thing = Kind::Attendance.load(db, event)?.0;
                }
                new = link(db, session, &thing, &[id])?;
                shop = thing.shop;
            }
            match thing.filter(|_| new > 0) {
                None => activity::nothing_new(db),
                Some((kind, of)) => Did::new("photo")
                    .of(of)
                    .at(shop)
                    .with("of", kind.rule().name)
                    .save(db, session)?,
            }
            Ok(json!({ "id": id, "width": picture.width, "height": picture.height }))
        })
        .await?;
    forget_unused(&app).await;
    Ok(Json(shown))
}

/// Exact in every language, and nobody can guess another one.
fn new_number() -> ApiResult<i64> {
    let mut number = [0; 8];
    getrandom::fill(&mut number).map_err(ApiError::internal)?;
    i64::try_from(u64::from_le_bytes(number) >> 11).map_err(ApiError::internal)
}

fn keep(db: &Connection, session: &Session, id: i64, picture: &Picture) -> ApiResult<i64> {
    let added = db.execute(
        "INSERT INTO photos (id, shop_id, user_id, created_at, width, height, bytes, hash)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (user_id, hash) DO NOTHING",
        params![
            id,
            session.shop().ok(),
            session.user_id,
            clock::now(),
            picture.width,
            picture.height,
            picture.whole.len() as i64,
            picture.hash
        ],
    )?;
    let id = if added == 0 {
        // Begins to wait anew, so that it is not deleted right after this.
        let known = db.query_opt(
            "UPDATE photos SET created_at = CASE WHEN waiting THEN $3 ELSE created_at END,
                               shop_id = CASE WHEN waiting THEN $4 ELSE shop_id END
             WHERE user_id = $1 AND hash = $2 RETURNING id",
            params![
                session.user_id,
                picture.hash,
                clock::now(),
                session.shop().ok()
            ],
            |row| row.get(0),
        )?;
        // Unused for a month, and deleted this very moment.
        known.ok_or_else(ApiError::busy)?
    } else {
        id
    };
    // After a backup was put back, a photo can be known without its picture.
    db.execute(
        "INSERT INTO photo_files (photo_id, small, whole) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
        params![id, &picture.small[..], &picture.whole[..]],
    )?;
    Ok(id)
}

/// Deletes what nobody used. The photo that was just sent is safe already, so trouble here is
/// no reason to refuse it.
async fn forget_unused(app: &App) {
    let before = clock::now() - WAITING_DAYS * 24 * 60 * 60;
    let _ = app
        .db
        .write(move |db| {
            Ok(db.execute(
                "DELETE FROM photos WHERE id IN (SELECT id FROM photos
                     WHERE waiting AND created_at < $1 LIMIT 20 FOR UPDATE SKIP LOCKED)",
                [before],
            )?)
        })
        .await;
}

/// Deletes the faces of sign-ins from before three months, up to 20 at a time, and gives how many
/// those were. The line of the history stays. A picture that belongs to something else too is
/// kept there.
pub fn forget_faces(db: &Connection) -> ApiResult<u64> {
    let old = format!(
        "SELECT id, photo_id FROM (SELECT id, photo_id, added_at FROM photo_links
             WHERE kind = 'sign_in' ORDER BY of_id LIMIT 20) first
         WHERE added_at < EXTRACT(EPOCH FROM to_timestamp($1::BIGINT) - INTERVAL '{FACES_KEPT}')"
    );
    delete_faces(db, &old, [clock::now()])
}

/// The same for faces whose picture is gone, because backups leave them out.
pub fn forget_lost_faces(db: &Connection) -> ApiResult<u64> {
    let lost = "SELECT id, photo_id FROM photo_links l WHERE kind = 'sign_in'
        AND NOT EXISTS (SELECT 1 FROM photo_files f WHERE f.photo_id = l.photo_id)";
    delete_faces(db, lost, ())
}

fn delete_faces(db: &Connection, which: &str, values: impl Params) -> ApiResult<u64> {
    // If somebody uses the picture for something else at this moment, the link of that refuses
    // this as a whole, and the next time finds it.
    let sql = format!(
        "WITH old AS MATERIALIZED ({which}),
              links AS (DELETE FROM photo_links WHERE id IN (SELECT id FROM old)),
              photos AS (DELETE FROM photos WHERE id IN (SELECT photo_id FROM old)
                  AND NOT EXISTS (SELECT 1 FROM photo_links l
                      WHERE l.photo_id = photos.id AND l.id NOT IN (SELECT id FROM old)))
         SELECT COUNT(*) FROM old"
    );
    let gone: i64 = db.query_one(&sql, values, |row| row.get(0))?;
    Ok(gone.unsigned_abs())
}

/// Keeps a photo of the program that was used before, on the day of what it belongs to. Gives 0
/// if it is there already.
pub fn carry(
    db: &Connection,
    owner: &Session,
    kind: Kind,
    of: i64,
    picture: &Picture,
) -> ApiResult<u64> {
    let (thing, ..) = kind.load(db, of)?;
    lock::photos_of(db, kind.rule().name, of)?;
    // One that somebody took off here since does not come back.
    let known = db.exists(
        "SELECT 1 FROM photo_links l JOIN photos p ON p.id = l.photo_id
         WHERE l.kind = $1 AND l.of_id = $2 AND p.hash = $3",
        params![kind.rule().name, of, picture.hash],
    )?;
    // A person has one face, the newest. The one they got here must not give way to an old one.
    if known || kind == Kind::Person && linked(db, kind, of)? > 0 {
        return Ok(0);
    }
    // Whoever brings many in goes on after a refusal, so this one has saved nothing by then.
    if kind != Kind::OldRecord && linked(db, kind, of)? >= MOST as i64 {
        return Err(ApiError::invalid("too_many_photos"));
    }
    let photo = keep(db, owner, new_number()?, picture)?;
    link(db, owner, &thing, &[photo])?;
    db.execute(
        &format!(
            "UPDATE photo_links l SET business_date = v.business_date FROM ({}) v
             WHERE l.kind = $1 AND l.of_id = $2 AND l.photo_id = $3 AND v.business_date IS NOT NULL",
            match kind {
                Kind::Person => "SELECT joined AS business_date FROM people WHERE id = $2".to_owned(),
                Kind::Attendance => "SELECT a.business_date FROM attendance a
                     JOIN attendance_events e ON e.attendance_id = a.id WHERE e.id = $2"
                    .to_owned(),
                _ => format!("SELECT business_date FROM {} WHERE id = $2", kind.rule().table),
            }
        ),
        params![kind.rule().name, of, photo],
    )?;
    Ok(1)
}

/// Says that waiting photos belong to a voucher that is being saved. Whoever saves it has the
/// right to. Nobody can name somebody else's photo to see it: only one that waits in the same
/// shop, whose number no list shows.
pub fn attach(
    db: &Connection,
    session: &Session,
    kind: Kind,
    id: i64,
    photos: &[i64],
) -> ApiResult<()> {
    if photos.is_empty() {
        return Ok(());
    }
    let (thing, _, _) = kind.load(db, id)?;
    link(db, session, &thing, photos).map(drop)
}

/// The same for a voucher whose number is known and whose `id` nobody has asked for yet.
pub fn attach_to_number(
    db: &Connection,
    session: &Session,
    kind: Kind,
    number: &str,
    photos: &[i64],
) -> ApiResult<()> {
    if photos.is_empty() {
        return Ok(());
    }
    let sql = format!("SELECT id FROM {} WHERE number = $1", kind.rule().table);
    let id = db.query_one(&sql, [number], |row| row.get(0))?;
    attach(db, session, kind, id, photos)
}

/// Keeps the face of whoever is signing in with a card, and says so in the line that `did` is.
pub fn signed_in(db: &Connection, session: &Session, did: Did, face: &Picture) -> ApiResult<()> {
    let photo = keep(db, session, new_number()?, face)?;
    did.with("photo", photo).save(db, session)?;
    let line = activity::last_line(db)?;
    attach(db, session, Kind::SignIn, line, &[photo])
}

/// How many photos it has.
fn linked(db: &Connection, kind: Kind, id: i64) -> ApiResult<i64> {
    db.query_one(
        "SELECT COUNT(*) FROM photo_links WHERE kind = $1 AND of_id = $2 AND removed_at IS NULL",
        params![kind.rule().name, id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Gives how many of them did not belong to it yet.
fn link(db: &Connection, session: &Session, thing: &Thing, photos: &[i64]) -> ApiResult<u64> {
    let photos = &once(photos);
    if photos.len() > MOST {
        return Err(ApiError::invalid("too_many_photos"));
    }
    let rule = thing.kind.rule();
    if thing.kind == Kind::Product {
        lock::product_list(db)?;
    }
    lock::photos_of(db, rule.name, thing.id)?;
    // In one order, so that two vouchers with the same photos never wait for each other.
    let mut sorted = photos.to_vec();
    sorted.sort_unstable();
    for photo in sorted {
        // From now on nobody deletes it.
        let known = db.execute(
            "UPDATE photos SET waiting = false
             WHERE id = $1 AND (user_id = $2 OR ((waiting OR $4) AND shop_id = $3))",
            params![
                photo,
                session.user_id,
                session.shop().ok(),
                thing.kind == Kind::NotedPayment
            ],
        )?;
        if known == 0 {
            return Err(ApiError::invalid("unknown_photo").with(json!({ "photo_id": photo })));
        }
    }
    // An uploader can usually reuse a photo. Keep payment evidence in its own shop,
    // even if another request waited for the same photo above.
    if thing.kind != Kind::NotedPayment
        && db.exists(
            "SELECT 1 FROM noted_payments WHERE photo_id = ANY($1) LIMIT 1",
            params![photos],
        )?
    {
        return Err(ApiError::invalid("unknown_photo"));
    }
    // One that was taken off and comes back says who brought it back.
    let new = db.execute(
        "INSERT INTO photo_links (photo_id, kind, of_id, shop_id, business_date, added_at, added_by)
         SELECT photo, $2, $3, $4, $5, $6, $7
         FROM UNNEST($1::BIGINT[]) WITH ORDINALITY AS p(photo, place) ORDER BY place
         ON CONFLICT (kind, of_id, photo_id) DO UPDATE
             SET removed_at = NULL, removed_by = NULL, added_at = EXCLUDED.added_at,
                 added_by = EXCLUDED.added_by, business_date = EXCLUDED.business_date
             WHERE photo_links.removed_at IS NOT NULL",
        params![
            photos,
            rule.name,
            thing.id,
            thing.shop,
            clock::text(clock::today()),
            clock::now(),
            session.user_id
        ],
    )?;
    // Nobody can add to an old record, so all that it had comes along.
    if thing.kind != Kind::OldRecord && linked(db, thing.kind, thing.id)? > MOST as i64 {
        return Err(ApiError::invalid("too_many_photos"));
    }
    let mut first = 0;
    if thing.kind == Kind::Product {
        first = db.execute(
            "UPDATE products SET photo_url = $2 WHERE id = $1 AND photo_url IS NULL",
            params![thing.id, address(photos[0])],
        )?;
    }
    Ok(new.max(first))
}

/// Somebody may pick the same picture twice, and it has one number then.
fn once(photos: &[i64]) -> Vec<i64> {
    let mut each = Vec::with_capacity(photos.len());
    for photo in photos {
        if !each.contains(photo) {
            each.push(*photo);
        }
    }
    each
}

/// What a product says about the photo that stands for it, when it is kept here.
fn address(photo: i64) -> String {
    format!("photos/{photo}")
}

/// Whether a product may say this about its photo.
pub fn is_address(text: &str) -> bool {
    let number = text.strip_prefix("photos/");
    number.is_some_and(|number| {
        (1..=16).contains(&number.len()) && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// A corrected voucher shows the same paper as the one it replaces.
pub fn replaced(db: &Connection, kind: Kind, old: i64, new: i64) -> ApiResult<()> {
    db.execute(
        "INSERT INTO photo_links (photo_id, kind, of_id, shop_id, business_date, added_at, added_by)
         SELECT photo_id, kind, $3, shop_id, business_date, added_at, added_by FROM photo_links
         WHERE kind = $1 AND of_id = $2 AND removed_at IS NULL ORDER BY id
         ON CONFLICT DO NOTHING",
        params![kind.rule().name, old, new],
    )?;
    Ok(())
}

/// What became something else takes its photos along.
pub fn moved(db: &Connection, from: (Kind, i64), to: (Kind, i64)) -> ApiResult<()> {
    let (thing, ..) = to.0.load(db, to.1)?;
    db.execute(
        "UPDATE photo_links SET kind = $3, of_id = $4, shop_id = $5
         WHERE kind = $1 AND of_id = $2",
        params![
            from.0.rule().name,
            from.1,
            to.0.rule().name,
            to.1,
            thing.shop
        ],
    )?;
    Ok(())
}

const SHOWN: &str = "SELECT l.id AS link_id, l.photo_id AS id, l.kind AS \"for\", l.of_id AS \"of\",
        p.width, p.height, p.bytes, l.shop_id, l.added_at, a.username AS added_by,
        l.removed_at, r.username AS removed_by, l.added_by = $1 AND l.business_date = $2 AS own_today
    FROM photo_links l JOIN photos p ON p.id = l.photo_id JOIN users a ON a.id = l.added_by
    LEFT JOIN users r ON r.id = l.removed_by";

fn show(mut row: Value, session: &Session) -> Value {
    if let Some(fields) = row.as_object_mut() {
        let own = fields.remove("own_today") == Some(json!(true));
        fields.remove("link_id");
        let kind = fields["for"]
            .as_str()
            .and_then(|name| Kind::named(name).ok());
        let may = match kind {
            Some(Kind::Product) => session.may(Right::ChangePrices),
            Some(Kind::Person) => session.may(Right::ManagePeople),
            Some(Kind::OldRecord | Kind::NotedPayment | Kind::SignIn) => false,
            _ => own || session.is_owner(),
        };
        let there = fields["removed_at"].is_null();
        fields.insert("may_remove".into(), json!(may && there));
        if there {
            fields.remove("removed_at");
            fields.remove("removed_by");
        }
    }
    row
}

/// The photos of one thing, in the order they were added. A payment also shows those of its
/// sale, because a customer's proof is mostly taken while selling. The owner also sees what
/// was taken off.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(of): Query<Of>,
) -> ApiResult<Json<Value>> {
    let (kind, id) = of.required()?;
    let of_phones = [Kind::Arrival, Kind::Owed, Kind::Expense, Kind::NotedPayment];
    if session.phone && !of_phones.contains(&kind) {
        return Err(ApiError::forbidden());
    }
    app.db
        .read(move |db| {
            let thing = kind.seen(db, &session, id)?;
            let mut things = vec![(thing.kind, thing.id)];
            if kind == Kind::Receipt {
                let sale = "SELECT sale_id FROM receipts WHERE id = $1";
                // None for money that paid what a customer owes, whatever it was for.
                let sale: Option<i64> = db.query_one(sale, [id], |row| row.get(0))?;
                if let Some(sale) = sale
                    && Kind::Sale.seen(db, &session, sale).is_ok()
                {
                    things.push((Kind::Sale, sale));
                }
            }
            let mut photos = Vec::new();
            for (kind, id) in things {
                let sql = format!(
                    "{SHOWN} WHERE l.kind = $3 AND l.of_id = $4 AND ($5 OR l.removed_at IS NULL)
                     ORDER BY l.id"
                );
                let today = clock::text(clock::today());
                let name = kind.rule().name;
                photos.extend(db.query(
                    &sql,
                    params![session.user_id, today, name, id, session.is_owner()],
                    object,
                )?);
            }
            if kind == Kind::Product {
                first_one_first(db, id, &mut photos)?;
            }
            let photos: Vec<Value> = (photos.into_iter())
                .map(|photo| show(photo, &session))
                .collect();
            Ok(Json(json!(photos)))
        })
        .await
}

fn first_one_first(db: &Connection, product: i64, photos: &mut [Value]) -> ApiResult<()> {
    let sql = "SELECT photo_url FROM products WHERE id = $1";
    let first: Option<String> = db.query_one(sql, [product], |row| row.get(0))?;
    for photo in photos.iter_mut() {
        let its = photo["id"].as_i64().map(address);
        photo["first"] = json!(its.is_some() && its == first);
    }
    photos.sort_by_key(|photo| photo["first"] != json!(true));
    Ok(())
}

#[derive(Deserialize)]
pub struct Several {
    r#for: String,
    /// Numbers with commas between.
    of: String,
}

/// How many photos each of these has, for a mark in a list. What has none is left out, and so
/// is what this person may not see.
pub async fn counts(
    State(app): State<App>,
    session: Session,
    Query(several): Query<Several>,
) -> ApiResult<Json<Value>> {
    let kind = Kind::named(&several.r#for)?;
    let ids: Option<Vec<i64>> = (several.of.split(',')).map(|id| id.parse().ok()).collect();
    let ids = ids
        .filter(|ids| ids.len() <= COUNTED)
        .ok_or_else(|| ApiError::invalid("invalid_request"))?;
    app.db
        .read(move |db| {
            let counts: Vec<(i64, i64)> = db.query(
                "SELECT of_id, COUNT(*) FROM photo_links
                 WHERE kind = $1 AND of_id = ANY($2) AND removed_at IS NULL GROUP BY of_id",
                params![kind.rule().name, &ids[..]],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let mut seen = Map::new();
            for (id, count) in counts {
                match kind.seen(db, &session, id) {
                    Ok(_) => {
                        seen.insert(id.to_string(), json!(count));
                    }
                    Err(error) if error.status.is_client_error() => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(Json(Value::Object(seen)))
        })
        .await
}

#[derive(Deserialize)]
pub struct Recent {
    r#for: Option<String>,
    shop_id: Option<i64>,
    from: Option<String>,
    to: Option<String>,
    /// Where the last part ended.
    before: Option<i64>,
}

/// All photos that this person may see, the newest first, with what each belongs to.
pub async fn recent(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Recent>,
) -> ApiResult<Json<Value>> {
    let kind = filter.r#for.as_deref().map(Kind::named).transpose()?;
    app.db
        .report(move |db| {
            // The owner sees every shop unless they name one.
            let shop = match (filter.shop_id, session.is_owner()) {
                (None, true) => None,
                (named, _) => Some(session.readable_shop(named)?),
            };
            let from = checked_date(filter.from.as_deref(), "0001-01-01".to_owned())?;
            let to = checked_date(filter.to.as_deref(), "9999-12-31".to_owned())?;
            let sql = format!(
                "{SHOWN} WHERE l.removed_at IS NULL AND l.id < $3
                   AND (l.kind = $4 OR $4::TEXT IS NULL AND l.kind NOT IN ('old_record', 'sign_in'))
                   AND ($5::BIGINT IS NULL OR l.shop_id = $5 OR l.kind = 'product'
                        OR l.kind = 'transfer' AND EXISTS (SELECT 1 FROM transfers t
                               WHERE t.id = l.of_id AND t.to_shop_id = $5)
                        OR l.kind = 'cash_move' AND EXISTS (SELECT 1 FROM cash_moves c
                               WHERE c.id = l.of_id AND c.to_shop_id = $5))
                   AND l.business_date BETWEEN $6 AND $7
                 ORDER BY l.id DESC LIMIT {LOOKED_AT}"
            );
            let links: Vec<Value> = db.query(
                &sql,
                params![
                    session.user_id,
                    clock::text(clock::today()),
                    filter.before.unwrap_or(i64::MAX),
                    kind.map(|kind| kind.rule().name),
                    shop,
                    from,
                    to
                ],
                object,
            )?;
            let all = links.len() < LOOKED_AT as usize;
            let mut photos = Vec::new();
            let mut last = None;
            let mut rest = links.into_iter();
            for link in rest.by_ref() {
                last = link["link_id"].as_i64();
                let (Some(name), Some(of)) = (link["for"].as_str(), link["of"].as_i64()) else {
                    continue;
                };
                match Kind::named(name)?.seen(db, &session, of) {
                    Ok(thing) => {
                        let mut photo = show(link, &session);
                        photo["title"] = json!(thing.title);
                        photos.push(photo);
                    }
                    Err(error) if error.status.is_client_error() => {}
                    Err(error) => return Err(error),
                }
                if photos.len() == PAGE {
                    break;
                }
            }
            let more = !all || rest.next().is_some();
            Ok(Json(
                json!({ "photos": photos, "before": last.filter(|_| more) }),
            ))
        })
        .await
}

pub async fn whole(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    picture(app, session, id, "whole").await
}

pub async fn small(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    picture(app, session, id, "small").await
}

async fn picture(app: App, session: Session, id: i64, size: &'static str) -> ApiResult<Response> {
    stored(app, id, size, move |db| may_look(db, &session, id)).await
}

/// Whole, for the program that carries everything over.
pub async fn for_courier(app: App, id: i64) -> ApiResult<Response> {
    stored(app, id, "whole", |_| Ok(())).await
}

async fn stored(
    app: App,
    id: i64,
    size: &'static str,
    allowed: impl Fn(&Connection) -> ApiResult<()> + Send + 'static,
) -> ApiResult<Response> {
    let bytes = app
        .db
        .photo(move |db| {
            allowed(db)?;
            db.query_opt(
                &format!("SELECT {size} FROM photo_files WHERE photo_id = $1"),
                [id],
                |row| row.get::<Vec<u8>>(0),
            )?
            .ok_or_else(ApiError::not_found)
        })
        .await?;
    let headers = [
        (CONTENT_TYPE, "image/jpeg"),
        (CACHE_CONTROL, KEEP),
        (VARY, "authorization"),
        (X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((headers, bytes).into_response())
}

/// Whoever sent it may look at it while it waits. After that it takes a thing that they may
/// see and that it belongs to.
fn may_look(db: &Connection, session: &Session, id: i64) -> ApiResult<()> {
    let waits: Option<bool> = db.query_opt(
        "SELECT waiting AND user_id = $2 FROM photos WHERE id = $1",
        [id, session.user_id],
        |row| row.get(0),
    )?;
    if waits.ok_or_else(ApiError::not_found)? {
        return Ok(());
    }
    let links: Vec<(String, i64)> = db.query(
        "SELECT kind, of_id FROM photo_links
         WHERE photo_id = $1 AND (removed_at IS NULL OR $2)
         ORDER BY shop_id = $3 DESC NULLS LAST, id DESC LIMIT 1000",
        params![id, session.is_owner(), session.shop().ok()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    for (name, of) in links {
        match Kind::named(&name)?.seen(db, session, of) {
            Ok(_) => return Ok(()),
            Err(error) if error.status.is_client_error() => {}
            Err(error) => return Err(error),
        }
    }
    Err(ApiError::not_found())
}

/// Takes a photo off a thing. The photo itself stays, and the owner still sees it there.
pub async fn remove(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Query(of): Query<Of>,
) -> ApiResult<Json<Value>> {
    let (kind, of) = of.required()?;
    app.write_as(session, move |db, session| {
        let thing = kind.seen(db, session, of)?;
        if kind == Kind::NotedPayment {
            return Err(ApiError::forbidden());
        }
        if kind == Kind::Product {
            lock::product_list(db)?;
        }
        let name = kind.rule().name;
        let today = clock::text(clock::today());
        let link: Option<(i64, bool, bool)> = db.query_opt(
            "SELECT id, added_by = $4 AND business_date = $5, removed_at IS NULL
             FROM photo_links WHERE kind = $1 AND of_id = $2 AND photo_id = $3
             FOR NO KEY UPDATE",
            params![name, thing.id, id, session.user_id, today],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let (link, own_today, there) = link.ok_or_else(ApiError::not_found)?;
        match kind {
            Kind::Product => session.require(Right::ChangePrices)?,
            Kind::Person => session.require(Right::ManagePeople)?,
            Kind::OldRecord | Kind::SignIn => return Err(ApiError::not_found()),
            _ if own_today => {}
            _ => session.require_owner()?,
        }
        if there {
            db.execute(
                "UPDATE photo_links SET removed_at = $2, removed_by = $3 WHERE id = $1",
                [link, clock::now(), session.user_id],
            )?;
            Did::new("photo_remove")
                .of(of)
                .at(thing.shop)
                .with("of", name)
                .save(db, session)?;
        } else {
            activity::nothing_new(db);
        }
        if kind == Kind::Product {
            // Another one stands for the product then.
            db.execute(
                "UPDATE products SET photo_url = (
                     SELECT 'photos/' || photo_id FROM photo_links
                     WHERE kind = 'product' AND of_id = $1 AND removed_at IS NULL
                     ORDER BY id LIMIT 1)
                 WHERE id = $1 AND photo_url = $2",
                params![of, address(id)],
            )?;
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// Lets a photo stand for its product in every list.
pub async fn make_first(
    State(app): State<App>,
    session: Session,
    Path((product, id)): Path<(i64, i64)>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::ChangePrices)?;
        lock::product_list(db)?;
        let changed: Option<bool> = db.query_opt(
            "UPDATE products SET photo_url = $3 WHERE id = $1 AND EXISTS (
                 SELECT 1 FROM photo_links WHERE kind = 'product' AND of_id = $1
                   AND photo_id = $2 AND removed_at IS NULL)
             RETURNING new.photo_url IS DISTINCT FROM old.photo_url",
            params![product, id, address(id)],
            |row| row.get(0),
        )?;
        match changed.ok_or_else(ApiError::not_found)? {
            false => activity::nothing_new(db),
            true => Did::new("photo_first")
                .of(product)
                .called(Name::Product(product))
                .save(db, session)?,
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        let photo = image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]));
        JpegEncoder::new(&mut bytes).encode_image(&photo).unwrap();
        bytes
    }

    #[test]
    fn rules_are_in_the_order_of_the_kinds() {
        for (place, rule) in RULES.iter().enumerate() {
            assert_eq!(rule.kind as usize, place, "{}", rule.name);
        }
    }

    #[test]
    fn a_photo_is_made_small_and_anything_else_is_refused() {
        let (width, height, small) = shrink(&jpeg(1000, 500)).unwrap();
        assert_eq!((width, height), (1000, 500));
        let (width, height, _) = shrink(&small).unwrap();
        assert_eq!((width, height), (360, 180));
        // A small one is not made larger.
        assert_eq!(shrink(&shrink(&jpeg(90, 40)).unwrap().2).unwrap().0, 90);
        assert!(shrink(b"<html>no photo</html>").is_none());
        let cut = jpeg(1000, 500);
        assert!(shrink(&cut[..cut.len() * 9 / 10]).is_none());
        assert!(shrink(&jpeg(4097, 1)).is_none());
        // It says that it is too large to read into memory.
        assert!(shrink(&jpeg(3000, 2900)).is_none());
    }

    #[test]
    fn a_product_names_a_photo_and_nothing_else() {
        assert!(is_address("photos/12"));
        for wrong in ["photos/", "photos/1/small", "photos/-1", "/photos/1", "x"] {
            assert!(!is_address(wrong), "{wrong}");
        }
    }
}
