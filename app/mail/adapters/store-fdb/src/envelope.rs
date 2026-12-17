use crate::{
    FdbStore,
    content::Content,
    queue::{Envelope, Job},
    threading::References,
    transaction::Tx,
    transaction::nonce,
};
use mail_api::QueuedMessage;
use mail_kernel::{Error, MAX_MESSAGE_BYTES, valid_address};

impl FdbStore {
    pub(crate) fn envelope<'a>(&self, sender: &'a str, raw: &[u8]) -> Result<Envelope<'a>, Error> {
        if !sender.is_empty() && !valid_address(sender) {
            return Err(Error::Invalid);
        }
        if raw.len() > MAX_MESSAGE_BYTES {
            return Err(Error::OverQuota);
        }
        References::parse(raw)?;
        let id = nonce()?;
        let content = self.describe(&format!("queue/{id}"), raw)?;
        self.run(|tx| {
            let due = tx.now + 360;
            tx.set(&tx.root.clone().tag(b'E').part(&id), &(due, 0usize))?;
            tx.set(
                &tx.root.clone().tag(b'e').i64(due).part(&id),
                &(&id, &content),
            )
        })?;
        self.publish(&content, raw)?;
        Ok(Envelope {
            id,
            sender,
            content,
            send_at: 0,
            owner: None,
        })
    }

    pub(crate) fn queued(&self, job: Job) -> Result<QueuedMessage, Error> {
        Ok(QueuedMessage {
            sender: job.sender,
            received_at: job.received,
            retry_at: job.release,
            raw: self.fetch(&job.content)?,
        })
    }
}

impl Tx<'_> {
    pub fn sweep_envelopes(&mut self, now: i64, limit: usize) -> Result<(), Error> {
        let prefix = self.root.clone().tag(b'e');
        let mut range = prefix.range();
        range.end = prefix.i64(now).range().end;
        for (key, value) in self.rows(range, limit, false)? {
            let (id, content): (String, Content) = crate::transaction::decode(&value)?;
            let active = self.root.clone().tag(b'E').part(&id);
            let (_, count): (i64, usize) = self.require(&active)?;
            if count != 0 {
                return Err(Error::Unavailable);
            }
            self.remove(&crate::key::Key::new(&key));
            self.remove(&active);
            self.discard(&content)?;
        }
        Ok(())
    }
}
impl Job {
    pub fn retain(&self, tx: &mut Tx<'_>) -> Result<(), Error> {
        let key = tx.root.clone().tag(b'E').part(&self.message);
        let (due, count): (i64, usize) = tx.require(&key)?;
        if count == 0 {
            if due <= tx.now {
                return Err(Error::Conflict);
            }
            tx.remove(&tx.root.clone().tag(b'e').i64(due).part(&self.message));
        }
        tx.set(&key, &(due, count + 1))
    }
    pub fn release(&self, tx: &mut Tx<'_>) -> Result<(), Error> {
        self.release_charge(tx)?;
        let key = tx.root.clone().tag(b'E').part(&self.message);
        let (due, count): (i64, usize) = tx.require(&key)?;
        if count == 1 {
            tx.remove(&key);
            tx.discard(&self.content)
        } else {
            tx.set(
                &key,
                &(due, count.checked_sub(1).ok_or(Error::Unavailable)?),
            )
        }
    }
}
