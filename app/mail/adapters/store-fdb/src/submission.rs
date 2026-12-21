use crate::{FdbStore, query::Index, queue::Job, transaction::Tx};
use mail_api::{
    SubmissionAcceptance, SubmissionChanges, SubmissionFailure, SubmissionPage,
    SubmissionSelection, SubmissionStore,
};
use mail_kernel::{
    Error, Message, SubmissionDelivered, SubmissionDeliveryStatus, SubmissionQuery,
    SubmissionRecord, UndoStatus,
};
use std::collections::BTreeSet;

fn reset(record: &mut SubmissionRecord) {
    for status in record.delivery_status.values_mut() {
        status.delivered = SubmissionDelivered::Unknown;
        status.smtp_reply = "250 2.1.5 Queued".into();
    }
}

impl Tx<'_> {
    pub fn submission_head(&self, id: &str) -> Result<(u64, usize), Error> {
        if !mail_kernel::valid_identifier(id) {
            return Err(Error::NotFound);
        }
        if let Some(head) = self.cached(&self.account(id).tag(b'S'))? {
            return Ok(head);
        }
        self.header(id)?;
        Ok((0, 0))
    }

    fn check(&self, id: &str, revision: u64) -> Result<(), Error> {
        if self.submission_head(id)?.0 != revision {
            Err(Error::Conflict)
        } else {
            Ok(())
        }
    }

    fn change(
        &mut self,
        account: &str,
        id: &str,
        after: Option<&SubmissionRecord>,
    ) -> Result<u64, Error> {
        let (head, count) = self.submission_head(account)?;
        let revision = head.checked_add(1).ok_or(Error::OverQuota)?;
        let root = self.account(account);
        let key = root.clone().tag(b's').part(id);
        let index = root.clone().tag(b'i').part(id);
        let before: Option<SubmissionRecord> = self.cached(&key)?;
        let count = count
            .checked_sub(usize::from(before.is_some()))
            .ok_or(Error::Unavailable)?
            + usize::from(after.is_some());
        if count > 10_000 {
            return Err(Error::OverQuota);
        }
        if let Some(record) = after {
            self.set(&key, record)?;
            self.set(&index, &Index::from(record))?;
        } else {
            if before.is_none() {
                return Err(Error::NotFound);
            }
            self.remove(&key);
            self.remove(&index);
        }
        let changes = root.clone().tag(b'V');
        let version = changes.clone().u64(revision);
        self.set(&version.clone().tag(0), &before)?;
        self.set(&version.tag(1), &after)?;
        let log = root.clone().tag(b'I');
        self.set(
            &log.clone().u64(revision),
            &(id, before.as_ref().map(Index::from)),
        )?;
        if revision > 10_000 {
            self.clear(changes.u64(revision - 10_000).range());
            self.remove(&log.u64(revision - 10_000));
        }
        self.set(&root.tag(b'S'), &(revision, count))?;
        Ok(revision)
    }

    pub fn settle(
        &mut self,
        job: &Job,
        delivered: SubmissionDelivered,
        code: u16,
    ) -> Result<(), Error> {
        let Some(owner) = &job.owner else {
            return Ok(());
        };
        let pending = !self
            .rows(self.jobs(&job.message).range(), 1, false)?
            .is_empty();
        if !pending {
            self.remove(&self.root.clone().tag(b'L').part(&job.message));
        }
        if let Some(mut record) =
            self.cached::<SubmissionRecord>(&self.account(owner).tag(b's').part(&job.message))?
            && record.undo_status == UndoStatus::Pending
        {
            let previous = record.clone();
            if !pending {
                record.undo_status = UndoStatus::Final;
                reset(&mut record);
            } else if let Some(status) = record.delivery_status.get_mut(&job.address) {
                status.delivered = delivered;
                status.smtp_reply = code.to_string();
            }
            if previous != record {
                self.change(owner, &job.message, Some(&record))?;
            }
        }
        Ok(())
    }
}

impl SubmissionStore for FdbStore {
    fn submissions(
        &self,
        account: &str,
        ids: Option<&[String]>,
    ) -> Result<SubmissionSelection, Error> {
        if ids.is_some_and(|i| i.len() > 256) {
            return Err(Error::OverQuota);
        }
        self.run(|tx| {
            let revision = tx.submission_head(account)?.0;
            let prefix = tx.account(account).tag(b's');
            let records = if let Some(ids) = ids {
                let mut selected = Vec::new();
                for id in ids.iter().collect::<BTreeSet<_>>() {
                    if let Some(record) = tx.get(&prefix.clone().part(id))? {
                        selected.push(record);
                    }
                }
                selected
            } else {
                let records = tx.list(&prefix, 257)?;
                if records.len() > 256 {
                    return Err(Error::OverQuota);
                }
                records
            };
            Ok(SubmissionSelection { revision, records })
        })
    }

    fn accept_submission(
        &self,
        account: &str,
        revision: u64,
        acceptance: SubmissionAcceptance,
    ) -> Result<SubmissionSelection, Error> {
        let mut template = acceptance.record;
        if template.identity_id != account
            || !template.id.is_empty()
            || !(0..=i64::MAX - 432000).contains(&template.send_at)
            || template.undo_status != UndoStatus::Pending
        {
            return Err(Error::Invalid);
        }
        let mut envelope = self.envelope(&template.envelope.mail_from.email, &acceptance.raw)?;
        envelope.owner = Some(account);
        envelope.send_at = template.send_at;
        template.id = envelope.id.clone();
        let mut recipients = Vec::new();
        template.delivery_status.clear();
        for recipient in &mut template.envelope.rcpt_to {
            if let Some((local, domain)) = recipient.email.rsplit_once('@') {
                recipient.email = format!("{local}@{}", domain.to_ascii_lowercase());
            }
            recipients.push(recipient.email.clone());
            template.delivery_status.insert(
                recipient.email.clone(),
                SubmissionDeliveryStatus {
                    smtp_reply: "250 2.1.5 Queued".into(),
                    delivered: SubmissionDelivered::Queued,
                },
            );
        }
        if serde_json::to_vec(&template)
            .map_err(|_| Error::Invalid)?
            .len()
            > 65536
        {
            return Err(Error::OverQuota);
        }
        self.run(|tx| {
            tx.check(account, revision)?;
            if tx.header(account)?.revision != acceptance.email_revision {
                return Err(Error::Conflict);
            }
            let email: Message = tx.require(&tx.message(account, &template.email_id))?;
            let mut record = template.clone();
            record.thread_id = email.thread_id().to_string();
            envelope.submit(tx, account, &recipients, acceptance.allow_remote)?;
            let revision = tx.change(account, &record.id, Some(&record))?;
            Ok(SubmissionSelection {
                revision,
                records: vec![record],
            })
        })
    }

    fn cancel_submission(
        &self,
        account: &str,
        revision: u64,
        id: &str,
    ) -> Result<SubmissionSelection, SubmissionFailure> {
        self.try_run(|tx| {
            tx.check(account, revision)?;
            let mut record: SubmissionRecord = tx
                .cached(&tx.account(account).tag(b's').part(id))?
                .ok_or(Error::NotFound)?;
            let jobs = tx.list::<Job>(&tx.jobs(id), 101)?;
            if record.undo_status != UndoStatus::Pending
                || jobs.is_empty()
                || jobs.len() > 100
                || tx
                    .get::<bool>(&tx.root.clone().tag(b'L').part(id))?
                    .unwrap_or(false)
                || jobs
                    .iter()
                    .any(|j| j.attempt != 0 || j.owner.as_deref() != Some(account))
            {
                return Err(SubmissionFailure::CannotUnsend);
            }
            for job in jobs {
                job.unschedule(tx);
                job.release(tx)?;
            }
            record.undo_status = UndoStatus::Canceled;
            reset(&mut record);
            let revision = tx.change(account, id, Some(&record))?;
            Ok(SubmissionSelection {
                revision,
                records: vec![record],
            })
        })
    }

    fn destroy_submission(&self, account: &str, revision: u64, id: &str) -> Result<u64, Error> {
        self.run(|tx| {
            tx.check(account, revision)?;
            tx.change(account, id, None)
        })
    }

    fn query_submissions(
        &self,
        account: &str,
        revision: Option<u64>,
        query: &SubmissionQuery,
    ) -> Result<SubmissionPage, SubmissionFailure> {
        self.try_run(|tx| tx.query(account, revision, query))
    }

    fn submission_changes(
        &self,
        account: &str,
        since: u64,
        limit: usize,
    ) -> Result<SubmissionChanges, Error> {
        if !(1..=10_000).contains(&limit) {
            return Err(Error::Invalid);
        }
        self.run(|tx| {
            let latest = tx.submission_head(account)?.0;
            if since > latest || latest - since > 10_000 {
                return Err(Error::Conflict);
            }
            let revision = latest.min(since.saturating_add(limit as u64));
            let changes = tx.submission_page(account, since, revision)?;
            Ok(SubmissionChanges {
                revision,
                has_more: revision < latest,
                changes,
            })
        })
    }
}
