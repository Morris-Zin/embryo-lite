//! Counting goods on the shelf and comparing them with what should be there.
//!
//! A count changes no stock. The owner corrects a difference with an ordinary stock
//! adjustment, or accepts it. Sales go on meanwhile, so what counts is the difference at the
//! moment of the count, not the number.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{Did, Name};
use crate::admin::{Adjustment, Reason, post_adjustment};
use crate::arrivals::{Filter, NOTE, PHOTO};
use crate::auth::{self, Session};
use crate::clock;
use crate::corrections;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::links;
use crate::money;
use crate::parties::{optional, required};
use crate::people::scanned;
use crate::photos::{self, Kind};
use crate::rights::Right;
use crate::sales::checked_date;
use crate::stock::newest_moves;
use crate::vouchers::{parse, post_once};

const MOST_LINES: usize = 200;
const MOST_PEOPLE: usize = 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Counted {
    product_id: i64,
    qty: i64,
    /// The product's newest movement before they counted it.
    last_move: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewCheck {
    lines: Vec<Counted>,
    /// Who counted.
    #[serde(default)]
    badges: Vec<String>,
    #[serde(default)]
    note: String,
    photo: Option<String>,
    /// Waiting photos that belong to it.
    #[serde(default)]
    photos: Vec<i64>,
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewCheck = parse(&body)?;
    if input.lines.is_empty() || input.lines.len() > MOST_LINES || input.badges.len() > MOST_PEOPLE
    {
        return Err(ApiError::invalid("invalid_request"));
    }
    // Sorted, so that two checks lock the same people in the same order.
    let badges: BTreeSet<String> = (input.badges.iter())
        .map(|badge| auth::badge_hash(badge))
        .collect();
    let note = optional(Some(&input.note), NOTE)?.unwrap_or_default();
    let photo = optional(input.photo.as_deref(), PHOTO)?;
    post_once(
        &app,
        session,
        &headers,
        "stock-check",
        body,
        move |db, session| {
            session.require(Right::CheckStock)?;
            let shop = session.shop()?;
            lock::keep_links(db)?;
            let counted = in_pieces(db, &input.lines)?;
            let products: Vec<i64> = counted.keys().copied().collect();
            // Nothing moves these goods between reading what should be there and saving.
            lock::stock(db, products.iter().copied())?;
            not_moved(db, shop, &input.lines, &products)?;
            let mut people = BTreeSet::new();
            for badge in &badges {
                people.insert(scanned(db, session, Some(badge), None)?.0);
            }
            let id = db.insert(
                "INSERT INTO stock_checks (shop_id, business_date, created_at, user_id, note, photo)
                 VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
                params![
                    shop,
                    clock::text(clock::today()),
                    clock::now(),
                    session.user_id,
                    note,
                    photo
                ],
            )?;
            photos::attach(db, session, Kind::StockCheck, id, &input.photos)?;
            db.execute(
                "INSERT INTO stock_check_people (check_id, person_id)
                 SELECT $1::BIGINT, person FROM UNNEST($2::BIGINT[]) person",
                params![id, people.into_iter().collect::<Vec<i64>>()],
            )?;
            let earlier = overtake(db, Some(shop), &products)?;
            let (again, differences): (Vec<i64>, Vec<i64>) = earlier.into_iter().unzip();
            db.execute(
                "INSERT INTO stock_check_lines (check_id, shop_id, product_id, counted_qty,
                                                expected_qty, last_move_id,
                                                earlier_difference_qty, status)
                 SELECT $1, $2, c.product, c.qty, COALESCE(s.qty, 0), COALESCE(m.id, 0),
                        e.difference,
                        CASE WHEN c.qty = COALESCE(s.qty, 0) AND e.product IS NULL THEN 'same'
                             ELSE 'open' END
                 FROM UNNEST($3::BIGINT[], $4::BIGINT[]) AS c(product, qty)
                 LEFT JOIN UNNEST($5::BIGINT[], $6::BIGINT[]) AS e(product, difference)
                      ON e.product = c.product
                 LEFT JOIN stock s ON s.product_id = c.product AND s.shop_id = $2
                 LEFT JOIN LATERAL (SELECT MAX(id) AS id FROM stock_moves
                                    WHERE product_id = c.product) m ON true",
                params![
                    id,
                    shop,
                    products,
                    counted.values().copied().collect::<Vec<i64>>(),
                    again,
                    differences
                ],
            )?;
            corrections::counted(db, shop, &products)?;
            let differs: i64 = db.query_one(
                "SELECT COUNT(*) FROM stock_check_lines WHERE check_id = $1 AND status = 'open'",
                [id],
                |row| row.get(0),
            )?;
            Did::new("stock_check")
                .of(id)
                .with("products", products.len())
                .with("differs", differs)
                .with("note", note.as_str())
                .save(db, session)?;
            Ok(json!({ "id": id, "differs": differs }))
        },
    )
    .await
}

/// Goods that were sold or came in while someone counted would look like a difference.
fn not_moved(db: &Connection, shop: i64, lines: &[Counted], held: &[i64]) -> ApiResult<()> {
    let products: Vec<i64> = lines.iter().map(|line| line.product_id).collect();
    let codes = links::codes(db, &products)?;
    let newest = newest_moves(db, shop, held.iter().copied())?;
    let moved: BTreeSet<i64> = (lines.iter())
        .filter(|line| {
            let holder = codes.get(&line.product_id).map(|code| code.holder.id);
            let now = holder.and_then(|id| newest.get(&id)).copied();
            now.unwrap_or(0) != line.last_move
        })
        .map(|line| line.product_id)
        .collect();
    match moved.is_empty() {
        true => Ok(()),
        false => Err(ApiError::conflict("moved_since").with(json!({ "product_ids": moved }))),
    }
}

/// What was counted, by the code that holds the stock. Boxes and pieces are added up.
fn in_pieces(db: &Connection, lines: &[Counted]) -> ApiResult<BTreeMap<i64, i64>> {
    let products: Vec<i64> = lines.iter().map(|line| line.product_id).collect();
    let codes = links::codes(db, &products)?;
    let mut counted = BTreeMap::new();
    for line in lines {
        let code = codes
            .get(&line.product_id)
            .ok_or_else(|| ApiError::unknown_product(line.product_id))?;
        let pieces = match line.qty {
            0 => 0,
            qty => code.holder.pieces(money::check_qty(qty)?)?,
        };
        *counted.entry(code.holder.id).or_default() += pieces;
    }
    Ok(counted)
}

/// Goods that are counted again or corrected in another way: a difference that was found
/// before must not be corrected as well. Their stock is locked. Without a shop it is all of
/// them, for codes that become one stock.
///
/// Gives each product with the first difference that nobody has answered.
pub fn overtake(
    db: &Connection,
    shop: Option<i64>,
    products: &[i64],
) -> ApiResult<Vec<(i64, i64)>> {
    Ok(db.query(
        "UPDATE stock_check_lines SET status = 'overtaken'
         WHERE ($1::BIGINT IS NULL OR shop_id = $1) AND product_id = ANY($2) AND status = 'open'
         RETURNING product_id, COALESCE(earlier_difference_qty, counted_qty - expected_qty)",
        params![shop, products],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// What came in and went out after the count without being sold. It may be what the count
/// found, such as a purchase that was entered later or a wrong sale that was taken back.
const SINCE: &str = "LEFT JOIN LATERAL (
    SELECT COALESCE(SUM(m.qty) FILTER (WHERE m.qty > 0), 0)::BIGINT AS came_since_qty,
           COALESCE(-SUM(m.qty) FILTER (WHERE m.qty < 0), 0)::BIGINT AS went_since_qty
    FROM stock_moves m
    WHERE m.product_id = l.product_id AND m.shop_id = l.shop_id AND m.id > l.last_move_id
      AND m.kind <> 'sale') since ON l.status = 'open'";

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    session.require(Right::CheckStock)?;
    app.db
        .list(move |db| {
            // The owner sees every shop unless one is named.
            let shop = match (session.is_owner(), filter.shop_id) {
                (true, None) => None,
                (_, shop) => Some(session.readable_shop(shop)?),
            };
            let (from, to) = match shop {
                Some(shop) => filter.days(db, &session, shop)?,
                None => {
                    let today = clock::text(clock::today());
                    (
                        checked_date(filter.from.as_deref(), today.clone())?,
                        checked_date(filter.to.as_deref(), today)?,
                    )
                }
            };
            let which = match filter.open {
                true => {
                    "c.id IN (SELECT check_id FROM stock_check_lines WHERE status = 'open'
                              AND ($1::BIGINT IS NULL OR shop_id = $1))
                     AND ($2::DATE, $3::DATE) IS NOT NULL"
                }
                false => {
                    "($1::BIGINT IS NULL OR c.shop_id = $1) AND c.business_date BETWEEN $2 AND $3"
                }
            };
            let mut checks: Vec<Value> = db.query(
                &format!(
                    "SELECT c.id, c.shop_id, s.name AS shop, c.business_date AS date, c.created_at,
                            u.username AS entered_by, c.note, c.photo,
                            (SELECT STRING_AGG(p.name, ', ' ORDER BY p.name)
                             FROM stock_check_people w JOIN people p ON p.id = w.person_id
                             WHERE w.check_id = c.id) AS counted_by
                     FROM stock_checks c JOIN shops s ON s.id = c.shop_id
                     JOIN users u ON u.id = c.user_id
                     WHERE {which} AND c.id < $4 ORDER BY c.id DESC LIMIT 100"
                ),
                params![shop, from, to, filter.before_id.unwrap_or(i64::MAX)],
                object,
            )?;
            let ids: Vec<i64> = checks
                .iter()
                .filter_map(|check| check["id"].as_i64())
                .collect();
            let lines: Vec<Value> = db.query(
                &format!(
                    "SELECT l.id, l.check_id, l.product_id, p.code, p.name, p.sale_unit AS unit,
                            l.counted_qty, l.expected_qty,
                            l.counted_qty - l.expected_qty AS difference_qty,
                            l.earlier_difference_qty, l.status, since.came_since_qty,
                            since.went_since_qty, u.username AS answered_by, l.answered_at,
                            CASE WHEN $2 THEN l.answer END AS answer
                     FROM stock_check_lines l JOIN products p ON p.id = l.product_id
                     LEFT JOIN users u ON u.id = l.answered_by {SINCE}
                     WHERE l.check_id = ANY($1) ORDER BY l.id"
                ),
                params![ids, session.is_owner()],
                object,
            )?;
            for check in &mut checks {
                let its = lines.iter().filter(|line| line["check_id"] == check["id"]);
                check["lines"] = json!(its.collect::<Vec<_>>());
            }
            Ok(Json(json!(checks)))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Correction {
    /// What the owner saw next to the difference.
    came_since_qty: i64,
    went_since_qty: i64,
    /// Needed when goods were found.
    unit_cost_cents: Option<i64>,
    #[serde(default)]
    note: String,
}

/// Corrects the stock by the difference that was found.
pub async fn correct(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let input: Correction = parse(&body)?;
    let route = format!("stock-check-correct-{id}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require_owner()?;
        lock::keep_links(db)?;
        let product: i64 = db
            .query_opt(
                "SELECT product_id FROM stock_check_lines WHERE id = $1",
                [id],
                |row| row.get(0),
            )?
            .ok_or_else(ApiError::not_found)?;
        let holder = links::Holder::of(db, product)?;
        lock::stock(db, [holder.id])?;
        let (shop, difference, came, went): (i64, i64, i64, i64) = db
            .query_opt(
                &format!(
                    "SELECT l.shop_id, l.counted_qty - l.expected_qty, came_since_qty,
                            went_since_qty
                     FROM stock_check_lines l {SINCE}
                     WHERE l.id = $1 AND l.status = 'open' FOR NO KEY UPDATE OF l"
                ),
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?
            .ok_or_else(|| ApiError::conflict("not_open"))?;
        if (came, went) != (input.came_since_qty, input.went_since_qty) {
            return Err(ApiError::conflict("goods_moved")
                .with(json!({ "came_since_qty": came, "went_since_qty": went })));
        }
        if difference == 0 {
            return Err(ApiError::invalid("nothing_to_correct"));
        }
        answer(db, session, id, "corrected", &input.note)?;
        post_adjustment(
            db,
            session,
            &Adjustment {
                shop_id: shop,
                product_id: product,
                reason: Reason::Count,
                qty_change: difference,
                unit_cost_cents: input.unit_cost_cents,
                seen_qty: None,
                note: input.note.clone(),
            },
        )
    })
    .await
}

fn answer(db: &Connection, session: &Session, id: i64, status: &str, note: &str) -> ApiResult<u64> {
    Ok(db.execute(
        "UPDATE stock_check_lines SET status = $2, answered_by = $3, answered_at = $4, answer = $5
         WHERE id = $1 AND status = 'open'",
        params![
            id,
            status,
            session.user_id,
            clock::now(),
            optional(Some(note), 500)?
        ],
    )?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Accepted {
    note: String,
}

/// Leaves the stock as it is, for a reason.
pub async fn accept(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Accepted>,
) -> ApiResult<Json<Value>> {
    session.require_owner()?;
    let note = required(&input.note, "note_required")?;
    app.write_as(session, move |db, session| {
        if answer(db, session, id, "accepted", &note)? == 0 {
            return match db.exists("SELECT 1 FROM stock_check_lines WHERE id = $1", [id])? {
                true => Err(ApiError::conflict("not_open")),
                false => Err(ApiError::not_found()),
            };
        }
        let (shop, product): (i64, i64) = db.query_one(
            "SELECT shop_id, product_id FROM stock_check_lines WHERE id = $1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Did::new("stock_check_answer")
            .of(id)
            .at(shop)
            .called(Name::Product(product))
            .with("note", note.as_str())
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}
