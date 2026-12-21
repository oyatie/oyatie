use crate::{
    FdbStore,
    queue::Job,
    transaction::{Tx, nonce, now},
};
use mail_api::{DeliveryOutcome, DeliveryTarget, OutboundLease, QueuedMessage, SubmissionQueue};
use mail_kernel::{Error, SubmissionDelivered};

impl Tx<'_> {
    fn outbound(&self, l: &OutboundLease) -> Result<Job, Error> {
        self.leased(
            &self.job(&l.message, &l.account, Some(&l.recipient)),
            l.epoch,
            l.attempt,
        )
    }
}

impl SubmissionQueue for FdbStore {
    fn enqueue_submission(
        &self,
        account: &str,
        sender: &str,
        recipients: &[String],
        raw: &[u8],
    ) -> Result<String, Error> {
        let envelope = self.envelope(sender, raw)?;
        self.run(|tx| envelope.submit(tx, account, recipients, true))?;
        Ok(envelope.id)
    }

    fn claim_outbound(&self, limit: usize) -> Result<Vec<OutboundLease>, Error> {
        self.run(|tx| {
            tx.claim(true, limit)?
                .into_iter()
                .map(|j| {
                    Ok(OutboundLease {
                        message: j.message,
                        account: j.account,
                        recipient: j.address,
                        epoch: j.epoch,
                        attempt: j.attempt,
                    })
                })
                .collect()
        })
    }

    fn outbound_message(&self, lease: &OutboundLease) -> Result<QueuedMessage, Error> {
        self.queued(self.run(|tx| tx.outbound(lease))?)
    }

    fn renew_outbound(&self, lease: &OutboundLease) -> Result<(), Error> {
        self.run(|tx| {
            let mut job = tx.outbound(lease)?;
            job.unschedule(tx);
            job.due = tx.now + mail_api::QUEUE_LEASE_SECS;
            job.schedule(tx)
        })
    }

    fn finish_outbound(
        &self,
        lease: &OutboundLease,
        outcome: DeliveryOutcome,
    ) -> Result<(), Error> {
        let code = match outcome {
            DeliveryOutcome::Delivered => 250,
            DeliveryOutcome::Temporary(c @ 400..500) | DeliveryOutcome::Permanent(c @ 500..600) => {
                c
            }
            _ => return Err(Error::Invalid),
        };
        let notice = if code == 250 {
            None
        } else {
            let job = self.run(|tx| tx.outbound(lease))?;
            let expired =
                job.attempt >= mail_api::retry::MAX_ATTEMPTS || job.release <= now()? - 432000;
            if code >= 500 || expired {
                let raw = notice_body(&job, code, expired)?;
                Some(self.envelope("", raw.as_bytes())?)
            } else {
                None
            }
        };
        self.run(|tx| {
            let mut job = tx.outbound(lease)?;
            let (delivered, reply) = if code == 250 {
                job.unschedule(tx);
                job.release(tx)?;
                (SubmissionDelivered::Yes, 250)
            } else if let Some(envelope) = &notice {
                job.unschedule(tx);
                job.release(tx)?;
                envelope.local(
                    tx,
                    &[DeliveryTarget {
                        account: job.account.clone(),
                        address: job.sender.clone(),
                    }],
                    true,
                )?;
                (
                    SubmissionDelivered::No,
                    if code >= 500 { code } else { 554 },
                )
            } else {
                if job.expired(tx) {
                    return Err(Error::Busy);
                }
                job.defer(tx)?;
                (SubmissionDelivered::Queued, code)
            };
            tx.settle(&job, delivered, reply)
        })
    }
}

fn notice_body(job: &Job, code: u16, expired: bool) -> Result<String, Error> {
    let id = nonce()?;
    let status = if expired { "5.4.7" } else { "5.0.0" };
    let date = mail_builder::headers::date::Date::new(now()?).to_rfc822();
    Ok(format!(
        "From: Mail Delivery System <MAILER-DAEMON@localhost>\r\nTo: {}\r\nDate: {date}\r\nMessage-ID: <{id}@localhost>\r\nAuto-Submitted: auto-generated\r\nSubject: Delivery failure\r\nMIME-Version: 1.0\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"{id}\"\r\n\r\n--{id}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nDelivery to {} failed.\r\n\r\n--{id}\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; localhost\r\nOriginal-Envelope-Id: {}\r\n\r\nFinal-Recipient: rfc822; {}\r\nAction: failed\r\nStatus: {status}\r\nDiagnostic-Code: smtp; {code}\r\n\r\n--{id}--\r\n",
        job.sender, job.address, job.message, job.address
    ))
}
