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
    pub fn parse(value: &str) -> ApiResult<Self> {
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
    let long = digits.strip_prefix("00").unwrap_or(&digits);
    let international = value.trim_start().starts_with('+')
        || long.len() < digits.len()
        || long.starts_with("959") && long.len() >= 10;
    match long.strip_prefix("95") {
        Some(rest) if international => format!("0{}", rest.trim_start_matches('0')),
        _ => digits,
    }
}

/// A "contains" pattern. Nobody types more than 200 characters into a search box.
pub fn like(value: &str) -> String {
    let mut pattern = String::from("%");
    for c in value.trim().chars().take(200) {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

pub fn required(value: &str, code: &'static str) -> ApiResult<String> {
    optional(Some(value), 200)?.ok_or_else(|| ApiError::invalid(code))
}

/// Trims text and refuses anything longer than `max` characters. Empty becomes `None`.
pub fn optional(value: Option<&str>, max: usize) -> ApiResult<Option<String>> {
    let text = value.unwrap_or_default().trim();
    if text.chars().count() > max {
        return Err(ApiError::invalid("text_too_long").with(json!({ "max": max })));
    }
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

/// A name, phone and address ready to store.
pub struct Party {
    name: String,
    phone: String,
    address: String,
}

impl Party {
    pub fn check(name: &str, phone: &str, address: &str) -> ApiResult<Self> {
        let phone = normal_phone(phone);
        if phone.is_empty() || phone.len() > 20 {
            return Err(ApiError::invalid("phone_required"));
        }
        Ok(Self {
            name: required(name, "name_required")?,
            phone,
            address: optional(Some(address), 500)?.unwrap_or_default(),
        })
    }

    /// Refuses a phone number that another record already uses.
    fn check_new(&self, db: &Connection, kind: Kind, own_id: i64) -> ApiResult<()> {
        let matches = find(
            db,
            kind,
            "phone = ?1 AND id <> ?2",
            params![self.phone, own_id],
        )?;
        if matches.is_empty() {
            Ok(())
        } else {
            Err(ApiError::conflict("possible_duplicate").with(json!(matches)))
        }
    }

    pub fn insert(&self, db: &Connection, kind: Kind, allow_duplicate: bool) -> ApiResult<i64> {
        if !allow_duplicate {
            self.check_new(db, kind, 0)?;
        }
        db.prepare_cached(&format!(
            "INSERT INTO {} (name, phone, address) VALUES (?1, ?2, ?3)",
            kind.table()
        ))?
        .execute([&self.name, &self.phone, &self.address])?;
        Ok(db.last_insert_rowid())
    }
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
            // "Shop 5" is a name. Searching phones for "5" would bury the right customer.
            let rows = if phone.is_empty() || query.q.chars().any(char::is_alphabetic) {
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
    session: Session,
    Path((kind, id)): Path<(String, i64)>,
    Json(input): Json<NewParty>,
) -> ApiResult<Json<Value>> {
    let kind = Kind::parse(&kind)?;
    let party = Party::check(&input.name, &input.phone, &input.address)?;
    app.write_as(session, move |db, _| {
        if !input.allow_duplicate {
            party.check_new(db, kind, id)?;
        }
        let changed = db.execute(
            &format!(
                "UPDATE {} SET name = ?2, phone = ?3, address = ?4 WHERE id = ?1",
                kind.table()
            ),
            params![id, party.name, party.phone, party.address],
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
    session: Session,
    Path(kind): Path<String>,
    Json(input): Json<NewParty>,
) -> ApiResult<Json<Value>> {
    let kind = Kind::parse(&kind)?;
    let party = Party::check(&input.name, &input.phone, &input.address)?;
    app.write_as(session, move |db, _| {
        Ok(Json(
            json!({ "id": party.insert(db, kind, input.allow_duplicate)? }),
        ))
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
            "+95 09 123 456 789",
            "0095 9 123456789",
            "၀၉၁၂၃၄၅၆၇၈၉",
        ] {
            assert_eq!(normal_phone(written), "09123456789", "{written}");
        }
        assert_eq!(normal_phone("+95 1 234567"), normal_phone("01 234567"));
    }
}
