use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use tokio::sync::Semaphore;

use crate::error::{ApiError, ApiResult};

const SCHEMA_VERSION: i64 = 1;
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
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let mut writer = Connection::open(path)?;
        writer.pragma_update(None, "journal_mode", "WAL")?;
        // A confirmed voucher must survive a power cut.
        writer.pragma_update(None, "synchronous", "FULL")?;
        tune(&writer)?;
        migrate(&mut writer)?;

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

fn migrate(connection: &mut Connection) -> rusqlite::Result<()> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version == 0 {
        tx.execute_batch(include_str!("schema.sql"))?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    } else if version != SCHEMA_VERSION {
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "database schema {version} does not match this program ({SCHEMA_VERSION})"
        )));
    }
    tx.commit()
}
