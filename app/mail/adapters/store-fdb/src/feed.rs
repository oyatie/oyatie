use crate::change_feed::Mark;
use crate::{
    FdbStore,
    key::{Key, read_u64},
    transaction::{Tx, decode},
};
use mail_api::{Consumer, Cursor, HistoryPage};
use mail_kernel::{Account, Error, HistoryEntry, Retention, RetentionPolicy};

impl Tx<'_> {
    pub fn observe(&mut self, c: Consumer, a: &Account) -> Result<(Cursor, bool), Error> {
        if let Some(rev) = self.get(&self.cursor(c, &a.id))? {
            return Ok((Cursor(rev), false));
        }
        let key = self.dirty_key(c, &a.id);
        if let Some(mut mark) = self.get::<Mark>(&key)? {
            if let Some(start) = mark.start {
                return Ok((Cursor(start), true));
            }
            mark.start = Some(a.revision);
            self.set(&key, &mark)?;
        }
        Ok((Cursor(a.revision), true))
    }

    fn position(&self, c: Consumer, a: &Account) -> Result<u64, Error> {
        if let Some(rev) = self.get(&self.cursor(c, &a.id))? {
            return Ok(rev);
        }
        Ok(self
            .get::<Mark>(&self.dirty_key(c, &a.id))?
            .and_then(|mark| mark.start)
            .unwrap_or(a.revision))
    }

    pub fn record(&mut self, a: &Account, entries: &[HistoryEntry]) -> Result<(), Error> {
        let root = self.account(&a.id);
        let history = root.clone().tag(b'H').u64(a.revision);
        for (index, entry) in entries.iter().enumerate() {
            self.set(&history.clone().u64(index as u64), entry)?;
        }
        let stamp = root.clone().tag(b'Z');
        let now = self.now.max(self.get(&stamp)?.unwrap_or(0));
        self.set(&stamp, &now)?;
        self.set(&root.tag(b'A').i64(now).u64(a.revision), &a.revision)?;
        for consumer in self.enabled {
            self.mark(*consumer, a)?;
        }
        Ok(())
    }

    pub fn history(&self, id: &str, since: u64, limit: usize) -> Result<HistoryPage, Error> {
        let account = self.header(id)?;
        if since > account.revision {
            return Err(Error::Conflict);
        }
        let mut page = HistoryPage {
            since,
            revision: account.revision,
            floor: account.history_floor,
            ..HistoryPage::default()
        };
        if page.below_floor() || since == account.revision {
            return Ok(page);
        }
        let prefix = self.account(id).tag(b'H');
        let limit = limit.clamp(1, 10_000);
        let mut range = prefix.range();
        range.begin = prefix.clone().u64(since + 1).into_bytes();
        for (key, value) in self.rows(range, limit + 1, false)? {
            let revision = revision(&prefix, &key)?;
            if page.rows.len() == limit {
                page.rows.retain(|(r, _)| *r < revision);
                page.has_more = true;
                page.revision = page.rows.last().ok_or(Error::OverQuota)?.0;
                break;
            }
            page.rows.push((revision, decode(&value)?));
        }
        Ok(page)
    }

    pub fn compact(
        &mut self,
        id: &str,
        now: i64,
        policy: RetentionPolicy,
        cursors: &[(Consumer, u64)],
    ) -> Result<Retention, Error> {
        let mut a = self.header(id)?;
        let history = self.account(id).tag(b'H');
        let times = self.account(id).tag(b'A');
        let mut wanted = a.history_floor;
        let cutoff = now.saturating_sub(policy.max_age_secs);
        let mut by_age = times.range();
        by_age.end = times.clone().i64(cutoff).into_bytes();
        if let Some((_, value)) = self.rows(by_age, 1, true)?.pop() {
            wanted = wanted.max(decode(&value)?);
        }
        let retain = usize::try_from(policy.max_rows).unwrap_or(usize::MAX);
        if retain < i32::MAX as usize
            && let Some((key, _)) = self.reverse_nth(history.range(), retain)?
        {
            wanted = wanted.max(revision(&history, &key)?);
        }
        let mut named: Vec<_> = cursors.iter().map(|(c, r)| (c.name(), *r)).collect();
        for c in self.enabled {
            named.push((c.name(), self.position(*c, &a)?));
        }
        let result = policy.floor(a.history_floor, wanted.min(a.revision), &named);
        let floor = match &result {
            Retention::Advanced { floor } | Retention::Blocked { floor, .. } => *floor,
        };
        if floor > a.history_floor {
            let mut range = history.range();
            range.end = history.u64(floor).range().end;
            self.clear(range);
            // Timestamps are monotonic per account. The floor can be between two
            // commits, so use the final retained boundary rather than wall time.
            if let Some((mut last, _)) = self.rows(by_age_for_clear(&times, cutoff), 1, true)?.pop()
                && revision_from_end(&last)? <= floor
            {
                last.push(0);
                self.clear(crate::key::KeyRange {
                    begin: times.into_bytes(),
                    end: last,
                });
            }
            a.history_floor = floor;
            self.save_header(a)?;
        }
        Ok(result)
    }
}

fn revision(prefix: &Key, key: &[u8]) -> Result<u64, Error> {
    read_u64(key, prefix.as_bytes().len()).ok_or(Error::Unavailable)
}

fn by_age_for_clear(times: &Key, cutoff: i64) -> crate::key::KeyRange {
    crate::key::KeyRange {
        begin: times.as_bytes().to_vec(),
        end: times.clone().i64(cutoff).into_bytes(),
    }
}
fn revision_from_end(key: &[u8]) -> Result<u64, Error> {
    read_u64(key, key.len().saturating_sub(8)).ok_or(Error::Unavailable)
}
