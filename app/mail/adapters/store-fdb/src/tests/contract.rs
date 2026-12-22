use super::*;
use mail_sqlite_store::contract::{AccountSpec, run_suite};

fn fresh(consumers: &[Consumer], accounts: &[AccountSpec<'_>]) -> FdbStore {
    let (store, _) = empty(consumers);
    for &(id, tenant, address) in accounts {
        store
            .provision(
                Account::new(id, tenant, id, address).unwrap(),
                &nonce().unwrap(),
            )
            .unwrap();
    }
    store
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_store_contract() {
    let result = run_suite(&fresh);
    assert!(result.is_ok(), "{result:?}");
    let report = result.unwrap();
    let probes: Vec<_> = report.measures.iter().filter(|m| m.gate == 2).collect();
    assert_eq!(probes.len(), 8);
    assert!(probes.iter().all(|m| m.value > 0), "{probes:?}");
    eprintln!("{:?}", report.measures);
}

#[test]
#[cfg_attr(feature = "fdb", ignore = "requires a live cluster")]
fn live_feed_destination_registration_is_atomic_and_audited_once() {
    use mail_api::FeedSource;
    let consumer = Consumer::FoundryRecords;
    let (db, _) = empty(&[consumer]);
    assert_eq!(db.destination(consumer), Err(Error::NotFound));
    db.provision(Account::new("a", "t", "a", "a@example.org").unwrap(), TOKEN)
        .unwrap();
    assert_eq!(db.destination(consumer).unwrap(), None);
    assert_eq!(
        db.register_destination(consumer, [1; 32], ""),
        Err(Error::Invalid)
    );
    assert_eq!(db.destination(consumer).unwrap(), None);
    let (left, right) = std::thread::scope(|scope| {
        let first = scope.spawn(|| db.register_destination(consumer, [1; 32], "op@a"));
        let second = db.register_destination(consumer, [2; 32], "op@b");
        (first.join().unwrap(), second)
    });
    assert!(matches!(
        (left, right),
        (Ok(()), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(()))
    ));
    let winner = if left.is_ok() { [1; 32] } else { [2; 32] };
    assert_eq!(db.destination(consumer).unwrap(), Some(winner));
    db.register_destination(consumer, winner, "op@a").unwrap();
    assert_eq!(
        db.audit(10)
            .unwrap()
            .iter()
            .filter(|row| row.kind == "destination-registered")
            .count(),
        1
    );
}
