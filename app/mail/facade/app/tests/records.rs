use mail_api::{ChangeFeed, Consumer, FeedSource, MetadataStore, Precondition};
use mail_kernel::{Account, Command, Error};
use mail_sqlite_store::SqliteStore;
use rusqlite::Connection;
use std::{
    path::{Path, PathBuf},
    process::{Child, Command as Process, Stdio},
    time::{Duration, Instant},
};

const RECORDS: Consumer = Consumer::FoundryRecords;
const TOKEN: &str = "test-test-test-test-test-test-test-test-test";

fn command(mode: &str) -> Process {
    let mut cli = Process::new(
        option_env!("MAIL_APP_BINARY")
            .or(option_env!("CARGO_BIN_EXE_mail-app"))
            .expect("mail executable"),
    );
    cli.args(["records", mode]);
    cli
}

fn success(cli: &mut Process) -> String {
    let out = cli.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn change(db: &dyn MetadataStore, account: &str, revision: u64) {
    db.execute(
        account,
        Precondition::Require(revision - 1),
        vec![Command::CreateMailbox {
            name: format!("work-{revision}"),
        }],
    )
    .unwrap();
}

fn events(log: &Path) -> Vec<(String, u64)> {
    let connection = Connection::open(log).unwrap();
    let mut query = connection.prepare(
        "SELECT tenant_id,payload FROM action_log WHERE action_type='mail.account.changed' ORDER BY tenant_id,ordinal"
    ).unwrap();
    query
        .query_map([], |row| Ok((row.get(0)?, u64::from_be_bytes(row.get(1)?))))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

struct Fixture {
    db: SqliteStore,
    source: PathBuf,
    log: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("mail.sqlite");
        let log = dir.path().join("records.sqlite");
        let db = SqliteStore::open(&source)
            .unwrap()
            .with_consumers(&[RECORDS]);
        db.provision(
            Account::new("a", "ta", "alice", "a@example.org").unwrap(),
            TOKEN,
        )
        .unwrap();
        Self {
            db,
            source,
            log,
            _dir: dir,
        }
    }

    fn cli(&self, mode: &str) -> Process {
        let mut cli = command(mode);
        cli.arg("sqlite").arg(&self.source).arg(&self.log);
        cli
    }

    fn cursor(&self) -> Option<u64> {
        self.db
            .cursors("a", &[RECORDS])
            .unwrap()
            .first()
            .map(|(_, rev)| *rev)
    }
}

#[test]
fn failed_append_and_lost_ack_replay_the_original_tail_exactly_once() {
    let f = Fixture::new();
    success(&mut f.cli("init"));
    change(&f.db, "a", 1);
    let log = Connection::open(&f.log).unwrap();
    log.execute_batch("CREATE TRIGGER stop_write BEFORE INSERT ON action_log BEGIN SELECT RAISE(ABORT, 'disk full'); END;").unwrap();
    assert!(!f.cli("once").output().unwrap().status.success());
    assert_eq!(f.cursor(), None);
    assert!(events(&f.log).is_empty());
    log.execute_batch("DROP TRIGGER stop_write").unwrap();
    change(&f.db, "a", 2);
    let source = Connection::open(&f.source).unwrap();
    source.execute_batch("CREATE TRIGGER stop_ack BEFORE INSERT ON feed_cursors BEGIN SELECT RAISE(ABORT,'lost ack'); END;").unwrap();
    assert!(!f.cli("once").output().unwrap().status.success());
    assert_eq!(f.cursor(), None);
    assert_eq!(events(&f.log), [("ta".into(), 1)]);
    source.execute_batch("DROP TRIGGER stop_ack").unwrap();
    change(&f.db, "a", 3);
    success(&mut f.cli("once"));
    assert_eq!(f.cursor(), Some(3));
    assert!(success(&mut f.cli("once")).contains("published=0"));
    assert_eq!(
        events(&f.log),
        [("ta".into(), 1), ("ta".into(), 2), ("ta".into(), 3)]
    );
}

#[test]
fn a_busy_account_cannot_starve_the_next_tenant_or_exceed_the_round_limit() {
    let f = Fixture::new();
    f.db.provision(
        Account::new("b", "tb", "bob", "b@example.org").unwrap(),
        &"b".repeat(32),
    )
    .unwrap();
    success(&mut f.cli("init"));
    change(&f.db, "a", 1);
    let mut worker = foundry_mail_records_app::Worker::open(
        Box::new(SqliteStore::open_feed(&f.source).unwrap()),
        &f.log,
    )
    .unwrap();
    assert_eq!(worker.poll(), Ok(1));
    for revision in 2..=132 {
        change(&f.db, "a", revision);
    }
    // Restart to put the busy tenant first.
    drop(worker);
    change(&f.db, "b", 1);
    let mut worker = foundry_mail_records_app::Worker::open(
        Box::new(SqliteStore::open_feed(&f.source).unwrap()),
        &f.log,
    )
    .unwrap();
    assert_eq!(worker.poll(), Ok(64));
    assert_eq!(f.cursor(), Some(65));
    assert!(f.db.cursors("b", &[RECORDS]).unwrap().is_empty());
    assert_eq!(worker.poll(), Ok(64));
    assert_eq!(f.db.cursors("b", &[RECORDS]).unwrap(), [(RECORDS, 1)]);
    assert_eq!(worker.poll(), Ok(4));
    assert_eq!(worker.poll(), Ok(0));
    assert_eq!(f.cursor(), Some(132));
    assert_eq!(events(&f.log).len(), 133);
}

#[test]
fn missing_mismatched_and_damaged_stores_never_advance_a_cursor() {
    let mut f = Fixture::new();
    let mut other = Fixture::new();
    let missing = f.log.with_extension("missing");
    assert!(
        !command("init")
            .arg("sqlite")
            .arg(&missing)
            .arg(&f.log)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!missing.exists() && !f.log.exists());
    assert!(
        !command("init")
            .arg("sqlite")
            .arg(&f.source)
            .arg(&f.source)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!f.cli("once").output().unwrap().status.success());
    assert!(!f.log.exists());
    success(&mut f.cli("init"));
    success(&mut other.cli("init"));
    let original = f.db.destination(RECORDS).unwrap().unwrap();
    f.db.register_destination(RECORDS, original, "op@here")
        .unwrap();
    assert_eq!(
        f.db.register_destination(RECORDS, [0; 32], "op@here"),
        Err(Error::Conflict)
    );
    assert_eq!(
        f.db.audit(10)
            .unwrap()
            .iter()
            .filter(|row| row.kind == "destination-registered")
            .count(),
        1
    );
    change(&f.db, "a", 1);
    std::mem::swap(&mut f.log, &mut other.log);
    assert!(!f.cli("once").output().unwrap().status.success());
    assert!(events(&f.log).is_empty());
    std::mem::swap(&mut f.log, &mut other.log);
    Connection::open(&f.log)
        .unwrap()
        .execute_batch("DROP TABLE action_log")
        .unwrap();
    assert!(!f.cli("once").output().unwrap().status.success());
    std::fs::rename(&f.log, &missing).unwrap();
    assert!(!f.cli("once").output().unwrap().status.success());
    assert!(!f.cli("init").output().unwrap().status.success());
    assert!(!f.log.exists());
    assert_eq!(f.cursor(), None);
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        self.0.wait().unwrap();
    }
}

#[test]
fn continuous_worker_retries_and_survives_a_process_restart() {
    let f = Fixture::new();
    success(&mut f.cli("init"));
    let log = Connection::open(&f.log).unwrap();
    log.execute_batch("CREATE TRIGGER stop_write BEFORE INSERT ON action_log BEGIN SELECT RAISE(ABORT, 'disk full'); END;").unwrap();
    change(&f.db, "a", 1);
    let mut worker = Running(f.cli("run").stderr(Stdio::null()).spawn().unwrap());
    let source = Connection::open(&f.source).unwrap();
    let mut wait_for = |ready: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready() {
            assert!(worker.0.try_wait().unwrap().is_none() && Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    wait_for(&|| {
        source
            .query_row("SELECT EXISTS(SELECT 1 FROM feed_starts)", [], |row| {
                row.get(0)
            })
            .unwrap()
    });
    assert_eq!(f.cursor(), None);
    assert!(!f.cli("once").output().unwrap().status.success());
    log.execute_batch("DROP TRIGGER stop_write").unwrap();
    wait_for(&|| f.cursor() == Some(1));
    drop(worker);
    change(&f.db, "a", 2);
    success(&mut f.cli("once"));
    assert_eq!(events(&f.log), [("ta".into(), 1), ("ta".into(), 2)]);
}

#[cfg(feature = "fdb")]
#[path = "records/regional.rs"]
mod regional;

#[path = "records/refusals.rs"]
mod refusals;
