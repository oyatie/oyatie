use crate::transaction::{Tx, decode};
use mail_api::Change;
use mail_kernel::{Error, SubmissionRecord};

impl Tx<'_> {
    pub fn submission_page(
        &self,
        id: &str,
        since: u64,
        through: u64,
    ) -> Result<Vec<Change<SubmissionRecord>>, Error> {
        let prefix = self.account(id).tag(b'V');
        let mut range = prefix.range();
        range.begin = prefix.clone().u64(since).range().end;
        range.end = prefix.clone().u64(through).range().end;
        let count = (through - since) as usize;
        let rows = self.rows(range, 2 * count + 1, false)?;
        if rows.len() != 2 * count {
            return Err(Error::Unavailable);
        }
        rows.as_chunks::<2>()
            .0
            .iter()
            .enumerate()
            .map(|(n, pair)| {
                let revision = since + n as u64 + 1;
                let key = prefix.clone().u64(revision);
                if pair[0].0 != key.clone().tag(0).as_bytes() || pair[1].0 != key.tag(1).as_bytes()
                {
                    return Err(Error::Unavailable);
                }
                let before: Option<SubmissionRecord> = decode(&pair[0].1)?;
                let after: Option<SubmissionRecord> = decode(&pair[1].1)?;
                let id = before
                    .as_ref()
                    .or(after.as_ref())
                    .ok_or(Error::Unavailable)?
                    .id
                    .clone();
                Ok(Change {
                    revision,
                    id,
                    before,
                    after,
                })
            })
            .collect()
    }
}
