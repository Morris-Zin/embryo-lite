//! Where the goods of a sale are on their way to the customer: they reached the gate, which is
//! the bus or cargo station that takes them, the gate accepted them, or they reached the buyer.
//!
//! Staff mark each step when they hear of it, in any order, because not every customer has a
//! gate. What a delivery proves is marked with it.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did, Name};
use crate::auth::Session;
use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::rights::Right;
use crate::sales;
use crate::vouchers::{parse, post_once};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    AtGate,
    Accepted,
    Arrived,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::AtGate => "at_gate",
            Self::Accepted => "accepted",
            Self::Arrived => "arrived",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mark {
    step: Step,
}

/// Marks a step. If a colleague already did, theirs stays.
pub async fn mark(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Path(sale): Path<i64>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: Mark = parse(&body)?;
    let route = format!("sale-step-{sale}");
    post_once(&app, session, &headers, &route, body, move |db, session| {
        session.require(Right::HandleOrders)?;
        sales::check_sent(db, session, sale)?;
        lock::row(db, "sales", sale)?;
        let step = input.step.name();
        let new = db.execute(
            "INSERT INTO sale_steps (sale_id, step, marked_at, marked_by) VALUES ($1, $2, $3, $4)
             ON CONFLICT (sale_id, step) WHERE taken_back_at IS NULL DO NOTHING",
            params![sale, step, clock::now(), session.user_id],
        )?;
        let id: i64 = db.query_one(
            "SELECT id FROM sale_steps WHERE sale_id = $1 AND step = $2 AND taken_back_at IS NULL",
            params![sale, step],
            |row| row.get(0),
        )?;
        match new {
            0 => activity::nothing_new(db),
            _ => told(db, session, "sale_step", sale, step)?,
        }
        Ok(json!({ "id": id }))
    })
    .await
}

/// Takes back a step that was marked by mistake. It names the mark and not the step, so that
/// nobody takes back a newer one that they have not seen.
pub async fn take_back(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        let (sale, step): (i64, String) = db
            .query_opt(
                "SELECT sale_id, step FROM sale_steps WHERE id = $1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .ok_or_else(ApiError::not_found)?;
        sales::check_sent(db, session, sale)?;
        lock::row(db, "sales", sale)?;
        let changed = db.execute(
            "UPDATE sale_steps SET taken_back_at = $2, taken_back_by = $3
             WHERE id = $1 AND taken_back_at IS NULL",
            [id, clock::now(), session.user_id],
        )?;
        match changed {
            0 => activity::nothing_new(db),
            _ => told(db, session, "sale_step_back", sale, &step)?,
        }
        Ok(Json(json!({ "id": id })))
    })
    .await
}

fn told(
    db: &Connection,
    session: &Session,
    kind: &'static str,
    sale: i64,
    step: &str,
) -> ApiResult<()> {
    Did::new(kind)
        .of(sale)
        .at_shop_of("sales", sale)
        .called(Name::Number("sales", sale))
        .with("step", step)
        .save(db, session)
}

/// Marks the sales of these orders, which must be locked, as brought. To the buyer, or only to
/// the gate if the customer has one: how the goods go on from there is not known yet.
pub fn brought(db: &Connection, session: &Session, orders: &[i64]) -> ApiResult<()> {
    let step = "CASE WHEN c.gate IS NULL THEN 'arrived' ELSE 'at_gate' END";
    mark_orders(db, session, orders, step)
}

/// The buyer came for these orders.
pub fn collected(db: &Connection, session: &Session, order: i64) -> ApiResult<()> {
    mark_orders(db, session, &[order], "'arrived'")
}

fn mark_orders(db: &Connection, session: &Session, orders: &[i64], step: &str) -> ApiResult<()> {
    db.execute(
        &format!(
            "INSERT INTO sale_steps (sale_id, step, marked_at, marked_by)
             SELECT s.id, {step}, $2, $3 FROM order_sales o JOIN sales s ON s.id = o.sale_id
             LEFT JOIN customers c ON c.id = s.customer_id
             WHERE o.order_id = ANY($1) ORDER BY s.id
             ON CONFLICT (sale_id, step) WHERE taken_back_at IS NULL DO NOTHING"
        ),
        params![orders, clock::now(), session.user_id],
    )?;
    Ok(())
}
