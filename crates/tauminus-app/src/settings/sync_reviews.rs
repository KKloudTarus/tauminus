// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The effective settings stay in settings.json. Incoming values needing review
//! live in a separate device file, with the value the user saw before the merge.

use super::*;
use serde::{Deserialize, Serialize};
use tauminus_domain::settings::SyncRule;

#[derive(Clone)]
pub struct SharedSettings {
    book: Arc<SettingsBook>,
    held: Arc<dyn SettingsStore>,
}

impl std::fmt::Debug for SharedSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedSettings").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum StoredValue {
    Bool(bool),
    Int(i64),
    Text(String),
    Opaque(String),
}

impl From<Value> for StoredValue {
    fn from(value: Value) -> Self {
        match value {
            Value::Bool(v) => Self::Bool(v),
            Value::Int(v) => Self::Int(v),
            Value::Text(v) => Self::Text(v),
            Value::Opaque(v) => Self::Opaque(v),
        }
    }
}
impl From<StoredValue> for Value {
    fn from(value: StoredValue) -> Self {
        match value {
            StoredValue::Bool(v) => Self::Bool(v),
            StoredValue::Int(v) => Self::Int(v),
            StoredValue::Text(v) => Self::Text(v),
            StoredValue::Opaque(v) => Self::Opaque(v),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Proposal {
    previous: Option<StoredValue>,
    incoming: Option<StoredValue>,
    published: Option<StoredValue>,
    device: String,
}

#[derive(Debug, Clone)]
pub struct SettingReview {
    pub host: Option<HostId>,
    pub id: String,
    pub previous: Option<Value>,
    pub incoming: Option<Value>,
    published: Option<Value>,
    pub device: String,
    pub fingerprint: String,
}

type Keys = BTreeSet<(Option<HostId>, String)>;

fn keys(doc: &SettingsDoc) -> Keys {
    doc.app
        .keys()
        .map(|id| (None, id.clone()))
        .chain(
            doc.hosts
                .iter()
                .flat_map(|(host, r)| r.keys().map(move |id| (Some(host.clone()), id.clone()))),
        )
        .collect()
}

fn get<'a>(doc: &'a SettingsDoc, host: Option<&HostId>, id: &str) -> Option<&'a Value> {
    match host {
        Some(host) => doc.hosts.get(host)?.get(id),
        None => doc.app.get(id),
    }
}

fn set(doc: &mut SettingsDoc, host: Option<&HostId>, id: &str, value: Option<Value>) {
    let record = match host {
        Some(host) => doc.hosts.entry(host.clone()).or_default(),
        None => &mut doc.app,
    };
    if let Some(v) = value {
        record.insert(id.to_owned(), v);
    } else {
        record.remove(id);
    }
    if let Some(host) = host
        && record.is_empty()
    {
        doc.hosts.remove(host);
    }
}

fn invalid() -> SettingsBookError {
    SettingsBookError::Changed("local sync review".into())
}

fn proposals(
    doc: &SettingsDoc,
    held: &SettingsDoc,
) -> Result<Vec<SettingReview>, SettingsBookError> {
    let mut proposals = Vec::new();
    for (host, id) in keys(held) {
        let Some(Value::Opaque(raw)) = get(held, host.as_ref(), &id) else {
            return Err(invalid());
        };
        let received: Proposal = serde_json::from_str(raw).map_err(|_| invalid())?;
        let previous = received.previous.map(Value::from);
        if get(doc, host.as_ref(), &id) == previous.as_ref() {
            proposals.push(SettingReview {
                fingerprint: digest(
                    &serde_json::to_string(&(host.as_ref().map(HostId::as_str), &id))
                        .map_err(|_| invalid())?,
                    raw,
                ),
                host,
                id,
                previous,
                incoming: received.incoming.map(Value::from),
                published: received.published.map(Value::from),
                device: received.device,
            });
        }
    }
    Ok(proposals)
}

fn overlay(mut doc: SettingsDoc, held: &SettingsDoc) -> Result<SettingsDoc, SettingsBookError> {
    for p in proposals(&doc, held)? {
        set(&mut doc, p.host.as_ref(), &p.id, p.published);
    }
    Ok(doc)
}

impl SharedSettings {
    #[must_use]
    pub fn new(book: Arc<SettingsBook>, held: Arc<dyn SettingsStore>) -> Self {
        Self { book, held }
    }

    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.book.changes()
    }

    pub fn enabled(&self, key: &str) -> bool {
        self.book.device_available()
            && matches!(self.book.get(key, None), Ok((Value::Bool(true), _)))
    }

    /// Reads actual local edits plus previously received proposals awaiting review.
    pub async fn snapshot(&self) -> Result<SettingsDoc, SettingsBookError> {
        let held = Arc::clone(&self.held);
        self.book
            .run(move |core| async move {
                let doc = core.shared.load().await?;
                core.write_inner().doc = doc.clone();
                overlay(doc, &held.load().await?)
            })
            .await
    }

    pub async fn reviews(&self) -> Result<Vec<SettingReview>, SettingsBookError> {
        let held = Arc::clone(&self.held);
        self.book.run(move |core| async move {
            proposals(&core.shared.load().await?, &held.load().await?)
        }).await
    }

    /// A local edit while the target was being read asks sync to merge again.
    pub async fn replace_if(
        &self,
        before: SettingsDoc,
        next: SettingsDoc,
        devices: &BTreeMap<(String, String), String>,
        alternatives: &crate::ports::SettingAlternatives,
    ) -> Result<bool, SettingsBookError> {
        let held = Arc::clone(&self.held);
        let devices = devices.clone();
        let alternatives = alternatives.clone();
        self.book
            .run(move |core| async move {
                let prior = core.shared.load().await?;
                core.write_inner().doc = prior.clone();
                let pending = held.load().await?;
                if overlay(prior.clone(), &pending)? != before {
                    return Ok(false);
                }
                let mut effective = next;
                let mut reviews = SettingsDoc::default();
                let mut changed = keys(&prior);
                changed.extend(keys(&effective));
                changed.extend(keys(&pending));
                for (record, id) in alternatives.keys() {
                    let host = if record == "setting:app" {
                        None
                    } else if let Some(host) = record
                        .strip_prefix("setting:host/")
                        .and_then(|h| HostId::parse(h).ok())
                    {
                        Some(host)
                    } else {
                        continue;
                    };
                    changed.insert((host, id.clone()));
                }
                for (host, id) in changed {
                    let old = get(&prior, host.as_ref(), &id);
                    let new = get(&effective, host.as_ref(), &id);
                    let record = host.as_ref().map_or_else(
                        || "setting:app".into(),
                        |host| format!("setting:host/{host}"),
                    );
                    let key = (record, id.clone());
                    let alternative = alternatives
                        .get(&key)
                        .filter(|(value, _)| value.as_ref() != old);
                    let previous = get(&pending, host.as_ref(), &id);
                    let prior_proposal = previous.and_then(|value| match value {
                        Value::Opaque(raw) => serde_json::from_str::<Proposal>(raw).ok(),
                        _ => None,
                    });
                    let incoming = alternative.map_or(new, |(value, _)| value.as_ref());
                    if alternative.is_none()
                        && let Some(previous_proposal) = &prior_proposal
                        && previous_proposal.previous == old.cloned().map(Into::into)
                        && previous_proposal.published == new.cloned().map(Into::into)
                    {
                        set(&mut reviews, host.as_ref(), &id, previous.cloned());
                        set(&mut effective, host.as_ref(), &id, old.cloned());
                        continue;
                    }
                    if old == incoming
                        || !core.registry.get(&id).is_some_and(|def| {
                            def.sync == SyncRule::Held
                                || (def.sync == SyncRule::Shared && alternative.is_some())
                        })
                    {
                        continue;
                    }
                    let device = alternative
                        .map(|(_, device)| device.clone())
                        .or_else(|| devices.get(&key).cloned())
                        .or_else(|| prior_proposal.map(|p| p.device))
                        .unwrap_or_else(|| "another device".into());
                    let proposal = Proposal {
                        previous: old.cloned().map(Into::into),
                        incoming: incoming.cloned().map(Into::into),
                        published: new.cloned().map(Into::into),
                        device,
                    };
                    let encoded = serde_json::to_string(&proposal).map_err(|_| invalid())?;
                    set(
                        &mut reviews,
                        host.as_ref(),
                        &id,
                        Some(Value::Opaque(encoded)),
                    );
                    set(&mut effective, host.as_ref(), &id, old.cloned());
                }
                // A crash after this write leaves a proposal, never an unreviewed effective value.
                if pending != reviews {
                    held.save(&reviews).await?;
                }
                match core.save_doc(effective).await {
                    Err(SettingsBookError::Store(StoreError::Conflict)) => Ok(false),
                    result => result.map(|()| true),
                }
            })
            .await
    }

    /// Applies the exact proposal reviewed or keeps the current device value.
    pub async fn resolve(
        &self,
        fingerprint: String,
        use_incoming: bool,
    ) -> Result<bool, SettingsBookError> {
        let held = Arc::clone(&self.held);
        self.book
            .run(move |core| async move {
                let mut doc = core.shared.load().await?;
                core.write_inner().doc = doc.clone();
                let mut pending = held.load().await?;
                let Some(review) = proposals(&doc, &pending)?
                    .into_iter()
                    .find(|r| r.fingerprint == fingerprint)
                else {
                    return Ok(false);
                };
                if use_incoming {
                    if let Some(value) = &review.incoming {
                        check_value(core.def(&review.id)?, value)?;
                    }
                    set(&mut doc, review.host.as_ref(), &review.id, review.incoming);
                    core.save_doc(doc).await?;
                }
                set(&mut pending, review.host.as_ref(), &review.id, None);
                held.save(&pending).await?;
                // Keeping the effective value may change the next publication
                // even when settings.json has nothing to write.
                core.changes
                    .send_modify(|revision| *revision = revision.wrapping_add(1));
                Ok(true)
            })
            .await
    }
}
