#![forbid(unsafe_code)]

use foundry_records_sqlite_draft::MailLog;
use mail_api::{Consumer, Error, FeedSource, Resume};
use std::path::Path;

const RECORDS: Consumer = Consumer::FoundryRecords;

/// Bind once, before starting consumption. A failed or uncertain registration
/// cannot publish anything. Reopening checks the durable registration.
pub fn initialize(feed: &dyn FeedSource, path: &Path, operator: &str) -> Result<(), String> {
    if feed
        .destination(RECORDS)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("Foundry Records is already initialized for this Mail source".into());
    }
    let log =
        MailLog::create(path).map_err(|e| format!("cannot create a new Records log: {e:?}"))?;
    feed.register_destination(RECORDS, log.id(), operator)
        .map_err(|e| format!("cannot register Records log: {e}"))
}

pub struct Worker {
    feed: Box<dyn FeedSource>,
    log: MailLog,
    resume: Resume,
}

impl Worker {
    pub fn open(feed: Box<dyn FeedSource>, path: &Path) -> Result<Self, String> {
        let id = feed
            .destination(RECORDS)
            .map_err(|e| e.to_string())?
            .ok_or("no Records destination registered for this Mail source")?;
        let log = MailLog::open(path).map_err(|e| format!("cannot reopen Records log: {e:?}"))?;
        if id != log.id() {
            return Err(
                "Records log does not match the registered file for this Mail source".into(),
            );
        }
        Ok(Self {
            feed,
            log,
            resume: Resume::default(),
        })
    }

    pub fn poll(&mut self) -> Result<usize, Error> {
        self.log.consume(self.feed.as_ref(), &mut self.resume, 64)
    }
}
