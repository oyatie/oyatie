use crate::{FdbConfig, FdbStore, transaction::nonce};
use mail_api::{
    BlobStore, ChangeFeed, Consumer, DeliveryQueue, DeliveryTarget, FeedRead, Identity,
    MetadataStore, ObjectReplica, Precondition, SubmissionQueue,
};
use mail_kernel::{Account, Command, Error, Retention, RetentionPolicy};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(not(feature = "fdb"))]
#[path = "tests/memory.rs"]
mod memory;
#[cfg(not(feature = "fdb"))]
pub(crate) use memory::Memory;
#[path = "tests/concurrency.rs"]
mod concurrency;
#[path = "tests/contract.rs"]
mod contract;
#[path = "tests/jobs.rs"]
mod jobs;
#[path = "tests/recovery.rs"]
mod recovery;

const RAW: &[u8] = b"Subject: first\r\nMessage-ID: <test@host>\r\n\r\nbody";
const TOKEN: &str = "test-test-test-test-test-test-test-test-test";
#[derive(Default)]
struct Region {
    name: String,
    data: Mutex<BTreeMap<String, Option<Vec<u8>>>>,
    down: AtomicBool,
    refuse_retire: AtomicBool,
    stall: Mutex<Option<recovery::StalledPut>>,
}
impl ObjectReplica for Region {
    fn region(&self) -> &str {
        &self.name
    }
    fn endpoint(&self) -> &str {
        &self.name
    }
    fn create(&self, key: &str, bytes: &[u8]) -> Result<(), Error> {
        let stalled = self.stall.lock().unwrap().take();
        if let Some(put) = &stalled {
            put.wait.recv().map_err(|_| Error::Unavailable)?;
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(Error::Unavailable);
        }
        self.data
            .lock()
            .unwrap()
            .entry(key.into())
            .or_insert_with(|| Some(bytes.to_vec()));
        if let Some(put) = stalled {
            let _ = put.finished.send(());
        }
        Ok(())
    }
    fn retire(&self, key: &str) -> Result<(), Error> {
        if self.refuse_retire.load(Ordering::SeqCst) {
            return Err(Error::Unavailable);
        }
        self.data.lock().unwrap().insert(key.into(), None);
        Ok(())
    }
    fn read(&self, key: &str, _: usize) -> Result<Vec<u8>, Error> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Error::Unavailable);
        }
        self.data
            .lock()
            .unwrap()
            .get(key)
            .and_then(Clone::clone)
            .ok_or(Error::Unavailable)
    }
}

fn open(config: FdbConfig) -> FdbStore {
    #[cfg(feature = "fdb")]
    {
        FdbStore::open(config).unwrap()
    }
    #[cfg(not(feature = "fdb"))]
    {
        FdbStore {
            config,
            enabled: Vec::new(),
            replicas: Vec::new(),
            memory: Memory::default(),
        }
    }
}

fn fixture() -> (FdbStore, Vec<Arc<Region>>) {
    let (store, regions) = empty(&Consumer::ALL);
    store
        .provision(
            Account::new("a", "tenant", "alice", "alice@example.org").unwrap(),
            TOKEN,
        )
        .unwrap();
    (store, regions)
}

fn empty(consumers: &[Consumer]) -> (FdbStore, Vec<Arc<Region>>) {
    let config = FdbConfig {
        cluster_file: std::env::var_os("FDB_CLUSTER_FILE")
            .unwrap_or_default()
            .into(),
        cell: nonce().unwrap(),
    };
    let regions: Vec<_> = ["east", "west", "south"]
        .iter()
        .map(|n| {
            Arc::new(Region {
                name: n.to_string(),
                ..Region::default()
            })
        })
        .collect();
    let store = open(config)
        .with_consumers(consumers)
        .with_replicas(
            regions
                .iter()
                .map(|r| r.clone() as Arc<dyn ObjectReplica>)
                .collect(),
        )
        .unwrap();

    (store, regions)
}

fn append(db: &FdbStore) -> Command {
    Command::Append {
        mailboxes: vec!["inbox".into()],
        blob: db.persist("a", "test", RAW, 360).unwrap(),
        keywords: vec![],
        received_at: 10,
    }
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_durability_before_visibility_and_recovery_after_a_region_is_lost() {
    let (db, regions) = fixture();
    let bad = open(db.config().clone()).with_replicas(vec![regions[0].clone(), regions[0].clone()]);
    assert!(matches!(bad, Err(Error::Invalid)));
    regions[0].down.store(true, Ordering::SeqCst);
    regions[1].down.store(true, Ordering::SeqCst);
    assert_eq!(
        db.deliver_once("a", "first", RAW, 10),
        Err(Error::Unavailable)
    );
    assert_eq!(db.put_blob("a", RAW), Err(Error::Unavailable));
    assert_eq!(db.account("a").unwrap().revision, 0);
    assert!(db.history("a", 0, 10).unwrap().rows.is_empty());
    regions[1].down.store(false, Ordering::SeqCst);
    db.deliver_once("a", "first", RAW, 10).unwrap();
    let blob = db.put_blob("a", RAW).unwrap();
    regions[1].data.lock().unwrap().clear();
    regions[1].down.store(true, Ordering::SeqCst);
    #[cfg(feature = "fdb")]
    let db = open(db.config().clone())
        .with_replicas(
            regions
                .iter()
                .map(|r| r.clone() as Arc<dyn ObjectReplica>)
                .collect(),
        )
        .unwrap();
    assert_eq!(db.blob("a", "e1").unwrap(), RAW);
    assert_eq!(db.blob("a", &blob).unwrap(), RAW);
    assert_eq!(db.blob("other", &blob), Err(Error::NotFound));
    db.deliver_once("a", "first", RAW, 10).unwrap();
    assert_eq!(db.deliver_once("a", "first", RAW, 11), Err(Error::Conflict));
    regions[2]
        .data
        .lock()
        .unwrap()
        .values_mut()
        .flatten()
        .for_each(|v| v[0] ^= 1);
    assert_eq!(db.blob("a", "e1"), Err(Error::Unavailable));
    regions[1].down.store(false, Ordering::SeqCst);
    assert_eq!(
        db.deliver_once("a", "other", RAW, 10),
        Err(Error::Unavailable)
    );
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_atomic_mutations_uids_history_and_replay() {
    let (db, _) = fixture();
    assert_eq!(db.authenticate(TOKEN).unwrap().account, "a");
    assert_eq!(db.resolve("alice@EXAMPLE.ORG").unwrap(), "a");
    let error = db.execute(
        "a",
        Precondition::Require(0),
        vec![
            append(&db),
            Command::Destroy {
                id: "missing".into(),
            },
        ],
    );
    assert_eq!(error, Err(Error::NotFound));
    assert_eq!(db.blob("a", "e1"), Err(Error::NotFound));
    db.deliver_once("a", "key", RAW, 10).unwrap();
    db.deliver_once("a", "duplicate", RAW, 10).unwrap();
    assert_eq!(
        db.execute("a", Precondition::Require(0), vec![append(&db)]),
        Err(Error::Conflict)
    );
    let selected = db.mailbox_uids("a", "inbox").unwrap();
    assert_eq!(
        (
            selected.uid_validity,
            selected.uid_next,
            selected.highest_modseq
        ),
        (1, 2, 1)
    );
    assert_eq!(selected.uids, vec![(1, "e1".into())]);
    let changed = db
        .execute(
            "a",
            Precondition::Require(1),
            vec![
                Command::CreateMailbox {
                    name: "Archive".into(),
                },
                Command::Transfer {
                    id: "e1".into(),
                    mailbox: "m2".into(),
                    remove_from: Some("inbox".into()),
                },
            ],
        )
        .unwrap();
    assert_eq!(changed.revision, 3);
    assert_eq!(db.blob("a", "e3").unwrap(), RAW);
    assert_eq!(db.blob("a", "e1"), Err(Error::NotFound));
    assert_eq!(db.history("a", 0, 2).unwrap().revision, 1);
    assert_eq!(db.history("a", 1, 1), Err(Error::OverQuota));
    assert_eq!(
        db.messages("a", &["e3".into()]).unwrap().messages[0].modseq,
        3
    );
    assert_eq!(
        db.messages("a", &vec![String::new(); 257]),
        Err(Error::OverQuota)
    );
    db.execute(
        "a",
        Precondition::Observed(1),
        vec![Command::Destroy { id: "e3".into() }],
    )
    .unwrap();
    db.deliver_once("a", "key", RAW, 10).unwrap();
    assert_eq!(db.account("a").unwrap().used_bytes, 0);
    let consumer = Consumer::FoundryRecords;
    assert_eq!(db.acknowledge(consumer, "a", 5, 0, 0), Err(Error::Conflict));
    db.acknowledge(consumer, "a", 1, 0, 0).unwrap();
    db.acknowledge(consumer, "a", 1, 0, 0).unwrap();
    let FeedRead::Changes { cursor, page, .. } = db.changes(consumer, "a", 10).unwrap() else {
        panic!()
    };
    assert_eq!(cursor.0, 1);
    assert_eq!(page.revision, 4);
    let result = db
        .compact_history(
            "a",
            0,
            RetentionPolicy {
                max_age_secs: 120,
                max_rows: 0,
            },
            &[(mail_api::Consumer::FoundryRecords, 1)],
        )
        .unwrap();
    assert!(matches!(
        result,
        Retention::Blocked {
            floor: 1,
            wanted: 4,
            ..
        }
    ));
    assert!(db.history("a", 0, 10).unwrap().below_floor());
    db.revoke("a").unwrap();
    assert_eq!(db.authenticate(TOKEN), Err(Error::Forbidden));
}
