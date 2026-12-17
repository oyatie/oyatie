use crate::{SqliteStore, storage};
use mail_api::MessagePage;
use mail_kernel::Error;
use rusqlite::{OptionalExtension, params};

pub(super) fn messages(
    store: &SqliteStore,
    account: &str,
    ids: &[String],
) -> Result<mail_api::MessageSelection, Error> {
    if ids.len() > 256 {
        return Err(Error::OverQuota);
    }
    let mut db = store.connection.lock().map_err(|_| Error::Unavailable)?;
    let tx = db.transaction().map_err(storage)?;
    let revision: u64 = tx
        .query_row(
            "SELECT revision FROM accounts WHERE id=?1",
            [account],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage)?
        .ok_or(Error::NotFound)?;
    let ids = ids.iter().map(String::as_str).collect();
    let messages = crate::records::by_ids(&tx, account, &ids)?;
    Ok(mail_api::MessageSelection { revision, messages })
}

pub(super) fn page(
    store: &SqliteStore,
    id: &str,
    position: i64,
    limit: usize,
) -> Result<MessagePage, Error> {
    if limit > 256 {
        return Err(Error::OverQuota);
    }
    let mut db = store.connection.lock().map_err(|_| Error::Unavailable)?;
    let tx = db.transaction().map_err(storage)?;
    let (revision,total)=tx.query_row(
        "SELECT revision,(SELECT count(*) FROM messages WHERE account=?1) FROM accounts WHERE id=?1",
        [id],|r|Ok((r.get(0)?,r.get(1)?))
    ).optional().map_err(storage)?.ok_or(Error::NotFound)?;
    let position = MessagePage::offset(total, position);
    let mut query=tx.prepare(
        "SELECT id FROM messages WHERE account=?1 ORDER BY received_at DESC,id LIMIT ?2 OFFSET ?3"
    ).map_err(storage)?;
    let ids = query
        .query_map(params![id, limit, position], |r| {
            crate::count_row();
            r.get(0)
        })
        .map_err(storage)?
        .collect::<Result<_, _>>()
        .map_err(storage)?;
    Ok(MessagePage {
        revision,
        position,
        total,
        ids,
    })
}

pub(super) fn state(store: &SqliteStore, id: &str) -> Result<mail_api::PushState, Error> {
    let db = store.connection.lock().map_err(|_| Error::Unavailable)?;
    db.query_row(
        "SELECT a.revision,a.identity_revision,a.vacation_revision,coalesce(s.revision,0)
         FROM accounts a LEFT JOIN submission_heads s ON s.account=a.id WHERE a.id=?1",
        [id],
        |r| {
            Ok(mail_api::PushState {
                revision: r.get(0)?,
                identity: r.get(1)?,
                vacation: r.get(2)?,
                submission: r.get(3)?,
            })
        },
    )
    .optional()
    .map_err(storage)?
    .ok_or(Error::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_api::MetadataStore;
    use mail_kernel::Account;
    #[test]
    fn recent_ids_use_timestamp_then_lexical_order_and_a_consistent_total() {
        let db = SqliteStore::open(":memory:").unwrap();
        db.provision(
            Account::new("a", "t", "alice", "a@example.org").unwrap(),
            &"x".repeat(32),
        )
        .unwrap();
        for n in 1..=10 {
            db.deliver_once(
                "a",
                &format!("delivery{n}"),
                b"test",
                if n == 2 { 5 } else { 4 },
            )
            .unwrap();
        }
        let page = db.recent("a", 1, 2).unwrap();
        assert_eq!((page.position, page.total, page.revision), (1, 10, 10));
        assert_eq!(page.ids, ["e1", "e10"]);
        assert_eq!(db.recent("a", -1, 2).unwrap().ids, ["e9"]);
        assert_eq!(db.recent("a", 100, 2).unwrap().position, 10);
        assert_eq!(db.recent("a", 0, 257), Err(Error::OverQuota));
        assert!(db.folders("a").unwrap().messages.is_empty());
    }
}
