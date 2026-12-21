use mail_api::{DeliveryQueue, ObjectReplica};
use mail_kernel::Account;
use mail_store_fdb::{FdbConfig, FdbStore, S3Region};
use std::{env, sync::Arc};

pub(super) fn storage(config: FdbConfig, serve: bool) -> Result<FdbStore, String> {
    if let Some(reason) = FdbStore::refusal() {
        return Err(reason.into());
    }
    let store = FdbStore::open_regional(config)
        .map_err(|_| "cannot verify available three_datacenter FoundationDB cluster")?;
    if !serve {
        return Ok(store);
    }
    let mut replicas = Vec::<Arc<dyn ObjectReplica>>::new();
    for slot in 1..=3 {
        let required = |field: &str| {
            let name = format!("MAIL_S3_{slot}_{field}");
            env::var(&name).map_err(|_| format!("missing {name}"))
        };
        let ca = env::var_os(format!("MAIL_S3_{slot}_CA_PEM"))
            .map(std::fs::read)
            .transpose()
            .map_err(|_| format!("cannot read MAIL_S3_{slot}_CA_PEM"))?;
        let replica = S3Region::new(
            &required("ENDPOINT")?,
            &required("BUCKET")?,
            &required("REGION")?,
            required("ACCESS_KEY_ID")?,
            required("SECRET_ACCESS_KEY")?,
            ca.as_deref(),
        )
        .map_err(|_| format!("invalid or unavailable MAIL_S3_{slot} storage"))?;
        replicas.push(Arc::new(replica));
    }
    store
        .with_replicas(replicas)
        .map_err(|_| "three distinct S3 endpoints and regions are required".into())
}

pub(super) async fn run(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let expected = match args[1].as_str() {
        "serve-fdb" | "retry-fdb" => 6,
        "provision-fdb" => 8,
        "failed-fdb" => 5,
        _ => 0,
    };
    if args.len() != expected {
        return Err("usage: mail-app serve-fdb CLUSTER_FILE CELL CERTIFICATE_PEM PRIVATE_KEY_PEM (MAIL_S3_{1,2,3}_{ENDPOINT,BUCKET,REGION,ACCESS_KEY_ID,SECRET_ACCESS_KEY}, optional per-region CA_PEM) | provision-fdb CLUSTER_FILE CELL TENANT ACCOUNT OWNER ADDRESS (MAIL_TOKEN) | failed-fdb CLUSTER_FILE CELL ACCOUNT | retry-fdb CLUSTER_FILE CELL ACCOUNT MESSAGE".into());
    }
    let config = FdbConfig {
        cluster_file: args[2].clone().into(),
        cell: args[3].clone(),
    };
    let serve = args[1] == "serve-fdb";
    let store = tokio::task::spawn_blocking(move || storage(config, serve)).await??;
    match args[1].as_str() {
        "serve-fdb" => {
            super::serve(
                Arc::new(store.with_consumers(&super::feed::consumers()?)),
                &args[4],
                &args[5],
            )
            .await
        }
        "provision-fdb" => {
            let token =
                env::var("MAIL_TOKEN").map_err(|_| "MAIL_TOKEN is required (at least 32 bytes)")?;
            store.provision(
                Account::new(&args[5], &args[4], &args[6], &args[7])?,
                &token,
            )?;
            Ok(())
        }
        "failed-fdb" => {
            for failure in store.failed_deliveries(&args[4], 1000)? {
                println!(
                    "{} {} {}",
                    failure.message, failure.failed_at, failure.reason
                );
            }
            Ok(())
        }
        "retry-fdb" => {
            store.retry_failed_delivery(&args[4], &args[5])?;
            Ok(())
        }
        _ => Err("unsupported distributed mail command".into()),
    }
}
