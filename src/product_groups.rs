//! The groups and subgroups that goods are sorted into. A product keeps the name of its group, so a
//! new name goes to all of its goods at once. A trigger adds a group that a product brings along.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::activity::Did;
use crate::auth::Session;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::parties::{optional, required};
use crate::rights::Right;
use crate::text;
use crate::vouchers::{Edit, Replaced, parse, post_once, require_all, still};

const LONGEST_CODE: usize = 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    #[serde(default)]
    code: String,
    name: String,
    #[serde(default)]
    remark: String,
}

impl Group {
    /// Cleaned, with what products have as their group.
    fn checked(self) -> ApiResult<(Self, String)> {
        let code = optional(Some(&text::latin_digits(&self.code)), LONGEST_CODE)?;
        let name = required(&self.name, "name_required")?;
        let shown = match &code {
            Some(code) => required(&format!("{code} - {name}"), "name_required")?,
            None => name.clone(),
        };
        let cleaned = Self {
            code: code.unwrap_or_default(),
            name,
            remark: optional(Some(&self.remark), 500)?.unwrap_or_default(),
        };
        Ok((cleaned, shown))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewSubgroup {
    group_id: i64,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subgroup {
    name: String,
}

/// The state that the person who deletes something has seen.
#[derive(Deserialize)]
pub struct Seen {
    version: i64,
}

pub async fn list(State(app): State<App>, _: Session) -> ApiResult<Json<Value>> {
    app.db
        .read(|db| {
            let sql =
                "SELECT id, version, code, name, remark, shown FROM product_groups ORDER BY shown";
            let mut groups: Vec<(i64, Value)> = db.query(sql, (), |row| {
                let id = row.get::<i64>(0)?;
                let group = json!({
                    "id": id,
                    "version": row.get::<i64>(1)?,
                    "code": row.get::<String>(2)?,
                    "name": row.get::<String>(3)?,
                    "remark": row.get::<String>(4)?,
                    "group": row.get::<String>(5)?,
                });
                Ok((id, group))
            })?;
            let sql =
                "SELECT group_id, id, version, name FROM product_subgroups ORDER BY group_id, name";
            let subgroups: Vec<(i64, Value)> = db.query(sql, (), |row| {
                let subgroup = json!({
                    "id": row.get::<i64>(1)?,
                    "version": row.get::<i64>(2)?,
                    "name": row.get::<String>(3)?,
                });
                Ok((row.get(0)?, subgroup))
            })?;
            for (id, group) in &mut groups {
                let from = subgroups.partition_point(|(of, _)| of < id);
                let under = subgroups[from..].iter().take_while(|(of, _)| of == id);
                group["subgroups"] = under.map(|(_, subgroup)| subgroup.clone()).collect();
            }
            let groups: Vec<Value> = groups.into_iter().map(|(_, group)| group).collect();
            Ok(Json(json!(groups)))
        })
        .await
}

pub async fn create(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let (new, shown) = parse::<Group>(&body)?.checked()?;
    let work = move |db: &Connection, session: &Session| {
        session.require(Right::ChangePrices)?;
        lock::product_list(db)?;
        let id = db.insert(
            "INSERT INTO product_groups (code, name, remark, shown) VALUES ($1, $2, $3, $4) RETURNING id",
            params![new.code, new.name, new.remark, shown],
        )?;
        Did::new("product_group")
            .of(id)
            .numbered(&shown)
            .save(db, session)?;
        Ok(json!({ "id": id, "group": shown }))
    };
    post_once(&app, session, &headers, "product-group", body, work).await
}

pub async fn update(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new: body }: Edit<Value>,
) -> ApiResult<Json<Value>> {
    require_all(&body, &["name", "code", "remark"])?;
    let (new, shown) = parse::<Group>(&body)?.checked()?;
    app.write_as(session, move |db, session| {
        session.require(Right::ChangePrices)?;
        lock::product_list(db)?;
        let replaced = Replaced::lock(db, "product_groups", id, seen)?;
        let before = shown_as(db, id)?;
        db.execute(
            "UPDATE product_groups SET code = $2, name = $3, remark = $4, shown = $5 WHERE id = $1",
            params![id, new.code, new.name, new.remark, shown],
        )?;
        let products = rename(db, "product_group", &before, None, &shown)?;
        let did = Did::new("product_group_change").numbered(&shown);
        replaced.finish(db, session, did.with("products", products))?;
        Ok(Json(json!({ "id": id, "group": shown })))
    })
    .await
}

pub async fn delete(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Query(seen): Query<Seen>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::ChangePrices)?;
        lock::product_list(db)?;
        still_so(db, "product_groups", id, &seen)?;
        let shown = shown_as(db, id)?;
        let (products, subgroups): (i64, i64) = db.query_one(
            "SELECT (SELECT COUNT(*) FROM products WHERE spelled(product_group) = spelled($2)),
                    (SELECT COUNT(*) FROM product_subgroups WHERE group_id = $1)",
            params![id, shown],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if products + subgroups > 0 {
            let left = json!({ "products": products, "subgroups": subgroups });
            return Err(ApiError::conflict("group_in_use").with(left));
        }
        let before: Value = db.query_one(
            "DELETE FROM product_groups WHERE id = $1 RETURNING json_build_object(
                'code', code, 'name', name, 'remark', remark)",
            [id],
            |row| row.get(0),
        )?;
        Did::new("product_group_delete")
            .with("before", before)
            .of(id)
            .numbered(&shown)
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub async fn create_subgroup(
    State(app): State<App>,
    session: Session,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let input: NewSubgroup = parse(&body)?;
    let name = required(&input.name, "name_required")?;
    let work = move |db: &Connection, session: &Session| {
        session.require(Right::ChangePrices)?;
        lock::product_list(db)?;
        let group = shown_as(db, input.group_id)?;
        let id = db.insert(
            "INSERT INTO product_subgroups (group_id, name) VALUES ($1, $2) RETURNING id",
            params![input.group_id, name],
        )?;
        Did::new("product_subgroup")
            .of(id)
            .numbered(&name)
            .with("group", group)
            .save(db, session)?;
        Ok(json!({ "id": id }))
    };
    post_once(&app, session, &headers, "product-subgroup", body, work).await
}

pub async fn update_subgroup(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Edit { seen, new }: Edit<Subgroup>,
) -> ApiResult<Json<Value>> {
    let name = required(&new.name, "name_required")?;
    app.write_as(session, move |db, session| {
        session.require(Right::ChangePrices)?;
        lock::product_list(db)?;
        let replaced = Replaced::lock(db, "product_subgroups", id, seen)?;
        let (group, before) = subgroup(db, id)?;
        db.execute(
            "UPDATE product_subgroups SET name = $2 WHERE id = $1",
            params![id, name],
        )?;
        let products = rename(db, "subgroup", &group, Some(&before), &name)?;
        let did = Did::new("product_subgroup_change").numbered(&name);
        let did = did.with("group", group).with("products", products);
        replaced.finish(db, session, did)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

pub async fn delete_subgroup(
    State(app): State<App>,
    session: Session,
    Path(id): Path<i64>,
    Query(seen): Query<Seen>,
) -> ApiResult<Json<Value>> {
    app.write_as(session, move |db, session| {
        session.require(Right::ChangePrices)?;
        lock::product_list(db)?;
        still_so(db, "product_subgroups", id, &seen)?;
        let (group, name) = subgroup(db, id)?;
        let products: i64 = db.query_one(
            "SELECT COUNT(*) FROM products
             WHERE spelled(product_group) = spelled($1) AND spelled(subgroup) = spelled($2)",
            params![group, name],
            |row| row.get(0),
        )?;
        if products > 0 {
            return Err(ApiError::conflict("group_in_use").with(json!({ "products": products })));
        }
        let before: Value = db.query_one(
            "DELETE FROM product_subgroups WHERE id = $1 RETURNING json_build_object(
                'group_id', group_id, 'name', name)",
            [id],
            |row| row.get(0),
        )?;
        Did::new("product_subgroup_delete")
            .with("before", before)
            .of(id)
            .numbered(&name)
            .with("group", group)
            .save(db, session)?;
        Ok(Json(json!({ "id": id })))
    })
    .await
}

/// Gives all products of a group, or of one of its subgroups, the new name in `field`. Returns how
/// many they were.
fn rename(
    db: &Connection,
    field: &str,
    group: &str,
    subgroup: Option<&str>,
    name: &str,
) -> ApiResult<usize> {
    // In the order in which vouchers lock products, or the two would wait for each other.
    let sql = format!(
        "SELECT id FROM products
         WHERE spelled(product_group) = spelled($1)
           AND ($2::TEXT IS NULL OR spelled(subgroup) = spelled($2)) AND {field} <> $3
         ORDER BY id FOR NO KEY UPDATE"
    );
    let products: Vec<i64> = db.query(&sql, params![group, subgroup, name], |row| row.get(0))?;
    let sql = format!("UPDATE products SET {field} = $2 WHERE id = ANY($1)");
    db.execute(&sql, params![products, name])?;
    Ok(products.len())
}

/// What products have as their group.
fn shown_as(db: &Connection, id: i64) -> ApiResult<String> {
    let sql = "SELECT shown FROM product_groups WHERE id = $1";
    db.query_opt(sql, [id], |row| row.get(0))?
        .ok_or_else(ApiError::not_found)
}

/// The group that products of this subgroup have, and the subgroup.
fn subgroup(db: &Connection, id: i64) -> ApiResult<(String, String)> {
    let sql = "SELECT g.shown, s.name FROM product_subgroups s
               JOIN product_groups g ON g.id = s.group_id WHERE s.id = $1";
    db.query_opt(sql, [id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .ok_or_else(ApiError::not_found)
}

/// Locks it, unless somebody changed it since the person looked.
fn still_so(db: &Connection, table: &str, id: i64, seen: &Seen) -> ApiResult<()> {
    let sql = format!("SELECT version FROM {table} WHERE id = $1 FOR UPDATE");
    let now = db
        .query_opt(&sql, [id], |row| row.get(0))?
        .ok_or_else(ApiError::not_found)?;
    still("changed_since", "version", seen.version, now)
}
