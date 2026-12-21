use crate::{
    content::Content,
    key::Key,
    transaction::{Tx, decode, nonce},
};
use mail_api::DeliveryTarget;
use mail_kernel::{Error, valid_address};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// A local replay uses the same mailbox receipt. Leave half the regional
// recovery budget for that replay if the original worker disappeared.
const LOCAL_DELIVERY_LEASE_SECS: i64 = 60;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Job {
    pub message: String,
    pub account: String,
    pub address: String,
    pub sender: String,
    pub content: Content,
    pub received: i64,
    pub release: i64,
    pub due: i64,
    pub remote: bool,
    pub owner: Option<String>,
    pub epoch: u64,
    pub claimed: bool,
    pub attempt: u32,
}

pub(crate) struct Envelope<'a> {
    pub id: String,
    pub sender: &'a str,
    pub content: Content,
    pub send_at: i64,
    pub owner: Option<&'a str>,
}

impl Job {
    pub fn key(&self, tx: &Tx<'_>) -> Key {
        tx.job(
            &self.message,
            &self.account,
            self.remote.then_some(&self.address),
        )
    }

    fn due_key(&self, tx: &Tx<'_>) -> Key {
        tx.due(self.remote)
            .i64(self.due)
            .raw(self.key(tx).as_bytes())
    }

    pub fn schedule(&self, tx: &mut Tx<'_>) -> Result<(), Error> {
        let key = self.key(tx);
        tx.set(&key, self)?;
        tx.set(
            &self.due_key(tx),
            &(
                self.message.as_str(),
                self.account.as_str(),
                self.address.as_str(),
            ),
        )
    }

    pub fn unschedule(&self, tx: &mut Tx<'_>) {
        tx.remove(&self.due_key(tx));
        tx.remove(&self.key(tx));
    }

    pub fn defer(&mut self, tx: &mut Tx<'_>) -> Result<(), Error> {
        self.unschedule(tx);
        self.claimed = false;
        self.due = tx.now
            + mail_api::retry::delay_secs(
                self.attempt,
                u64::from_str_radix(&nonce()?[..16], 16).map_err(|_| Error::Unavailable)?,
            );
        self.schedule(tx)
    }

    pub fn expired(&self, tx: &Tx<'_>) -> bool {
        self.attempt >= mail_api::retry::MAX_ATTEMPTS || self.release <= tx.now - 432000
    }

    pub fn charge(&self, tx: &mut Tx<'_>, notice: bool) -> Result<(), Error> {
        let a = tx.header(&self.account)?;
        let key = tx.account(&self.account).tag(b'Q');
        let (count, bytes) = tx.get::<(usize, usize)>(&key)?.unwrap_or_default();
        let next = bytes
            .checked_add(self.content.size)
            .ok_or(Error::OverQuota)?;
        if !notice
            && (count >= 1000
                || next > a.quota_bytes
                || (!self.remote && next.saturating_add(a.used_bytes) > a.quota_bytes))
        {
            return Err(Error::OverQuota);
        }
        tx.set(&key, &(count + 1, next))
    }

    pub fn release_charge(&self, tx: &mut Tx<'_>) -> Result<(), Error> {
        let key = tx.account(&self.account).tag(b'Q');
        let (count, bytes): (usize, usize) = tx.require(&key)?;
        tx.set(
            &key,
            &(
                count.checked_sub(1).ok_or(Error::Unavailable)?,
                bytes
                    .checked_sub(self.content.size)
                    .ok_or(Error::Unavailable)?,
            ),
        )
    }
}

impl Envelope<'_> {
    pub fn local(
        &self,
        tx: &mut Tx<'_>,
        targets: &[DeliveryTarget],
        notice: bool,
    ) -> Result<(), Error> {
        if targets.is_empty() || targets.len() > 100 {
            return Err(Error::Invalid);
        }
        let mut unique = BTreeMap::new();
        for target in targets {
            if !valid_address(&target.address) || !mail_kernel::valid_identifier(&target.account) {
                return Err(Error::Invalid);
            }
            let a = tx.header(&target.account)?;
            if !a.address.eq_ignore_ascii_case(&target.address) {
                return Err(Error::Forbidden);
            }
            unique.insert(&target.account, &target.address);
        }
        for (account, address) in unique {
            self.add(tx, account, address, false, notice)?;
        }
        Ok(())
    }

    pub fn submit(
        &self,
        tx: &mut Tx<'_>,
        account: &str,
        recipients: &[String],
        remote_allowed: bool,
    ) -> Result<(), Error> {
        if !valid_address(self.sender) || recipients.is_empty() || recipients.len() > 100 {
            return Err(Error::Invalid);
        }
        if !tx
            .header(account)?
            .address
            .eq_ignore_ascii_case(self.sender)
        {
            return Err(Error::Forbidden);
        }
        let mut local = vec![];
        let mut remote = BTreeSet::new();
        for address in recipients {
            if !valid_address(address) {
                return Err(Error::Invalid);
            }
            if let Some(owner) = tx.get(&tx.address(address))? {
                local.push(DeliveryTarget {
                    account: owner,
                    address: address.clone(),
                });
            } else {
                if !remote_allowed {
                    return Err(Error::Forbidden);
                }
                let (name, domain) = address.rsplit_once('@').ok_or(Error::Invalid)?;
                remote.insert(format!("{name}@{}", domain.to_ascii_lowercase()));
            }
        }
        if !local.is_empty() {
            self.local(tx, &local, false)?;
        }
        for address in remote {
            self.add(tx, account, &address, true, false)?;
        }
        Ok(())
    }

    fn add(
        &self,
        tx: &mut Tx<'_>,
        account: &str,
        address: &str,
        remote: bool,
        notice: bool,
    ) -> Result<(), Error> {
        let release = self.send_at.max(tx.now);
        let job = Job {
            message: self.id.clone(),
            account: account.to_string(),
            address: address.into(),
            sender: self.sender.into(),
            content: self.content.clone(),
            received: tx.now,
            release,
            due: release,
            remote,
            owner: self.owner.map(str::to_owned),
            epoch: 0,
            claimed: false,
            attempt: 0,
        };
        job.charge(tx, notice)?;
        job.retain(tx)?;
        job.schedule(tx)
    }
}

impl Tx<'_> {
    pub fn jobs(&self, message: &str) -> Key {
        self.root.clone().tag(b'j').part(message)
    }
    pub fn job(&self, message: &str, account: &str, recipient: Option<&str>) -> Key {
        let key = self.jobs(message).part(account);
        match recipient {
            None => key.tag(0),
            Some(address) => key.tag(1).part(address),
        }
    }
    fn due(&self, remote: bool) -> Key {
        self.root.clone().tag(b'q').tag(u8::from(remote))
    }

    pub fn claim(&mut self, remote: bool, limit: usize) -> Result<Vec<Job>, Error> {
        let prefix = self.due(remote);
        let mut range = prefix.range();
        range.end = prefix.i64(self.now).range().end;
        let mut claimed = Vec::new();
        for (index, value) in self.rows(range, limit.min(100), false)? {
            let (msg, account, recipient): (String, String, String) = decode(&value)?;
            let key = self.job(&msg, &account, remote.then_some(&recipient));
            let mut job: Job = self.require(&key)?;
            if index != job.due_key(self).as_bytes() {
                return Err(Error::Unavailable);
            }
            job.unschedule(self);
            job.attempt = job.attempt.checked_add(1).ok_or(Error::OverQuota)?;
            job.epoch = job.epoch.checked_add(1).ok_or(Error::OverQuota)?;
            job.claimed = true;
            job.due = self.now
                + if remote {
                    mail_api::QUEUE_LEASE_SECS
                } else {
                    LOCAL_DELIVERY_LEASE_SECS
                };
            job.schedule(self)?;
            if job.owner.is_some() {
                self.set(&self.root.clone().tag(b'L').part(&msg), &true)?;
            }
            claimed.push(job);
        }
        Ok(claimed)
    }

    pub fn leased(&self, key: &Key, epoch: u64, attempt: u32) -> Result<Job, Error> {
        self.get::<Job>(key)?
            .filter(|job| {
                job.claimed
                    && job.epoch == epoch
                    && job.attempt == attempt
                    && job.due > self.now
                    && job.key(self) == *key
            })
            .ok_or(Error::Conflict)
    }
}
