use super::*;

#[test]
fn a_conflicting_replay_quarantines_only_the_affected_account() {
    let f = Fixture::new();
    f.db.provision(
        Account::new("b", "tb", "bob", "b@example.org").unwrap(),
        &"b".repeat(32),
    )
    .unwrap();
    success(&mut f.cli("init"));
    let source = Connection::open(&f.source).unwrap();
    source.execute_batch("CREATE TRIGGER refuse_ack BEFORE INSERT ON feed_cursors BEGIN SELECT RAISE(ABORT, 'lost ack'); END;").unwrap();
    change(&f.db, "a", 1);
    assert!(!f.cli("once").output().unwrap().status.success());
    source.execute_batch("DROP TRIGGER refuse_ack").unwrap();
    let log = Connection::open(&f.log).unwrap();
    assert_eq!(
        log.execute("UPDATE action_log SET payload=?1", [99_u64.to_be_bytes()])
            .unwrap(),
        1
    );

    change(&f.db, "b", 1);
    assert!(!f.cli("once").output().unwrap().status.success());
    let poison = f.db.poisoned(RECORDS).unwrap();
    assert_eq!(poison.len(), 1);
    assert_eq!(poison[0].0.account, "a");
    assert_eq!(poison[0].1, "records-replay-conflict");
    success(&mut f.cli("once"));
    assert_eq!(f.cursor(), None);
    assert_eq!(f.db.cursors("b", &[RECORDS]).unwrap(), [(RECORDS, 1)]);
    assert_eq!(events(&f.log), [("ta".into(), 99), ("tb".into(), 1)]);
}

#[test]
fn a_replaced_log_cannot_receive_an_ack_from_a_running_worker() {
    let f = Fixture::new();
    success(&mut f.cli("init"));
    let mut worker = foundry_mail_records_app::Worker::open(
        Box::new(SqliteStore::open_feed(&f.source).unwrap()),
        &f.log,
    )
    .unwrap();
    change(&f.db, "a", 1);
    std::fs::rename(&f.log, f.log.with_extension("original")).unwrap();
    std::fs::write(&f.log, b"unrelated").unwrap();
    assert_eq!(worker.poll(), Err(Error::Unavailable));
    assert_eq!(f.cursor(), None);
    assert_eq!(std::fs::read(&f.log).unwrap(), b"unrelated");
}

#[cfg(not(feature = "fdb"))]
#[test]
fn a_build_without_foundationdb_refuses_before_creating_a_destination() {
    let f = Fixture::new();
    let result = command("init")
        .arg("fdb")
        .arg(&f.source)
        .arg("cell")
        .arg(&f.log)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(
        String::from_utf8(result.stderr)
            .unwrap()
            .contains("built without fdb feature")
    );
    assert!(!f.log.exists());
}

#[test]
fn a_closed_log_copy_cannot_inherit_the_original_cursor() {
    let f = Fixture::new();
    success(&mut f.cli("init"));
    let copy = f.log.with_extension("copy");
    std::fs::copy(&f.log, &copy).unwrap();
    change(&f.db, "a", 1);
    success(&mut f.cli("once"));
    change(&f.db, "a", 2);
    let output = command("once")
        .arg("sqlite")
        .arg(&f.source)
        .arg(&copy)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("does not match the registered file")
    );
    assert_eq!(f.cursor(), Some(1));
    assert!(events(&copy).is_empty());
    success(&mut f.cli("once"));
    assert_eq!(events(&f.log), [("ta".into(), 1), ("ta".into(), 2)]);
}

#[test]
fn missing_source_state_cannot_be_recreated_as_a_first_observation() {
    for table in ["feed_cursors", "feed_starts", "feed_dirty", "history"] {
        let f = Fixture::new();
        success(&mut f.cli("init"));
        change(&f.db, "a", 1);
        if table == "feed_starts" {
            f.db.changes(RECORDS, "a", 10).unwrap();
        } else {
            success(&mut f.cli("once"));
        }
        change(&f.db, "a", 2);
        change(&f.db, "a", 3);
        let source = Connection::open(&f.source).unwrap();
        source
            .execute_batch(&format!("DROP TABLE {table}"))
            .unwrap();
        assert!(!f.cli("once").output().unwrap().status.success(), "{table}");
        assert!(SqliteStore::open(&f.source).is_err(), "{table}");
        let exists: bool = source
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!exists, "{table}");
        assert_eq!(events(&f.log).len(), usize::from(table != "feed_starts"));
    }
}

#[test]
fn unbound_acknowledgements_refuse_new_registration() {
    let f = Fixture::new();
    change(&f.db, "a", 1);
    f.db.acknowledge(RECORDS, "a", 1, 1, 0).unwrap();
    assert_eq!(f.db.destination(RECORDS), Err(Error::Conflict));
    assert!(!f.cli("init").output().unwrap().status.success());
    assert!(!f.log.exists());
    assert_eq!(f.cursor(), Some(1));
}

#[test]
fn silently_ignored_appends_and_cursor_updates_are_not_acknowledgements() {
    let f = Fixture::new();
    success(&mut f.cli("init"));
    change(&f.db, "a", 1);
    for (path, table) in [(&f.log, "action_log"), (&f.source, "feed_cursors")] {
        let db = Connection::open(path).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER skip BEFORE INSERT ON {table} BEGIN SELECT RAISE(IGNORE); END;"
        ))
        .unwrap();
        assert!(!f.cli("once").output().unwrap().status.success());
        assert_eq!(f.cursor(), None);
        assert_eq!(events(&f.log).len(), usize::from(table == "feed_cursors"));
        db.execute_batch("DROP TRIGGER skip").unwrap();
    }
    success(&mut f.cli("once"));
    assert_eq!(f.cursor(), Some(1));
    assert_eq!(events(&f.log), [("ta".into(), 1)]);
}
