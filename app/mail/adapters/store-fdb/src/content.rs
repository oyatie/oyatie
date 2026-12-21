use crate::FdbStore;
use mail_api::ObjectReplica;
use mail_kernel::{Error, MAX_MESSAGE_BYTES, valid_identifier};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

type Request = Box<dyn FnOnce(&dyn ObjectReplica) + Send>;
const TIMEOUT: Duration = Duration::from_secs(10);

// Isolate blocking object I/O by region. A bounded queue per worker keeps a
// stalled endpoint from retaining unbounded message data. All operations on
// one key share a local worker. Retirement also fences writers on other hosts.
pub(crate) struct Replica {
    workers: Vec<mpsc::SyncSender<Request>>,
}

impl Replica {
    fn new(region: Arc<dyn ObjectReplica>) -> Result<Self, Error> {
        let mut workers = Vec::new();
        for _ in 0..4 {
            let (tx, rx) = mpsc::sync_channel::<Request>(4);
            let replica = region.clone();
            std::thread::Builder::new()
                .name("mail-object".into())
                .spawn(move || {
                    for request in rx {
                        request(replica.as_ref());
                    }
                })
                .map_err(|_| Error::Unavailable)?;
            workers.push(tx);
        }
        Ok(Self { workers })
    }

    fn submit(&self, key: &str, request: Request) -> Result<(), Error> {
        let lane = usize::from(*key.as_bytes().first().ok_or(Error::Invalid)?) % self.workers.len();
        self.workers[lane]
            .try_send(request)
            .map_err(|_| Error::Unavailable)
    }

    pub fn retire(&self, key: &str) -> Result<(), Error> {
        let (tx, rx) = mpsc::channel();
        let id = key.to_owned();
        self.submit(
            key,
            Box::new(move |replica| {
                let _ = tx.send(replica.retire(&id));
            }),
        )?;
        rx.recv_timeout(TIMEOUT).map_err(|_| Error::Unavailable)?
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Content {
    pub key: String,
    pub digest: String,
    pub size: usize,
}

impl FdbStore {
    pub fn with_replicas(mut self, replicas: Vec<Arc<dyn ObjectReplica>>) -> Result<Self, Error> {
        let mut names = BTreeSet::new();
        let mut endpoints = BTreeSet::new();
        if !(2..=3).contains(&replicas.len())
            || replicas.iter().any(|r| {
                !valid_identifier(r.region())
                    || r.endpoint().trim().is_empty()
                    || !names.insert(r.region().to_ascii_lowercase())
                    || !endpoints.insert(r.endpoint().trim_end_matches('/').to_ascii_lowercase())
            })
        {
            return Err(Error::Invalid);
        }
        self.replicas = replicas
            .into_iter()
            .map(Replica::new)
            .collect::<Result<_, _>>()?;
        Ok(self)
    }

    pub(crate) fn describe(&self, scope: &str, raw: &[u8]) -> Result<Content, Error> {
        if raw.len() > MAX_MESSAGE_BYTES {
            return Err(Error::OverQuota);
        }
        let digest = format!("{:x}", Sha256::digest(raw));
        let mut hash = Sha256::new();
        hash.update(self.config.cell.as_bytes());
        hash.update([0]);
        hash.update(scope.as_bytes());
        hash.update([0]);
        hash.update(digest.as_bytes());
        let key = format!("{:x}", hash.finalize());
        Ok(Content {
            key,
            digest,
            size: raw.len(),
        })
    }

    pub(crate) fn publish(&self, content: &Content, raw: &[u8]) -> Result<(), Error> {
        let deadline = Instant::now() + TIMEOUT;
        let bytes: Arc<[u8]> = raw.into();
        let (tx, rx) = mpsc::channel();
        for worker in &self.replicas {
            let key = content.key.clone();
            let data = bytes.clone();
            let result = tx.clone();
            let _ = worker.submit(
                &content.key,
                Box::new(move |replica| {
                    // Neither successful PUTs nor ETags alone establish durability.
                    if Instant::now() < deadline
                        && replica.create(&key, &data).is_ok()
                        && replica
                            .read(&key, data.len())
                            .is_ok_and(|stored| stored == data.as_ref())
                    {
                        let _ = result.send(());
                    }
                }),
            );
        }
        drop(tx);
        for _ in 0..2 {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| Error::Unavailable)?;
        }
        Ok(())
    }

    pub(crate) fn fetch(&self, content: &Content) -> Result<Vec<u8>, Error> {
        if content.size > MAX_MESSAGE_BYTES {
            return Err(Error::Unavailable);
        }
        let deadline = Instant::now() + TIMEOUT;
        let (tx, rx) = mpsc::channel();
        for worker in &self.replicas {
            let expected = content.clone();
            let result = tx.clone();
            if worker
                .submit(
                    &content.key,
                    Box::new(move |replica| {
                        let bytes =
                            replica
                                .read(&expected.key, expected.size)
                                .ok()
                                .filter(|bytes| {
                                    bytes.len() == expected.size
                                        && format!("{:x}", Sha256::digest(bytes)) == expected.digest
                                });
                        let _ = result.send(bytes);
                    }),
                )
                .is_ok()
            {
                // Give a healthy replica a short head start before hedging the read.
                if let Ok(Some(bytes)) = rx.recv_timeout(Duration::from_millis(25)) {
                    return Ok(bytes);
                }
            }
        }
        drop(tx);
        while let Ok(result) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if let Some(bytes) = result {
                return Ok(bytes);
            }
        }
        Err(Error::Unavailable)
    }

    pub(crate) fn upload(&self, account: &str, raw: &[u8]) -> Result<String, Error> {
        use mail_api::BlobStore;
        let scope = format!("upload:{:x}", Sha256::digest(raw));
        let blob = self.persist(account, &scope, raw, mail_api::UPLOAD_RESERVATION_SECS)?;
        Ok(format!("b{}", blob.hash))
    }
}
