use crate::{FdbStore, content::Content, threading::References, transaction::Tx};
use mail_api::{BlobStore, Execution, Precondition};
use mail_kernel::{Account, Command, Error, MAX_MESSAGE_BYTES, Message, Scope};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

type Bodies = BTreeMap<usize, (Content, References)>;

impl FdbStore {
    pub(crate) fn deliver(
        &self,
        account: &str,
        key: &str,
        raw: &[u8],
        received_at: i64,
    ) -> Result<(), Error> {
        if key.is_empty() || key.len() > 512 || key.chars().any(char::is_control) {
            return Err(Error::Invalid);
        }
        if raw.len() > MAX_MESSAGE_BYTES {
            return Err(Error::OverQuota);
        }
        let mut hash = Sha256::new();
        hash.update(received_at.to_be_bytes());
        hash.update(raw);
        let digest = format!("{:x}", hash.finalize());
        if self.run(|tx| tx.replayed(account, key, &digest))? {
            return Ok(());
        }
        self.mutate(
            account,
            Precondition::Observed(0),
            vec![Command::Append {
                mailboxes: vec!["inbox".into()],
                received_at,
                blob: self.persist(
                    account,
                    &format!("delivery:{digest}"),
                    raw,
                    mail_api::COMMAND_RESERVATION_SECS,
                )?,
                keywords: vec![],
            }],
            Some((key, &digest)),
        )?;
        Ok(())
    }

    pub(crate) fn mutate(
        &self,
        id: &str,
        pre: Precondition,
        commands: Vec<Command>,
        delivery: Option<(&str, &str)>,
    ) -> Result<Execution, Error> {
        self.batch(id, commands.len(), |tx| {
            let mut bodies = BTreeMap::new();
            let mut keys = Vec::new();
            let root = tx.account(id);
            for cmd in &commands {
                if let Command::Append { blob, .. } = cmd {
                    keys.push(root.clone().tag(b'b').part(&blob.hash));
                    keys.push(root.clone().tag(b'Y').part(&blob.hash));
                } else if let Scope::Message(mid) = cmd.scope() {
                    keys.push(tx.message(id, mid));
                }
            }
            tx.prefetch(keys)?;
            for (index, command) in commands.iter().enumerate() {
                if let Command::Append { blob, .. } = command {
                    bodies.insert(index, tx.prepared(id, blob)?);
                }
            }
            let mut references = Vec::new();
            for (_, refs) in bodies.values() {
                references.extend(refs.anchors(tx, id));
            }
            tx.prefetch(references)?;
            let mut a = tx.folders(id)?;
            if let Some((key, digest)) = delivery {
                if tx.replayed(id, key, digest)? {
                    return Ok(Execution::default());
                }
                tx.set(&tx.account(id).tag(b'D').part(key), &digest)?;
                let (_, refs) = bodies.get(&0).ok_or(Error::Invalid)?;
                if refs.duplicate(tx, &a)? {
                    return Ok(Execution::default());
                }
            }
            let stale = match pre {
                Precondition::Require(r) if r != a.revision => return Err(Error::Conflict),
                Precondition::Observed(r) => r != a.revision,
                _ => false,
            };
            a.messages = tx.working_set(id, &commands, &bodies)?;
            let before = a.clone();
            for (index, command) in commands.iter().enumerate() {
                if stale
                    && let Scope::Message(msg) = command.scope()
                    && !a.messages.iter().any(|m| m.id == msg)
                {
                    continue;
                }
                tx.apply(&mut a, command, bodies.get(&index))?;
            }
            if a.revision == before.revision {
                return Ok(Execution {
                    revision: a.revision,
                    ..Execution::default()
                });
            }
            let effects = a.commit(&before)?;
            tx.persist(&before, &a)?;
            tx.record(&a, &effects.history)?;
            tx.save_header(a)?;
            Ok(Execution {
                revision: effects.revision,
                ids: effects.ids,
                allocations: effects.allocations,
            })
        })
    }
}

impl Tx<'_> {
    fn replayed(&self, account: &str, key: &str, digest: &str) -> Result<bool, Error> {
        match self.get::<String>(&self.account(account).tag(b'D').part(key))? {
            Some(old) if old != digest => Err(Error::Conflict),
            other => Ok(other.is_some()),
        }
    }

    fn working_set(
        &self,
        account: &str,
        commands: &[Command],
        bodies: &Bodies,
    ) -> Result<Vec<Message>, Error> {
        let mut ids = BTreeSet::new();
        for cmd in commands {
            match cmd.scope() {
                Scope::Message(id) => {
                    ids.insert(id.to_owned());
                }
                Scope::Mailbox(id) => ids.extend(
                    self.list::<String>(&self.account(account).tag(b'u').part(id), usize::MAX)?,
                ),
                Scope::Flagged(id, _) => ids.extend(
                    self.list::<String>(&self.account(account).tag(b'x').part(id), usize::MAX)?,
                ),
                Scope::None => {}
            }
        }
        for (_, refs) in bodies.values() {
            refs.include_matches(self, account, &mut ids)?;
        }
        self.selected(account, ids.iter().map(String::as_str).collect())
    }

    fn apply(
        &mut self,
        a: &mut Account,
        cmd: &Command,
        body: Option<&(Content, References)>,
    ) -> Result<(), Error> {
        let held: Vec<_> = if body.is_some() {
            Vec::new()
        } else {
            a.messages.iter().map(|m| m.id.clone()).collect()
        };
        a.apply(cmd.clone())?;
        let id = format!("e{}", a.revision);
        let content = self.account(&a.id).tag(b'c').part(&id);
        if let Some((blob, refs)) = body {
            refs.join(self, a, &id)?;
            self.link(&a.id, blob, true)?;
            self.set(&content, blob)?;
            self.index_refs(&a.id, &id, refs, false)?;
        } else if let Command::Transfer { id: source, .. } = cmd {
            let body = self.content(&a.id, source)?;
            self.link(&a.id, &body, true)?;
            self.set(&content, &body)?;
            self.index_refs(&a.id, &id, &self.references(&a.id, source)?, false)?;
        }
        for old in held
            .iter()
            .filter(|old| !a.messages.iter().any(|m| m.id == **old))
        {
            self.index_refs(&a.id, old, &self.references(&a.id, old)?, true)?;
            self.link(&a.id, &self.content(&a.id, old)?, false)?;
            self.remove(&self.account(&a.id).tag(b'c').part(old));
        }
        Ok(())
    }

    fn persist(&mut self, before: &Account, after: &Account) -> Result<(), Error> {
        let root = self.account(&after.id);
        if before.messages.len() != after.messages.len() {
            let counter = root.clone().tag(b'N');
            let total = self
                .get::<usize>(&counter)?
                .unwrap_or(0)
                .checked_sub(before.messages.len())
                .and_then(|n| n.checked_add(after.messages.len()))
                .ok_or(Error::Unavailable)?;
            self.set(&counter, &total)?;
        }
        let recent = |m: &Message| {
            root.clone()
                .tag(b'n')
                .i64(!m.received_at)
                .raw(m.id.as_bytes())
        };
        for m in &before.mailboxes {
            if !after.mailboxes.iter().any(|new| new.id == m.id) {
                self.remove(&root.clone().tag(b'f').part(&m.id));
            }
        }
        for m in &after.mailboxes {
            if !before.mailboxes.contains(m) {
                self.set(&root.clone().tag(b'f').part(&m.id), m)?;
            }
        }
        for m in &before.messages {
            if after.messages.contains(m) {
                continue;
            }
            self.remove(&self.message(&after.id, &m.id));
            self.remove(&recent(m));
            self.remove(&root.clone().tag(b't').part(m.thread_id()).part(&m.id));
            for (folder, uid) in &m.mailboxes {
                self.remove(&root.clone().tag(b'u').part(folder).u32(*uid));
                self.remove(&root.clone().tag(b'x').part(folder).u32(*uid));
            }
        }
        for m in &after.messages {
            if before.messages.contains(m) {
                continue;
            }
            self.set(&self.message(&after.id, &m.id), m)?;
            self.set(&recent(m), &m.id)?;
            self.set(
                &root.clone().tag(b't').part(m.thread_id()).part(&m.id),
                &m.id,
            )?;
            for (folder, uid) in &m.mailboxes {
                self.set(&root.clone().tag(b'u').part(folder).u32(*uid), &m.id)?;
                if m.keywords.iter().any(|k| k == "$deleted") {
                    self.set(&root.clone().tag(b'x').part(folder).u32(*uid), &m.id)?;
                }
            }
        }
        Ok(())
    }
}
