use crate::{key::Key, transaction::Tx};
use mail_kernel::{Account, Error, Message};
use mail_parser::{HeaderForm, HeaderValue, MessageParser};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

#[derive(Serialize, Deserialize)]
pub(crate) struct References {
    subject: String,
    keys: BTreeSet<String>,
    first: Option<String>,
}

impl References {
    pub fn parse(raw: &[u8]) -> Result<Self, Error> {
        let parsed = MessageParser::default().parse_headers(raw);
        let subject = parsed
            .as_ref()
            .and_then(|m| m.thread_name())
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let mut refs = Self {
            subject: format!("{:x}", Sha256::digest(subject)),
            keys: BTreeSet::new(),
            first: None,
        };
        if let Some(message) = parsed {
            for name in ["Message-ID", "References", "In-Reply-To"] {
                for value in message.header_as(name, HeaderForm::MessageIds) {
                    let values = match value {
                        HeaderValue::Text(id) => vec![id],
                        HeaderValue::TextList(ids) => ids,
                        _ => continue,
                    };
                    for id in values {
                        let hash = format!("{:x}", Sha256::digest(id.as_bytes()));
                        if name == "Message-ID" && refs.first.is_none() {
                            refs.first = Some(hash.clone());
                        }
                        refs.keys.insert(hash);
                        if refs.keys.len() > 1000 {
                            return Err(Error::Invalid);
                        }
                    }
                }
            }
        }
        Ok(refs)
    }

    pub fn duplicate(&self, tx: &Tx<'_>, a: &Account) -> Result<bool, Error> {
        let Some(first) = &self.first else {
            return Ok(false);
        };
        let junk = a
            .mailboxes
            .iter()
            .find(|m| m.role.as_deref() == Some("junk"));
        for id in tx.list::<String>(&tx.account(&a.id).tag(b'r').part(first), usize::MAX)? {
            let m: Message = tx.require(&tx.message(&a.id, &id))?;
            if (m.uid_in("inbox").is_some() || junk.is_some_and(|j| m.uid_in(&j.id).is_some()))
                && tx.references(&a.id, &id)?.keys == self.keys
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn anchors(&self, tx: &Tx<'_>, account: &str) -> Vec<Key> {
        self.keys
            .iter()
            .map(|hash| tx.account(account).tag(b'l').part(hash).part(&self.subject))
            .collect()
    }

    fn threads(&self, tx: &Tx<'_>, account: &str) -> Result<BTreeSet<String>, Error> {
        let mut matches = BTreeSet::new();
        for key in self.anchors(tx, account) {
            if let Some(representative) = tx.cached::<String>(&key)? {
                matches.insert(representative);
            }
        }
        Ok(matches)
    }

    pub fn include_matches(
        &self,
        tx: &Tx<'_>,
        account: &str,
        ids: &mut BTreeSet<String>,
    ) -> Result<(), Error> {
        let matches = self.threads(tx, account)?;
        if matches.len() < 2 {
            ids.extend(matches);
            return Ok(());
        }
        let mut threads = BTreeSet::new();
        for id in matches {
            let m: Message = tx.require(&tx.message(account, &id))?;
            threads.insert(m.thread_id().to_owned());
            ids.insert(id);
        }
        if threads.len() < 2 {
            return Ok(());
        }
        for thread in threads {
            ids.extend(
                tx.list::<String>(&tx.account(account).tag(b't').part(&thread), usize::MAX)?,
            );
        }
        Ok(())
    }

    pub fn join(&self, tx: &Tx<'_>, a: &mut Account, id: &str) -> Result<(), Error> {
        let candidates = self.threads(tx, &a.id)?;
        let matched: BTreeSet<_> = a
            .messages
            .iter()
            .filter(|m| candidates.contains(&m.id))
            .map(|m| m.thread_id().to_string())
            .collect();
        let group = matched.first().map_or(id, String::as_str);
        let identity = a
            .messages
            .iter()
            .find(|m| m.thread_id() == group)
            .map_or(id, Message::thread_identity)
            .to_string();
        for message in &mut a.messages {
            if message.id == id {
                message.thread_identity = Some(identity.clone());
            }
            if message.id == id || matched.contains(message.thread_id()) {
                message.thread = (group != message.id).then(|| group.to_owned());
            }
        }
        Ok(())
    }
}

impl Tx<'_> {
    pub fn references(&self, account: &str, id: &str) -> Result<References, Error> {
        self.require(&self.account(account).tag(b'R').part(id))
    }

    pub fn index_refs(
        &mut self,
        account: &str,
        id: &str,
        refs: &References,
        remove: bool,
    ) -> Result<(), Error> {
        let root = self.account(account);
        let key = root.clone().tag(b'R').part(id);
        if remove {
            self.remove(&key);
        } else {
            self.set(&key, refs)?;
        }
        for hash in &refs.keys {
            let group = root.clone().tag(b'r').part(hash).part(&refs.subject);
            let anchor = root.clone().tag(b'l').part(hash).part(&refs.subject);
            let key = group.clone().part(id);
            let member = self.cached::<String>(&anchor)?;
            if remove {
                self.remove(&key);
                if member.as_deref() == Some(id) {
                    if let Some(other) = self.list::<String>(&group, 1)?.pop() {
                        self.set(&anchor, &other)?;
                    } else {
                        self.remove(&anchor);
                    }
                }
            } else {
                self.set(&key, &id)?;
                if member.is_none() {
                    self.set(&anchor, &id)?;
                }
            }
        }
        Ok(())
    }
}
