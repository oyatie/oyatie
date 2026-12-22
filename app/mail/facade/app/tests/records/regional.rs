use super::*;

#[test]
#[ignore = "requires an isolated live three_datacenter cluster"]
fn live_regional_feed_publishes_and_restarts_without_blob_credentials() {
    use mail_store_fdb::{FdbConfig, FdbStore};
    let cluster = PathBuf::from(std::env::var_os("FDB_CLUSTER_FILE").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("records.sqlite");
    let cell = format!(
        "records-{}",
        dir.path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .trim_start_matches('.')
    );
    let db = FdbStore::open_regional(FdbConfig {
        cluster_file: cluster.clone(),
        cell: cell.clone(),
    })
    .unwrap()
    .with_consumers(&[RECORDS]);
    db.provision(
        Account::new("a", "ta", "alice", "a@example.org").unwrap(),
        TOKEN,
    )
    .unwrap();
    let run = |mode| success(command(mode).arg("fdb").arg(&cluster).arg(&cell).arg(&log));
    run("init");
    change(&db, "a", 1);
    run("once");
    change(&db, "a", 2);
    change(&db, "a", 3);
    run("once");
    assert!(run("once").contains("published=0"));
    assert_eq!(db.cursors("a", &[RECORDS]).unwrap(), [(RECORDS, 3)]);
    assert_eq!(
        events(&log),
        [("ta".into(), 1), ("ta".into(), 2), ("ta".into(), 3)]
    );
}
