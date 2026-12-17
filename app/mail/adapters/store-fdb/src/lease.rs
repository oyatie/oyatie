use crate::{
    FdbStore,
    transaction::{Tx, nonce},
};
use mail_api::{BATCH_LEASE_MESSAGES, BATCH_LEASE_SECS, NodeLease};
use mail_kernel::Error;

impl NodeLease for FdbStore {
    fn heartbeat(&self, node: &str, schema: u64, ttl: i64) -> Result<(), Error> {
        if node.is_empty() || node.len() > 512 || ttl <= 0 || schema == 0 {
            return Err(Error::Invalid);
        }
        self.run(|tx| {
            let expiry = tx.now.checked_add(ttl).ok_or(Error::Invalid)?;
            let key = tx.root.clone().tag(b'K').part(node);
            if let Some((version, until)) = tx.get::<(u64, i64)>(&key)?
                && until > tx.now
                && version != schema
            {
                return Err(Error::Conflict);
            }
            tx.set(&key, &(schema, expiry))
        })
    }
}

impl FdbStore {
    pub(crate) fn batch<T>(
        &self,
        id: &str,
        count: usize,
        mut f: impl FnMut(&mut Tx<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let token = nonce()?;
        let large = count > BATCH_LEASE_MESSAGES;
        if large {
            self.run(|tx| {
                let key = tx.account(id).tag(b'G');
                tx.header(id)?;
                if tx
                    .get::<(String, i64)>(&key)?
                    .is_some_and(|(_, expiry)| expiry > tx.now)
                {
                    return Err(Error::Busy);
                }
                tx.set(&key, &(&token, tx.now + BATCH_LEASE_SECS))
            })?;
        }
        let result = self.run(|tx| {
            let key = tx.account(id).tag(b'G');
            let lease = tx
                .get::<(String, i64)>(&key)?
                .filter(|(_, expiry)| *expiry > tx.now);
            if large {
                if !lease.is_some_and(|(owner, _)| owner == token) {
                    return Err(Error::Busy);
                }
                tx.remove(&key);
            } else if lease.is_some() {
                return Err(Error::Busy);
            }
            f(tx)
        });
        if large && result.is_err() {
            let _ = self.run(|tx| {
                let key = tx.account(id).tag(b'G');
                if tx
                    .get::<(String, i64)>(&key)?
                    .is_some_and(|(owner, _)| owner == token)
                {
                    tx.remove(&key)
                }
                Ok(())
            });
        }
        result
    }
}
