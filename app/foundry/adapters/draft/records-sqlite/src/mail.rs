use foundry_records_draft::{ActionEnvelope, RecordsLog, RecordsLogError};
use mail_api::{ChangeFeed, Clock, Consumer, Dirty, Error, FeedRead, Resume};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

fn storage(error: RecordsLogError) -> Error {
    match error {
        RecordsLogError::IdempotencyConflict { .. } => Error::Conflict,
        RecordsLogError::Storage { .. } => Error::Unavailable,
    }
}

fn publish(records: &mut dyn RecordsLog, dirty: &Dirty, revision: u64) -> Result<(), Error> {
    if dirty.account.is_empty() || dirty.account.len() > 256 || revision == 0 {
        return Err(Error::Invalid);
    }
    let account = format!("mail/{:x}", Sha256::digest(&dirty.account));
    let key = format!("{account}/{revision}");
    let mut event = ActionEnvelope::new(
        &dirty.tenant,
        &account,
        "mail.account.changed",
        key,
        1,
        revision.to_be_bytes().to_vec(),
        Clock.now_secs() as u64 * 1000,
    )
    .map_err(|_| Error::Invalid)?;
    match records.append(event.clone()) {
        Ok(_) => Ok(()),
        Err(RecordsLogError::IdempotencyConflict { .. }) => {
            // Concurrent consumers can timestamp the same revision differently.
            // Only the stored observation time may differ from this publication.
            let winner = records
                .spent(&event.tenant_id, &event.idempotency_key)
                .map_err(storage)?
                .ok_or(Error::Conflict)?;
            event.observed_at_epoch_ms = winner.envelope.observed_at_epoch_ms;
            if winner.envelope == event {
                Ok(())
            } else {
                Err(Error::Conflict)
            }
        }
        Err(error) => Err(storage(error)),
    }
}

/// Consume one round of the Foundry Records feed. The first observation of
/// an account is its current tail. Subsequent pages carry whole revisions.
pub fn consume_mail(
    feed: &dyn ChangeFeed,
    records: &mut dyn RecordsLog,
    resume: &mut Resume,
    limit: usize,
) -> Result<usize, Error> {
    consume_checked(feed, records, resume, limit, || Ok(()))
}

pub(super) fn consume_checked(
    feed: &dyn ChangeFeed,
    records: &mut dyn RecordsLog,
    resume: &mut Resume,
    limit: usize,
    before_ack: impl Fn() -> Result<(), Error>,
) -> Result<usize, Error> {
    let c = Consumer::FoundryRecords;
    let now = Clock.now_secs();
    let limit = limit.min(1000);
    let mut count = 0;
    for dirty in feed.dirty(c, resume, now, 8, limit)? {
        if count >= limit {
            break;
        }
        // A single busy account can fill the round before we visit the
        // remainder of the scheduled page. Resume after the last visit.
        resume.after_tenant = Some(dirty.tenant.clone());
        let FeedRead::Changes {
            cursor,
            initial,
            page,
        } = feed.changes(c, &dirty.account, 10_000)?
        else {
            continue;
        };
        if page.below_floor() || cursor.0 != page.since || page.revision < cursor.0 {
            return Err(Error::Conflict);
        }
        let mut revisions = BTreeSet::new();
        if initial {
            revisions.insert(cursor.0);
        }
        for (rev, _) in page.rows {
            if rev <= cursor.0 || rev > page.revision {
                return Err(Error::Conflict);
            }
            revisions.insert(rev);
        }
        revisions.insert(page.revision);
        for rev in revisions.into_iter().take(limit - count) {
            if rev != 0 {
                if let Err(error) = publish(records, &dirty, rev) {
                    if matches!(error, Error::Conflict | Error::Invalid) {
                        feed.poison(c, &dirty.account, "records-replay-conflict")?;
                    }
                    return Err(error);
                }
                count += 1;
            }
            before_ack()?;
            feed.acknowledge(c, &dirty.account, rev, now, 0)?;
        }
    }
    Ok(count)
}
