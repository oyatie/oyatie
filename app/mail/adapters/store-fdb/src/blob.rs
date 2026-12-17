use crate::{
    FdbStore,
    content::Content,
    key::Key,
    threading::References,
    transaction::{Tx, decode},
};
use mail_api::BlobStore;
use mail_kernel::{BlobRef, Error, MAX_MESSAGE_BYTES, valid_identifier};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
struct Body {
    content: Content,
    version: u64,
    verified: bool,
    expires: i64,
    links: usize,
}

impl Body {
    fn reference(&self) -> BlobRef {
        BlobRef {
            hash: self.content.digest.clone(),
            version_id: self.version.to_string(),
            size: self.content.size,
        }
    }
    fn due(&self, tx: &Tx<'_>, id: &str) -> Key {
        tx.root
            .clone()
            .tag(b'y')
            .i64(self.expires)
            .part(id)
            .part(&self.content.digest)
    }
}

impl Tx<'_> {
    fn body_key(&self, id: &str, hash: &str) -> Key {
        self.account(id).tag(b'b').part(hash)
    }
    fn version(&self, id: &str, hash: &str) -> Result<u64, Error> {
        Ok(self
            .get(&self.account(id).tag(b'v').part(hash))?
            .unwrap_or(1))
    }
    fn charge_blob(
        &mut self,
        id: &str,
        size: usize,
        add: bool,
        quota: Option<usize>,
    ) -> Result<(), Error> {
        let key = self.account(id).tag(b'U');
        let (n, b) = self.get::<(usize, usize)>(&key)?.unwrap_or_default();
        let value = if add {
            let bytes = b.checked_add(size).ok_or(Error::OverQuota)?;
            if quota.is_some_and(|q| bytes > q || n >= 1000) {
                return Err(Error::OverQuota);
            }
            (n + 1, bytes)
        } else {
            (
                n.checked_sub(1).ok_or(Error::Unavailable)?,
                b.checked_sub(size).ok_or(Error::Unavailable)?,
            )
        };
        self.set(&key, &value)
    }
    fn save_body(&mut self, id: &str, body: &Body) -> Result<(), Error> {
        if body.links == 0 {
            self.set(&body.due(self, id), &(id, &body.content.digest))?;
        }
        self.set(&self.body_key(id, &body.content.digest), body)
    }
    pub fn link(&mut self, id: &str, content: &Content, add: bool) -> Result<(), Error> {
        let mut body: Body = self.require(&self.body_key(id, &content.digest))?;
        if body.content.key != content.key {
            return Err(Error::NotFound);
        }
        if add {
            if body.links == 0 {
                self.remove(&body.due(self, id));
                self.charge_blob(id, content.size, false, None)?;
            }
            body.links += 1;
        } else {
            body.links = body.links.checked_sub(1).ok_or(Error::Unavailable)?;
            if body.links == 0 {
                self.charge_blob(id, content.size, true, None)?;
            }
        }
        self.save_body(id, &body)
    }
    pub fn prepared(&self, id: &str, blob: &BlobRef) -> Result<(Content, References), Error> {
        let body: Body = self.require(&self.body_key(id, &blob.hash))?;
        if !body.verified || body.version.to_string() != blob.version_id {
            return Err(Error::NotFound);
        }
        if body.content.size != blob.size {
            return Err(Error::Invalid);
        }
        Ok((
            body.content,
            self.require(&self.account(id).tag(b'Y').part(&blob.hash))?,
        ))
    }
    pub fn content(&self, id: &str, key: &str) -> Result<Content, Error> {
        if !valid_identifier(key) {
            return Err(Error::NotFound);
        }
        if let Some(hash) = key.strip_prefix('b') {
            let body: Body = self.require(&self.body_key(id, hash))?;
            if !body.verified || (body.links == 0 && body.expires <= self.now) {
                return Err(Error::NotFound);
            }
            Ok(body.content)
        } else {
            self.require(&self.account(id).tag(b'c').part(key))
        }
    }

    fn reserve(&mut self, id: &str, scope: &str, body: &mut Body, ttl: i64) -> Result<(), Error> {
        let until = self.now.checked_add(ttl).ok_or(Error::Invalid)?;
        let key = self
            .account(id)
            .tag(b'w')
            .part(scope)
            .part(&body.content.digest);
        let prev = self.get::<(String, u64, i64)>(&key)?;
        let sweep = self.root.clone().tag(b'g');
        let mut expiry = until;
        if let Some((_, v, e)) = prev {
            self.remove(&sweep.clone().i64(e).raw(key.as_bytes()));
            if body.version == v {
                expiry = expiry.max(e)
            }
        }
        self.set(&key, &(&body.content.digest, body.version, expiry))?;
        self.set(&sweep.i64(expiry).raw(key.as_bytes()), &key.as_bytes())?;
        if body.links == 0 {
            self.remove(&body.due(self, id));
        }
        body.expires = body.expires.max(expiry);
        self.save_body(id, body)
    }
    pub fn discard(&mut self, content: &Content) -> Result<(), Error> {
        self.set(
            &self.root.clone().tag(b'J').part(&content.key),
            &content.key,
        )
    }
}

impl BlobStore for FdbStore {
    fn persist(&self, id: &str, scope: &str, raw: &[u8], ttl: i64) -> Result<BlobRef, Error> {
        if raw.len() > MAX_MESSAGE_BYTES || scope.is_empty() || scope.len() > 256 {
            return Err(Error::OverQuota);
        }
        if ttl < 0 {
            return Err(Error::Invalid);
        }
        let hash = format!("{:x}", Sha256::digest(raw));
        let refs = References::parse(raw)?;
        // Charge and schedule cleanup before any network writes. An unfinished
        // publication cannot be read or referenced by a metadata mutation.
        let (version, content) = self.run(|tx| {
            let quota = tx.header(id)?.quota_bytes;
            if raw.len() > quota {
                return Err(Error::OverQuota);
            }
            if let Some(body) = tx.get::<Body>(&tx.body_key(id, &hash))? {
                return Ok((body.version, body.content));
            }
            let version = tx.version(id, &hash)?;
            let content = self.describe(&format!("account/{id}/{version}"), raw)?;
            tx.charge_blob(id, raw.len(), true, Some(quota))?;
            tx.save_body(
                id,
                &Body {
                    content: content.clone(),
                    version,
                    verified: false,
                    expires: tx.now + 360,
                    links: 0,
                },
            )?;
            Ok((version, content))
        })?;
        self.publish(&content, raw)?;
        self.run(|tx| {
            let mut body: Body = tx.require(&tx.body_key(id, &hash))?;
            if body.version != version {
                return Err(Error::Conflict);
            }
            if !body.verified {
                tx.remove(&body.due(tx, id));
                body.verified = true;
                body.expires = 0;
                tx.set(&tx.account(id).tag(b'Y').part(&hash), &refs)?;
            }
            tx.reserve(id, scope, &mut body, ttl)?;
            Ok(body.reference())
        })
    }
    fn renew(&self, id: &str, scope: &str, ttl: i64) -> Result<(), Error> {
        if ttl < 0 {
            return Err(Error::Invalid);
        }
        self.run(|tx| {
            let mut found = false;
            for (hash, version, _) in
                tx.list::<(String, u64, i64)>(&tx.account(id).tag(b'w').part(scope), usize::MAX)?
            {
                if let Some(mut body) = tx.get::<Body>(&tx.body_key(id, &hash))?
                    && body.version == version
                {
                    tx.reserve(id, scope, &mut body, ttl)?;
                    found = true;
                }
            }
            if found { Ok(()) } else { Err(Error::NotFound) }
        })
    }
    fn read(&self, id: &str, blob: &BlobRef) -> Result<Vec<u8>, Error> {
        let content = self.run(|tx| {
            let body: Body = tx.require(&tx.body_key(id, &blob.hash))?;
            if !body.verified
                || body.reference() != *blob
                || (body.links == 0 && body.expires <= tx.now)
            {
                return Err(Error::NotFound);
            }
            Ok(body.content)
        })?;
        self.fetch(&content)
    }
    fn orphan_sweep(&self, now: i64, limit: usize) -> Result<usize, Error> {
        let limit = limit.min(1000);
        let count = self.run(|tx| {
            let mut count = 0;
            tx.sweep_envelopes(now, limit)?;
            for tag in *b"gy" {
                let prefix = tx.root.clone().tag(tag);
                let mut range = prefix.range();
                range.end = prefix.i64(now).range().end;
                for (key, value) in tx.rows(range, limit, false)? {
                    tx.remove(&Key::new(&key));
                    if tag == b'g' {
                        tx.remove(&Key::new(&decode::<Vec<u8>>(&value)?));
                        continue;
                    }
                    let (id, hash): (String, String) = decode(&value)?;
                    let key = tx.body_key(&id, &hash);
                    let body: Body = tx.require(&key)?;
                    if body.links > 0 || body.expires > now {
                        continue;
                    }
                    tx.remove(&key);
                    tx.remove(&tx.account(&id).tag(b'Y').part(&hash));
                    tx.charge_blob(&id, body.content.size, false, None)?;
                    tx.set(
                        &tx.account(&id).tag(b'v').part(&hash),
                        &body.version.checked_add(1).ok_or(Error::OverQuota)?,
                    )?;
                    tx.discard(&body.content)?;
                    count += 1;
                }
            }
            Ok(count)
        })?;
        let pending = self.run(|tx| tx.list::<String>(&tx.root.clone().tag(b'J'), limit))?;
        for key in pending {
            if !self.replicas.is_empty() && self.replicas.iter().all(|r| r.delete(&key).is_ok()) {
                self.run(|tx| {
                    tx.remove(&tx.root.clone().tag(b'J').part(&key));
                    Ok(())
                })?;
            }
        }
        Ok(count)
    }
}
