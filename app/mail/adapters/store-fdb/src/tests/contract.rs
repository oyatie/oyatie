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
    assert!(report.measures.iter().any(|m| m.value > 0));
    eprintln!("{:?}", report.measures);
}
