use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use http_body_util::BodyExt;
use mail_api::MetadataStore;
use mail_kernel::Account;
use mail_service::{MailService, OwnerPolicy};
use mail_sqlite_store::SqliteStore;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

const TOKEN: &str = "12345678901234567890123456789012";
const PATH: &str = "/events?types=Email%2CMailbox&closeafter=state&ping=0";

fn fixture() -> (Arc<SqliteStore>, Router) {
    let db = Arc::new(SqliteStore::open(":memory:").unwrap());
    db.provision(
        Account::new("alice", "tenant", "alice", "alice@example.org").unwrap(),
        TOKEN,
    )
    .unwrap();
    db.provision(
        Account::new("bob", "other", "bob", "bob@example.org").unwrap(),
        &TOKEN.repeat(2),
    )
    .unwrap();
    let service = Arc::new(MailService {
        outbound: None,
        queue: db.clone(),
        store: db.clone(),
        identity: db.clone(),
        policy: Arc::new(OwnerPolicy),
    });
    (
        db,
        mail_protocol_imap::jmap_router(service, "https://example.org".into()),
    )
}

struct Offline;

impl mail_api::Identity for Offline {
    fn authenticate(&self, _: &str) -> Result<mail_api::Principal, mail_kernel::Error> {
        Err(mail_kernel::Error::Unavailable)
    }
}

#[tokio::test]
async fn identity_outage_is_retryable_across_jmap_routes() {
    let (db, _) = fixture();
    let service = Arc::new(MailService {
        outbound: None,
        queue: db.clone(),
        store: db,
        identity: Arc::new(Offline),
        policy: Arc::new(OwnerPolicy),
    });
    let app = mail_protocol_imap::jmap_router(service, "https://example.org".into());
    for path in [PATH, "/.well-known/jmap", "/download/alice/b1/name"] {
        assert_eq!(
            get(&app, path, TOKEN, None).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    for path in ["/jmap", "/upload/alice"] {
        let req = Request::post(path)
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}

async fn get(app: &Router, path: &str, token: &str, id: Option<&str>) -> Response {
    let mut request = Request::builder()
        .uri(path)
        .header("authorization", format!("Bearer {token}"));
    if let Some(id) = id {
        request = request.header("last-event-id", id);
    }
    app.clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn frame(body: &mut Body) -> Option<String> {
    let bytes = tokio::time::timeout(Duration::from_secs(4), body.frame())
        .await
        .unwrap()?
        .unwrap()
        .into_data()
        .unwrap();
    Some(String::from_utf8(bytes.to_vec()).unwrap())
}

fn parse(text: &str) -> (&str, Value) {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .unwrap()
            .trim()
    };
    assert_eq!(field("event:"), "state");
    (field("id:"), serde_json::from_str(field("data:")).unwrap())
}

async fn checkpoint(body: &mut Body) -> String {
    let text = frame(body).await.unwrap();
    let id = text
        .strip_prefix("id: ")
        .unwrap()
        .strip_suffix("\n\n")
        .unwrap();
    assert!(!id.is_empty() && id.len() <= 193 && !id.contains('\n'));
    id.to_owned()
}

#[tokio::test]
async fn event_stream_tracks_filtered_state_and_resumes() {
    let (db, app) = fixture();
    let response = get(&app, PATH, TOKEN, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut body = response.into_body();
    let start = checkpoint(&mut body).await;
    db.deliver_once("bob", "first", b"private", 1).unwrap();
    db.deliver_once("alice", "first", b"private", 2).unwrap();
    let text = frame(&mut body).await.unwrap();
    let (id, data) = parse(&text);
    assert_ne!(start, id);
    assert_eq!(
        data,
        json!({"@type":"StateChange","changed":{"alice":{"Email":"1","Mailbox":"1"}}})
    );
    assert!(frame(&mut body).await.is_none());
    db.deliver_once("alice", "second", b"more", 3).unwrap();
    let mut resumed = get(&app, PATH, TOKEN, Some(id)).await.into_body();
    let next = frame(&mut resumed).await.unwrap();
    let (new_id, changed) = parse(&next);
    assert_ne!(id, new_id);
    assert_eq!(changed["changed"]["alice"]["Email"], "2");
    assert!(frame(&mut resumed).await.is_none());
    let mut current = get(&app, PATH, TOKEN, Some(new_id)).await.into_body();
    assert_eq!(checkpoint(&mut current).await, new_id);
    db.deliver_once("bob", "second", b"hidden", 4).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1200), current.frame())
            .await
            .is_err()
    );
    db.revoke("alice").unwrap();
    assert!(frame(&mut current).await.is_none());
}

#[tokio::test]
async fn digest_only_resume_upgrades_a_current_snapshot_and_recovers_a_stale_one() {
    let (db, app) = fixture();
    // Previous server's digest for Alice's Email and Mailbox at revision zero.
    let old = "45d5555a29229b2863bbe2b708dfab48ac02c334348aa2a61b7ac56f8a243297";
    let mut current = get(&app, PATH, TOKEN, Some(old)).await.into_body();
    let id = checkpoint(&mut current).await;
    assert_ne!(id, old);
    drop(current);
    db.deliver_once("alice", "first", b"one", 1).unwrap();
    let mut stale = get(&app, PATH, TOKEN, Some(old)).await.into_body();
    let text = frame(&mut stale).await.unwrap();
    assert_eq!(
        parse(&text).1["changed"],
        json!({"alice":{"Email":"1","Mailbox":"1"}})
    );
    assert!(frame(&mut stale).await.is_none());
}

#[tokio::test]
async fn resume_coalesces_only_changed_types_and_scopes_the_checkpoint() {
    let (db, app) = fixture();
    let path = "/events?types=*&closeafter=state&ping=0";
    let mut first = get(&app, path, TOKEN, Some("unknown")).await.into_body();
    let initial = frame(&mut first).await.unwrap();
    let (id, full) = parse(&initial);
    assert_eq!(full["changed"]["alice"].as_object().unwrap().len(), 6);
    db.deliver_once("alice", "first", b"one", 1).unwrap();
    db.deliver_once("alice", "second", b"two", 2).unwrap();
    let mut resumed = get(&app, path, TOKEN, Some(id)).await.into_body();
    let text = frame(&mut resumed).await.unwrap();
    let (next, event) = parse(&text);
    assert_eq!(
        event["changed"],
        json!({"alice":{"Email":"2","Mailbox":"2","Thread":"2"}})
    );
    assert!(frame(&mut resumed).await.is_none());
    for unusable in [format!("{next}0"), next[..next.len() - 1].to_owned()] {
        let mut retry = get(&app, path, TOKEN, Some(&unusable)).await.into_body();
        let text = frame(&mut retry).await.unwrap();
        let (same, snapshot) = parse(&text);
        assert_eq!(same, next);
        assert_eq!(snapshot["changed"]["alice"].as_object().unwrap().len(), 6);
    }
    let mut other = get(&app, path, &TOKEN.repeat(2), Some(id))
        .await
        .into_body();
    let text = frame(&mut other).await.unwrap();
    let (other_id, event) = parse(&text);
    assert_ne!(other_id, id);
    assert_eq!(event["changed"], json!({"bob":full["changed"]["alice"]}));
    let mut filtered = get(&app, PATH, TOKEN, Some(next)).await.into_body();
    let text = frame(&mut filtered).await.unwrap();
    assert_eq!(
        parse(&text).1["changed"],
        json!({"alice":{"Email":"2","Mailbox":"2"}})
    );
}

#[tokio::test]
async fn resume_ignores_unselected_changes_and_tracks_independent_heads() {
    let (db, app) = fixture();
    let path = "/events?types=Identity,VacationResponse&closeafter=state&ping=0";
    let mut first = get(&app, path, TOKEN, None).await.into_body();
    let start = checkpoint(&mut first).await;
    drop(first);
    db.deliver_once("alice", "first", b"one", 1).unwrap();
    let reordered = "/events?types=VacationResponse,Identity&closeafter=no&ping=1";
    let mut same = get(&app, reordered, TOKEN, Some(&start)).await.into_body();
    assert_eq!(checkpoint(&mut same).await, start);
    drop(same);
    db.execute(
        "alice",
        mail_api::Precondition::Require(1),
        vec![mail_kernel::Command::SetIdentity {
            settings: mail_kernel::IdentitySettings {
                name: "Alice".into(),
                ..Default::default()
            },
        }],
    )
    .unwrap();
    let mut resumed = get(&app, path, TOKEN, Some(&start)).await.into_body();
    let text = frame(&mut resumed).await.unwrap();
    let (next, event) = parse(&text);
    assert_ne!(next, start);
    assert_eq!(event["changed"], json!({"alice":{"Identity":"1"}}));
    assert!(frame(&mut resumed).await.is_none());
}

#[tokio::test]
async fn pings_are_idless_and_disconnect_releases_a_stream_slot() {
    let (_, app) = fixture();
    let path = "/events?types=*&closeafter=no&ping=1";
    assert_eq!(
        get(&app, path, "wrong", None).await.status(),
        StatusCode::UNAUTHORIZED
    );
    for bad in [
        "/events?types=*&closeafter=both&ping=0",
        "/events?types=Email,,Mailbox&closeafter=state&ping=0",
        "/events?types=*&closeafter=no&ping=-1",
    ] {
        assert_eq!(
            get(&app, bad, TOKEN, None).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    let mut bodies = Vec::new();
    for _ in 0..4 {
        bodies.push(get(&app, path, TOKEN, None).await.into_body());
    }
    assert_eq!(
        get(&app, path, TOKEN, None).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let mut active = bodies.pop().unwrap();
    checkpoint(&mut active).await;
    let ping = frame(&mut active).await.unwrap();
    assert!(ping.contains("event: ping"));
    assert!(ping.contains(r#"{"interval":1}"#));
    assert!(!ping.contains("id:"));
    drop(active);
    assert_eq!(get(&app, path, TOKEN, None).await.status(), StatusCode::OK);
}
