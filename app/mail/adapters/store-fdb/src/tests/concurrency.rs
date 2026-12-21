use super::*;

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_two_writers_allocate_once_under_a_required_revision() {
    let (db, _) = fixture();
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let start = || {
            gate.wait();
            db.execute("a", Precondition::Require(0), vec![append(&db)])
        };
        let left = scope.spawn(start);
        let right = start();
        let outcomes = [left.join().unwrap(), right];
        assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(outcomes.contains(&Err(Error::Conflict)));
    });
    assert_eq!(db.mailbox_uids("a", "inbox").unwrap().uid_next, 2);
    assert_eq!(db.history("a", 0, 10).unwrap().rows.len(), 1);
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_ordered_reads_continue_across_range_boundaries() {
    let (db, _) = fixture();
    db.run(|tx| {
        for n in 0..530u64 {
            tx.set(&tx.root.clone().tag(b'z').u64(n), &n)?;
        }
        Ok(())
    })
    .unwrap();
    db.run(|tx| {
        for reverse in [false, true] {
            let rows = tx.rows(tx.root.clone().tag(b'z').range(), 521, reverse)?;
            let numbers = rows
                .iter()
                .map(|(_, v)| crate::transaction::decode::<u64>(v).unwrap())
                .collect::<Vec<_>>();
            let want = (0..521)
                .map(|n| if reverse { 529 - n } else { n })
                .collect::<Vec<u64>>();
            assert_eq!(numbers, want);
        }
        Ok(())
    })
    .unwrap();
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_received_index_is_updated_with_the_account() {
    let (db, _) = fixture();
    let commands = (1..=10)
        .map(|n| {
            let mut next = append(&db);
            if let Command::Append { received_at, .. } = &mut next {
                *received_at = if n == 2 { 5 } else { 4 };
            }
            next
        })
        .collect();
    db.execute("a", Precondition::Require(0), commands).unwrap();
    let page = db.recent("a", 1, 2).unwrap();
    assert_eq!(page.ids, ["e1", "e10"]);
    assert_eq!((page.total, page.revision), (10, 10));
    db.execute(
        "a",
        Precondition::Require(10),
        vec![Command::Destroy { id: "e9".into() }],
    )
    .unwrap();
    let page = db.recent("a", -1, 3).unwrap();
    assert_eq!(page.ids, ["e8"]);
    assert_eq!((page.total, page.revision), (9, 11));
}

#[test]
#[cfg(not(feature = "fdb"))]
fn uncertain_commits_recover_once_and_unavailability_aborts() {
    use memory::Fault;
    let (db, _) = fixture();
    let command = append(&db);
    *db.memory.fault.lock().unwrap() = Some(Fault::Unavailable);
    assert_eq!(
        db.execute("a", Precondition::Observed(0), vec![command.clone()]),
        Err(Error::Unavailable)
    );
    assert!(db.history("a", 0, 10).unwrap().rows.is_empty());
    for (i, fault) in [Fault::LostReply, Fault::LostRequest, Fault::Conflict]
        .into_iter()
        .enumerate()
    {
        *db.memory.fault.lock().unwrap() = Some(fault);
        let result = db
            .execute("a", Precondition::Observed(0), vec![command.clone()])
            .unwrap();
        assert_eq!(result.revision, (i + 1) as u64);
    }
    assert_eq!(db.account("a").unwrap().messages.len(), 3);
    assert_eq!(db.history("a", 0, 10).unwrap().rows.len(), 3);
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_first_observation_survives_compaction_and_intervening_changes() {
    let (db, _) = fixture();
    let c = Consumer::FoundryRecords;
    for n in 1..=3 {
        db.execute("a", Precondition::Require(n - 1), vec![append(&db)])
            .unwrap();
        if n == 1 {
            assert!(
                matches!(db.changes(c, "a", 10).unwrap(), FeedRead::Changes { initial: true, cursor, .. } if cursor.0 == 1)
            );
        }
    }
    assert!(db.cursors("a", &[c]).unwrap().is_empty());
    db.compact_history(
        "a",
        i64::MAX / 2,
        RetentionPolicy {
            max_age_secs: 0,
            max_rows: 0,
        },
        &[],
    )
    .unwrap();
    let FeedRead::Changes {
        cursor,
        initial,
        page,
    } = db.changes(c, "a", 10).unwrap()
    else {
        panic!()
    };
    assert!(initial);
    assert_eq!(cursor.0, 1);
    assert_eq!(
        page.rows.iter().map(|row| row.0).collect::<Vec<_>>(),
        [2, 3]
    );
    db.acknowledge(c, "a", 1, 0, 0).unwrap();
    assert!(matches!(
        db.changes(c, "a", 10).unwrap(),
        FeedRead::Changes { initial: false, .. }
    ));
    db.retire_cursor(c, None, "ops", "reset consumer").unwrap();
    assert!(
        matches!(db.changes(c, "a", 10).unwrap(), FeedRead::Changes { cursor, .. } if cursor.0 == 3)
    );
}

#[test]
#[cfg(not(feature = "fdb"))]
fn lost_reply_with_a_busy_marker_probe_never_replays_an_append() {
    for failures in [1, 5] {
        let (db, _) = fixture();
        let command = append(&db);
        *db.memory.fault.lock().unwrap() = Some(memory::Fault::LostReplyThenBusy(failures));
        let result = db.execute("a", Precondition::Observed(0), vec![command]);
        if failures == 1 {
            assert_eq!(result.unwrap().allocations, [("inbox".into(), 1)]);
        } else {
            assert_eq!(result, Err(Error::Unavailable));
        }
        assert_eq!(db.mailbox_uids("a", "inbox").unwrap().uid_next, 2);
        assert_eq!(db.history("a", 0, 10).unwrap().rows.len(), 1);
    }
}
