use super::{SqliteRecordsLog, access_error, storage};
use foundry_records_draft::RecordsLogError;
use foundry_store_local_draft::{LocalStoreSet, StoreOpen};
use mail_api::{ChangeFeed, Error, Resume};
use sha2::{Digest, Sha256};
use std::path::Path;

/// A Mail destination never shares the Ontology action stream. Only explicit
/// initialization may create a file, and only on a previously unused path.
pub struct MailLog {
    log: SqliteRecordsLog,
    id: [u8; 32],
}

impl MailLog {
    pub fn create(path: &Path) -> Result<Self, RecordsLogError> {
        let access = LocalStoreSet::exclusive(&[(path.to_owned(), StoreOpen::CreateNew)])
            .and_then(|set| set.guard(path))
            .map_err(access_error)?;
        let log = SqliteRecordsLog::open_with_access(path, access)?;
        log.connection
            .execute_batch(
                "BEGIN IMMEDIATE;
             CREATE TABLE mail_destination (
                 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                 id BLOB NOT NULL CHECK(length(id)=32)
             );
             INSERT INTO mail_destination VALUES (1, randomblob(32));
             COMMIT;",
            )
            .map_err(storage)?;
        Self::verify(log)
    }

    pub fn open(path: &Path) -> Result<Self, RecordsLogError> {
        let access = LocalStoreSet::exclusive(&[(path.to_owned(), StoreOpen::Existing)])
            .and_then(|set| set.guard(path))
            .map_err(access_error)?;
        let log = SqliteRecordsLog::connect(path, access)?;
        let destination = Self::verify(log)?;
        destination.log.configure()?;
        Ok(destination)
    }

    fn verify(log: SqliteRecordsLog) -> Result<Self, RecordsLogError> {
        // Do not initialize a missing or broken action table on restart.
        log.connection
            .prepare("SELECT ordinal FROM action_log INDEXED BY action_log_idempotency LIMIT 0")
            .map_err(storage)?;
        let nonce: [u8; 32] = log
            .connection
            .query_row(
                "SELECT id FROM mail_destination WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .map_err(storage)?;
        log.access
            .validate(log.access.path())
            .map_err(access_error)?;
        // Copying a closed database copies its nonce, but the copy has a
        // different lifetime lock. Never let two files share one cursor.
        let file = log.access.access().identity();
        let id = Sha256::new()
            .chain_update(b"foundry.mail.records.local\0")
            .chain_update(nonce)
            .chain_update(file.device.to_be_bytes())
            .chain_update(file.inode.to_be_bytes())
            .finalize()
            .into();
        Ok(Self { log, id })
    }

    pub fn id(&self) -> [u8; 32] {
        self.id
    }

    pub fn consume(
        &mut self,
        feed: &dyn ChangeFeed,
        resume: &mut Resume,
        limit: usize,
    ) -> Result<usize, Error> {
        let access = self.log.access.clone();
        let validate = || {
            access
                .validate(access.path())
                .map_err(|_| Error::Unavailable)
        };
        validate()?;
        super::mail::consume_checked(feed, &mut self.log, resume, limit, validate)
    }
}
