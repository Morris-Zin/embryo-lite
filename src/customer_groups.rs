//! Lists of customers who want to hear of the same things, such as those who sell school books.
//! Each shop has its own.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::{self, Did};
use crate::arrivals::in_shop;
use crate::auth::Session;
use crate::db::params;
use crate::error::{ApiError, ApiResult};
use crate::history::object;
use crate::parties::required;
use crate::rights::Right;
use crate::vouchers::{Edit, Replaced, parse, post_once};

/// Customers that one request can name.
pub const MOST: usize = 2_000;
const MOST_GROUPS: i64 = 200;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Which {
    shop_id: Option<i64>,
    /// Says of each group whether this customer is in it.
    customer_id: Option<i64>,
}

pub async fn list(
    State(app): State<App>,
    session: Session,
    Query(which): Query<Which>,
) -> ApiResult<Json<Value>> {
    session.require(Right::HandleOrders)?;
    app.db
        .read(move |db| {
            let shop = session.readable_shop(which.shop_id)?;
            let mut groups: Vec<Value> = db.query(
                "SELECT g.id, g.version, g.name,
                        (SELECT COUNT(*) FROM customer_group_members m WHERE m.group_id = g.id)
                            AS customers,
                        EXISTS (SELECT 1 FROM customer_group_members m
                                WHERE m.group_id = g.id AND m.customer_id = $2) AS member
                 FROM customer_groups g WHERE g.shop_id = $1 AND g.active ORDER BY g.name, g.id",
                params![shop, which.customer_id],
                object,
            )?;
            if which.customer_id.is_none() {
                for fields in groups.iter_mut().filter_map(Value::as_object_mut) {
                    fields.remove("member");
                }
            }
            Ok(Json(json!(groups)))
        })
        .await
}

/// One group with everyone in it.
pub async fn show(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    session.require(Right::HandleOrders)?;
    app.db
        .read(move |db| {
            let mut group: Value = db
                .query_opt(
                    "SELECT id, version, shop_id, name, active FROM customer_groups WHERE id = $1",
                    [id],
                    object,
                )?
                .ok_or_else(ApiError::not_found)?;
            if session.readable_shop(group["shop_id"].as_i64()).is_err() {
                return Err(ApiError::not_found());
            }
            let customers: Vec<Value> = db.query(
                "SELECT c.id, c.name, c.phone, c.viber FROM customer_group_members m
                 JOIN customers c ON c.id = m.customer_id
                 WHERE m.group_id = $1 ORDER BY c.name, c.id",
                [id],
                object,
            )?;
            group["customers"] = json!(customers);
            Ok(Json(group))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewGroup {
    name: String,
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewGroup = parse(&body)?;
    let name = required(&input.name, "name_required")?;
    post_once(
        &app,
        session,
        &headers,
        "customer-group",
        body,
        move |db, session| {
            session.require(Right::HandleOrders)?;
            session.require(Right::AddCustomers)?;
            let shop = session.shop()?;
            let there: i64 = db.query_one(
                "SELECT COUNT(*) FROM customer_groups WHERE shop_id = $1 AND active",
                [shop],
                |row| row.get(0),
            )?;
            if there >= MOST_GROUPS {
                return Err(ApiError::invalid("too_many_groups"));
            }
            let id = db.insert(
                "INSERT INTO customer_groups (shop_id, name) VALUES ($1, $2) RETURNING id",
                params![shop, name],
            )?;
            Did::new("customer_group")
                .of(id)
                .numbered(&name)
                .save(db, session)?;
            Ok(json!({ "id": id }))
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    name: String,
    active: bool,
}

pub async fn update(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new }: Edit<Change>,
) -> ApiResult<Json<Value>> {
    let name = required(&new.name, "name_required")?;
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        session.require(Right::AddCustomers)?;
        let shop = in_shop(db, session, "customer_groups", id)?;
        let replaced = Replaced::lock(db, "customer_groups", id, seen)?;
        db.execute(
            "UPDATE customer_groups SET name = $2, active = $3 WHERE id = $1",
            params![id, name, new.active],
        )?;
        let did = Did::new("customer_group_change").at(shop).numbered(&name);
        replaced.finish(db, session, did)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Members {
    #[serde(default)]
    add: Vec<i64>,
    #[serde(default)]
    remove: Vec<i64>,
}

/// Names only who comes and who goes, so two people can work on one group at once.
pub async fn change_members(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Json(input): Json<Members>,
) -> ApiResult<Json<Value>> {
    let twice = input.add.iter().any(|id| input.remove.contains(id));
    if input.add.len() + input.remove.len() > MOST || twice {
        return Err(ApiError::invalid("invalid_request"));
    }
    app.write_as(session, move |db, session| {
        session.require(Right::HandleOrders)?;
        session.require(Right::AddCustomers)?;
        let shop = in_shop(db, session, "customer_groups", id)?;
        let removed = db.execute(
            "DELETE FROM customer_group_members WHERE group_id = $1 AND customer_id = ANY($2)",
            params![id, input.remove],
        )?;
        let added = db.execute(
            "INSERT INTO customer_group_members (group_id, customer_id)
             SELECT DISTINCT $1::BIGINT, c FROM UNNEST($2::BIGINT[]) c ORDER BY c
             ON CONFLICT DO NOTHING",
            params![id, input.add],
        )?;
        if added + removed == 0 {
            activity::nothing_new(db);
        } else {
            let name: String = db.query_one(
                "SELECT name FROM customer_groups WHERE id = $1",
                [id],
                |row| row.get(0),
            )?;
            Did::new("customer_group_members")
                .of(id)
                .at(shop)
                .numbered(&name)
                .with("added", added)
                .with("removed", removed)
                .save(db, session)?;
        }
        Ok(Json(
            json!({ "id": id, "added": added, "removed": removed }),
        ))
    })
    .await
}
