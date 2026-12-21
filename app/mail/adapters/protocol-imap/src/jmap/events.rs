use super::{Jmap, token};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response, Sse, sse::Event},
};
use futures_util::stream;
use mail_api::{Action, Principal, PushState};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, convert::Infallible, time::Duration};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};

type States = BTreeMap<&'static str, String>;

struct Options {
    types: String,
    close: bool,
    ping: u64,
}

impl Options {
    fn parse(mut args: BTreeMap<String, String>) -> Result<Self, StatusCode> {
        let bad = StatusCode::BAD_REQUEST;
        let types = args.remove("types").ok_or(bad)?;
        if types.len() > 1024
            || types != "*"
                && types.split(',').any(|t| {
                    t.is_empty() || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
        {
            return Err(bad);
        }
        let close = match args.remove("closeafter").as_deref() {
            Some("state") => true,
            Some("no") => false,
            _ => return Err(bad),
        };
        let raw = args.remove("ping").ok_or(bad)?;
        if !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad);
        }
        let ping = raw.parse::<u32>().map_err(|_| bad)?.min(3600);
        Ok(Self {
            types,
            close,
            ping: u64::from(ping),
        })
    }

    fn states(&self, state: PushState) -> States {
        [
            ("Email", state.revision),
            ("Mailbox", state.revision),
            ("Thread", state.revision),
            ("EmailSubmission", state.submission),
            ("Identity", state.identity),
            ("VacationResponse", state.vacation),
        ]
        .into_iter()
        .filter(|(name, _)| self.types == "*" || self.types.split(',').any(|s| s == *name))
        .map(|(k, v)| (k, v.to_string()))
        .collect()
    }
}

fn snapshot(state: &Jmap, credential: &str) -> Result<(Principal, PushState), StatusCode> {
    let principal = state
        .service
        .principal(credential)
        .map_err(super::authentication_error)?;
    state
        .service
        .authorize(credential, &principal.account, Action::Read)
        .map_err(super::authorization_error)?;
    let versions = state
        .service
        .store
        .push_state(&principal.account)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok((principal, versions))
}

struct Subscription {
    state: Jmap,
    credential: String,
    principal: Principal,
    options: Options,
    versions: States,
    last_sent: Instant,
    initial: Option<Event>,
    _slot: OwnedSemaphorePermit,
}

impl Subscription {
    fn id(&self) -> String {
        let mut hash = Sha256::new();
        for part in [
            &self.principal.tenant,
            &self.principal.account,
            &self.principal.subject,
        ] {
            hash.update(part);
            hash.update([0]);
        }
        for (kind, version) in &self.versions {
            hash.update(kind);
            hash.update(version);
            hash.update([0]);
        }
        format!("{:x}", hash.finalize())
    }

    fn event(&self, changed: States) -> Event {
        Event::default().event("state").id(self.id()).data(
            json!({
                "@type":"StateChange","changed":{&self.principal.account:changed}
            })
            .to_string(),
        )
    }

    async fn next(&mut self) -> Option<(Event, bool)> {
        if let Some(event) = self.initial.take() {
            return Some((event, true));
        }
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let credential = self.credential.clone();
            let (principal, state) = self
                .state
                .blocking(move |j| snapshot(&j, &credential))
                .await
                .ok()?;
            if principal != self.principal {
                return None;
            }
            let new = self.options.states(state);
            if self.versions != new {
                let previous = std::mem::replace(&mut self.versions, new);
                let changed = self
                    .versions
                    .iter()
                    .filter(|(k, v)| previous.get(*k) != Some(*v))
                    .map(|(&k, v)| (k, v.clone()))
                    .collect();
                return Some((self.event(changed), true));
            }
            let interval = self.options.ping;
            if interval != 0 && self.last_sent.elapsed() >= Duration::from_secs(interval) {
                return Some((
                    Event::default()
                        .event("ping")
                        .data(json!({"interval":interval}).to_string()),
                    false,
                ));
            }
        }
    }
}

pub(super) async fn connect(
    State(state): State<Jmap>,
    headers: HeaderMap,
    Query(args): Query<BTreeMap<String, String>>,
) -> Result<Response, StatusCode> {
    let credential = token(&headers)?.to_owned();
    let options = Options::parse(args)?;
    let (credential, principal, versions, slot) = state
        .blocking(move |j| {
            let (principal, versions) = snapshot(&j, &credential)?;
            let slot = j.streams.acquire(&principal)?;
            Ok((credential, principal, versions, slot))
        })
        .await?;
    let mut subscription = Subscription {
        state,
        credential,
        principal,
        versions: options.states(versions),
        options,
        last_sent: Instant::now(),
        initial: None,
        _slot: slot,
    };
    if let Some(previous) = headers.get("last-event-id")
        && previous != subscription.id().as_str()
        && !subscription.versions.is_empty()
    {
        subscription.initial = Some(subscription.event(subscription.versions.clone()));
    }
    let stream = stream::unfold(Some(subscription), |item| async move {
        let mut item = item?;
        let (event, changed) = item.next().await?;
        item.last_sent = Instant::now();
        let keep = !(changed && item.options.close);
        Some((Ok::<_, Infallible>(event), keep.then_some(item)))
    });
    let mut response = Sse::new(stream).into_response();
    response
        .headers_mut()
        .insert("cache-control", "private, no-store".parse().unwrap());
    Ok(response)
}
