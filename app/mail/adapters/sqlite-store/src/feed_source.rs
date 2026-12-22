use super::{OpenError, SCHEMA_VERSION, SchemaState, SqliteStore, feed, inspect, storage};
use mail_api::{Consumer, Error, FeedSource};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::path::Path;

impl SqliteStore {
    /// Never provision a fresh Mail store when starting a consumer.
    pub fn open_feed(path: &Path) -> Result<Self, OpenError> {
        if !path.is_file() || path == Path::new(":memory:") {
            return Err(Error::NotFound.into());
        }
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(storage)?;
        if !matches!(
            inspect(&db)?,
            SchemaState::Complete {
                version: SCHEMA_VERSION
            }
        ) {
            return Err(Error::Invalid.into());
        }
        validate_tables(&db)?;
        db.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(storage)?;
        db.execute_batch("PRAGMA synchronous=FULL")
            .map_err(storage)?;
        Ok(Self::from_connection(db))
    }
}

pub(super) fn registered(db: &Connection) -> Result<bool, Error> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='feed_destinations')",
        [],
        |row| row.get(0),
    ).map_err(storage)
}

pub(super) fn validate_tables(db: &Connection) -> Result<(), Error> {
    // Re-creating a missing cursor or initial observation would jump to
    // the current tail and skip every pending change.
    let complete: bool = db
        .query_row(
            "SELECT count(*)=6 FROM sqlite_schema WHERE type='table' AND name IN
         ('accounts', 'history', 'feed_dirty', 'feed_starts', 'feed_cursors', 'audit')",
            [],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !complete {
        return Err(Error::Unavailable);
    }
    Ok(())
}

fn destination(db: &Connection, consumer: Consumer) -> Result<Option<[u8; 32]>, Error> {
    if !db
        .query_row("SELECT EXISTS(SELECT 1 FROM accounts)", [], |row| {
            row.get::<_, bool>(0)
        })
        .map_err(storage)?
    {
        return Err(Error::NotFound);
    }
    if registered(db)?
        && let Some(id) = db
            .query_row(
                "SELECT log_id FROM feed_destinations WHERE consumer=?1",
                [consumer.name()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?
    {
        return Ok(Some(id));
    }
    let orphaned: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM feed_cursors WHERE consumer=?1)
          OR EXISTS(SELECT 1 FROM feed_starts WHERE consumer=?1)
          OR EXISTS(SELECT 1 FROM audit WHERE kind='destination-registered' AND detail=?1)",
            [consumer.name()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if orphaned {
        return Err(Error::Conflict);
    }
    Ok(None)
}

impl FeedSource for SqliteStore {
    fn destination(&self, consumer: Consumer) -> Result<Option<[u8; 32]>, Error> {
        let db = self.connection.lock().map_err(|_| Error::Unavailable)?;
        destination(&db, consumer)
    }

    fn register_destination(
        &self,
        consumer: Consumer,
        id: [u8; 32],
        operator: &str,
    ) -> Result<(), Error> {
        let mut db = self.connection.lock().map_err(|_| Error::Unavailable)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        if let Some(existing) = destination(&tx, consumer)? {
            return if existing == id {
                Ok(())
            } else {
                Err(Error::Conflict)
            };
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS feed_destinations(
                consumer TEXT PRIMARY KEY, log_id BLOB NOT NULL CHECK(length(log_id)=32)
             )",
        )
        .map_err(storage)?;
        let inserted = tx
            .execute(
                "INSERT INTO feed_destinations VALUES(?1,?2)",
                params![consumer.name(), id],
            )
            .map_err(storage)?;
        if inserted != 1 {
            return Err(Error::Unavailable);
        }
        feed::audited(
            &tx,
            "destination-registered",
            "initialize change consumer",
            operator,
            consumer.name(),
        )?;
        tx.commit().map_err(storage)
    }
}

pub(super) fn ready_tenants(
    db: &Connection,
    consumer: Consumer,
    resume: &mail_api::Resume,
    now: i64,
    limit: usize,
) -> Result<Vec<String>, Error> {
    let after = resume.after_tenant.as_deref().unwrap_or_default();
    let mut tenants = Vec::new();
    for comparison in [">", "<="] {
        if tenants.len() == limit {
            break;
        }
        let mut query = db
            .prepare(&format!(
                "SELECT DISTINCT tenant FROM feed_dirty
             WHERE consumer=?1 AND poison IS NULL AND not_before<=?2 AND tenant {comparison} ?3
             ORDER BY tenant LIMIT ?4"
            ))
            .map_err(storage)?;
        let rows = query
            .query_map(
                params![
                    consumer.name(),
                    now,
                    after,
                    (limit - tenants.len()).min(i64::MAX as usize) as i64
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(storage)?;
        for row in rows {
            crate::count_row();
            tenants.push(row.map_err(storage)?);
        }
    }
    Ok(tenants)
}
