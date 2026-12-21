use crate::{
    FdbStore,
    change_feed::Mark,
    transaction::{Tx, decode},
};
use mail_api::{AuditRow, Consumer};
use mail_kernel::Error;

impl FdbStore {
    pub fn with_consumers(mut self, enabled: &[Consumer]) -> Self {
        self.enabled = enabled.to_vec();
        self.enabled.sort_unstable();
        self.enabled.dedup();
        self
    }
    pub fn consumers(&self) -> &[Consumer] {
        &self.enabled
    }
    pub fn account_ids(&self) -> Result<Vec<String>, Error> {
        self.run(|tx| tx.list(&tx.root.clone().tag(b'P'), usize::MAX))
    }
    pub(crate) fn operate(
        &self,
        c: Consumer,
        tenant: Option<&str>,
        retire: bool,
        operator: &str,
        reason: &str,
    ) -> Result<u64, Error> {
        self.run(|tx| {
            let mut count = 0;
            for id in tx.list::<String>(&tx.root.clone().tag(b'P'), usize::MAX)? {
                let a = tx.header(&id)?;
                if tenant.is_some_and(|t| t != a.tenant) {
                    continue;
                }
                let key = tx.cursor(c, &id);
                let cursor = tx.get::<u64>(&key)?;
                if retire {
                    if cursor.is_some() {
                        tx.remove(&key);
                        count += 1;
                    }
                    tx.update(c, &a, None)?;
                } else if cursor.is_some_and(|r| r < a.revision)
                    && tx.get::<Mark>(&tx.dirty_key(c, &id))?.is_none()
                {
                    tx.mark(c, &a)?;
                    count += 1;
                }
            }
            let kind = if retire {
                "cursor-retired"
            } else {
                "reconcile"
            };
            let detail = format!(
                "consumer={} tenant={} count={count}",
                c.name(),
                tenant.unwrap_or("*")
            );
            tx.audit_action(kind, operator, reason, detail)?;
            Ok(count)
        })
    }
}

impl Tx<'_> {
    pub fn audit_action(
        &mut self,
        kind: &str,
        operator: &str,
        reason: &str,
        detail: String,
    ) -> Result<(), Error> {
        if operator.trim().is_empty() || reason.trim().is_empty() {
            return Err(Error::Invalid);
        }
        let key = self.root.clone().tag(b'O');
        let id = self
            .get::<u64>(&key)?
            .unwrap_or_default()
            .checked_add(1)
            .ok_or(Error::OverQuota)?;
        self.set(&key, &id)?;
        let d =
            time::OffsetDateTime::from_unix_timestamp(self.now).map_err(|_| Error::Unavailable)?;
        let stamp = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            d.year(),
            d.month() as u8,
            d.day(),
            d.hour(),
            d.minute(),
            d.second()
        );
        self.set(
            &self.root.clone().tag(b'o').u64(id),
            &(id, kind, operator, reason, stamp, detail),
        )
    }
    pub fn audit_rows(&self, limit: usize) -> Result<Vec<AuditRow>, Error> {
        self.rows(self.root.clone().tag(b'o').range(), limit.min(1000), true)?
            .into_iter()
            .map(|(_, v)| {
                let (id, kind, operator, reason, at_utc, detail) = decode(&v)?;
                Ok(AuditRow {
                    id,
                    kind,
                    operator,
                    reason,
                    at_utc,
                    detail,
                })
            })
            .collect()
    }
}

impl Tx<'_> {
    fn destination(&self, consumer: Consumer) -> Result<Option<[u8; 32]>, Error> {
        if self
            .rows(self.root.clone().tag(b'P').range(), 1, false)?
            .is_empty()
        {
            return Err(Error::NotFound);
        }
        self.get(&self.root.clone().tag(b'T').part(consumer.name()))
    }
}

impl mail_api::FeedSource for FdbStore {
    fn destination(&self, consumer: Consumer) -> Result<Option<[u8; 32]>, Error> {
        self.run(|tx| tx.destination(consumer))
    }

    fn register_destination(
        &self,
        consumer: Consumer,
        id: [u8; 32],
        operator: &str,
    ) -> Result<(), Error> {
        self.run(|tx| {
            if let Some(existing) = tx.destination(consumer)? {
                return if existing == id {
                    Ok(())
                } else {
                    Err(Error::Conflict)
                };
            }
            tx.set(&tx.root.clone().tag(b'T').part(consumer.name()), &id)?;
            tx.audit_action(
                "destination-registered",
                operator,
                "initialize change consumer",
                consumer.name().into(),
            )
        })
    }
}
