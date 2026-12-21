#![forbid(unsafe_code)]
use mail_api::{
    AccountInfo, Action, BlobStore, Execution, HistoryPage, Identity, MailboxSelection, Policy,
    Precondition, Principal, Store,
};
use mail_kernel::{Account, Command, Error};
use std::sync::Arc;
mod admission;
mod delivery;
mod email_submission;
pub mod notify;
mod submission;
mod submission_schedule;
pub use admission::{Budget, MUTATION_DEADLINE, PER_ACCOUNT_MUTATIONS, backoff};
pub use email_submission::{SubmitEmail, SubmitEmailError};
pub use submission_schedule::MAX_DELAYED_SEND;

pub struct MailService {
    pub outbound: Option<Arc<dyn mail_api::SubmissionQueue>>,
    pub queue: Arc<dyn mail_api::DeliveryQueue>,
    pub store: Arc<dyn Store>,
    pub identity: Arc<dyn Identity>,
    pub policy: Arc<dyn Policy>,
}

impl MailService {
    pub fn messages(
        &self,
        token: &str,
        account: &str,
        ids: &[String],
    ) -> Result<mail_api::MessageSelection, Error> {
        self.authorize(token, account, Action::Read)?;
        self.store.messages(account, ids)
    }
    pub fn mailbox_uids(
        &self,
        token: &str,
        account: &str,
        mailbox: &str,
    ) -> Result<MailboxSelection, Error> {
        self.authorize(token, account, Action::Read)?;
        self.store.mailbox_uids(account, mailbox)
    }
    /// History rows after `since`; `page.below_floor()` tells the caller to
    /// fall back per protocol.
    pub fn history(
        &self,
        token: &str,
        account: &str,
        since: u64,
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        self.authorize(token, account, Action::Read)?;
        self.store.history(account, since, limit)
    }
    /// Persist one literal under the command's reservation scope; each call
    /// renews that scope on its own key.
    pub fn persist(
        &self,
        token: &str,
        account: &str,
        scope: &str,
        raw: &[u8],
    ) -> Result<mail_kernel::BlobRef, Error> {
        self.authorize(token, account, Action::Write)?;
        self.store
            .persist(account, scope, raw, mail_api::COMMAND_RESERVATION_SECS)
    }
    /// One body, one command: persisted and referenced by the returned `Append`.
    pub fn append(
        &self,
        token: &str,
        account: &str,
        mailboxes: Vec<String>,
        raw: &[u8],
        keywords: Vec<String>,
        received_at: i64,
    ) -> Result<Command, Error> {
        self.authorize(token, account, Action::Write)?;
        self.store
            .append(account, mailboxes, raw, keywords, received_at)
    }
    pub fn upload(&self, token: &str, id: &str, raw: &[u8]) -> Result<String, Error> {
        self.authorize(token, id, Action::Write)?;
        self.store.put_blob(id, raw)
    }

    pub fn download(&self, token: &str, account: &str, blob: &str) -> Result<Vec<u8>, Error> {
        self.authorize(token, account, Action::Read)?;
        self.store.blob(account, blob)
    }

    pub fn principal(&self, token: &str) -> Result<Principal, Error> {
        self.identity.authenticate(token)
    }

    pub fn folders(&self, token: &str, id: &str) -> Result<Account, Error> {
        self.authorize(token, id, Action::Read)?;
        self.store.folders(id)
    }
    pub fn read(&self, token: &str, id: &str) -> Result<Account, Error> {
        self.authorize(token, id, Action::Read)?;
        self.store.account(id)
    }

    pub fn authorize(&self, token: &str, id: &str, action: Action) -> Result<AccountInfo, Error> {
        let principal = self.identity.authenticate(token)?;
        let account = self.store.account_info(id)?;
        self.policy.authorize(&principal, action, &account)?;
        Ok(account)
    }

    /// One mutation batch under the caller's budget: waits for a per-account
    /// slot (the wait counts toward the deadline), then commits once. `Busy`
    /// tells the caller to back off and re-attempt without holding a worker.
    pub fn execute(
        &self,
        token: &str,
        id: &str,
        precondition: Precondition,
        commands: Vec<Command>,
        budget: &Budget,
    ) -> Result<Execution, Error> {
        self.authorize(token, id, Action::Write)?;
        let _slot = admission::Admission::node().acquire(id, budget)?;
        if budget.expired() {
            return Err(Error::Busy);
        }
        let execution = self.store.execute(id, precondition, commands)?;
        notify::signal(id);
        Ok(execution)
    }

    /// Execute, then read the projection the protocol layer synchronizes from.
    pub fn execute_read(
        &self,
        token: &str,
        id: &str,
        precondition: Precondition,
        commands: Vec<Command>,
        budget: &Budget,
    ) -> Result<(Execution, Account), Error> {
        let execution = self.execute(token, id, precondition, commands, budget)?;
        let account = after_commit(budget, || self.store.account(id))?;
        Ok((execution, account))
    }
}

// The caller retries the entire command on Busy. Once committed, only
// the projection read can be retried, even if its own budget runs out.
fn after_commit<T>(
    budget: &Budget,
    mut read: impl FnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    for _ in 0..5 {
        match read() {
            Err(Error::Busy) if budget.expired() => break,
            Err(Error::Busy) => continue,
            result => return result,
        }
    }
    Err(Error::Unavailable)
}

/// Standalone policy grants only the authenticated account's owner. Hosted
/// composition replaces this adapter with its PDP-backed Policy implementation.
pub struct OwnerPolicy;
impl Policy for OwnerPolicy {
    fn authorize(
        &self,
        principal: &Principal,
        _: Action,
        account: &AccountInfo,
    ) -> Result<(), Error> {
        if principal.tenant == account.tenant
            && principal.subject == account.owner
            && principal.account == account.id
        {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
}

#[test]
fn busy_projection_after_commit_never_requests_command_replay() {
    let mut reads = [Err(Error::Busy), Ok(7)].into_iter();
    assert_eq!(
        after_commit(&Budget::fixed(), || reads.next().unwrap()),
        Ok(7)
    );
    assert_eq!(
        after_commit(&Budget::fixed(), || Err::<(), _>(Error::Busy)),
        Err(Error::Unavailable)
    );
    let expired = Budget::until(std::time::Instant::now());
    assert_eq!(
        after_commit(&expired, || Err::<(), _>(Error::Busy)),
        Err(Error::Unavailable)
    );
}
