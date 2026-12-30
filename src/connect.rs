//! How a person signs in for their AI assistant: OAuth 2.1, as the Model Context Protocol asks.
//!
//! The assistant's app sends the person to a page here. They type their shop name and password
//! into it, never into the assistant. If the owner allows them an assistant, the app gets a
//! token of its own. That token opens `/mcp` and nothing else.

use axum::Json;
use axum::extract::{Form, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::App;
use crate::activity::{self, Did};
use crate::auth;
use crate::clock;
use crate::db::{Connection, params};
use crate::error::{ApiError, ApiResult, PAGE};
use crate::guesses::Client;

const CODE_SECONDS: i64 = 60;
const TOKEN_SECONDS: i64 = 60 * 60;
/// An answer can get lost, so the token before it may ask again this long.
const AGAIN_SECONDS: i64 = 30;

/// The apps that may connect, and where each gets its answer. Nobody else can receive one, and
/// this server never has to fetch an address that a stranger gives it.
const HOSTED: (&str, &str) = (
    "https://claude.ai/",
    "https://claude.ai/api/mcp/auth_callback",
);
const ON_A_COMPUTER: &str = "https://claude.ai/oauth/claude-code-client-metadata";

fn known(client: &str, target: &str) -> bool {
    if target == HOSTED.1 {
        return client.starts_with(HOSTED.0);
    }
    client == ON_A_COMPUTER
        && ["http://localhost:", "http://127.0.0.1:"]
            .iter()
            .filter_map(|host| target.strip_prefix(host)?.strip_suffix("/callback"))
            .any(|port| {
                port.parse::<u16>().is_ok() && port.bytes().all(|digit| digit.is_ascii_digit())
            })
}

fn address(app: &App) -> ApiResult<&str> {
    app.address.as_deref().ok_or_else(ApiError::not_found)
}

/// Before anything of the request is read.
pub async fn only_with_address(
    State(app): State<App>,
    request: Request,
    next: Next,
) -> ApiResult<Response> {
    address(&app)?;
    Ok(next.run(request).await)
}

/// Tells an app without a token where to begin.
pub fn challenge(app: &App) -> String {
    match &app.address {
        Some(address) => format!(
            "Bearer resource_metadata=\"{address}/.well-known/oauth-protected-resource/mcp\""
        ),
        None => "Bearer".into(),
    }
}

pub async fn resource(State(app): State<App>) -> ApiResult<Json<Value>> {
    let address = address(&app)?;
    Ok(Json(json!({
        "resource": format!("{address}/mcp"),
        "authorization_servers": [address],
        "bearer_methods_supported": ["header"],
    })))
}

pub async fn server(State(app): State<App>) -> ApiResult<Json<Value>> {
    let address = address(&app)?;
    Ok(Json(json!({
        "issuer": address,
        "authorization_endpoint": format!("{address}/authorize"),
        "token_endpoint": format!("{address}/token"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "client_id_metadata_document_supported": true,
        "authorization_response_iss_parameter_supported": true,
    })))
}

// ------------------------------------------------------------------ the page

/// What the app asks for. The page sends it back unchanged with the name and the password.
#[derive(Deserialize)]
pub struct Wish {
    response_type: String,
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    code_challenge_method: String,
    state: Option<String>,
    resource: Option<String>,
}

impl Wish {
    fn is_right(&self, address: &str) -> bool {
        known(&self.client_id, &self.redirect_uri)
            && self.response_type == "code"
            && self.code_challenge_method == "S256"
            && self.code_challenge.len() == 43
            && (self.resource.as_ref()).is_none_or(|told| *told == format!("{address}/mcp"))
    }
}

#[derive(Deserialize)]
pub struct Allowed {
    username: String,
    password: String,
    shop: String,
    #[serde(flatten)]
    wish: Wish,
}

pub async fn page(
    State(app): State<App>,
    wish: Result<Query<Wish>, axum::extract::rejection::QueryRejection>,
) -> ApiResult<Response> {
    let address = address(&app)?;
    Ok(match wish {
        Ok(Query(wish)) if wish.is_right(address) => show(StatusCode::OK, Some(&wish), ""),
        _ => refused(),
    })
}

pub async fn allow(
    State(app): State<App>,
    Client(client): Client,
    Form(input): Form<Allowed>,
) -> ApiResult<Response> {
    let address = address(&app)?.to_owned();
    let wish = input.wish;
    if !wish.is_right(&address) {
        return Ok(refused());
    }
    let account = match auth::who_is(&app, client, &input.username, input.password).await {
        Ok(account) => account,
        Err(error) if error.status.is_server_error() => return Err(error),
        Err(error) => {
            let text = match error.status {
                StatusCode::TOO_MANY_REQUESTS => "ခဏစောင့်ပြီး ထပ်ကြိုးစားပါ။",
                _ => "အမည် သို့မဟုတ် စကားဝှက် မှားနေပါသည်။",
            };
            return Ok(show(error.status, Some(&wish), text));
        }
    };
    let code = auth::new_token()?;
    let hash = auth::token_hash(&code);
    let shop = crate::text::code(&input.shop);
    let (client_id, target, challenge) = (
        wish.client_id.clone(),
        wish.redirect_uri.clone(),
        wish.code_challenge.clone(),
    );
    let made = app
        .db
        .write(move |db| {
            activity::told(db, || {
                let now = clock::now();
                let (agent, all_shops): (i64, bool) = db
                    .query_opt(
                        // The password again, in case it changed while this was running.
                        "SELECT a.id, a.sees_vouchers AND a.sees_money AND NOT a.prepares
                     FROM agents a JOIN users u ON u.id = a.user_id
                     WHERE u.id = $1 AND NOT a.has_key AND a.ended_at IS NULL
                       AND a.expires_at > $2 AND u.active AND u.password_hash = $3
                     FOR SHARE OF u",
                        params![account.id, now, account.hash],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?
                    .ok_or_else(ApiError::forbidden)?;
                let asked: Option<i64> = match shop.is_empty() {
                    true => None,
                    false => Some(
                        db.query_opt(
                            "SELECT id FROM shops WHERE LOWER(code) = LOWER($1)",
                            [&shop],
                            |row| row.get(0),
                        )?
                        .ok_or_else(|| ApiError::invalid("choose_a_shop"))?,
                    ),
                };
                let shop_id = auth::choose_shop(db, &account, asked)
                    .map_err(|_| ApiError::invalid("choose_a_shop"))?;
                // Only an owner's assistant that sees everything works without one.
                if shop_id.is_none() && !all_shops {
                    return Err(ApiError::invalid("choose_a_shop"));
                }
                db.execute(
                "INSERT INTO agent_codes (code_hash, agent_id, shop_id, client_id, redirect_uri,
                                          challenge, expires_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                params![
                    hash,
                    agent,
                    shop_id,
                    client_id,
                    target,
                    challenge,
                    now + CODE_SECONDS
                ],
            )?;
                Did::new("sign_in")
                    .with("how", "password")
                    .with("for_assistant", true)
                    .save_for(db, account.id, shop_id)
            })
        })
        .await;
    let text = match made {
        Ok(()) => {
            let state = wish.state.as_deref().map_or_else(String::new, |state| {
                format!("&state={}", crate::agents::escaped(state))
            });
            let iss = crate::agents::escaped(&address);
            let back = format!("{}?code={code}{state}&iss={iss}", wish.redirect_uri);
            let headers = [
                (header::LOCATION, back),
                (header::CACHE_CONTROL, "no-store".into()),
                (header::REFERRER_POLICY, "no-referrer".into()),
            ];
            return Ok((StatusCode::SEE_OTHER, headers).into_response());
        }
        Err(error) if error.status.is_server_error() => return Err(error),
        Err(error) if error.code == "choose_a_shop" => "သင်အလုပ်လုပ်သော ဆိုင်၏ ကုဒ်ကို ရိုက်ထည့်ပါ။",
        Err(_) => "ပိုင်ရှင်က သင့်အတွက် AI ကို ခွင့်မပြုရသေးပါ။",
    };
    Ok(show(StatusCode::FORBIDDEN, Some(&wish), text))
}

fn refused() -> Response {
    let text = "ဤ App ကို ချိတ်ဆက်၍ မရပါ။";
    show(StatusCode::BAD_REQUEST, None, text)
}

fn escaped(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '&' | '<' | '>' | '"' | '\'' => format!("&#{};", c as u32),
            c => c.to_string(),
        })
        .collect()
}

fn show(status: StatusCode, wish: Option<&Wish>, told: &str) -> Response {
    let form = wish.map_or_else(String::new, |wish| {
        let host = wish.redirect_uri.split('/').nth(2).unwrap_or_default();
        let here = match host == "claude.ai" {
            true => "",
            false => "<p><b>ဤကွန်ပျူတာပေါ်ရှိ App တစ်ခုက တောင်းဆိုနေသည်။ သင်ကိုယ်တိုင် စတင်ခဲ့မှသာ ဆက်လုပ်ပါ။</b></p>",
        };
        let kept: String = [
            ("response_type", Some(&wish.response_type)),
            ("client_id", Some(&wish.client_id)),
            ("redirect_uri", Some(&wish.redirect_uri)),
            ("code_challenge", Some(&wish.code_challenge)),
            ("code_challenge_method", Some(&wish.code_challenge_method)),
            ("state", wish.state.as_ref()),
            ("resource", wish.resource.as_ref()),
        ]
        .into_iter()
        .filter_map(|(name, value)| {
            let value = escaped(value?);
            Some(format!("<input type=hidden name={name} value=\"{value}\">"))
        })
        .collect();
        format!(
            "<p><b>{}</b> သို့ ချိတ်ဆက်မည်။</p>{here}\
             <p>AI သည် သင်မြင်ခွင့်ရှိသည်ထက် ပို၍ မမြင်ရပါ။ ဘောက်ချာကို ပြင်ဆင်ပေးနိုင်သော်လည်း \
             မသိမ်းနိုင်ပါ။ AI ဖတ်သမျှကို ထို AI ကုမ္ပဏီသို့ ပို့ပါမည်။</p>\
             <form method=post action=/authorize>{kept}\
             <label>အသုံးပြုသူအမည်<input name=username autocomplete=username autocapitalize=none required></label>\
             <label>စကားဝှက်<input name=password type=password autocomplete=current-password required></label>\
             <label>ဆိုင်ကုဒ် (ဆိုင်တစ်ခုထက်ပိုလျှင်)<input name=shop autocapitalize=characters></label>\
             <button>ချိတ်ဆက်မည်</button></form>",
            escaped(host)
        )
    });
    let told = match told {
        "" => String::new(),
        told => format!("<p role=alert>{told}</p>"),
    };
    let page = format!(
        "<!doctype html><html lang=my><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\"><title>AI ချိတ်ဆက်ရန်</title>\
         <style>body{{font:16px/1.7 system-ui,sans-serif;max-width:26rem;margin:0 auto;padding:1.5rem;\
         color:#1b1f24;background:#fff}}label{{display:block;margin:1rem 0}}\
         input{{display:block;width:100%;box-sizing:border-box;font:inherit;padding:.6rem;\
         border:1px solid #8a9099;border-radius:6px}}\
         button{{font:inherit;width:100%;padding:.7rem;border:0;border-radius:6px;color:#fff;background:#1f5fbf}}\
         [role=alert]{{color:#a31515}}</style><h1>AI ချိတ်ဆက်ရန်</h1>{told}{form}"
    );
    let headers = [
        (header::CONTENT_TYPE, PAGE),
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::CONTENT_SECURITY_POLICY,
            // Without `form-action`: browsers hold it against every step of the way back, and the
            // app may lead on to an address that nobody here knows.
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'",
        ),
    ];
    (status, headers, page).into_response()
}

// ------------------------------------------------------------------ tokens

#[derive(Deserialize)]
pub struct Exchange {
    grant_type: String,
    client_id: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    resource: Option<String>,
}

/// Whom the next token is for.
struct SignIn {
    agent: i64,
    shop: Option<i64>,
    client: String,
    id: String,
}

pub async fn token(
    State(app): State<App>,
    headers: HeaderMap,
    Form(input): Form<Exchange>,
) -> ApiResult<Response> {
    let address = address(&app)?;
    let wrong = |code: &str| {
        let headers = [(header::CACHE_CONTROL, "no-store")];
        let body = Json(json!({ "error": code }));
        (StatusCode::BAD_REQUEST, headers, body).into_response()
    };
    // Apps ask from their own servers, not from a web page.
    if headers.contains_key(header::ORIGIN) {
        return Ok(wrong("invalid_request"));
    }
    if (input.resource.as_ref()).is_some_and(|told| *told != format!("{address}/mcp")) {
        return Ok(wrong("invalid_target"));
    }
    if !["authorization_code", "refresh_token"].contains(&input.grant_type.as_str()) {
        return Ok(wrong("unsupported_grant_type"));
    }
    let (token, refresh) = (auth::new_token()?, auth::new_token()?);
    let hashes = (auth::token_hash(&token), auth::token_hash(&refresh));
    let made = app
        .db
        .write(move |db| {
            let shown = match input.grant_type.as_str() {
                "authorization_code" => &input.code,
                _ => &input.refresh_token,
            };
            let shown = auth::token_hash(shown.as_deref().unwrap_or_default());
            // One at a time for each assistant. Otherwise a new password, or a copied token that
            // is found out, would miss a token that is being given out at that moment.
            db.query_opt(
                "SELECT id FROM agents WHERE id IN (
                     SELECT agent_id FROM agent_codes WHERE code_hash = $1
                     UNION SELECT agent_id FROM agent_tokens WHERE refresh_hash = $1 OR sign_in = $1)
                 FOR NO KEY UPDATE",
                [&shown],
                |row| row.get::<i64>(0),
            )?;
            let found = match input.grant_type.as_str() {
                "authorization_code" => first(db, &input)?,
                _ => next(db, &input)?,
            };
            let Some(sign_in) = found else {
                return Ok(false);
            };
            // Whoever may not use it any more gets no new one either.
            let now = clock::now();
            db.execute(
                "INSERT INTO agent_tokens (token_hash, refresh_hash, agent_id, shop_id, client_id,
                                           sign_in, follows, expires_at)
                 SELECT $1, $2, a.id, $4::BIGINT, $5, $6, $9, $7::BIGINT
                 FROM agents a JOIN users u ON u.id = a.user_id
                 WHERE a.id = $3 AND a.ended_at IS NULL AND a.expires_at > $8 AND u.active
                   AND (u.role = 'owner' OR EXISTS (
                       SELECT 1 FROM user_shops m WHERE m.user_id = u.id AND m.shop_id = $4))",
                params![
                    hashes.0,
                    hashes.1,
                    sign_in.agent,
                    sign_in.shop,
                    sign_in.client,
                    sign_in.id,
                    now + TOKEN_SECONDS,
                    now,
                    shown
                ],
            )
            .map(|made| made == 1)
            .map_err(ApiError::from)
        })
        .await?;
    if !made {
        return Ok(wrong("invalid_grant"));
    }
    let headers = [(header::CACHE_CONTROL, "no-store")];
    let body = Json(json!({ "access_token": token, "token_type": "Bearer",
                            "expires_in": TOKEN_SECONDS, "refresh_token": refresh }));
    Ok((headers, body).into_response())
}

/// Takes the code, which is gone afterwards even when the rest is wrong.
fn first(db: &Connection, input: &Exchange) -> ApiResult<Option<SignIn>> {
    let hash = auth::token_hash(input.code.as_deref().unwrap_or_default());
    let found = db.query_opt(
        "DELETE FROM agent_codes WHERE code_hash = $1
         RETURNING agent_id, shop_id, client_id, redirect_uri, challenge, expires_at",
        [&hash],
        |row| {
            let sign_in = SignIn {
                agent: row.get(0)?,
                shop: row.get(1)?,
                client: row.get(2)?,
                id: hash.clone(),
            };
            let kept: (String, String, i64) = (row.get(3)?, row.get(4)?, row.get(5)?);
            Ok((sign_in, kept))
        },
    )?;
    let Some((sign_in, (target, challenge, expires_at))) = found else {
        // Somebody else has seen a code that comes twice.
        db.execute("DELETE FROM agent_tokens WHERE sign_in = $1", [&hash])?;
        return Ok(None);
    };
    let verifier = input.code_verifier.as_deref().unwrap_or_default();
    let right = expires_at > clock::now()
        && input.client_id.as_ref() == Some(&sign_in.client)
        && input.redirect_uri.as_ref() == Some(&target)
        && (43..=128).contains(&verifier.len())
        && base64url(&Sha256::digest(verifier)) == challenge;
    Ok(right.then_some(sign_in))
}

/// Takes a refresh token. Each works once. One that comes back later was copied, so everything
/// from that sign-in ends.
fn next(db: &Connection, input: &Exchange) -> ApiResult<Option<SignIn>> {
    let hash = auth::token_hash(input.refresh_token.as_deref().unwrap_or_default());
    let now = clock::now();
    let found = db.query_opt(
        "SELECT agent_id, shop_id, client_id, sign_in, refreshed_at FROM agent_tokens
         WHERE refresh_hash = $1 FOR UPDATE",
        [&hash],
        |row| {
            let sign_in = SignIn {
                agent: row.get(0)?,
                shop: row.get(1)?,
                client: row.get(2)?,
                id: row.get(3)?,
            };
            Ok((sign_in, row.get::<Option<i64>>(4)?))
        },
    )?;
    let Some((sign_in, refreshed_at)) = found else {
        return Ok(None);
    };
    if input.client_id.as_ref() != Some(&sign_in.client) {
        return Ok(None);
    }
    // Somebody has gone on from a later token, or from another one that came from the same.
    let went_on = db.exists(
        "SELECT 1 FROM agent_tokens WHERE refreshed_at IS NOT NULL AND refresh_hash <> $1
         AND (follows = $1 OR follows = (SELECT follows FROM agent_tokens WHERE refresh_hash = $1))",
        [&hash],
    )?;
    if went_on || refreshed_at.is_some_and(|at| at + AGAIN_SECONDS < now) {
        db.execute("DELETE FROM agent_tokens WHERE sign_in = $1", [&sign_in.id])?;
        return Ok(None);
    }
    db.execute(
        "UPDATE agent_tokens SET refreshed_at = COALESCE(refreshed_at, $2) WHERE refresh_hash = $1",
        params![hash, now],
    )?;
    Ok(Some(sign_in))
}

/// Stops everything that this person's assistants could still use. The caller has already changed
/// what lets them in. Waits for a token that is being given out right now, to delete it too.
pub fn end_all(db: &Connection, user: i64, also_keys: bool) -> ApiResult<()> {
    let agents: Vec<i64> = db.query(
        "SELECT id FROM agents WHERE user_id = $1 AND ($2 OR NOT has_key)
         ORDER BY id FOR NO KEY UPDATE",
        params![user, also_keys],
        |row| row.get(0),
    )?;
    for table in ["agent_codes", "agent_tokens"] {
        db.execute(
            &format!("DELETE FROM {table} WHERE agent_id = ANY($1)"),
            params![agents],
        )?;
    }
    Ok(())
}

/// Deletes what nobody can use or needs any more.
pub fn tidy(db: &Connection) -> ApiResult<()> {
    let now = clock::now();
    db.execute("DELETE FROM agent_codes WHERE expires_at <= $1", [now])?;
    db.execute(
        "DELETE FROM agent_tokens t USING agents a
         WHERE a.id = t.agent_id AND (a.ended_at IS NOT NULL OR a.expires_at <= $1)",
        [now],
    )?;
    db.execute(
        "DELETE FROM agent_calls WHERE at < $1",
        [now - crate::agents::LASTS],
    )?;
    Ok(())
}

fn base64url(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut text = String::new();
    for part in bytes.chunks(3) {
        let joined = (0..3).fold(0, |sum, at| {
            sum << 8 | u32::from(part.get(at).copied().unwrap_or(0))
        });
        for at in 0..=part.len() {
            let place = joined >> (18 - 6 * at) & 63;
            text.push(char::from(LETTERS[place as usize]));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_challenge_is_the_one_of_the_standard() {
        // RFC 7636, appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(base64url(&Sha256::digest(verifier)), challenge);
    }

    #[test]
    fn answers_go_to_known_places_only() {
        let hosted = "https://claude.ai/oauth/any";
        assert!(known(hosted, HOSTED.1));
        assert!(known(ON_A_COMPUTER, "http://localhost:3118/callback"));
        for (client, target) in [
            ("https://claude.ai.example.com/", HOSTED.1),
            (hosted, "http://localhost:3118/callback"),
            (hosted, "https://claude.ai/api/mcp/auth_callback/../x"),
            (ON_A_COMPUTER, "http://localhost:3118@example.com/callback"),
            (ON_A_COMPUTER, "http://localhost:example.com:80/callback"),
            (ON_A_COMPUTER, "http://localhost:80/x/callback"),
            (ON_A_COMPUTER, "http://localhost.example.com:80/callback"),
            (ON_A_COMPUTER, "https://example.com/callback"),
        ] {
            assert!(!known(client, target), "{client} {target}");
        }
    }
}
