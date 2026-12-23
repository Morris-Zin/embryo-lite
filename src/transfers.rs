use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::clock;
use crate::error::{ApiError, ApiResult};
use crate::history::{Filter, object};
use crate::money;
use crate::products::{self, Source};
use crate::sales::{check_lines, checked_date};
use crate::vouchers::{next_number, parse, post_once};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTransfer {
    to_shop_id: i64,
    lines: Vec<NewTransferLine>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTransferLine {
    product_id: i64,
    qty: i64,
}

/// The sending shop posts the transfer, so nobody can take stock from another shop.
pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewTransfer = parse(&body)?;
    post_once(
        &app,
        session,
        &headers,
        "transfer",
        body,
        move |db, session| post_transfer(db, session, &input),
    )
    .await
}

fn post_transfer(db: &Connection, session: &Session, input: &NewTransfer) -> ApiResult<Value> {
    let shop = session.shop()?;
    check_lines(&input.lines)?;
    if input.to_shop_id == shop {
        return Err(ApiError::invalid("same_shop"));
    }
    let date = clock::text(clock::today());
    let number = next_number(db, shop, "T")?;
    db.execute(
        "INSERT INTO transfers (number, shop_id, to_shop_id, user_id, business_date) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![number, shop, input.to_shop_id, session.user_id, date],
    )?;
    let id = db.last_insert_rowid();
    let from = Source {
        shop,
        user: session.user_id,
        date: &date,
        kind: "transfer",
        ref_id: Some(id),
    };
    let to = Source {
        shop: input.to_shop_id,
        ..from
    };
    for line in &input.lines {
        let qty = money::check_qty(line.qty)?;
        let cost = products::stock_out(db, from, line.product_id, qty)?;
        products::stock_in(db, to, line.product_id, qty, cost)?;
        db.prepare_cached(
            "INSERT INTO transfer_lines (transfer_id, product_id, qty, cost_cents) VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute([id, line.product_id, qty, cost])?;
    }
    Ok(json!({ "id": id, "number": number }))
}

const SELECT: &str = "SELECT t.id, t.number, t.business_date AS date, t.shop_id AS from_shop_id,
        f.name AS from_shop, t.to_shop_id, d.name AS to_shop
    FROM transfers t JOIN shops f ON f.id = t.shop_id JOIN shops d ON d.id = t.to_shop_id";

/// Transfers sent or received by one shop.
pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let shop = session.readable_shop(filter.shop_id)?;
            let today = clock::text(clock::today());
            let from = checked_date(filter.from.as_deref(), today.clone())?
                .max(session.earliest_visible(db, shop)?);
            let to = checked_date(filter.to.as_deref(), today)?;
            let rows: Vec<Value> = db
                .prepare_cached(&format!(
                    "{SELECT} WHERE (t.shop_id = ?1 OR t.to_shop_id = ?1)
                       AND t.business_date BETWEEN ?2 AND ?3 AND t.id < ?4
                     ORDER BY t.id DESC LIMIT 100"
                ))?
                .query_map(
                    params![shop, from, to, filter.before_id.unwrap_or(i64::MAX)],
                    object,
                )?
                .collect::<Result<_, _>>()?;
            Ok(Json(json!(rows)))
        })
        .await
}

pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.db
        .read(move |db| {
            let mut transfer = db
                .prepare_cached(&format!("{SELECT} WHERE t.id = ?1"))?
                .query_row([id], object)
                .optional()?
                .ok_or_else(ApiError::not_found)?;
            let mine = ["from_shop_id", "to_shop_id"]
                .into_iter()
                .filter_map(|side| transfer[side].as_i64())
                .find(|shop| session.readable_shop(Some(*shop)).is_ok())
                .ok_or_else(ApiError::not_found)?;
            if transfer["date"].as_str() < Some(session.earliest_visible(db, mine)?.as_str()) {
                return Err(ApiError::not_found());
            }
            let lines: Vec<Value> = db
                .prepare_cached(
                    "SELECT l.product_id, p.code, p.name, p.sale_unit AS unit, l.qty
                     FROM transfer_lines l JOIN products p ON p.id = l.product_id
                     WHERE l.transfer_id = ?1 ORDER BY l.id",
                )?
                .query_map([id], object)?
                .collect::<Result<_, _>>()?;
            transfer["lines"] = json!(lines);
            Ok(Json(transfer))
        })
        .await
}
