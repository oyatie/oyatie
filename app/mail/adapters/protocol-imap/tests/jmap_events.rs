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

#[tokio::test]
async fn event_stream_tracks_filtered_state_and_resumes() {
    let (db, app) = fixture();
    let response = get(&app, PATH, TOKEN, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut body = response.into_body();
    db.deliver_once("bob", "first", b"private", 1).unwrap();
    db.deliver_once("alice", "first", b"private", 2).unwrap();
    let text = frame(&mut body).await.unwrap();
    let (id, data) = parse(&text);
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
    let ping = frame(&mut bodies.pop().unwrap()).await.unwrap();
    assert!(ping.contains("event: ping"));
    assert!(ping.contains(r#"{"interval":1}"#));
    assert!(!ping.contains("id:"));
    assert_eq!(get(&app, path, TOKEN, None).await.status(), StatusCode::OK);
}
