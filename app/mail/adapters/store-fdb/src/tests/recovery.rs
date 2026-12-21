use super::*;
use mail_api::{NodeLease, Resume};
use std::{sync::mpsc, time::Duration};

pub(super) struct StalledPut {
    pub wait: mpsc::Receiver<()>,
    pub finished: mpsc::Sender<()>,
}

impl Region {
    fn stall_put(&self) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
        let (release, wait) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        *self.stall.lock().unwrap() = Some(StalledPut { wait, finished });
        (release, done)
    }

    fn no_payloads(&self) -> bool {
        self.data.lock().unwrap().values().all(Option::is_none)
    }
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_partial_write_is_invisible_and_collected() {
    let (db, regions) = fixture();
    regions[0].down.store(true, Ordering::SeqCst);
    regions[1].down.store(true, Ordering::SeqCst);
    assert_eq!(db.put_blob("a", RAW), Err(Error::Unavailable));
    use sha2::{Digest, Sha256};
    let id = format!("b{:x}", Sha256::digest(RAW));
    assert_eq!(db.blob("a", &id), Err(Error::NotFound));
    assert_eq!(db.orphan_sweep(i64::MAX, 10), Ok(1));
    assert!(regions[2].no_payloads());
    for r in &regions {
        r.down.store(false, Ordering::SeqCst);
    }
    let old = db.persist("a", "one", RAW, 60).unwrap();
    db.renew("a", "one", 120).unwrap();
    assert_eq!(db.orphan_sweep(mail_api::Clock.now_secs() + 75, 10), Ok(0));
    assert_eq!(db.orphan_sweep(i64::MAX, 10), Ok(1));
    let new = db.persist("a", "two", RAW, 60).unwrap();
    assert_ne!(new.version_id, old.version_id);
    assert_eq!(db.read("a", &old), Err(Error::NotFound));
    assert_eq!(db.read("a", &new).unwrap(), RAW);
    let cmd = Command::Append {
        mailboxes: vec!["inbox".into()],
        blob: old,
        received_at: 1,
        keywords: vec![],
    };
    assert_eq!(
        db.execute("a", Precondition::Require(0), vec![cmd]),
        Err(Error::NotFound)
    );
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_cleanup_waits_for_failed_recipient_recovery() {
    let (db, regions) = fixture();
    db.provision(
        Account::new("b", "tenant", "bob", "bob@example.org").unwrap(),
        &nonce().unwrap(),
    )
    .unwrap();
    let targets = [
        DeliveryTarget {
            account: "a".into(),
            address: "alice@example.org".into(),
        },
        DeliveryTarget {
            account: "b".into(),
            address: "bob@example.org".into(),
        },
    ];
    assert!(db.enqueue("", &[], RAW).is_err());
    let message = db.enqueue("", &targets, RAW).unwrap();
    let leases = db.claim(2).unwrap();
    db.finish(&leases[0], Ok(())).unwrap();
    db.orphan_sweep(i64::MAX, 10).unwrap();
    assert_eq!(db.queued_message(&leases[1]).unwrap().raw, RAW);
    db.finish(&leases[1], Err(Error::Invalid)).unwrap();
    db.orphan_sweep(i64::MAX, 10).unwrap();
    db.retry_failed_delivery(&leases[1].account, &message)
        .unwrap();
    let retry = db.claim(1).unwrap().pop().unwrap();
    assert!(retry.epoch > leases[1].epoch);
    assert_eq!(db.queued_message(&retry).unwrap().raw, RAW);
    db.finish(&retry, Ok(())).unwrap();
    db.orphan_sweep(i64::MAX, 10).unwrap();
    for r in &regions {
        assert!(r.no_payloads())
    }
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_recovery_requires_an_audited_operator_action() {
    let (db, _) = fixture();
    db.heartbeat("node", 1, 120).unwrap();
    assert_eq!(db.heartbeat("node", 2, 120), Err(Error::Conflict));
    let c = Consumer::FoundryRecords;
    db.acknowledge(c, "a", 0, 0, 0).unwrap();
    db.deliver_once("a", "envelope", RAW, 0).unwrap();
    let dirty = || db.dirty(c, &mut Resume::default(), 1, 1, 1).unwrap();
    assert_eq!(dirty().len(), 1);
    db.poison(c, "a", "bad record").unwrap();
    assert!(dirty().is_empty());
    assert_eq!(db.acknowledge(c, "a", 1, 0, 0), Err(Error::Forbidden));
    assert_eq!(db.dead_letter(c, "a", 1, "", "reason"), Err(Error::Invalid));
    assert_eq!(db.poisoned(c).unwrap().len(), 1);
    db.dead_letter(c, "a", 1, "ops@host", "bad record").unwrap();
    assert!(db.poisoned(c).unwrap().is_empty());
    db.acknowledge(c, "a", 1, 0, 0).unwrap();
    assert!(dirty().is_empty());
    let audit = db.audit(5).unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].kind, "dead-letter");
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_two_verified_copies_allow_progress_while_a_put_is_stalled() {
    let (db, regions) = fixture();
    let (release, done) = regions[0].stall_put();
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let result = db.put_blob("a", RAW).and_then(|id| db.blob("a", &id));
            tx.send(result).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(3));
        release.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(result.unwrap().unwrap(), RAW);
    });
    assert_eq!(db.orphan_sweep(i64::MAX, 10), Ok(1));
    assert!(regions.iter().all(|r| r.no_payloads()));
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_retirement_survives_restart_and_fences_a_delayed_put() {
    let (db, regions) = fixture();
    let (release, done) = regions[0].stall_put();
    let target = DeliveryTarget {
        account: "a".into(),
        address: "alice@example.org".into(),
    };
    db.enqueue("", &[target], RAW).unwrap();
    let lease = db.claim(1).unwrap().pop().unwrap();
    db.finish(&lease, Ok(())).unwrap();
    let reopen = |db: FdbStore| {
        #[cfg(feature = "fdb")]
        let db = open(db.config().clone());
        db.with_replicas(
            regions
                .iter()
                .map(|r| r.clone() as Arc<dyn ObjectReplica>)
                .collect(),
        )
        .unwrap()
    };
    let pending = |db: &FdbStore| {
        db.run(|tx| tx.list::<String>(&tx.root.clone().tag(b'J'), 1))
            .unwrap()
    };

    // An independent worker pool must keep the durable retry on partial failure.
    let other = reopen(db);
    let key = pending(&other).pop().unwrap();
    regions[1].refuse_retire.store(true, Ordering::SeqCst);
    other.orphan_sweep(i64::MAX, 10).unwrap();
    assert_eq!(pending(&other), std::slice::from_ref(&key));
    assert_eq!(regions[1].read(&key, RAW.len()).unwrap(), RAW);
    regions[1].refuse_retire.store(false, Ordering::SeqCst);
    let other = reopen(other);
    other.orphan_sweep(i64::MAX, 10).unwrap();
    assert!(pending(&other).is_empty());

    // Let the PUT reach storage only after the final cleanup record is gone.
    release.send(()).unwrap();
    done.recv_timeout(Duration::from_secs(3)).unwrap();
    let restarted = reopen(other);
    restarted.orphan_sweep(i64::MAX, 10).unwrap();
    for region in &regions {
        assert_eq!(region.data.lock().unwrap().get(&key), Some(&None));
        assert!(region.read(&key, 0).is_err());
        assert!(region.no_payloads());
    }
}
