//! The SQLite records log, held to the port's conformance suite — including
//! the durability clause the in-memory reference could only decline.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use foundry_records_draft::conformance::{
    RecordsFixture, check_append_assigns_dense_per_tenant_ordinals,
    check_conflicting_idempotency_key_reuse_is_refused, check_durability_across_reopen,
    check_head_tracks_the_last_ordinal, check_idempotent_replay_returns_the_original_receipt,
    check_object_sequences_are_dense_per_object, check_replay_is_tenant_isolated,
    check_replay_returns_envelopes_in_order, check_spent_answers_the_original_envelope,
};
use foundry_records_draft::{ActionEnvelope, Receipt, RecordsLog, RecordsLogError, SealedEnvelope};
use foundry_records_sqlite_draft::SqliteRecordsLog;

struct SqliteFixture {
    path: PathBuf,
    log: SqliteRecordsLog,
}

impl SqliteFixture {
    fn new(case: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "foundry-records-{case}-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let log = SqliteRecordsLog::open(&path).expect("open a fresh database");
        Self { path, log }
    }
}

impl Drop for SqliteFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl RecordsFixture for SqliteFixture {
    type Log = SqliteRecordsLog;

    fn log(&mut self) -> &mut Self::Log {
        &mut self.log
    }

    fn reopen(&mut self) -> bool {
        // The durability clause: drop the connection entirely and come back
        // through the front door. Byte-identical replay is then checked by the
        // suite, not assumed here.
        self.log = SqliteRecordsLog::open(&self.path).expect("reopen the database");
        true
    }
}

type Check = fn(&mut SqliteFixture) -> Result<(), String>;

#[test]
fn sqlite_log_satisfies_every_conformance_check() {
    let checks: [(&str, Check); 9] = [
        (
            "dense ordinals",
            check_append_assigns_dense_per_tenant_ordinals,
        ),
        (
            "object sequences",
            check_object_sequences_are_dense_per_object,
        ),
        (
            "idempotent replay",
            check_idempotent_replay_returns_the_original_receipt,
        ),
        (
            "conflict refusal",
            check_conflicting_idempotency_key_reuse_is_refused,
        ),
        (
            "spent key answers",
            check_spent_answers_the_original_envelope,
        ),
        ("ordered replay", check_replay_returns_envelopes_in_order),
        ("tenant isolation", check_replay_is_tenant_isolated),
        ("head tracking", check_head_tracks_the_last_ordinal),
        ("durability", check_durability_across_reopen),
    ];
    for (name, check) in checks {
        let mut fixture = SqliteFixture::new(name.replace(' ', "-").as_str());
        check(&mut fixture).unwrap_or_else(|violation| panic!("{name}: {violation}"));
    }
}

#[test]
fn a_deduplicated_append_survives_reopen_with_the_original_receipt() {
    let mut fixture = SqliteFixture::new("dedup-reopen");
    let envelope =
        ActionEnvelope::new("ten_a", "obj:1", "create", "key-1", 1, b"{}".to_vec(), 5).unwrap();
    let first = fixture.log().append(envelope.clone()).unwrap();
    assert!(fixture.reopen());
    let again = fixture.log().append(envelope).unwrap();
    assert!(again.deduplicated);
    assert_eq!(
        (again.ordinal, again.object_sequence),
        (first.ordinal, first.object_sequence)
    );
    assert_eq!(fixture.log().head("ten_a").unwrap(), 1);
}

use foundry_records_sqlite_draft::consume_mail;
use mail_api::{
    AuditRow, ChangeFeed, Consumer, Cursor, Dirty, Error, FeedRead, HistoryPage, Resume,
};
use std::sync::Mutex;

#[derive(Default)]
struct Feed {
    cursor: Mutex<usize>,
    fault: Mutex<bool>,
    tail: Option<u64>,
    acknowledged: Mutex<Vec<u64>>,
    poisoned: Mutex<bool>,
}

impl ChangeFeed for Feed {
    fn dirty(
        &self,
        c: Consumer,
        _: &mut Resume,
        _: i64,
        _: usize,
        limit: usize,
    ) -> Result<Vec<Dirty>, Error> {
        assert_eq!(c, Consumer::FoundryRecords);
        Ok(["one", "two"]
            .into_iter()
            .enumerate()
            .skip(*self.cursor.lock().unwrap())
            .take(limit)
            .map(|(n, t)| Dirty {
                account: format!("account-{n}"),
                tenant: t.into(),
                not_before: 0,
            })
            .collect())
    }
    fn changes(&self, _: Consumer, _: &str, _: usize) -> Result<FeedRead, Error> {
        Ok(FeedRead::Changes {
            cursor: Cursor(1),
            initial: true,
            page: HistoryPage {
                since: 1,
                revision: self.tail.unwrap_or(1),
                ..HistoryPage::default()
            },
        })
    }
    fn acknowledge(
        &self,
        c: Consumer,
        id: &str,
        revision: u64,
        _: i64,
        _: i64,
    ) -> Result<(), Error> {
        assert_eq!(c, Consumer::FoundryRecords);
        let mut cursor = self.cursor.lock().unwrap();
        assert_eq!(id, format!("account-{}", *cursor));
        if std::mem::take(&mut *self.fault.lock().unwrap()) {
            return Err(Error::Unavailable);
        }
        self.acknowledged.lock().unwrap().push(revision);
        if revision == self.tail.unwrap_or(1) {
            *cursor += 1;
        }
        Ok(())
    }
    fn poison(&self, _: Consumer, _: &str, _: &str) -> Result<(), Error> {
        *self.poisoned.lock().unwrap() = true;
        Ok(())
    }
    fn poisoned(&self, _: Consumer) -> Result<Vec<(Dirty, String)>, Error> {
        unreachable!()
    }
    fn cursors(&self, _: &str, _: &[Consumer]) -> Result<Vec<(Consumer, u64)>, Error> {
        unreachable!()
    }
    fn reconcile(&self, _: Consumer, _: &str, _: &str) -> Result<u64, Error> {
        unreachable!()
    }
    fn dead_letter(&self, _: Consumer, _: &str, _: u64, _: &str, _: &str) -> Result<(), Error> {
        unreachable!()
    }
    fn retire_cursor(&self, _: Consumer, _: Option<&str>, _: &str, _: &str) -> Result<u64, Error> {
        unreachable!()
    }
    fn audit(&self, _: usize) -> Result<Vec<AuditRow>, Error> {
        unreachable!()
    }
}

#[test]
fn lost_mail_ack_replays_into_a_durable_tenant_stream() {
    let source = Feed::default();
    *source.fault.lock().unwrap() = true;
    let mut fixture = SqliteFixture::new("mail-ack");
    let mut resume = Resume::default();
    assert_eq!(
        consume_mail(&source, fixture.log(), &mut resume, 2),
        Err(Error::Unavailable)
    );
    assert_eq!(*source.cursor.lock().unwrap(), 0);
    assert!(fixture.reopen());
    assert_eq!(fixture.log().head("one").unwrap(), 1);
    assert_eq!(consume_mail(&source, fixture.log(), &mut resume, 1), Ok(1));
    assert_eq!(consume_mail(&source, fixture.log(), &mut resume, 2), Ok(1));
    assert_eq!(consume_mail(&source, fixture.log(), &mut resume, 2), Ok(0));
    assert!(fixture.reopen());
    assert_eq!(fixture.log().head("one").unwrap(), 1);
    assert_eq!(fixture.log().head("two").unwrap(), 1);
    let mut event = fixture.log().replay("one", 1).unwrap().remove(0).envelope;
    assert_eq!(event.payload, 1u64.to_be_bytes());
    event.payload.clear();
    let mut corrupt = SqliteFixture::new("mail-conflict");
    corrupt.log().append(event).unwrap();
    let replay = Feed::default();
    assert_eq!(
        consume_mail(&replay, corrupt.log(), &mut resume, 1),
        Err(Error::Conflict)
    );
    assert!(*replay.poisoned.lock().unwrap());
    assert_eq!(*replay.cursor.lock().unwrap(), 0);
}

#[test]
fn initial_observation_is_published_even_if_the_tail_advanced_before_retry() {
    let source = Feed {
        tail: Some(2),
        ..Feed::default()
    };
    let mut fixture = SqliteFixture::new("mail-observation");
    assert_eq!(
        consume_mail(&source, fixture.log(), &mut Resume::default(), 2),
        Ok(2)
    );
    assert_eq!(*source.acknowledged.lock().unwrap(), [1, 2]);
    assert!(fixture.reopen());
    let revisions: Vec<_> = fixture
        .log()
        .replay("one", 1)
        .unwrap()
        .into_iter()
        .map(|e| u64::from_be_bytes(e.envelope.payload.try_into().unwrap()))
        .collect();
    assert_eq!(revisions, [1, 2]);
}

#[test]
fn concurrent_publishers_share_the_first_observation_time() {
    struct Race<'a>(&'a mut SqliteRecordsLog, SqliteRecordsLog);
    impl RecordsLog for Race<'_> {
        fn append(&mut self, event: ActionEnvelope) -> Result<Receipt, RecordsLogError> {
            let mut first = event.clone();
            first.observed_at_epoch_ms -= 1000;
            self.1.append(first)?;
            self.0.append(event)
        }

        fn replay(&self, tenant: &str, from: u64) -> Result<Vec<SealedEnvelope>, RecordsLogError> {
            self.0.replay(tenant, from)
        }

        fn head(&self, tenant: &str) -> Result<u64, RecordsLogError> {
            self.0.head(tenant)
        }
    }

    let source = Feed::default();
    let mut fixture = SqliteFixture::new("mail-race");
    let other = SqliteRecordsLog::open(&fixture.path).unwrap();
    let mut race = Race(fixture.log(), other);
    assert_eq!(
        consume_mail(&source, &mut race, &mut Resume::default(), 1),
        Ok(1)
    );
    assert_eq!(race.head("one").unwrap(), 1);
    assert_eq!(*source.acknowledged.lock().unwrap(), [1]);
    assert!(!*source.poisoned.lock().unwrap());
}
