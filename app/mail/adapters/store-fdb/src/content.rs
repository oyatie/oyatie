use crate::FdbStore;
use mail_api::ObjectReplica;
use mail_kernel::{Error, MAX_MESSAGE_BYTES, valid_identifier};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::Arc};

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
        self.replicas = replicas;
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
        let key = content.key.as_str();
        // Neither successful PUTs nor ETags alone establish durability.
        let mut verified = 0;
        for replica in &self.replicas {
            if replica.create(key, raw).is_ok()
                && replica
                    .read(key, raw.len())
                    .is_ok_and(|stored| stored == raw)
            {
                verified += 1;
            }
        }
        if verified < 2 {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    pub(crate) fn fetch(&self, content: &Content) -> Result<Vec<u8>, Error> {
        if content.size > MAX_MESSAGE_BYTES {
            return Err(Error::Unavailable);
        }
        for replica in &self.replicas {
            if let Ok(bytes) = replica.read(&content.key, content.size)
                && bytes.len() == content.size
                && format!("{:x}", Sha256::digest(&bytes)) == content.digest
            {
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
