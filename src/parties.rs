use axum::Json;
use axum::extract::{Path, Query, State};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::App;
use crate::auth::Session;
use crate::error::{ApiError, ApiResult};

#[derive(Clone, Copy)]
pub enum Kind {
    Customers,
    Suppliers,
}

impl Kind {
    fn parse(value: &str) -> ApiResult<Self> {
        match value {
            "customers" => Ok(Self::Customers),
            "suppliers" => Ok(Self::Suppliers),
            _ => Err(ApiError::not_found()),
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Customers => "customers",
            Self::Suppliers => "suppliers",
        }
    }
}

#[derive(Deserialize)]
pub struct NewParty {
    name: String,
    phone: String,
    #[serde(default)]
    address: String,
    /// Set after staff have looked at the matches and still want a new record.
    #[serde(default)]
    allow_duplicate: bool,
}

#[derive(Deserialize)]
pub struct Search {
    #[serde(default)]
    pub q: String,
}

/// Digits only, in Latin numerals, with the +95 country code written as a leading 0.
pub fn normal_phone(value: &str) -> String {
    let digits: String = value
        .chars()
        .filter_map(|c| match c {
            '0'..='9' => Some(c),
            '\u{1040}'..='\u{1049}' => char::from_digit(c as u32 - 0x1040, 10),
            _ => None,
        })
        .collect();
    match digits.strip_prefix("959") {
        Some(rest) if value.trim_start().starts_with('+') || rest.len() >= 7 => format!("09{rest}"),
        _ => digits,
    }
}

pub fn like(value: &str) -> String {
    let mut pattern = String::from("%");
    for c in value.trim().chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

pub fn required(value: &str, code: &'static str) -> ApiResult<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 200 {
        return Err(ApiError::invalid(code));
    }
    Ok(trimmed.to_owned())
}

fn find(
    db: &Connection,
    kind: Kind,
    clause: &str,
    args: impl rusqlite::Params,
) -> ApiResult<Vec<Value>> {
    let sql = format!(
        "SELECT id, name, phone, address FROM {} WHERE {clause} ORDER BY name, id LIMIT 30",
        kind.table()
    );
    let rows = db
        .prepare_cached(&sql)?
        .query_map(args, |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "name": row.get::<_, String>(1)?,
                "phone": row.get::<_, String>(2)?,
                "address": row.get::<_, String>(3)?,
            }))
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

pub async fn search(
    State(app): State<App>,
    _: Session,
    Path(kind): Path<String>,
    Query(query): Query<Search>,
) -> ApiResult<Json<Value>> {
    let kind = Kind::parse(&kind)?;
    app.db
        .read(move |db| {
            let phone = normal_phone(&query.q);
            let rows = if phone.is_empty() {
                find(db, kind, "name LIKE ?1 ESCAPE '\\'", [like(&query.q)])?
            } else {
                find(
                    db,
                    kind,
                    "name LIKE ?1 ESCAPE '\\' OR phone LIKE ?2",
                    [like(&query.q), like(&phone)],
                )?
            };
            Ok(Json(json!(rows)))
        })
        .await
}

pub async fn update(
    State(app): State<App>,
    _: Session,
    Path((kind, id)): Path<(String, i64)>,
    Json(input): Json<NewParty>,
) -> ApiResult<Json<Value>> {
    let kind = Kind::parse(&kind)?;
    let name = required(&input.name, "name_required")?;
    let phone = normal_phone(&input.phone);
    if phone.is_empty() {
        return Err(ApiError::invalid("phone_required"));
    }
    app.db
        .write(move |db| {
            let changed = db.execute(
                &format!(
                    "UPDATE {} SET name = ?2, phone = ?3, address = ?4 WHERE id = ?1",
                    kind.table()
                ),
                params![id, name, phone, input.address.trim()],
            )?;
            if changed == 0 {
                return Err(ApiError::not_found());
            }
            Ok(Json(json!({ "id": id })))
        })
        .await
}

pub async fn create(
    State(app): State<App>,
    _: Session,
    Path(kind): Path<String>,
    Json(input): Json<NewParty>,
) -> ApiResult<Json<Value>> {
    let kind = Kind::parse(&kind)?;
    let name = required(&input.name, "name_required")?;
    let phone = normal_phone(&input.phone);
    if phone.is_empty() {
        return Err(ApiError::invalid("phone_required"));
    }
    app.db
        .write(move |db| {
            if !input.allow_duplicate {
                let matches = find(db, kind, "phone = ?1", [&phone])?;
                if !matches.is_empty() {
                    return Err(ApiError::conflict("possible_duplicate").with(json!(matches)));
                }
            }
            db.execute(
                &format!(
                    "INSERT INTO {} (name, phone, address) VALUES (?1, ?2, ?3)",
                    kind.table()
                ),
                params![name, phone, input.address.trim()],
            )?;
            Ok(Json(json!({ "id": db.last_insert_rowid() })))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_phone_written_differently_matches() {
        for written in [
            "09 123-456-789",
            "+95 9 123 456 789",
            "959123456789",
            "၀၉၁၂၃၄၅၆၇၈၉",
        ] {
            assert_eq!(normal_phone(written), "09123456789", "{written}");
        }
    }
}
