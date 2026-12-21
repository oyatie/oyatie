use crate::{
    FdbStore,
    key::KeyRange,
    transaction::{Commit, Engine, Rows},
};
use mail_kernel::Error;
use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
};

type Data = BTreeMap<Vec<u8>, Vec<u8>>;
#[derive(Default)]
pub(crate) struct Memory {
    data: Mutex<Data>,
    pub(super) fault: Mutex<Option<Fault>>,
}
pub(super) enum Fault {
    LostReply,
    LostReplyThenBusy(u8),
    BusyRead(u8),
    LostRequest,
    Conflict,
    Unavailable,
}

struct Batch<'a> {
    data: MutexGuard<'a, Data>,
    undo: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    fault: &'a Mutex<Option<Fault>>,
}

impl FdbStore {
    pub(crate) fn engine(&self) -> Result<Box<dyn Engine + '_>, Error> {
        let data = self.memory.data.lock().unwrap();
        Ok(Box::new(Batch {
            undo: BTreeMap::new(),
            data,
            fault: &self.memory.fault,
        }))
    }
}

impl Engine for Batch<'_> {
    fn read(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let mut fault = self.fault.lock().unwrap();
        if let Some(Fault::BusyRead(remaining)) = &mut *fault {
            *remaining -= 1;
            if *remaining == 0 {
                *fault = None;
            }
            return Err(Error::Busy);
        }
        Ok(self.data.get(key).cloned())
    }
    fn range(
        &self,
        range: KeyRange,
        limit: usize,
        reverse: bool,
        offset: usize,
    ) -> Result<Rows, Error> {
        let rows = self
            .data
            .range(range.begin..range.end)
            .map(|(k, v)| (k.clone(), v.clone()));
        Ok(if reverse {
            rows.rev().skip(offset).take(limit).collect()
        } else {
            rows.skip(offset).take(limit).collect()
        })
    }
    fn put(&mut self, key: &[u8], v: &[u8]) {
        let old = self.data.insert(key.to_vec(), v.to_vec());
        self.undo.entry(key.to_vec()).or_insert(old);
    }
    fn clear(&mut self, range: KeyRange) {
        let keys: Vec<_> = self
            .data
            .range(range.begin..range.end)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            let old = self.data.remove(&key);
            self.undo.entry(key).or_insert(old);
        }
    }
    fn commit(&mut self) -> Result<Commit, Error> {
        let fault = self.fault.lock().unwrap().take();
        match fault {
            Some(Fault::LostReplyThenBusy(n)) => {
                *self.fault.lock().unwrap() = Some(Fault::BusyRead(n));
            }
            Some(Fault::Conflict) => return Ok(Commit::Retry),
            Some(Fault::LostRequest) => return Ok(Commit::Uncertain),
            Some(Fault::Unavailable) => return Err(Error::Unavailable),
            _ => {}
        }
        self.undo.clear();
        Ok(if fault.is_some() {
            Commit::Uncertain
        } else {
            Commit::Applied
        })
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        for (key, old) in std::mem::take(&mut self.undo) {
            if let Some(v) = old {
                self.data.insert(key, v);
            } else {
                self.data.remove(&key);
            }
        }
    }
}
