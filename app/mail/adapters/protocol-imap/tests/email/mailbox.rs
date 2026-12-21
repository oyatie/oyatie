use super::*;

#[tokio::test]
async fn mailbox_creation_references_and_reordered_query_changes_replay_correctly() {
    let db = Arc::new(SqliteStore::open(":memory:").unwrap());
    db.provision(
        Account::new("a", "t", "alice", "alice@example.org").unwrap(),
        TOKEN,
    )
    .unwrap();
    let app = mail_protocol_imap::jmap_router(
        Arc::new(MailService {
            outbound: None,
            queue: db.clone(),
            store: db.clone(),
            identity: db.clone(),
            policy: Arc::new(OwnerPolicy),
        }),
        "http://localhost".into(),
    );
    let created = call(&app,"Mailbox/set",json!({"accountId":"a","create":{
        "child":{"name":"Child","parentId":"#parent"},"parent":{"name":"Parent"},"other":{"name":"Alpha"}
    }})).await;
    let child = created["created"]["child"]["id"]
        .as_str()
        .expect("forward parent creation reference");
    let parent = created["created"]["parent"]["id"].as_str().unwrap();
    let other = created["created"]["other"]["id"].as_str().unwrap();
    let before = call(
        &app,
        "Mailbox/query",
        json!({"accountId":"a","sort":[{"property":"name"}]}),
    )
    .await;
    let changed = call(
        &app,
        "Mailbox/set",
        json!({"accountId":"a","update":{other:{"name":"Zulu"}}}),
    )
    .await;
    assert!(changed["updated"].as_object().unwrap().contains_key(other));
    let changes = call(&app,"Mailbox/queryChanges",json!({"accountId":"a","sort":[{"property":"name"}],"sinceQueryState":before["queryState"]})).await;
    let mut ids = before["ids"].as_array().unwrap().clone();
    ids.retain(|id| !changes["removed"].as_array().unwrap().contains(id));
    for added in changes["added"].as_array().unwrap() {
        ids.insert(
            added["index"].as_u64().unwrap() as usize,
            added["id"].clone(),
        );
    }
    let after = call(
        &app,
        "Mailbox/query",
        json!({"accountId":"a","sort":[{"property":"name"}]}),
    )
    .await;
    assert_eq!(json!(ids), after["ids"]);
    let snapshot = db.account("a").unwrap();
    let refused = call(
        &app,
        "Mailbox/set",
        json!({"accountId":"a","update":{parent:{"parentId":child}}}),
    )
    .await;
    assert_eq!(refused["notUpdated"][parent]["type"], "invalidProperties");
    assert_eq!(db.account("a").unwrap(), snapshot);
    let deleted = call(
        &app,
        "Mailbox/set",
        json!({"accountId":"a","destroy":[parent,child]}),
    )
    .await;
    assert_eq!(deleted["destroyed"].as_array().unwrap().len(), 2);
    let readonly = mail_protocol_imap::jmap_router(
        Arc::new(MailService {
            outbound: None,
            queue: db.clone(),
            store: db.clone(),
            identity: db.clone(),
            policy: Arc::new(CopyPolicy {
                source_write: false,
                target_write: false,
            }),
        }),
        "http://localhost".into(),
    );
    let get = call(
        &readonly,
        "Mailbox/get",
        json!({"accountId":"a","ids":["inbox"]}),
    )
    .await;
    assert_eq!(get["list"][0]["myRights"]["mayAddItems"], false);
    assert_eq!(get["list"][0]["myRights"]["mayCreateChild"], false);
}

#[tokio::test]
async fn mailbox_thread_counts_distinguish_messages_and_unread_threads() {
    let db = Arc::new(SqliteStore::open(":memory:").unwrap());
    db.provision(
        Account::new("a", "t", "alice", "alice@example.org").unwrap(),
        TOKEN,
    )
    .unwrap();
    for raw in [
        b"Message-ID: <first@example.org>\r\n\r\nfirst".as_slice(),
        b"Message-ID: <reply@example.org>\r\nIn-Reply-To: <first@example.org>\r\n\r\nreply",
    ] {
        db.deliver(&["alice@example.org".into()], raw).unwrap();
    }
    let app = mail_protocol_imap::jmap_router(
        Arc::new(MailService {
            outbound: None,
            queue: db.clone(),
            store: db.clone(),
            identity: db.clone(),
            policy: Arc::new(OwnerPolicy),
        }),
        "https://localhost".into(),
    );
    // Deliveries only move counters: updatedProperties names them, and a
    // created mailbox in the span does not change that; a rename of an
    // updated mailbox is a property change: null.
    let since = db.account("a").unwrap().revision - 2;
    let changes = |since: u64| {
        call(
            &app,
            "Mailbox/changes",
            json!({"accountId":"a","sinceState":since.to_string()}),
        )
    };
    let counters = changes(since).await;
    assert_eq!(counters["updated"], json!(["inbox"]));
    let four = json!([
        "totalEmails",
        "unreadEmails",
        "totalThreads",
        "unreadThreads"
    ]);
    assert_eq!(counters["updatedProperties"], four);
    let set = call(
        &app,
        "Mailbox/set",
        json!({"accountId":"a","create":{"m":{"name":"Made"}}}),
    )
    .await;
    let made = set["created"]["m"]["id"].as_str().unwrap();
    let created = changes(since).await;
    assert_eq!(created["created"], json!([made]));
    assert_eq!(created["updatedProperties"], four);
    for (seen, unread_emails, unread_threads) in
        [(None, 2, 1), (Some("e1"), 1, 1), (Some("e2"), 0, 0)]
    {
        if let Some(id) = seen {
            let revision = db.account("a").unwrap().revision;
            db.execute(
                "a",
                mail_api::Precondition::Observed(revision),
                vec![Command::Keywords {
                    id: id.into(),
                    keywords: vec!["$seen".into()],
                }],
            )
            .unwrap();
        }
        let mailboxes = call(
            &app,
            "Mailbox/get",
            json!({"accountId":"a", "ids":["inbox"]}),
        )
        .await;
        let inbox = &mailboxes["list"][0];
        assert_eq!(inbox["totalEmails"], 2);
        assert_eq!(inbox["totalThreads"], 1);
        assert_eq!(inbox["unreadEmails"], unread_emails);
        assert_eq!(inbox["unreadThreads"], unread_threads);
    }
    let mid = db.account("a").unwrap().revision;
    call(
        &app,
        "Mailbox/set",
        json!({"accountId":"a","update":{made:{"name":"Renamed"}}}),
    )
    .await;
    db.deliver(&["alice@example.org".into()], b"Subject: third\r\n\r\nx")
        .unwrap();
    let renamed = changes(mid).await;
    let mut updated = renamed["updated"].clone();
    updated
        .as_array_mut()
        .unwrap()
        .sort_by_key(|v| v.to_string());
    let mut expected = json!(["inbox", made]);
    expected
        .as_array_mut()
        .unwrap()
        .sort_by_key(|v| v.to_string());
    assert_eq!(updated, expected);
    assert_eq!(renamed["updatedProperties"], Value::Null);
}

#[tokio::test]
async fn seen_change_reports_every_mailbox_with_new_counters() {
    let db = Arc::new(SqliteStore::open(":memory:").unwrap());
    db.provision(
        Account::new("a", "t", "alice", "alice@example.org").unwrap(),
        TOKEN,
    )
    .unwrap();
    let app = mail_protocol_imap::jmap_router(
        Arc::new(MailService {
            outbound: None,
            queue: db.clone(),
            store: db.clone(),
            identity: db.clone(),
            policy: Arc::new(OwnerPolicy),
        }),
        "https://localhost".into(),
    );
    db.execute(
        "a",
        Precondition::Require(0),
        vec![Command::CreateMailbox {
            name: "Archive".into(),
        }],
    )
    .unwrap();
    let append = db
        .append(
            "a",
            vec!["inbox".into(), "m1".into()],
            b"Subject: flags\r\n\r\nbody",
            vec![],
            1,
        )
        .unwrap();
    let added = db
        .execute("a", Precondition::Require(1), vec![append])
        .unwrap();
    let query = call(&app, "Mailbox/query", json!({"accountId":"a"})).await;
    db.execute(
        "a",
        Precondition::Require(added.revision),
        vec![Command::Keywords {
            id: added.ids[0].clone(),
            keywords: vec!["$seen".into()],
        }],
    )
    .unwrap();
    let changes = call(
        &app,
        "Mailbox/changes",
        json!({"accountId":"a","sinceState":added.revision.to_string()}),
    )
    .await;
    assert_eq!(changes["updated"], json!(["inbox", "m1"]));
    assert!(
        changes["updatedProperties"]
            .as_array()
            .unwrap()
            .contains(&json!("unreadEmails"))
    );
    let delta = call(
        &app,
        "Mailbox/queryChanges",
        json!({"accountId":"a","sinceQueryState":query["queryState"]}),
    )
    .await;
    assert_eq!(delta["removed"], json!(["inbox", "m1"]));
    assert_eq!(delta["added"].as_array().unwrap().len(), 2);
}
