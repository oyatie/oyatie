use foundry_mail_records_app::{Worker, initialize};
use mail_api::FeedSource;
use mail_sqlite_store::SqliteStore;
use mail_store_fdb::FdbConfig;
use std::{path::Path, time::Duration};

pub(super) const USAGE: &str = "mail-app records init|once|run sqlite DATABASE RECORDS_LOG | fdb CLUSTER_FILE CELL RECORDS_LOG (set MAIL_CONSUMERS=foundry-records on Mail writers)";

fn open(args: &[String]) -> Result<Option<Worker>, String> {
    let words: Vec<_> = args.iter().map(String::as_str).collect();
    let [mode @ ("init" | "once" | "run"), source @ .., path] = words.as_slice() else {
        return Err(USAGE.into());
    };
    let feed: Box<dyn FeedSource> = match source {
        ["sqlite", db] => Box::new(
            SqliteStore::open_feed(Path::new(db))
                .map_err(|e| format!("cannot open existing Mail database: {e}"))?,
        ),
        ["fdb", cluster, cell] => Box::new(super::distributed::storage(
            FdbConfig {
                cluster_file: cluster.into(),
                cell: (*cell).into(),
            },
            false,
        )?),
        _ => return Err(USAGE.into()),
    };
    if *mode == "init" {
        initialize(feed.as_ref(), Path::new(path), &super::convert::operator())?;
        return Ok(None);
    }
    Worker::open(feed, Path::new(path)).map(Some)
}

pub(super) async fn run(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let once = args.first().is_some_and(|mode| mode == "once");
    let Some(mut worker) = tokio::task::spawn_blocking(move || open(&args)).await?? else {
        eprintln!("mail-app: event=destination-registered consumer=foundry-records");
        return Ok(());
    };
    let shutdown = super::shutdown();
    tokio::pin!(shutdown);
    let idle = Duration::from_millis(250);
    let mut retry = idle;
    loop {
        // Finish the bounded round before closing the source and destination.
        let (next, result) = tokio::task::spawn_blocking(move || {
            let result = worker.poll();
            (worker, result)
        })
        .await?;
        worker = next;
        if once {
            println!("consumer=foundry-records published={}", result?);
            return Ok(());
        }
        let delay = match result {
            Ok(count) => {
                retry = idle;
                if count == 0 {
                    idle
                } else {
                    eprintln!("mail-app: consumer=foundry-records published={count}");
                    Duration::ZERO
                }
            }
            Err(error) => {
                eprintln!(
                    "mail-app: consumer=foundry-records error={error} retry_ms={}",
                    retry.as_millis()
                );
                let delay = retry;
                retry = (retry * 2).min(Duration::from_secs(10));
                delay
            }
        };
        tokio::select! {
            biased;
            signal = &mut shutdown => return Ok(signal?),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}
