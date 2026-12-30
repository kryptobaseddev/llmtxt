//! Scripted host inputs only. The language module does not implement CLEO access,
//! workflow or source binding. Keep these checks separate from its observations.
use llmtxt_core::{hash_content, lmd::*};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Store {
    sources: Vec<Document>,
    decision_snapshots: Value,
    predecessors: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    project: String,
    doc_uid: String,
    doc_version: u64,
    version_uid: String,
    key: Option<String>,
    projection_rev: Option<u64>,
    decision_id: Option<String>,
    fields: Option<Value>,
    sections: Option<Vec<Value>>,
    source_sha256: String,
    artifact_sha256: Option<String>,
}

#[derive(Deserialize)]
pub struct Request {
    pub actor: String,
    pub project: String,
    pub target: String,
    pub field: String,
    pub purpose: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Host {
    pub snapshot: String,
    pub outcome: String,
    pub pin: Option<String>,
    pub requested_access: Option<String>,
    pub before_return: Option<String>,
    pub resolved_version_uid: Option<String>,
    source_sha256: Option<String>,
    artifact_sha256: Option<String>,
    successor_visible: Option<bool>,
    pub proposal: Option<Value>,
}

fn digest(mut value: Value) -> String {
    value.sort_all_objects();
    hash_content(&value.to_string())
}

impl Document {
    fn valid(&self) -> bool {
        match (&self.fields, &self.sections) {
            (Some(fields), None) => {
                fields.is_object()
                    && digest(fields.clone()) == self.source_sha256
                    && self.decision_id.is_some()
                    && self.citation().is_some()
            }
            (None, Some(sections)) => {
                if sections
                    .iter()
                    .any(|s| s.get("title").is_some_and(|v| !v.is_string()))
                {
                    return false;
                }
                let mut sorted = sections.clone();
                sorted.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                let artifact =
                    digest(json!({"format": 1, "sections": sorted, "source": self.source_sha256}));
                digest(json!(sections)) == self.source_sha256
                    && self.artifact_sha256.as_deref() == Some(&artifact)
            }
            _ => false,
        }
    }

    fn citation(&self) -> Option<String> {
        Some(format!(
            "project:{}/{}@{}",
            self.project,
            self.key.as_ref()?,
            self.projection_rev?
        ))
    }

    fn matches_digests(&self, host: &Host) -> bool {
        host.source_sha256
            .as_ref()
            .is_none_or(|h| h == &self.source_sha256)
            && host
                .artifact_sha256
                .as_ref()
                .is_none_or(|h| Some(h) == self.artifact_sha256.as_ref())
    }
}

pub struct Grant {
    pub text: String,
    pub title: Option<String>,
    pub address: String,
    pub binding: Value,
}

impl Grant {
    pub fn resolution(&self) -> Resolution {
        Resolution::Found {
            text: self.text.clone(),
            address: self.address.clone(),
            hash: hash_content(&self.text),
        }
    }
}

type Decision<T> = Result<T, &'static str>;

impl Store {
    pub fn valid(&self) -> bool {
        let mut ids = HashSet::new();
        !self.sources.is_empty()
            && self
                .sources
                .iter()
                .all(|d| ids.insert(&d.version_uid) && d.valid())
    }

    fn version(&self, id: &str) -> Decision<&Document> {
        self.sources
            .iter()
            .find(|d| d.version_uid == id)
            .ok_or("unknown version")
    }

    fn later(&self, project: &str, candidate: &str, original: &str) -> bool {
        let mut predecessor = self.predecessors[project][candidate].as_str();
        for _ in 0..self.sources.len() {
            let Some(parent) = predecessor else {
                return false;
            };
            if parent == original {
                return true;
            }
            predecessor = self.predecessors[project][parent].as_str();
        }
        false
    }

    fn state<'a>(&'a self, host: &Host, doc: &Document) -> Option<&'a str> {
        self.decision_snapshots[&host.snapshot][&doc.project][doc.decision_id.as_ref()?].as_str()
    }

    fn successor(&self, host: &Host, original: &Document) -> Decision<&Document> {
        let origin = original.decision_id.as_deref().ok_or("no decision")?;
        let mut candidates = self.sources.iter().filter(|d| {
            d.project == original.project
                && self.state(host, d) == Some("current")
                && d.decision_id
                    .as_deref()
                    .is_some_and(|id| self.later(&d.project, id, origin))
        });
        let current = candidates.next().ok_or("no current successor")?;
        candidates
            .next()
            .is_none()
            .then_some(current)
            .ok_or("multiple current successors")
    }

    pub fn authorize(
        &self,
        req: &Request,
        host: &Host,
        r: &Reference<'_>,
        access: &str,
    ) -> Decision<Grant> {
        if req.actor.is_empty() || access != "allow" {
            return Err("access");
        }
        let original = self.version(host.pin.as_deref().ok_or("unresolved")?)?;
        let doc = match &host.resolved_version_uid {
            Some(uid) => self.version(uid)?,
            None => original,
        };
        if original.project != req.project || doc.project != req.project {
            return Err("project");
        }
        if req.purpose != "follow-current" && doc.version_uid != original.version_uid {
            return Err("version binding");
        }
        if !doc.matches_digests(host) {
            return Err("source or artifact digest");
        }
        let mut binding = json!({
            "versionUid": doc.version_uid, "docUid": doc.doc_uid, "docVersion": doc.doc_version
        });
        let (address, text, title) = match (r.scheme, r.akb_pin()) {
            (Some("ref"), Some(AkbPin::Digest(pin))) => {
                if req.field != "text" || req.purpose != "current" {
                    return Err("field or purpose");
                }
                let mut matches = doc
                    .sections
                    .iter()
                    .flatten()
                    .filter(|s| s["id"] == r.target);
                let section = matches.next().ok_or("missing section")?;
                if matches.next().is_some() || digest(section.clone()) != pin {
                    return Err("canonical section pin");
                }
                (
                    format!("{}@{pin}", r.target),
                    section["text"].as_str().ok_or("missing text")?,
                    section["title"].as_str().map(str::to_owned),
                )
            }
            (Some("project"), Some(AkbPin::Revision(_))) => {
                if original.citation().as_deref() != Some(r.address) {
                    return Err("original citation");
                }
                let current = self.state(host, doc).ok_or("no decision")?;
                match req.purpose.as_str() {
                    "current" if current == "current" => {}
                    "history" if matches!(current, "current" | "replaced") => {}
                    "follow-current" if host.requested_access.as_deref() == Some("allow") => {
                        if self.successor(host, original)?.version_uid != doc.version_uid {
                            return Err("successor binding");
                        }
                    }
                    _ => return Err("decision or origin access"),
                }
                let decision = doc.decision_id.as_deref().ok_or("missing decision")?;
                binding["decisionId"] = json!(decision);
                if host.successor_visible != Some(false) {
                    binding["state"] = json!(current);
                    binding["newer"] = json!(self.sources.iter().any(|s| s.project == doc.project
                        && matches!(self.state(host, s), Some("current" | "replaced"))
                        && s.decision_id.as_deref().is_some_and(|id| self.later(
                            &doc.project,
                            id,
                            decision
                        ))));
                }
                let text = doc
                    .fields
                    .as_ref()
                    .and_then(|v| v[&req.field].as_str())
                    .ok_or("missing field")?;
                (doc.citation().ok_or("missing citation")?, text, None)
            }
            _ => return Err("invalid pin"),
        };
        binding["citation"] = json!(address);
        Ok(Grant {
            address,
            text: text.into(),
            title,
            binding,
        })
    }

    // Compare against private source data without including any of it in receipts.
    pub fn leaks(&self, host: &Host, req: &Request, output: &str) -> Vec<&'static str> {
        let mut leaks = Vec::new();
        let origin = host.pin.as_deref();
        let resolved = host
            .resolved_version_uid
            .as_deref()
            .filter(|id| Some(*id) != origin);
        for id in origin.into_iter().chain(resolved) {
            if output.contains(id) {
                leaks.push("version identity");
            }
            let Ok(doc) = self.version(id) else { continue };
            if output.contains(&doc.doc_uid)
                || doc
                    .citation()
                    .is_some_and(|citation| output.contains(&citation))
                || doc.decision_id.as_ref().is_some_and(|d| output.contains(d))
            {
                leaks.push("document identity");
            }
            if output.contains(&doc.source_sha256)
                || doc
                    .artifact_sha256
                    .as_ref()
                    .is_some_and(|h| output.contains(h))
            {
                leaks.push("source or artifact digest");
            }
            let fields = doc
                .fields
                .iter()
                .flat_map(|v| v.as_object())
                .flat_map(|map| map.values());
            let sections = doc.sections.iter().flatten().map(|s| &s[&req.field]);
            for text in fields.chain(sections).filter_map(Value::as_str) {
                if output.contains(text) || output.contains(&hash_content(text)) {
                    leaks.push("field text or field digest");
                }
                let n = text.len();
                if [
                    format!("{n} bytes"),
                    format!("length\":{n}"),
                    format!("bytes\":{n}"),
                    format!("size\":{n}"),
                    format!("length=\\\"{n}"),
                    format!("size=\\\"{n}"),
                ]
                .iter()
                .any(|marker| output.contains(marker))
                {
                    leaks.push("field length");
                }
            }
        }
        leaks
    }

    // Exercise only the byte guard. There is no head mutation or review workflow.
    pub fn proposal(&self, host: &Host, proposal: &Value) -> Option<Value> {
        let base = self.version(proposal["baseVersionUid"].as_str()?).ok()?;
        let head = self.version(proposal["headVersionUid"].as_str()?).ok()?;
        if base.doc_uid != head.doc_uid
            || proposal["docUid"] != head.doc_uid
            || base.project != head.project
        {
            return None;
        }
        let text = head.fields.as_ref()?.to_string();
        let edit = edit_section(
            &text,
            "s0",
            proposal["change"].as_str()?,
            &base.source_sha256,
        );
        let mut active = self
            .sources
            .iter()
            .filter(|s| s.project == head.project && self.state(host, s) == Some("current"));
        let current = active.next()?;
        if active.next().is_some() || !matches!(edit, Err(EditConflict::HashMismatch { .. })) {
            return None;
        }
        Some(
            json!({"result":"fresh-review-required", "headVersionUid":head.version_uid,
                    "currentDecisionId":current.decision_id}),
        )
    }
}
