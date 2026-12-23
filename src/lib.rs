pub mod admin;
mod auth;
mod clock;
mod db;
mod error;
mod money;
mod parties;
mod products;
mod purchases;
mod reports;
mod sales;
mod vouchers;

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post, put};
use tokio::sync::Semaphore;

pub use error::ApiError;

#[derive(Clone)]
pub struct App {
    db: db::Db,
    logins: Arc<Semaphore>,
    /// Checked when a username does not exist, so both cases take equally long.
    decoy_hash: Arc<str>,
}

impl App {
    pub fn open(path: &Path) -> Result<Self, String> {
        let db = db::Db::open(path).map_err(|error| error.to_string())?;
        let decoy =
            auth::hash_password("no account has this").map_err(|error| error.code.to_owned())?;
        Ok(Self {
            db,
            logins: Arc::new(Semaphore::new(1)),
            decoy_hash: decoy.into(),
        })
    }
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/health", get(async || "ok"))
        .route("/login", post(auth::login))
        .route("/logout", post(auth::logout))
        .route("/shops", get(admin::list_shops).post(admin::create_shop))
        .route("/staff", post(admin::create_staff).put(admin::update_staff))
        .route("/stock-adjustments", post(admin::adjust_stock))
        .route(
            "/parties/{kind}",
            get(parties::search).post(parties::create),
        )
        .route("/products", get(products::search).post(products::create))
        .route("/products/{id}/prices", put(products::change_prices))
        .route("/products/{id}/stock", get(products::stock_everywhere))
        .route("/sales", get(sales::list).post(sales::create))
        .route("/sales/{id}", get(sales::show))
        .route("/sales/{id}/receipts", post(sales::pay))
        .route("/returns", post(sales::give_back))
        .route("/purchases", post(purchases::create))
        .route("/purchases/preview", post(purchases::preview))
        .route("/expenses", post(reports::add_expense))
        .route("/reports/today", get(reports::today))
        .route("/reports/profit", get(reports::profit))
        .layer(DefaultBodyLimit::max(256 * 1024))
        .with_state(app)
}
