use crate::{
    FdbStore,
    key::Key,
    transaction::{Tx, decode},
};
use mail_api::{
    AccountInfo, Consumer, Execution, HistoryPage, Identity, MailboxSelection, MessageSelection,
    MetadataStore, Precondition, Principal,
};
use mail_kernel::{Account, Command, Error, Message, Retention, RetentionPolicy, valid_identifier};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

impl Tx<'_> {
    pub fn header(&self, id: &str) -> Result<Account, Error> {
        if !valid_identifier(id) {
            return Err(Error::NotFound);
        }
        let account: Account = self.require(&self.account(id).tag(b'h'))?;
        if account.id != id || !account.messages.is_empty() || !account.mailboxes.is_empty() {
            return Err(Error::Unavailable);
        }
        Ok(account)
    }

    pub fn folders(&self, id: &str) -> Result<Account, Error> {
        let mut result = self.header(id)?;
        result.mailboxes = self.list(&self.account(id).tag(b'f'), usize::MAX)?;
        result.mailboxes.sort_by_key(|m| m.created_revision);
        Ok(result)
    }

    pub fn save_header(&mut self, mut account: Account) -> Result<(), Error> {
        account.messages.clear();
        account.mailboxes.clear();
        self.set(&self.account(&account.id).tag(b'h'), &account)
    }

    pub fn address(&self, address: &str) -> Key {
        self.root
            .clone()
            .tag(b'd')
            .part(&address.to_ascii_lowercase())
    }

    pub fn message(&self, id: &str, msg: &str) -> Key {
        self.account(id).tag(b'm').part(msg)
    }

    pub fn selected(&self, account: &str, ids: BTreeSet<&str>) -> Result<Vec<Message>, Error> {
        let mut result = Vec::new();
        for id in ids {
            if let Some(m) = self.get(&self.message(account, id))? {
                crate::mapped();
                result.push(m);
            }
        }
        Ok(result)
    }
}

impl FdbStore {
    pub fn provision(&self, account: Account, token: &str) -> Result<(), Error> {
        let mut initial = Account::new(
            &account.id,
            &account.tenant,
            &account.owner,
            &account.address,
        )?;
        initial.quota_bytes = account.quota_bytes;
        if account != initial
            || !(32..=4096).contains(&token.len())
            || token.chars().any(char::is_control)
        {
            return Err(Error::Invalid);
        }
        let digest = format!("{:x}", Sha256::digest(token));
        self.run(|tx| {
            let root = tx.account(&account.id);
            let address = tx.address(&account.address);
            let credential = tx.root.clone().tag(b'p').part(&digest);
            if tx.get::<Account>(&root.clone().tag(b'h'))?.is_some()
                || tx.get::<String>(&address)?.is_some()
                || tx.get::<String>(&credential)?.is_some()
            {
                return Err(Error::Conflict);
            }
            tx.set(&address, &account.id)?;
            tx.set(&tx.root.clone().tag(b'P').part(&account.id), &account.id)?;
            tx.set(&credential, &account.id)?;
            tx.set(&root.clone().tag(b'p'), &digest)?;
            for m in &account.mailboxes {
                tx.set(&root.clone().tag(b'f').part(&m.id), m)?;
            }
            tx.save_header(account.clone())
        })
    }

    pub fn revoke(&self, id: &str) -> Result<(), Error> {
        self.run(|tx| {
            let key = tx.account(id).tag(b'p');
            if let Some(digest) = tx.get::<String>(&key)? {
                tx.remove(&tx.root.clone().tag(b'p').part(&digest));
                tx.remove(&key);
            }
            Ok(())
        })
    }
}

impl Identity for FdbStore {
    fn authenticate(&self, token: &str) -> Result<Principal, Error> {
        if !(32..=4096).contains(&token.len()) {
            return Err(Error::Forbidden);
        }
        let digest = format!("{:x}", Sha256::digest(token));
        self.run(|tx| {
            let id = tx
                .get::<String>(&tx.root.clone().tag(b'p').part(&digest))?
                .ok_or(Error::Forbidden)?;
            let a = tx.header(&id)?;
            Ok(Principal {
                tenant: a.tenant,
                subject: a.owner,
                account: a.id,
            })
        })
    }
}

impl MetadataStore for FdbStore {
    fn folders(&self, id: &str) -> Result<Account, Error> {
        self.run(|tx| tx.folders(id))
    }
    fn recent(
        &self,
        id: &str,
        position: i64,
        limit: usize,
    ) -> Result<mail_api::MessagePage, Error> {
        self.run(|tx| tx.recent(id, position, limit))
    }
    fn push_state(&self, id: &str) -> Result<mail_api::PushState, Error> {
        self.run(|tx| {
            let a = tx.header(id)?;
            let (submission, _) = tx
                .get::<(u64, usize)>(&tx.account(id).tag(b'S'))?
                .unwrap_or_default();
            Ok(mail_api::PushState {
                revision: a.revision,
                identity: a.identity_revision,
                vacation: a.vacation_revision,
                submission,
            })
        })
    }
    fn account_info(&self, id: &str) -> Result<AccountInfo, Error> {
        let a = self.run(|tx| tx.header(id))?;
        Ok(AccountInfo {
            id: a.id,
            tenant: a.tenant,
            owner: a.owner,
            address: a.address,
            quota_bytes: a.quota_bytes,
        })
    }
    fn account(&self, id: &str) -> Result<Account, Error> {
        self.run(|tx| {
            let mut a = tx.folders(id)?;
            a.messages = tx.list(&tx.account(id).tag(b'm'), usize::MAX)?;
            for _ in &a.messages {
                crate::mapped();
            }
            Ok(a)
        })
    }
    fn messages(&self, account: &str, ids: &[String]) -> Result<MessageSelection, Error> {
        if ids.len() > 256 {
            return Err(Error::OverQuota);
        }
        self.run(|tx| {
            tx.prefetch(ids.iter().map(|id| tx.message(account, id)).collect())?;
            Ok(MessageSelection {
                revision: tx.header(account)?.revision,
                messages: tx.selected(account, ids.iter().map(String::as_str).collect())?,
            })
        })
    }
    fn mailbox_uids(&self, account: &str, mailbox: &str) -> Result<MailboxSelection, Error> {
        self.run(|tx| {
            let revision = tx.header(account)?.revision;
            let folder: mail_kernel::Mailbox =
                tx.require(&tx.account(account).tag(b'f').part(mailbox))?;
            let prefix = tx.account(account).tag(b'u').part(mailbox);
            let mut uids = Vec::new();
            for (k, v) in tx.rows(prefix.range(), usize::MAX, false)? {
                crate::mapped();
                let uid = u32::from_be_bytes(
                    k[prefix.as_bytes().len()..]
                        .try_into()
                        .map_err(|_| Error::Unavailable)?,
                );
                uids.push((uid, decode(&v)?));
            }
            if uids.len() != folder.total_emails {
                return Err(Error::Unavailable);
            }
            Ok(MailboxSelection {
                revision,
                uid_validity: folder.uid_validity,
                uid_next: folder.uid_next,
                highest_modseq: folder.highest_modseq,
                uids,
            })
        })
    }
    fn resolve(&self, address: &str) -> Result<String, Error> {
        self.run(|tx| tx.require(&tx.address(address)))
    }
    fn execute(
        &self,
        id: &str,
        precondition: Precondition,
        commands: Vec<Command>,
    ) -> Result<Execution, Error> {
        self.mutate(id, precondition, commands, None)
    }
    fn deliver_once(
        &self,
        account: &str,
        key: &str,
        raw: &[u8],
        received_at: i64,
    ) -> Result<(), Error> {
        self.deliver(account, key, raw, received_at)
    }
    fn put_blob(&self, account: &str, raw: &[u8]) -> Result<String, Error> {
        self.upload(account, raw)
    }
    fn blob(&self, account: &str, id: &str) -> Result<Vec<u8>, Error> {
        let content = self.run(|tx| tx.content(account, id))?;
        self.fetch(&content)
    }
    fn history(&self, account: &str, since: u64, limit: usize) -> Result<HistoryPage, Error> {
        self.run(|tx| tx.history(account, since, limit))
    }
    fn compact_history(
        &self,
        account: &str,
        now: i64,
        policy: RetentionPolicy,
        cursors: &[(Consumer, u64)],
    ) -> Result<Retention, Error> {
        self.run(|tx| tx.compact(account, now, policy, cursors))
    }
}
