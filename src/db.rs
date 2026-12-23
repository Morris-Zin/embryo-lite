use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use tokio::sync::Semaphore;

use crate::error::{ApiError, ApiResult};

pub const SCHEMA_VERSION: i64 = 3;
/// The oldest version that can still be upgraded.
const OLDEST_VERSION: i64 = 2;
/// Each step takes the database one version further, starting at `OLDEST_VERSION`.
/// A released step is never edited: databases that already ran it would differ.
const UPGRADES: [&str; (SCHEMA_VERSION - OLDEST_VERSION) as usize] =
    [include_str!("upgrade_3.sql")];
const READERS: usize = 3;

struct Pool {
    connections: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
}

impl Pool {
    fn new(connections: Vec<Connection>) -> Self {
        let permits = Arc::new(Semaphore::new(connections.len()));
        Self {
            connections: Mutex::new(connections),
            permits,
        }
    }
}

/// One writer and a few readers over a single SQLite file.
#[derive(Clone)]
pub struct Db {
    // Closed first: only the writer can tidy the log file away when it closes last.
    readers: Arc<Pool>,
    writer: Arc<Pool>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut writer = Self::open_writer(path).map_err(|error| error.to_string())?;
        migrate(&mut writer, path)?;
        Self::with_readers(path, writer).map_err(|error| error.to_string())
    }

    fn open_writer(path: &Path) -> rusqlite::Result<Connection> {
        let writer = Connection::open(path)?;
        writer.pragma_update(None, "journal_mode", "WAL")?;
        // A confirmed voucher must survive a power cut.
        writer.pragma_update(None, "synchronous", "FULL")?;
        tune(&writer)?;
        Ok(writer)
    }

    fn with_readers(path: &Path, writer: Connection) -> rusqlite::Result<Self> {
        let mut readers = Vec::with_capacity(READERS);
        for _ in 0..READERS {
            let reader = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            tune(&reader)?;
            readers.push(reader);
        }
        Ok(Self {
            writer: Arc::new(Pool::new(vec![writer])),
            readers: Arc::new(Pool::new(readers)),
        })
    }

    /// Runs `work` in one transaction. Any error rolls everything back.
    pub async fn write<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction) -> ApiResult<T> + Send + 'static,
    {
        run(self.writer.clone(), move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = work(&tx)?;
            tx.commit()?;
            Ok(result)
        })
        .await
    }

    /// Runs `work` against one consistent snapshot.
    pub async fn read<T, F>(&self, work: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction) -> ApiResult<T> + Send + 'static,
    {
        run(self.readers.clone(), move |connection| {
            let tx = connection.transaction()?;
            work(&tx)
        })
        .await
    }
}

async fn run<T, F>(pool: Arc<Pool>, work: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce(&mut Connection) -> ApiResult<T> + Send + 'static,
{
    let permit = pool
        .permits
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    // The permit moves into the job, so a client that disconnects cannot free it early.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut lease = Lease::take(&pool)?;
        work(lease.connection())
    })
    .await
    .map_err(ApiError::internal)?
}

/// Returns the connection to its pool even if the work panics.
struct Lease<'a> {
    pool: &'a Pool,
    connection: Option<Connection>,
}

impl<'a> Lease<'a> {
    fn take(pool: &'a Pool) -> ApiResult<Self> {
        let connection = pool.connections.lock().map_err(ApiError::internal)?.pop();
        if connection.is_none() {
            return Err(ApiError::internal("connection pool is empty"));
        }
        Ok(Self { pool, connection })
    }

    fn connection(&mut self) -> &mut Connection {
        self.connection
            .as_mut()
            .expect("the lease holds a connection until it is dropped")
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let (Some(connection), Ok(mut free)) =
            (self.connection.take(), self.pool.connections.lock())
        {
            free.push(connection);
        }
    }
}

fn tune(connection: &Connection) -> rusqlite::Result<()> {
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.pragma_update(None, "cache_size", -4096)?;
    connection.set_prepared_statement_cache_capacity(64);
    Ok(())
}

/// Creates the tables, or brings an older database up to date. The file as it was is
/// kept beside it first, so going back to the older program stays possible.
fn migrate(connection: &mut Connection, path: &Path) -> Result<(), String> {
    let found = version(connection)?;
    if found == SCHEMA_VERSION {
        return Ok(());
    }
    if found != 0 && !(OLDEST_VERSION..SCHEMA_VERSION).contains(&found) {
        return Err(format!(
            "this program cannot open database version {found}, only {OLDEST_VERSION} to {SCHEMA_VERSION}"
        ));
    }
    if found != 0 {
        keep_copy(connection, path, found)?;
    }
    let upgrade = |connection: &mut Connection| -> rusqlite::Result<()> {
        // Rebuilding a table would otherwise trip over rows that point to it.
        connection.pragma_update(None, "foreign_keys", false)?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Exclusive)?;
        if found == 0 {
            tx.execute_batch(include_str!("schema.sql"))?;
        } else {
            for sql in &UPGRADES[(found - OLDEST_VERSION) as usize..] {
                tx.execute_batch(sql)?;
            }
        }
        let broken = tx.prepare("PRAGMA foreign_key_check")?.exists([])?;
        if broken {
            return Err(rusqlite::Error::InvalidParameterName(
                "rows point to missing records".to_owned(),
            ));
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        connection.pragma_update(None, "foreign_keys", true)
    };
    upgrade(connection).map_err(|error| format!("cannot prepare the database: {error}"))
}

pub fn version(connection: &Connection) -> Result<i64, String> {
    connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())
}

fn keep_copy(connection: &Connection, path: &Path, version: i64) -> Result<(), String> {
    let mut copy = path.as_os_str().to_owned();
    copy.push(format!(".version{version}"));
    let copy = Path::new(&copy);
    if copy.exists() {
        return Err(format!("move {} away first", copy.display()));
    }
    let name = copy.to_str().ok_or("the database path is not valid text")?;
    connection
        .execute("VACUUM INTO ?1", [name])
        .map_err(|error| format!("cannot copy the database before the upgrade: {error}"))?;
    eprintln!("upgrading the database; the old one is kept as {name}");
    Ok(())
}
