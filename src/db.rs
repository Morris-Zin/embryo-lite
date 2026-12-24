//! The PostgreSQL database: its connections, transactions and queries.
//!
//! Work runs on plain blocking threads, one connection each. A voucher is one transaction,
//! and `lock` says what it may not share with others.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::error::Error as StdError;
use std::fmt;
use std::panic::resume_unwind;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use postgres::error::SqlState;
use postgres::fallible_iterator::FallibleIterator;
use postgres::types::private::BytesMut;
use postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};
use postgres::{Client, Config, NoTls, Statement};
use time::{Date, macros::date};
use tokio::sync::Semaphore;

use crate::clock;
use crate::error::{ApiError, ApiResult};

pub const SCHEMA_VERSION: i64 = 2;

/// Vouchers saved at the same time. More would only wait for the same disk.
const WRITERS: usize = 8;
/// Kept apart from the writers, so that a scan never waits behind vouchers.
const READERS: usize = 4;
/// Apart again, because every request, also a sale, looks up who sent it. A few slow reports
/// can keep all the readers busy.
const LOOKUPS: usize = 2;
/// How often a voucher is tried again after it got in the way of another one.
const TRIES: usize = 10;

type BoxedError = Box<dyn StdError + Sync + Send>;

#[derive(Debug)]
pub enum Error {
    /// A row that had to be there was not.
    NoRow,
    Database(postgres::Error),
}

impl From<postgres::Error> for Error {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::NoRow => f.write_str("no row found"),
            Self::Database(error) => match error.as_db_error() {
                Some(told) => write!(f, "{} ({})", told.message(), told.code().code()),
                None => write!(f, "{error}"),
            },
        }
    }
}

impl Error {
    pub fn is_missing_reference(&self) -> bool {
        // A name that is looked up inside a statement gives nothing if it does not exist.
        matches!(
            self.state(),
            Some(&SqlState::FOREIGN_KEY_VIOLATION | &SqlState::NOT_NULL_VIOLATION)
        )
    }

    /// The field that has a value another row already has.
    pub fn repeated_field(&self) -> Option<&str> {
        let Self::Database(error) = self else {
            return None;
        };
        let told = error.as_db_error()?;
        if *told.code() != SqlState::UNIQUE_VIOLATION {
            return None;
        }
        // PostgreSQL names such an index after the table and the field: shops_code_key.
        let index = told.constraint()?.strip_suffix("_key")?;
        index.strip_prefix(told.table()?)?.strip_prefix('_')
    }

    /// True when trying again can work, because two vouchers waited for each other.
    pub fn is_clash(&self) -> bool {
        [
            Some(&SqlState::T_R_DEADLOCK_DETECTED),
            Some(&SqlState::T_R_SERIALIZATION_FAILURE),
        ]
        .contains(&self.state())
    }

    /// Text with a character that PostgreSQL cannot store, such as an empty byte.
    pub fn is_bad_text(&self) -> bool {
        self.state() == Some(&SqlState::CHARACTER_NOT_IN_REPERTOIRE)
    }

    fn state(&self) -> Option<&SqlState> {
        match self {
            Self::Database(error) => error.code(),
            Self::NoRow => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A value sent to the database. Dates are text in the program and dates in the tables.
pub trait Param: Sync {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError>;
}

impl Param for i64 {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        match *ty {
            Type::INT4 => i32::try_from(*self)?.to_sql_checked(ty, out),
            _ => self.to_sql_checked(ty, out),
        }
    }
}

impl Param for str {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        match *ty {
            Type::DATE => {
                let day = clock::parse(self).ok_or("not a date")?;
                let days = (day - EPOCH).whole_days();
                Param::send(&i32::try_from(days)?, &Type::INT4, out)
            }
            _ => self.to_sql_checked(ty, out),
        }
    }
}

macro_rules! sent_as_is {
    ($($ty:ty),*) => {$(
        impl Param for $ty {
            fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
                self.to_sql_checked(ty, out)
            }
        }
    )*};
}
sent_as_is!(i32, bool, [i64], [Option<i64>], [bool], [&str], [String]);

impl Param for String {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        self.as_str().send(ty, out)
    }
}

impl<T: Sync> Param for Vec<T>
where
    [T]: Param,
{
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        self.as_slice().send(ty, out)
    }
}

impl<T: Param> Param for Option<T> {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        match self {
            Some(value) => value.send(ty, out),
            None => Ok(IsNull::Yes),
        }
    }
}

impl<T: Param + ?Sized> Param for &T {
    fn send(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        (**self).send(ty, out)
    }
}

/// Lets the driver send a `Param`.
struct Sent<'a>(&'a dyn Param);

impl fmt::Debug for Sent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a value")
    }
}

impl ToSql for Sent<'_> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxedError> {
        self.0.send(ty, out)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

/// The values for `$1`, `$2` and so on.
pub trait Params {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param>;
}

impl Params for () {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param> {
        std::iter::empty()
    }
}

impl<T: Param, const N: usize> Params for [T; N] {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param> {
        self.iter().map(|value| value as &dyn Param)
    }
}

impl<T: Param> Params for Vec<T> {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param> {
        self.iter().map(|value| value as &dyn Param)
    }
}

impl Params for &[&dyn Param] {
    fn each(&self) -> impl ExactSizeIterator<Item = &dyn Param> {
        self.iter().copied()
    }
}

/// Values of different types in one list.
macro_rules! params {
    ($($value:expr),* $(,)?) => { &[$(&$value as &dyn $crate::db::Param),*][..] };
}
pub(crate) use params;

const EPOCH: Date = date!(2000 - 01 - 01);

/// A value read from the database.
pub trait Column: Sized {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError>;

    fn missing() -> std::result::Result<Self, BoxedError> {
        Err("the value is empty".into())
    }
}

impl Column for i64 {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::INT8 => i64::from_sql(ty, bytes),
            Type::INT4 => i32::from_sql(ty, bytes).map(Self::from),
            // What adding up whole numbers gives.
            Type::NUMERIC => whole_number(bytes),
            _ => Err(format!("{ty} is not a whole number").into()),
        }
    }
}

impl Column for bool {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::BOOL => bool::from_sql(ty, bytes),
            _ => Err(format!("{ty} is not yes or no").into()),
        }
    }
}

impl Column for String {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::DATE => {
                let days = i32::from_sql(&Type::INT4, bytes)?;
                Ok(clock::text(EPOCH + time::Duration::days(days.into())))
            }
            _ if <&str as FromSql>::accepts(ty) => <&str>::from_sql(ty, bytes).map(str::to_owned),
            _ => Err(format!("{ty} is not text").into()),
        }
    }
}

impl Column for Vec<i64> {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        match *ty {
            Type::INT8_ARRAY => Self::from_sql(ty, bytes),
            _ => Err(format!("{ty} is not a list of whole numbers").into()),
        }
    }
}

impl<T: Column> Column for Option<T> {
    fn read(ty: &Type, bytes: &[u8]) -> std::result::Result<Self, BoxedError> {
        T::read(ty, bytes).map(Some)
    }

    fn missing() -> std::result::Result<Self, BoxedError> {
        Ok(None)
    }
}

/// Reads PostgreSQL's NUMERIC: digits in base 10,000, the first one worth 10,000 to the
/// power of `weight`.
fn whole_number(bytes: &[u8]) -> std::result::Result<i64, BoxedError> {
    let refused = || BoxedError::from("not a whole number of 64 bits");
    let mut words = bytes
        .chunks_exact(2)
        .map(|pair| i16::from_be_bytes([pair[0], pair[1]]));
    let mut next = || words.next().ok_or_else(refused);
    let (count, weight, sign, _) = (next()?, next()?, next()?, next()?);
    let mut value: i128 = 0;
    for _ in 0..count {
        value = value * 10_000 + i128::from(next()?);
    }
    // Zeros at the end are left out. Fewer places than digits means some follow the point.
    let places = match count {
        0 => 0,
        _ => i32::from(weight) + 1 - i32::from(count),
    };
    let zeros = u32::try_from(places).map_err(|_| refused())?;
    let value = 10_000_i128
        .checked_pow(zeros)
        .and_then(|factor| value.checked_mul(factor))
        .ok_or_else(refused)?;
    match sign {
        0 => Ok(i64::try_from(value)?),
        0x4000 => Ok(i64::try_from(-value)?),
        _ => Err(refused()),
    }
}

/// Lets the driver read a `Column`.
struct Read<T>(T);

impl<'a, T: Column> FromSql<'a> for Read<T> {
    fn from_sql(ty: &Type, bytes: &'a [u8]) -> std::result::Result<Self, BoxedError> {
        T::read(ty, bytes).map(Self)
    }

    fn from_sql_null(_: &Type) -> std::result::Result<Self, BoxedError> {
        T::missing().map(Self)
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

pub struct Row(postgres::Row);

impl Row {
    pub fn get<T: Column>(&self, index: usize) -> Result<T> {
        Ok(self.0.try_get::<_, Read<T>>(index)?.0)
    }

    /// The name and type of every column.
    pub fn columns(&self) -> impl Iterator<Item = (&str, &Type)> {
        self.0
            .columns()
            .iter()
            .map(|column| (column.name(), column.type_()))
    }
}

/// One connection, usually inside a transaction.
pub struct Connection {
    client: RefCell<Client>,
    /// Statements the database has already planned, by their text.
    prepared: RefCell<HashMap<Box<str>, Statement>>,
    /// Set once a statement failed. PostgreSQL then throws the transaction away, even if
    /// the program asks to keep it.
    failed: Cell<bool>,
}

impl Connection {
    pub fn open(address: &str) -> Result<Self> {
        let mut config: Config = address.parse()?;
        config.application_name("embryo-lite");
        config.connect_timeout(Duration::from_secs(5));
        Ok(Self {
            client: RefCell::new(config.connect(NoTls)?),
            prepared: RefCell::default(),
            failed: Cell::new(false),
        })
    }

    fn note<T>(&self, result: std::result::Result<T, postgres::Error>) -> Result<T> {
        if result.is_err() {
            self.failed.set(true);
        }
        Ok(result?)
    }

    fn prepared(&self, sql: &str) -> Result<Statement> {
        if let Some(known) = self.prepared.borrow().get(sql) {
            return Ok(known.clone());
        }
        let statement = self.note(self.client.borrow_mut().prepare(sql))?;
        self.prepared
            .borrow_mut()
            .insert(sql.into(), statement.clone());
        Ok(statement)
    }

    fn rows(&self, sql: &str, values: impl Params) -> Result<Vec<postgres::Row>> {
        let statement = self.prepared(sql)?;
        let values: Vec<Sent> = values.each().map(Sent).collect();
        let values: Vec<&(dyn ToSql + Sync)> = values
            .iter()
            .map(|value| value as &(dyn ToSql + Sync))
            .collect();
        self.note(self.client.borrow_mut().query(&statement, &values))
    }

    /// Runs a statement and returns how many rows it changed.
    pub fn execute(&self, sql: &str, values: impl Params) -> Result<u64> {
        let statement = self.prepared(sql)?;
        let values: Vec<Sent> = values.each().map(Sent).collect();
        let values: Vec<&(dyn ToSql + Sync)> = values
            .iter()
            .map(|value| value as &(dyn ToSql + Sync))
            .collect();
        self.note(self.client.borrow_mut().execute(&statement, &values))
    }

    /// Runs several statements without values.
    pub fn batch(&self, sql: &str) -> Result<()> {
        self.note(self.client.borrow_mut().batch_execute(sql))
    }

    pub fn query<T>(
        &self,
        sql: &str,
        values: impl Params,
        mut read: impl FnMut(&Row) -> Result<T>,
    ) -> Result<Vec<T>> {
        self.rows(sql, values)?
            .into_iter()
            .map(|row| read(&Row(row)))
            .collect()
    }

    pub fn query_opt<T>(
        &self,
        sql: &str,
        values: impl Params,
        read: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<Option<T>> {
        let first = self.rows(sql, values)?.into_iter().next();
        first.map(|row| read(&Row(row))).transpose()
    }

    /// The first row, which must be there.
    pub fn query_one<T>(
        &self,
        sql: &str,
        values: impl Params,
        read: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<T> {
        self.query_opt(sql, values, read)?.ok_or(Error::NoRow)
    }

    /// Adds a row with `INSERT … RETURNING id` and returns its number.
    pub fn insert(&self, sql: &str, values: impl Params) -> Result<i64> {
        self.query_one(sql, values, |row| row.get(0))
    }

    /// Numbers for new rows, for when other rows have to name them in the same statement.
    pub fn new_ids(&self, table: &str, count: usize) -> Result<Vec<i64>> {
        self.query(
            "SELECT NEXTVAL(PG_GET_SERIAL_SEQUENCE($1, 'id')) FROM GENERATE_SERIES(1, $2)",
            params![table, count as i64],
            |row| row.get(0),
        )
    }

    pub fn exists(&self, sql: &str, values: impl Params) -> Result<bool> {
        Ok(!self.rows(sql, values)?.is_empty())
    }

    /// Reads rows one by one, so that a long history never has to fit in memory. `read`
    /// must not use this connection.
    pub fn stream(
        &self,
        sql: &str,
        values: impl Params,
        mut read: impl FnMut(&Row) -> ApiResult<()>,
    ) -> ApiResult<()> {
        let statement = self.prepared(sql)?;
        let values: Vec<Sent> = values.each().map(Sent).collect();
        let mut client = self.client.borrow_mut();
        let mut rows = self.note(client.query_raw(&statement, values.iter()))?;
        while let Some(row) = self.note(rows.next())? {
            read(&Row(row))?;
        }
        Ok(())
    }

    /// Runs `work` in one transaction. Any error undoes everything.
    fn transaction<T>(
        &self,
        begin: &str,
        work: impl FnOnce(&Self) -> ApiResult<T>,
    ) -> ApiResult<T> {
        self.begin(begin)?;
        self.finish(work)
    }

    fn begin(&self, begin: &str) -> Result<()> {
        self.failed.set(false);
        self.batch(begin)
    }

    /// Runs `work` in the transaction that has begun, and ends it.
    fn finish<T>(&self, work: impl FnOnce(&Self) -> ApiResult<T>) -> ApiResult<T> {
        let undo = Undo(self);
        let result = work(self)?;
        if self.failed.get() {
            return Err(ApiError::internal("a statement failed and was ignored"));
        }
        let saved = self.batch("COMMIT");
        std::mem::forget(undo);
        match saved {
            // The database said no. Any other failure means its answer never came.
            Err(error) if error.state().is_none() => Err(ApiError::outcome_unknown(error)),
            saved => Ok(saved.map(|()| result)?),
        }
    }
}

/// Rolls back when it is dropped, which also happens if the work panics.
struct Undo<'a>(&'a Connection);

impl Drop for Undo<'_> {
    fn drop(&mut self) {
        let _ = self.0.batch("ROLLBACK");
    }
}

struct Pool {
    address: Arc<str>,
    free: Mutex<Vec<Connection>>,
    turns: Arc<Semaphore>,
}

impl Pool {
    fn new(address: &Arc<str>, size: usize) -> Arc<Self> {
        Arc::new(Self {
            address: address.clone(),
            free: Mutex::default(),
            turns: Arc::new(Semaphore::new(size)),
        })
    }

    /// A connection in a new transaction. One that the database closed, for example because
    /// it restarted, only shows that when it is used, and the next one is tried.
    fn take(&self, begin: &str) -> ApiResult<Connection> {
        loop {
            let free = self.free.lock().map_err(ApiError::internal)?.pop();
            let Some(connection) = free else {
                let connection = Connection::open(&self.address)?;
                connection.begin(begin)?;
                return Ok(connection);
            };
            if connection.begin(begin).is_ok() {
                return Ok(connection);
            }
        }
    }

    fn give_back(&self, connection: Connection) {
        if let Ok(mut free) = self.free.lock() {
            free.push(connection);
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if let Ok(free) = self.free.get_mut() {
            apart(|| free.clear());
        }
    }
}

#[derive(Clone)]
pub struct Db {
    writers: Arc<Pool>,
    readers: Arc<Pool>,
    lookups: Arc<Pool>,
}

impl Db {
    /// Opens a database whose tables are there already.
    pub fn open(address: &str) -> Self {
        let address = Arc::from(address);
        Self {
            writers: Pool::new(&address, WRITERS),
            readers: Pool::new(&address, READERS),
            lookups: Pool::new(&address, LOOKUPS),
        }
    }

    /// Runs `work` in one transaction. Any error undoes everything. When it gets in the way
    /// of another one it is run again from the start, so it must only change the database.
    pub async fn write<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Fn(&Connection) -> ApiResult<T> + Send + 'static,
    {
        run(self.writers.clone(), "BEGIN", move |connection| {
            let mut result = connection.finish(&work);
            for _ in 1..TRIES {
                match result {
                    Err(error) if error.is_clash() => {}
                    result => return result,
                }
                result = connection.transaction("BEGIN", &work);
            }
            result
        })
        .await
    }

    /// Runs `work` against one consistent snapshot.
    pub async fn read<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> ApiResult<T> + Send + 'static,
    {
        run(self.readers.clone(), SNAPSHOT, move |connection| {
            connection.finish(work)
        })
        .await
    }

    /// The same for something small that every request needs.
    pub async fn look_up<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> ApiResult<T> + Send + 'static,
    {
        run(self.lookups.clone(), SNAPSHOT, move |connection| {
            connection.finish(work)
        })
        .await
    }
}

const SNAPSHOT: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

async fn run<T, F>(pool: Arc<Pool>, begin: &'static str, work: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> ApiResult<T> + Send + 'static,
{
    let turn = pool
        .turns
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    // The turn moves into the job, so a client that disconnects cannot free it early.
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        let connection = pool.take(begin)?;
        let result = work(&connection);
        pool.give_back(connection);
        result
    })
    .await
    .map_err(ApiError::internal)?
}

/// What a transaction may not share with others. Everything is held until it ends, and is
/// always taken in the order below, so that two can never wait for each other.
pub mod lock {
    use super::{Connection, Result};

    /// Numbers below 0, because products have the others.
    const LINKS: i64 = -1;
    const PRODUCT_LIST: i64 = -2;
    const TABLES: i64 = -3;
    const PARTIES: i64 = -4;
    /// Undoing a purchase of product 7 is this plus 7.
    const UNDOING: i64 = i64::MIN;

    /// For vouchers: codes keep their links until this one is saved.
    pub fn keep_links(db: &Connection) -> Result<()> {
        db.query_one("SELECT pg_advisory_xact_lock_shared($1)", [LINKS], |_| {
            Ok(())
        })
    }

    /// Waits until no voucher is being saved, and lets none start.
    pub fn change_links(db: &Connection) -> Result<()> {
        exclusive(db, LINKS)
    }

    /// One change to the product list at a time, so that its newest revision always tells
    /// whether names in memory are complete.
    pub fn product_list(db: &Connection) -> Result<()> {
        exclusive(db, PRODUCT_LIST)
    }

    /// One new customer or supplier at a time, so that a phone number is noticed twice.
    pub fn parties(db: &Connection) -> Result<()> {
        exclusive(db, PARTIES)
    }

    /// One program at a time creates the tables.
    pub fn tables(db: &Connection) -> Result<()> {
        exclusive(db, TABLES)
    }

    /// One voucher, so that nobody else can change it or pay for it meanwhile.
    pub fn row(db: &Connection, table: &str, id: i64) -> Result<()> {
        let sql = format!("SELECT 1 FROM {table} WHERE id = $1 FOR NO KEY UPDATE");
        db.exists(&sql, [id]).map(drop)
    }

    /// One purchase at a time is undone for each of these products, because undoing writes down
    /// what goods should have cost long before it locks the stock.
    pub fn undoing(db: &Connection, products: impl IntoIterator<Item = i64>) -> Result<()> {
        all(db, products.into_iter().map(|product| UNDOING + product))
    }

    /// The stock of these products in every shop. A product's movements are numbered in the
    /// order in which they really happened, because each one is saved under this lock.
    pub fn stock(db: &Connection, products: impl IntoIterator<Item = i64>) -> Result<()> {
        all(db, products)
    }

    /// The totals of some shops on some days. Many vouchers change more than one of them, and
    /// their order depends on the voucher. Voucher numbers are always taken before.
    pub fn days(db: &Connection, places: &[(i64, &str)]) -> Result<()> {
        let (shops, dates): (Vec<i64>, Vec<&str>) = places.iter().copied().unzip();
        db.execute(
            "INSERT INTO day_totals (shop_id, business_date)
             SELECT DISTINCT shop, day::DATE FROM UNNEST($1::BIGINT[], $2::TEXT[]) AS d(shop, day)
             ORDER BY 2, 1
             ON CONFLICT (shop_id, business_date) DO UPDATE SET vouchers = day_totals.vouchers",
            params![shops, dates],
        )
        .map(drop)
    }

    fn all(db: &Connection, numbers: impl IntoIterator<Item = i64>) -> Result<()> {
        let mut numbers: Vec<i64> = numbers.into_iter().collect();
        numbers.sort_unstable();
        numbers.dedup();
        db.query(
            "SELECT pg_advisory_xact_lock(id) FROM UNNEST($1::BIGINT[]) id",
            [numbers],
            |_| Ok(()),
        )
        .map(drop)
    }

    fn exclusive(db: &Connection, number: i64) -> Result<()> {
        db.query_one("SELECT pg_advisory_xact_lock($1)", [number], |_| Ok(()))
    }
}

/// Runs `work` on a thread of its own, because the driver cannot start inside a thread that
/// already serves requests.
pub fn apart<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    thread::scope(|scope| match scope.spawn(work).join() {
        Ok(result) => result,
        Err(panic) => resume_unwind(panic),
    })
}

/// Creates the tables in an empty database, or checks that they fit this program.
pub fn prepare(address: &str, create: bool) -> std::result::Result<Connection, String> {
    let connection =
        Connection::open(address).map_err(|error| format!("cannot open the database: {error}"))?;
    let found = connection.transaction("BEGIN", |db| {
        lock::tables(db)?;
        let found = version(db)?;
        if found.is_none() && create {
            if db.exists("SELECT 1 FROM pg_tables WHERE schemaname = 'public'", ())? {
                return Err(ApiError::conflict("this is not a shop database"));
            }
            db.batch(include_str!("schema.sql"))?;
            db.execute("INSERT INTO schema_version VALUES ($1)", [SCHEMA_VERSION])?;
            return Ok(Some(SCHEMA_VERSION));
        }
        Ok(found)
    });
    match found.map_err(|error| error.code.to_owned())? {
        Some(SCHEMA_VERSION) => Ok(connection),
        Some(other) => Err(format!(
            "this program cannot open database version {other}, only {SCHEMA_VERSION}"
        )),
        None => Err("there are no shops in this database. create-owner sets it up.".to_owned()),
    }
}

fn version(db: &Connection) -> Result<Option<i64>> {
    if !db.exists(
        "SELECT 1 FROM pg_tables WHERE tablename = 'schema_version'",
        (),
    )? {
        return Ok(None);
    }
    db.query_opt("SELECT version FROM schema_version", (), |row| row.get(0))
}

/// One consistent moment of a database, for a job on the server itself.
pub fn snapshot<T>(
    connection: &Connection,
    work: impl FnOnce(&Connection) -> ApiResult<T>,
) -> ApiResult<T> {
    connection.transaction(SNAPSHOT, work)
}

#[cfg(test)]
mod tests {
    use super::whole_number;

    fn numeric(weight: i16, sign: i16, digits: &[i16]) -> Vec<u8> {
        [&[digits.len() as i16, weight, sign, 0], digits]
            .concat()
            .iter()
            .flat_map(|word| word.to_be_bytes())
            .collect()
    }

    #[test]
    fn sums_are_read_exactly() {
        for (bytes, value) in [
            (numeric(0, 0, &[]), 0),
            (numeric(0, 0, &[7]), 7),
            (numeric(1, 0x4000, &[12, 34]), -120_034),
            (numeric(2, 0, &[5]), 500_000_000),
            (
                numeric(4, 0, &[922, 3372, 368, 5477, 5807]),
                9_223_372_036_854_775_807,
            ),
        ] {
            assert_eq!(whole_number(&bytes).unwrap(), value);
        }
        assert!(whole_number(&numeric(4, 0, &[922, 3372, 368, 5477, 5808])).is_err());
        assert!(whole_number(&numeric(-1, 0, &[5000])).is_err());
        assert!(whole_number(&numeric(0, -0x4000, &[])).is_err());
    }
}
