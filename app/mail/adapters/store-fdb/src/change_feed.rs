use crate::{
    FdbStore,
    key::Key,
    transaction::{Tx, decode},
};
use mail_api::{AuditRow, ChangeFeed, Consumer, Cursor, Dirty, FeedRead, Resume};
use mail_kernel::{Account, Error};
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Mark {
    pub due: i64,
    order: u64,
    pub poison: Option<String>,
}

impl Tx<'_> {
    pub fn cursor(&self, c: Consumer, id: &str) -> Key {
        self.account(id).tag(b'C').part(c.name())
    }

    pub fn position(&self, c: Consumer, a: &Account) -> Result<u64, Error> {
        Ok(self.get(&self.cursor(c, &a.id))?.unwrap_or(a.revision))
    }

    pub fn dirty_key(&self, c: Consumer, id: &str) -> Key {
        self.account(id).tag(b'B').part(c.name())
    }

    fn ready(&self, c: Consumer) -> Key {
        self.root.clone().tag(b'W').part(c.name())
    }
    fn poisoned(&self, c: Consumer) -> Key {
        self.root.clone().tag(b'X').part(c.name())
    }
    fn index(&self, c: Consumer, a: &Account, mark: &Mark) -> Key {
        if mark.poison.is_some() {
            self.poisoned(c).part(&a.id)
        } else {
            self.ready(c)
                .raw(a.tenant.as_bytes())
                .tag(0)
                .i64(mark.due)
                .u64(mark.order)
                .part(&a.id)
        }
    }

    pub fn mark(&mut self, c: Consumer, a: &Account) -> Result<(), Error> {
        if self.get::<Mark>(&self.dirty_key(c, &a.id))?.is_none() {
            self.update(c, a, Some(Mark::default()))?;
        }
        Ok(())
    }

    pub fn update(&mut self, c: Consumer, a: &Account, next: Option<Mark>) -> Result<(), Error> {
        let key = self.dirty_key(c, &a.id);
        if let Some(old) = self.get::<Mark>(&key)? {
            self.remove(&self.index(c, a, &old));
        }
        if let Some(mut mark) = next {
            if mark.order == 0 {
                let order = self.root.clone().tag(b'R').part(c.name()).part(&a.tenant);
                mark.order = self
                    .get::<u64>(&order)?
                    .unwrap_or_default()
                    .checked_add(1)
                    .ok_or(Error::OverQuota)?;
                self.set(&order, &mark.order)?;
            }
            self.set(&key, &mark)?;
            self.set(
                &self.index(c, a, &mark),
                &(&a.tenant, &a.id, mark.due, mark.poison),
            )?;
        } else {
            self.remove(&key);
        }
        Ok(())
    }

    fn schedule(
        &self,
        c: Consumer,
        resume: &Resume,
        now: i64,
        cap: usize,
        limit: usize,
    ) -> Result<(Vec<Dirty>, Resume), Error> {
        let prefix = self.ready(c);
        let mut next = resume.clone();
        let mut out = Vec::new();
        let mut first = prefix.range();
        let mut wrap = prefix.range();
        if let Some(after) = &resume.after_tenant {
            first.begin = prefix.clone().raw(after.as_bytes()).tag(0).range().end;
        }
        wrap.end = first.begin.clone();
        let mut budget = limit.saturating_add(64);
        for mut range in [first, wrap] {
            while out.len() < limit && cap > 0 && budget > 0 {
                let Some((_, value)) = self.rows(range.clone(), 1, false)?.pop() else {
                    break;
                };
                crate::mapped();
                budget -= 1;
                let (tenant, _, _, _): (String, String, i64, Option<String>) = decode(&value)?;
                let group = prefix.clone().raw(tenant.as_bytes()).tag(0);
                let mut due = group.range();
                range.begin = due.end.clone();
                due.end = group.i64(now).range().end;
                for (_, value) in self.rows(due, cap.min(limit - out.len()), false)? {
                    let (tenant, account, not_before, _): (String, String, i64, Option<String>) =
                        decode(&value)?;
                    crate::mapped();
                    out.push(Dirty {
                        tenant,
                        account,
                        not_before,
                    });
                }
                next.after_tenant = Some(tenant);
            }
        }
        Ok((out, next))
    }
}

impl ChangeFeed for FdbStore {
    fn dirty(
        &self,
        c: Consumer,
        resume: &mut Resume,
        now: i64,
        per_tenant: usize,
        limit: usize,
    ) -> Result<Vec<Dirty>, Error> {
        let (items, next) =
            self.run(|tx| tx.schedule(c, resume, now, per_tenant, limit.min(1000)))?;
        *resume = next;
        Ok(items)
    }

    fn changes(&self, c: Consumer, id: &str, limit: usize) -> Result<FeedRead, Error> {
        self.run(|tx| {
            let a = tx.header(id)?;
            let cursor = Cursor(tx.position(c, &a)?);
            if cursor.0 < a.history_floor {
                let mut mark = tx.get::<Mark>(&tx.dirty_key(c, id))?.unwrap_or_default();
                if mark.poison.is_none() {
                    mark.poison = Some("cursor-below-floor".into());
                    tx.update(c, &a, Some(mark))?;
                }
                Ok(FeedRead::BelowFloor {
                    cursor,
                    floor: a.history_floor,
                })
            } else {
                Ok(FeedRead::Changes {
                    cursor,
                    page: tx.history(id, cursor.0, limit)?,
                })
            }
        })
    }

    fn acknowledge(
        &self,
        c: Consumer,
        id: &str,
        revision: u64,
        now: i64,
        delay: i64,
    ) -> Result<(), Error> {
        self.run(|tx| {
            let a = tx.header(id)?;
            if revision > a.revision || revision < a.history_floor {
                return Err(Error::Conflict);
            }
            let mark = tx.get::<Mark>(&tx.dirty_key(c, id))?;
            if mark.as_ref().is_some_and(|m| m.poison.is_some()) {
                return Err(Error::Forbidden);
            }
            let key = tx.cursor(c, id);
            let through = revision.max(tx.get(&key)?.unwrap_or(0));
            tx.set(&key, &through)?;
            let next = (through < a.revision).then(|| Mark {
                due: now.saturating_add(delay.max(0)),
                ..Mark::default()
            });
            tx.update(c, &a, next)
        })
    }

    fn poison(&self, c: Consumer, id: &str, reason: &str) -> Result<(), Error> {
        self.run(|tx| {
            let a = tx.header(id)?;
            let mut mark = tx.get::<Mark>(&tx.dirty_key(c, id))?.unwrap_or_default();
            mark.poison = Some(reason.into());
            tx.update(c, &a, Some(mark))
        })
    }
    fn poisoned(&self, c: Consumer) -> Result<Vec<(Dirty, String)>, Error> {
        self.run(|tx| {
            let rows = tx.list::<(String, String, i64, String)>(&tx.poisoned(c), usize::MAX)?;
            Ok(rows
                .into_iter()
                .map(|(tenant, account, not_before, reason)| {
                    (
                        Dirty {
                            tenant,
                            account,
                            not_before,
                        },
                        reason,
                    )
                })
                .collect())
        })
    }
    fn cursors(&self, id: &str, enabled: &[Consumer]) -> Result<Vec<(Consumer, u64)>, Error> {
        self.run(|tx| {
            tx.header(id)?;
            let mut rows = Vec::new();
            for &c in enabled {
                if let Some(r) = tx.get(&tx.cursor(c, id))? {
                    rows.push((c, r));
                }
            }
            Ok(rows)
        })
    }
    fn reconcile(&self, c: Consumer, operator: &str, reason: &str) -> Result<u64, Error> {
        self.operate(c, None, false, operator, reason)
    }
    fn retire_cursor(
        &self,
        c: Consumer,
        tenant: Option<&str>,
        operator: &str,
        reason: &str,
    ) -> Result<u64, Error> {
        self.operate(c, tenant, true, operator, reason)
    }
    fn dead_letter(
        &self,
        c: Consumer,
        id: &str,
        revision: u64,
        operator: &str,
        reason: &str,
    ) -> Result<(), Error> {
        self.run(|tx| {
            let a = tx.header(id)?;
            if revision < a.history_floor
                || revision > a.revision
                || !tx
                    .get::<Mark>(&tx.dirty_key(c, id))?
                    .is_some_and(|m| m.poison.is_some())
            {
                return Err(Error::Conflict);
            }
            let cursor = tx.cursor(c, id);
            let through = revision.max(tx.get(&cursor)?.unwrap_or(0));
            tx.set(&cursor, &through)?;
            tx.update(c, &a, Some(Mark::default()))?;
            tx.audit_action(
                "dead-letter",
                operator,
                reason,
                format!(
                    "consumer={} tenant={} account={} revision={revision}",
                    c.name(),
                    a.tenant,
                    id
                ),
            )
        })
    }
    fn audit(&self, limit: usize) -> Result<Vec<AuditRow>, Error> {
        self.run(|tx| tx.audit_rows(limit))
    }
}
