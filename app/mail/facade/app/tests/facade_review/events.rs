use super::*;
use mail_api::{MetadataStore, Precondition};
use mail_kernel::{Account, Command as Mutation};
use reqwest::blocking::{Client, Response};
use serde_json::{Value, json};

const TOKEN: &str = "alice-events-0123456789abcdef0123456789";

fn account() -> Account {
    Account::new("alice", "acme", "alice", "alice@example.org").unwrap()
}

fn connect(client: &Client, endpoints: &[String], id: Option<&str>, close: &str) -> Response {
    let url = endpoint(endpoints, "JMAP ");
    let mut request = client
        .get(format!("{url}/events?types=*&closeafter={close}&ping=0"))
        .bearer_auth(TOKEN);
    if let Some(id) = id {
        request = request.header("last-event-id", id);
    }
    let response = request.send().unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    response
}

fn state(response: Response) -> (String, Value) {
    let text = response.text().unwrap();
    assert_eq!(text.matches("event: state").count(), 1);
    let field = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap()
    };
    let data: Value = serde_json::from_str(field("data: ")).unwrap();
    assert_eq!(data["@type"], "StateChange");
    (field("id: ").to_owned(), data)
}

fn restart(fixture: &Fixture, store: &dyn MetadataStore, command: impl Fn() -> Command) {
    let cert = std::fs::read(&fixture.cert).unwrap();
    let client = Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_pem(&cert).unwrap())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let (mut server, endpoints) = launch(command());
    let mut idle = BufReader::new(connect(&client, &endpoints, None, "no"));
    let mut opening = String::new();
    idle.read_line(&mut opening).unwrap();
    let id = opening.trim_end().strip_prefix("id: ").unwrap();
    assert!(!id.is_empty());
    let mut rest = String::new();
    idle.read_line(&mut rest).unwrap();
    assert_eq!(rest, "\n");
    server.terminate();
    server.wait_for_shutdown();
    assert_eq!(idle.read_to_string(&mut rest).unwrap(), 0);

    for revision in 0..2 {
        store
            .execute(
                "alice",
                Precondition::Require(revision),
                vec![Mutation::CreateMailbox {
                    name: format!("folder-{revision}"),
                }],
            )
            .unwrap();
    }
    let (mut server, endpoints) = launch(command());
    let (next, resumed) = state(connect(&client, &endpoints, Some(id), "state"));
    assert_ne!(id, next);
    assert_eq!(
        resumed["changed"],
        json!({"alice":{"Email":"2","Mailbox":"2","Thread":"2"}})
    );
    server.terminate();
    server.wait_for_shutdown();
}

#[test]
fn idle_stream_drains_and_resumes_after_mail_process_restart() {
    let fixture = Fixture::new();
    let db = mail_sqlite_store::SqliteStore::open(fixture.root.path().join("mail.db")).unwrap();
    db.provision(account(), TOKEN).unwrap();
    restart(&fixture, &db, || fixture.command());
}

#[cfg(feature = "fdb")]
#[test]
#[ignore = "requires an isolated live three_datacenter cluster"]
fn live_regional_event_stream_resumes_after_mail_process_restart() {
    use mail_store_fdb::{FdbConfig, FdbStore};
    let fixture = Fixture::new();
    let cluster = PathBuf::from(std::env::var_os("FDB_CLUSTER_FILE").unwrap());
    let suffix = fixture.root.path().file_name().unwrap().to_string_lossy();
    let cell = format!("events-{}", suffix.trim_start_matches('.'));
    let store = FdbStore::open_regional(FdbConfig {
        cluster_file: cluster.clone(),
        cell: cell.clone(),
    })
    .unwrap();
    store.provision(account(), TOKEN).unwrap();
    restart(&fixture, &store, || {
        let mut command = fixture.listener();
        command
            .arg("serve-fdb")
            .arg(&cluster)
            .arg(&cell)
            .arg(&fixture.cert)
            .arg(&fixture.key);
        // Only metadata changes. No object endpoint is available to these processes.
        for slot in 1..=3 {
            let prefix = format!("MAIL_S3_{slot}");
            command
                .env(
                    format!("{prefix}_ENDPOINT"),
                    format!("https://127.0.0.1:{slot}"),
                )
                .env(format!("{prefix}_BUCKET"), "mail")
                .env(format!("{prefix}_REGION"), format!("region-{slot}"))
                .env(format!("{prefix}_ACCESS_KEY_ID"), "fixture")
                .env(format!("{prefix}_SECRET_ACCESS_KEY"), "fixture")
                .env_remove(format!("{prefix}_CA_PEM"));
        }
        command
    });
}
