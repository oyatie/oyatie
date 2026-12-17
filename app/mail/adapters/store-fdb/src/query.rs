use crate::transaction::{Tx, decode};
use mail_api::{SubmissionFailure, SubmissionPage};
use mail_kernel::{
    Error, SubmissionFilter as Filter, SubmissionQuery, SubmissionRecord,
    SubmissionSortField as Field, UndoStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize)]
pub(crate) struct Index {
    id: String,
    identity: String,
    email: String,
    thread: String,
    send_at: i64,
    status: UndoStatus,
}
impl From<&SubmissionRecord> for Index {
    fn from(r: &SubmissionRecord) -> Self {
        Self {
            id: r.id.clone(),
            identity: r.identity_id.clone(),
            email: r.email_id.clone(),
            thread: r.thread_id.clone(),
            send_at: r.send_at,
            status: r.undo_status,
        }
    }
}
impl Index {
    fn matches(&self, f: &Filter) -> bool {
        match f {
            Filter::All => true,
            Filter::And(parts) => parts.iter().all(|x| self.matches(x)),
            Filter::Or(parts) => parts.iter().any(|x| self.matches(x)),
            Filter::Not(parts) => !parts.iter().any(|x| self.matches(x)),
            Filter::IdentityIds(ids) => ids.contains(&self.identity),
            Filter::EmailIds(ids) => ids.contains(&self.email),
            Filter::ThreadIds(ids) => ids.contains(&self.thread),
            Filter::UndoStatus(s) => self.status == *s,
            Filter::Before(t) => self.send_at < *t,
            Filter::After(t) => self.send_at > *t,
        }
    }
}

fn validate(f: &Filter, depth: usize, nodes: &mut usize, values: &mut usize) -> Result<(), Error> {
    *nodes += 1;
    if depth > 16 || *nodes > 256 {
        return Err(Error::OverQuota);
    }
    match f {
        Filter::And(parts) | Filter::Or(parts) | Filter::Not(parts) => {
            if parts.is_empty() {
                return Err(Error::Invalid);
            }
            for child in parts {
                validate(child, depth + 1, nodes, values)?;
            }
        }
        Filter::IdentityIds(ids) | Filter::EmailIds(ids) | Filter::ThreadIds(ids) => {
            if ids.len() > 256 || ids.iter().any(|id| id.len() > 256) {
                return Err(Error::OverQuota);
            }
            *values += ids.len();
        }
        Filter::All => {}
        _ => *values += 1,
    }
    if *values > 512 {
        return Err(Error::OverQuota);
    }
    Ok(())
}

impl Tx<'_> {
    pub fn query(
        &self,
        id: &str,
        revision: Option<u64>,
        query: &SubmissionQuery,
    ) -> Result<SubmissionPage, SubmissionFailure> {
        if query.limit > 10000 || query.sort.len() > 3 {
            return Err(Error::OverQuota.into());
        }
        validate(&query.filter, 0, &mut 0, &mut 2)?;
        let (latest, count) = self.submission_head(id)?;
        let revision = revision.unwrap_or(latest);
        if revision > latest || latest - revision > 10000 {
            return Err(Error::Conflict.into());
        }
        let mut records: BTreeMap<_, _> = self
            .list::<Index>(&self.account(id).tag(b'i'), 10001)?
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();
        if records.len() != count {
            return Err(Error::Unavailable.into());
        }
        if revision < latest {
            let prefix = self.account(id).tag(b'I');
            let mut range = prefix.range();
            range.begin = prefix.u64(revision + 1).into_bytes();
            let versions = self.rows(range, 10001, true)?;
            if versions.len() as u64 != latest - revision {
                return Err(Error::Conflict.into());
            }
            for (_, v) in versions {
                let (id, before): (String, Option<Index>) = decode(&v)?;
                if let Some(row) = before {
                    records.insert(id, row);
                } else {
                    records.remove(&id);
                }
            }
        }
        let mut rows: Vec<_> = records
            .into_values()
            .filter(|r| r.matches(&query.filter))
            .collect();
        let sort = if query.sort.is_empty() {
            &[(Field::SentAt, true)][..]
        } else {
            &query.sort[..]
        };
        rows.sort_by(|a, b| {
            for (field, asc) in sort {
                let order = match field {
                    Field::EmailId => a.email.cmp(&b.email),
                    Field::ThreadId => a.thread.cmp(&b.thread),
                    Field::SentAt => a.send_at.cmp(&b.send_at),
                };
                if !order.is_eq() {
                    return if *asc { order } else { order.reverse() };
                }
            }
            a.id.cmp(&b.id)
        });
        let total = rows.len();
        let position = if let Some(anchor) = &query.anchor {
            if anchor.len() > 256 {
                return Err(Error::Invalid.into());
            }
            let at = rows
                .iter()
                .position(|r| r.id == *anchor)
                .ok_or(SubmissionFailure::AnchorNotFound)?;
            (at as i64).saturating_add(query.anchor_offset).max(0) as usize
        } else if query.position < 0 {
            (total as i64).saturating_add(query.position).max(0) as usize
        } else {
            query.position as usize
        };
        let ids = rows
            .into_iter()
            .skip(position)
            .take(query.limit)
            .map(|r| r.id)
            .collect();
        let position = if query.anchor.is_none() && position > total {
            0
        } else {
            position
        };
        Ok(SubmissionPage {
            revision,
            ids,
            total,
            position,
        })
    }
}
