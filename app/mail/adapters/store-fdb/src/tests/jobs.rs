use super::*;
use mail_api::{DeliveryOutcome, SubmissionAcceptance, SubmissionFailure, SubmissionStore};
use mail_kernel::{
    EnvelopeAddress, SubmissionEnvelope, SubmissionFilter, SubmissionQuery, SubmissionRecord,
    UndoStatus,
};

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_queue_is_atomic_fenced_and_recoverable() {
    let (db, regions) = fixture();
    let target = DeliveryTarget {
        account: "a".into(),
        address: "alice@example.org".into(),
    };
    let invalid = DeliveryTarget {
        account: "missing".into(),
        address: "other@example.org".into(),
    };
    assert_eq!(
        db.enqueue("", &[target.clone(), invalid], RAW),
        Err(Error::NotFound)
    );
    assert!(db.claim(10).unwrap().is_empty());
    let id = db.enqueue("", &[target], RAW).unwrap();
    regions[0].down.store(true, Ordering::SeqCst);
    let mut lease = db.claim(1).unwrap().pop().unwrap();
    assert_eq!(db.queued_message(&lease).unwrap().raw, RAW);
    let token = std::mem::take(&mut lease.epoch);
    assert_eq!(db.finish(&lease, Ok(())), Err(Error::Conflict));
    lease.epoch = token;
    db.finish(&lease, Err(Error::Invalid)).unwrap();
    assert_eq!(db.failed_deliveries("a", 10).unwrap()[0].message, id);
    db.retry_failed_delivery("a", &id).unwrap();
    let renewed = db.claim(1).unwrap().pop().unwrap();
    assert_ne!(lease.epoch, renewed.epoch);
    assert_eq!(db.finish(&lease, Ok(())), Err(Error::Conflict));
    assert_eq!(db.queued_message(&renewed).unwrap().raw, RAW);
    db.finish(&renewed, Ok(())).unwrap();
    assert!(db.claim(100).unwrap().is_empty());
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_crashed_local_worker_leaves_time_to_replay_after_failover() {
    let (db, _) = fixture();
    let target = DeliveryTarget {
        account: "a".into(),
        address: "alice@example.org".into(),
    };
    db.enqueue("", &[target], RAW).unwrap();
    let (start, first) = db
        .run(|tx| Ok((tx.now, tx.claim(false, 1)?.pop().unwrap())))
        .unwrap();
    let lease = |job: crate::queue::Job| mail_api::DeliveryLease {
        message: job.message,
        account: job.account,
        epoch: job.epoch,
        attempt: job.attempt,
    };
    let stale = lease(first);
    let next = db
        .run(|tx| {
            tx.now = start + 59;
            assert!(tx.claim(false, 1)?.is_empty());
            tx.now = start + 60;
            Ok(tx.claim(false, 1)?.pop())
        })
        .unwrap()
        .expect("a replacement needs the remaining minute for replay");
    let current = lease(next);
    assert_eq!(current.delivery_id(), stale.delivery_id());
    assert!(current.epoch > stale.epoch);
    assert!(matches!(db.queued_message(&stale), Err(Error::Conflict)));
    assert_eq!(db.finish(&stale, Ok(())), Err(Error::Conflict));
    assert_eq!(db.queued_message(&current).unwrap().raw, RAW);
    db.finish(&current, Ok(())).unwrap();
    assert!(db.claim(1).unwrap().is_empty());
}

fn acceptance() -> SubmissionAcceptance {
    let address = |email: &str| EnvelopeAddress {
        email: email.into(),
        parameters: BTreeMap::new(),
    };
    SubmissionAcceptance {
        record: SubmissionRecord {
            id: String::new(),
            email_id: "e1".into(),
            identity_id: "a".into(),
            thread_id: String::new(),
            envelope: SubmissionEnvelope {
                mail_from: address("alice@example.org"),
                rcpt_to: vec![address("alice@example.org"), address("remote@example.net")],
            },
            send_at: 0,
            undo_status: UndoStatus::Pending,
            delivery_status: BTreeMap::new(),
            dsn_blob_ids: Vec::new(),
        },
        email_revision: 1,
        raw: RAW.into(),
        allow_remote: true,
    }
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_local_and_remote_are_accepted_together_and_cancel_is_fenced() {
    let (db, _) = fixture();
    db.execute("a", Precondition::Require(0), vec![append(&db)])
        .unwrap();
    let mut refused = acceptance();
    refused.allow_remote = false;
    assert!(matches!(
        db.accept_submission("a", 0, refused),
        Err(Error::Forbidden)
    ));
    assert!(db.claim(1).unwrap().is_empty());
    let mut delayed = acceptance();
    delayed.record.send_at = crate::transaction::now().unwrap() + 600;
    let a = db.accept_submission("a", 0, delayed).unwrap();
    assert!(db.claim(1).unwrap().is_empty());
    assert!(db.claim_outbound(1).unwrap().is_empty());
    db.cancel_submission("a", 1, &a.records[0].id).unwrap();
    let b = db.accept_submission("a", 2, acceptance()).unwrap();
    let id = &b.records[0].id;
    let local = db.claim(1).unwrap().pop().unwrap();
    let outbound = db.claim_outbound(1).unwrap().pop().unwrap();
    assert_eq!(db.outbound_message(&outbound).unwrap().raw, RAW);
    db.renew_outbound(&outbound).unwrap();
    db.run(|tx| {
        tx.now += 60;
        assert!(tx.claim(true, 1)?.is_empty());
        Ok(())
    })
    .unwrap();
    assert!(matches!(
        db.cancel_submission("a", 3, id),
        Err(SubmissionFailure::CannotUnsend)
    ));
    db.finish(&local, Ok(())).unwrap();
    db.finish_outbound(&outbound, DeliveryOutcome::Permanent(550))
        .unwrap();
    assert_eq!(db.renew_outbound(&outbound), Err(Error::Conflict));
    let notice = db.claim(1).unwrap().pop().unwrap();
    let body = db.queued_message(&notice).unwrap();
    assert!(body.sender.is_empty());
    assert!(
        String::from_utf8(body.raw)
            .unwrap()
            .contains("Diagnostic-Code: smtp; 550")
    );
    let changes = db.submission_changes("a", 0, 4).unwrap();
    assert!(changes.has_more);
    assert_eq!(changes.revision, 4);
    assert_eq!(db.destroy_submission("a", 5, id), Ok(6));
    let query = SubmissionQuery {
        filter: SubmissionFilter::UndoStatus(UndoStatus::Pending),
        sort: vec![],
        position: 0,
        anchor: None,
        anchor_offset: 0,
        limit: 5,
    };
    assert_eq!(
        db.query_submissions("a", Some(3), &query).unwrap().ids,
        vec![id.clone()]
    );
    assert_eq!(db.query_submissions("a", None, &query).unwrap().total, 0);
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_retry_keeps_the_submission_owner_until_both_recipients_settle() {
    for local_last in [true, false] {
        let (db, _) = fixture();
        db.execute("a", Precondition::Require(0), vec![append(&db)])
            .unwrap();
        let accepted = db.accept_submission("a", 0, acceptance()).unwrap();
        let id = &accepted.records[0].id;
        let failed = db.claim(1).unwrap().pop().unwrap();
        let remote = db.claim_outbound(1).unwrap().pop().unwrap();
        db.finish(&failed, Err(Error::Invalid)).unwrap();
        db.retry_failed_delivery(&failed.account, id).unwrap();
        let retry = db.claim(1).unwrap().pop().unwrap();
        let finish_local = || db.finish(&retry, Ok(())).unwrap();
        let finish_remote = || {
            db.finish_outbound(&remote, DeliveryOutcome::Delivered)
                .unwrap()
        };
        if local_last {
            finish_remote()
        } else {
            finish_local()
        }
        assert_eq!(
            db.submissions("a", None).unwrap().records[0].undo_status,
            UndoStatus::Pending
        );
        if local_last {
            finish_local()
        } else {
            finish_remote()
        }
        assert_eq!(
            db.submissions("a", None).unwrap().records[0].undo_status,
            UndoStatus::Final
        );
        db.run(|tx| {
            assert!(
                tx.get::<bool>(&tx.root.clone().tag(b'L').part(id))?
                    .is_none()
            );
            Ok(())
        })
        .unwrap();
    }
}
