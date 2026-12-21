use crate::{
    FdbStore,
    ffi::{ErrorPredicate, KeySelector, RangeOptions, Transaction},
    key::KeyRange,
    transaction::{Commit, Engine, Rows},
};
use mail_kernel::Error;

fn unavailable(error: crate::ffi::FdbError) -> Error {
    #[cfg(test)]
    eprintln!("FoundationDB transaction failed: {error}");
    if error.satisfies(ErrorPredicate::RetryableNotCommitted) {
        Error::Busy
    } else {
        Error::Unavailable
    }
}

impl FdbStore {
    pub(crate) fn engine(&self) -> Result<Box<dyn Engine + '_>, Error> {
        let tx = self.database().create_transaction().map_err(unavailable)?;
        tx.timeout_millis(4000).map_err(unavailable)?;
        Ok(Box::new(tx))
    }
}

impl Engine for Transaction {
    fn read(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.get(key, false)
            .block()
            .and_then(|r| r.value())
            .map_err(unavailable)
    }

    fn read_conflict(&self, key: &[u8]) -> Result<(), Error> {
        Transaction::read_conflict(self, key).map_err(unavailable)
    }
    fn read_many(&self, keys: &[crate::key::Key]) -> Result<Vec<Option<Vec<u8>>>, Error> {
        let futures: Vec<_> = keys.iter().map(|k| self.get(k.as_bytes(), false)).collect();
        futures
            .into_iter()
            .map(|f| f.block().and_then(|r| r.value()).map_err(unavailable))
            .collect()
    }

    fn range(
        &self,
        mut range: KeyRange,
        limit: usize,
        reverse: bool,
        offset: usize,
    ) -> Result<Rows, Error> {
        let mut rows = Vec::new();
        while rows.len() < limit {
            let options = RangeOptions {
                limit: (limit - rows.len()).min(256) as i32,
                reverse,
                ..RangeOptions::default()
            };
            let page = self
                .get_range(
                    KeySelector::new(
                        &range.begin,
                        false,
                        if !reverse && rows.is_empty() {
                            i32::try_from(offset.saturating_add(1)).map_err(|_| Error::OverQuota)?
                        } else {
                            1
                        },
                    ),
                    KeySelector::new(
                        &range.end,
                        false,
                        if reverse && rows.is_empty() {
                            1 - i32::try_from(offset).map_err(|_| Error::OverQuota)?
                        } else {
                            1
                        },
                    ),
                    options,
                )
                .block()
                .and_then(|r| r.key_values())
                .map_err(unavailable)?;
            if page.more {
                let last = page.pairs.last().ok_or(Error::Unavailable)?.0.clone();
                if reverse {
                    range.end = last;
                } else {
                    range.begin = last;
                    range.begin.push(0);
                }
            }
            rows.extend(page.pairs);
            if !page.more {
                break;
            }
        }
        Ok(rows)
    }

    fn put(&mut self, key: &[u8], value: &[u8]) {
        self.set(key, value)
    }
    fn clear(&mut self, range: KeyRange) {
        self.clear_range(&range.begin, &range.end)
    }
    fn commit(&mut self) -> Result<Commit, Error> {
        match Transaction::commit(self).block() {
            Ok(_) => Ok(Commit::Applied),
            Err(e) if e.satisfies(ErrorPredicate::MaybeCommitted) => Ok(Commit::Uncertain),
            Err(e) if e.satisfies(ErrorPredicate::RetryableNotCommitted) => {
                self.on_error(e).block().map_err(|_| Error::Busy)?;
                Ok(Commit::Retry)
            }
            Err(error) => Err(unavailable(error)),
        }
    }
}
