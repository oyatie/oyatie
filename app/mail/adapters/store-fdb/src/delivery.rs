use crate::{FdbStore, queue::Job, transaction::Tx};
use mail_api::{DeliveryFailure, DeliveryLease, DeliveryQueue, DeliveryTarget, QueuedMessage};
use mail_kernel::{Error, SubmissionDelivered};

impl Tx<'_> {
    fn local(&self, lease: &DeliveryLease) -> Result<Job, Error> {
        self.leased(
            &self.job(&lease.message, &lease.account, None),
            lease.epoch,
            lease.attempt,
        )
    }
}

impl DeliveryQueue for FdbStore {
    fn enqueue(
        &self,
        sender: &str,
        recipients: &[DeliveryTarget],
        raw: &[u8],
    ) -> Result<String, Error> {
        let envelope = self.envelope(sender, raw)?;
        self.run(|tx| envelope.local(tx, recipients, false))?;
        Ok(envelope.id)
    }

    fn claim(&self, limit: usize) -> Result<Vec<DeliveryLease>, Error> {
        self.run(|tx| {
            tx.claim(false, limit)?
                .into_iter()
                .map(|j| {
                    Ok(DeliveryLease {
                        message: j.message,
                        account: j.account,
                        epoch: j.epoch,
                        attempt: j.attempt,
                    })
                })
                .collect()
        })
    }

    fn queued_message(&self, lease: &DeliveryLease) -> Result<QueuedMessage, Error> {
        self.queued(self.run(|tx| tx.local(lease))?)
    }

    fn finish(&self, lease: &DeliveryLease, outcome: Result<(), Error>) -> Result<(), Error> {
        self.run(|tx| {
            let mut job = tx.local(lease)?;
            let (delivered, code) = match outcome {
                Ok(()) => {
                    job.unschedule(tx);
                    job.release(tx)?;
                    (SubmissionDelivered::Yes, 250)
                }
                Err(e)
                    if job.expired(tx)
                        || mail_api::retry::classify(e) == mail_api::retry::Class::Terminal =>
                {
                    job.unschedule(tx);
                    let key = tx.account(&job.account).tag(b'F').part(&job.message);
                    tx.set(&key, &(&job, tx.now, format!("{e:?}")))?;
                    (SubmissionDelivered::No, 550)
                }
                Err(_) => {
                    job.defer(tx)?;
                    (SubmissionDelivered::Queued, 451)
                }
            };
            tx.settle(&job, delivered, code)
        })
    }

    fn failed_deliveries(
        &self,
        account: &str,
        limit: usize,
    ) -> Result<Vec<DeliveryFailure>, Error> {
        self.run(|tx| {
            let mut failures: Vec<_> = tx
                .list::<(Job, i64, String)>(&tx.account(account).tag(b'F'), 1000)?
                .into_iter()
                .map(|(job, failed_at, reason)| DeliveryFailure {
                    message: job.message,
                    account: job.account,
                    failed_at,
                    reason,
                })
                .collect();
            failures.sort_by_key(|f| f.failed_at);
            failures.truncate(limit);
            Ok(failures)
        })
    }

    fn retry_failed_delivery(&self, account: &str, message: &str) -> Result<(), Error> {
        self.run(|tx| {
            let key = tx.account(account).tag(b'F').part(message);
            let (mut job, _, _): (Job, i64, String) = tx.require(&key)?;
            job.release_charge(tx)?;
            job.charge(tx, false)?;
            job.owner = None;
            job.due = tx.now;
            job.claimed = false;
            job.attempt = 0;
            job.schedule(tx)?;
            tx.remove(&key);
            Ok(())
        })
    }
}
