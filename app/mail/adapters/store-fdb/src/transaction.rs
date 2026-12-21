use crate::{
    FdbStore,
    key::{Key, KeyRange},
};
use mail_kernel::Error;
use serde::{Serialize, de::DeserializeOwned};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{any::Any, cell::RefCell, collections::BTreeMap};

pub(crate) type Row = (Vec<u8>, Vec<u8>);
pub(crate) type Rows = Vec<Row>;

#[cfg_attr(not(any(feature = "fdb", test)), allow(dead_code))]
pub(crate) enum Commit {
    Applied,
    Retry,
    Uncertain,
}

pub(crate) trait Engine {
    fn read(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error>;
    fn read_conflict(&self, key: &[u8]) -> Result<(), Error> {
        self.read(key).map(|_| ())
    }
    fn read_many(&self, keys: &[Key]) -> Result<Vec<Option<Vec<u8>>>, Error> {
        keys.iter().map(|k| self.read(k.as_bytes())).collect()
    }
    fn range(
        &self,
        range: KeyRange,
        limit: usize,
        reverse: bool,
        offset: usize,
    ) -> Result<Rows, Error>;
    fn put(&mut self, key: &[u8], value: &[u8]);
    fn clear(&mut self, range: KeyRange);
    fn commit(&mut self) -> Result<Commit, Error>;
}

pub(crate) fn now() -> Result<i64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Unavailable)?
        .as_secs()
        .try_into()
        .map_err(|_| Error::Unavailable)
}

pub(crate) fn nonce() -> Result<String, Error> {
    let mut bytes = [0; 16];
    aws_lc_rs::rand::fill(&mut bytes).map_err(|_| Error::Unavailable)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    let row = serde_json::from_slice(bytes).map_err(|_| Error::Unavailable)?;
    crate::mapped();
    Ok(row)
}

pub(crate) struct Tx<'a> {
    engine: Box<dyn Engine + 'a>,
    pub root: Key,
    pub now: i64,
    pub enabled: &'a [mail_api::Consumer],
    dirty: bool,
    prefetched: BTreeMap<Key, Option<Vec<u8>>>,
    decoded: RefCell<BTreeMap<Key, Box<dyn Any>>>,
}

impl Tx<'_> {
    pub fn account(&self, id: &str) -> Key {
        self.root.clone().tag(b'a').part(id)
    }

    pub fn prefetch(&mut self, mut keys: Vec<Key>) -> Result<(), Error> {
        keys.sort_unstable();
        keys.dedup();
        for chunk in keys.chunks(128) {
            if chunk.iter().any(|key| key.as_bytes().len() > 10_000) {
                return Err(Error::Invalid);
            }
            let values = self.engine.read_many(chunk)?;
            self.prefetched.extend(chunk.iter().cloned().zip(values));
        }
        Ok(())
    }

    pub fn get<T: DeserializeOwned>(&self, key: &Key) -> Result<Option<T>, Error> {
        if key.as_bytes().len() > 10_000 {
            return Err(Error::Invalid);
        }
        if let Some(value) = self.prefetched.get(key) {
            return value.as_deref().map(decode).transpose();
        }
        self.engine
            .read(key.as_bytes())?
            .map(|v| decode(&v))
            .transpose()
    }

    // Only memoize keys shared by multiple steps of the same transaction.
    pub fn cached<T: DeserializeOwned + Clone + 'static>(
        &self,
        key: &Key,
    ) -> Result<Option<T>, Error> {
        if let Some(row) = self.decoded.borrow().get(key) {
            return row
                .downcast_ref::<Option<T>>()
                .cloned()
                .ok_or(Error::Unavailable);
        }
        let row = self.get::<T>(key)?;
        self.decoded
            .borrow_mut()
            .insert(key.clone(), Box::new(row.clone()));
        Ok(row)
    }

    pub fn require<T: DeserializeOwned>(&self, key: &Key) -> Result<T, Error> {
        self.get(key)?.ok_or(Error::NotFound)
    }

    pub fn set(&mut self, key: &Key, value: &impl Serialize) -> Result<(), Error> {
        let bytes = serde_json::to_vec(value).map_err(|_| Error::Invalid)?;
        if bytes.len() > 100_000 || key.as_bytes().len() > 10_000 {
            return Err(Error::OverQuota);
        }
        self.dirty = true;
        self.engine.put(key.as_bytes(), &bytes);
        self.decoded.get_mut().remove(key);
        if let Some(cached) = self.prefetched.get_mut(key) {
            *cached = Some(bytes);
        }
        Ok(())
    }

    pub fn remove(&mut self, key: &Key) {
        self.decoded.get_mut().remove(key);
        if let Some(cached) = self.prefetched.get_mut(key) {
            *cached = None
        }
        self.dirty = true;
        self.engine.clear(KeyRange {
            begin: key.as_bytes().to_vec(),
            end: key.clone().tag(0).into_bytes(),
        });
    }

    pub fn clear(&mut self, range: KeyRange) {
        self.dirty = true;
        self.decoded.get_mut().retain(|k, _| {
            k.as_bytes() < range.begin.as_slice() || k.as_bytes() >= range.end.as_slice()
        });
        self.prefetched.retain(|k, _| {
            k.as_bytes() < range.begin.as_slice() || k.as_bytes() >= range.end.as_slice()
        });
        self.engine.clear(range);
    }

    pub fn rows(&self, range: KeyRange, limit: usize, reverse: bool) -> Result<Rows, Error> {
        if limit == 0 || range.begin >= range.end {
            return Ok(Vec::new());
        }
        if range.begin.len() > 10_000 || range.end.len() > 10_000 {
            return Err(Error::Invalid);
        }
        self.engine.range(range, limit, reverse, 0)
    }

    pub fn reverse_nth(&self, range: KeyRange, offset: usize) -> Result<Option<Row>, Error> {
        Ok(self.engine.range(range, 1, true, offset)?.pop())
    }

    pub fn recent(
        &self,
        id: &str,
        position: i64,
        limit: usize,
    ) -> Result<mail_api::MessagePage, Error> {
        if limit > 256 {
            return Err(Error::OverQuota);
        }
        let revision = self.header(id)?.revision;
        let total = self.get(&self.account(id).tag(b'N'))?.unwrap_or(0);
        let position = mail_api::MessagePage::offset(total, position);
        let count = limit.min(total - position);
        let ids = if count == 0 {
            vec![]
        } else {
            self.engine
                .range(self.account(id).tag(b'n').range(), count, false, position)?
                .into_iter()
                .map(|(_, v)| decode(&v))
                .collect::<Result<Vec<_>, _>>()?
        };
        if ids.len() != count {
            return Err(Error::Unavailable);
        }
        Ok(mail_api::MessagePage {
            revision,
            position,
            total,
            ids,
        })
    }

    pub fn list<T: DeserializeOwned>(&self, prefix: &Key, limit: usize) -> Result<Vec<T>, Error> {
        self.rows(prefix.range(), limit, false)?
            .into_iter()
            .map(|(_, v)| decode(&v))
            .collect()
    }
}

// A synchronous worker has at most one outstanding commit. Reusing its slot
// bounds the number of markers independently of message throughput.
thread_local! {
    static SLOT: Result<String, Error> = nonce();
}

impl FdbStore {
    fn begin(&self) -> Result<Tx<'_>, Error> {
        let engine = self.engine()?;
        Ok(Tx {
            engine,
            root: Key::new(b"oyatie/mail/v1/").part(&self.config.cell),
            now: now()?,
            enabled: &self.enabled,
            dirty: false,
            prefetched: BTreeMap::new(),
            decoded: RefCell::default(),
        })
    }

    #[cfg(not(any(feature = "fdb", test)))]
    fn engine(&self) -> Result<Box<dyn Engine + '_>, Error> {
        Err(Error::Unavailable)
    }

    // Only a committed fence proves the mutation can be retried. Busy here
    // describes the probe, while the original commit may already be visible.
    fn committed(&self, key: &Key, id: &str) -> Result<bool, Error> {
        let probe = || {
            let mut check = self.begin()?;
            if check.get::<String>(key)?.as_deref() == Some(id) {
                return Ok(true);
            }
            check.set(key, &String::new())?;
            match check.engine.commit()? {
                Commit::Applied => Ok(false),
                Commit::Retry | Commit::Uncertain => Err(Error::Busy),
            }
        };
        for _ in 0..5 {
            match probe() {
                Err(Error::Busy) => continue,
                result => return result,
            }
        }
        Err(Error::Unavailable)
    }

    pub(crate) fn run<T>(
        &self,
        work: impl FnMut(&mut Tx<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.try_run(work)
    }

    pub(crate) fn try_run<T, E: From<Error>>(
        &self,
        mut work: impl FnMut(&mut Tx<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        for _ in 0..5 {
            let mut tx = self.begin()?;
            let output = work(&mut tx)?;
            if !tx.dirty {
                return Ok(output);
            }
            let key = tx.root.clone().tag(b'!').part(&SLOT.with(Clone::clone)?);
            let id = nonce()?;
            // Register a read conflict with any fence on this worker slot.
            // Only recovery needs the contents of the previous decision.
            tx.engine.read_conflict(key.as_bytes())?;
            tx.set(&key, &id)?;
            match tx.engine.commit()? {
                Commit::Applied => return Ok(output),
                Commit::Retry => continue,
                Commit::Uncertain => {
                    drop(tx);
                    if self.committed(&key, &id)? {
                        return Ok(output);
                    }
                }
            }
        }
        Err(Error::Busy.into())
    }
}
