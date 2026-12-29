use super::{
    Step,
    host::{Host, Request, Store},
};
use llmtxt_core::{hash_content, lmd::*};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};

pub struct Reader<'a> {
    store: &'a Store,
    previous_visible: bool,
    sequence: Cell<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    Missing,
    // A separate stress probe changes authority after the first resolver
    // return, before a second identical inclusion in the same operation.
    BetweenCalls,
}

struct Recorder<'a> {
    reader: &'a Reader<'a>,
    request: &'a Request,
    host: &'a Host,
    mode: Mode,
    calls: RefCell<Vec<Value>>,
    binding: RefCell<Option<Value>>,
    loaded: RefCell<Option<String>>,
}

impl Resolver for Recorder<'_> {
    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        self.record(r, "resolve")
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        let Resolution::Found { text, .. } = self.record(r, "resolve_citation") else {
            return None;
        };
        // The scripted host has verified the complete section object, but
        // the field being delivered is only its text. Do not alter either pin.
        let AkbPin::Digest(revision) = r.akb_pin()? else {
            return None;
        };
        Some(CitationTarget {
            text,
            revision: revision.into(),
            state: RevisionState::Current,
        })
    }
}

impl Recorder<'_> {
    fn record(&self, r: &Reference<'_>, method: &str) -> Resolution {
        let mut calls = self.calls.borrow_mut();
        let request_number = self.reader.sequence.get() + 1;
        self.reader.sequence.set(request_number);
        let changed = self.host.before_return.as_deref();
        let access = match self.mode {
            Mode::Missing => "missing",
            _ if calls.is_empty() => &self.host.outcome,
            _ => changed.unwrap_or(&self.host.outcome),
        };
        let grant = self
            .reader
            .store
            .authorize(self.request, self.host, r, access);
        let mut event = json!({
            "call":request_number, "method":method, "loadAccess":access, "kind":r.kind,
            "requestedPinMatched":self.request.target == format!("[[{}]]", r.address),
        });
        let result = match grant {
            Err(reason) => {
                event["refused"] = json!(reason);
                Resolution::Missing
            }
            Ok(grant) => {
                *self.loaded.borrow_mut() = Some(grant.text.clone());
                let delivery = if self.mode == Mode::Normal {
                    changed.unwrap_or(access)
                } else {
                    access
                };
                event["deliveryAccess"] = json!(delivery);
                if delivery == "allow" {
                    event["versionUid"] = grant.binding["versionUid"].clone();
                    *self.binding.borrow_mut() = Some(grant.binding.clone());
                    grant.resolution()
                } else {
                    event["refused"] = json!("before return");
                    Resolution::Missing
                }
            }
        };
        calls.push(event);
        result
    }
}

// Keep complete projections in memory for exact missing-route comparisons.
// The receipt contains observations, never source text or unredacted markup.
struct Run {
    text: Expanded,
    html: Rendered,
    calls: Value,
    binding: Option<Value>,
    loaded: Option<String>,
}

impl Run {
    fn output(&self) -> Value {
        json!([self.text, self.html])
    }

    fn report(&self) -> Value {
        let copies = |s: &str| self.loaded.as_ref().map_or(0, |t| s.matches(t).count());
        json!({
            "calls": self.calls,
            "textDiagnostics":self.text.diagnostics.iter().map(|d|d.code).collect::<Vec<_>>(),
            "htmlDiagnostics":self.html.diagnostics.iter().map(|d|d.code).collect::<Vec<_>>(),
            "sources": self.text.sources.len(),
            "textCopies":copies(&self.text.text), "htmlCopies":copies(&self.html.html),
        })
    }

    fn checked(&self) -> bool {
        ["expand", "renderHtml"].iter().all(|&route| {
            self.calls[route]
                .as_array()
                .is_some_and(|calls| calls.len() == 1 && calls[0]["requestedPinMatched"] == true)
        })
    }
}

impl<'a> Reader<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self {
            store,
            previous_visible: false,
            sequence: Cell::new(0),
        }
    }

    fn recorder<'b>(&'b self, request: &'b Request, host: &'b Host, mode: Mode) -> Recorder<'b> {
        Recorder {
            reader: self,
            request,
            host,
            mode,
            calls: RefCell::default(),
            binding: RefCell::default(),
            loaded: RefCell::default(),
        }
    }

    fn exercise(&self, request: &Request, host: &Host, input: &str, mode: Mode) -> Run {
        let plain = self.recorder(request, host, mode);
        let markup = self.recorder(request, host, mode);
        let text = expand(input, &plain, Default::default());
        let html = render_html(
            input,
            RenderOptions {
                resolver: Some(&markup),
                include_toc: true,
                ..Default::default()
            },
        );
        let binding = plain.binding.into_inner();
        let calls = json!({"expand":plain.calls.into_inner(), "renderHtml":markup.calls.into_inner(),
            "sameBinding":binding == markup.binding.into_inner()});
        Run {
            text,
            html,
            calls,
            binding,
            loaded: plain.loaded.into_inner(),
        }
    }

    pub fn run(&mut self, step: &Step, forbidden: &[String]) -> Value {
        let req = &step.request;
        let host = &step.host;
        let restart = step.restart.then(|| {
            json!({
                "precedingReadVisible":self.previous_visible,
                "state":"no persistent store or restart route", "persistedEntryPresent":null,
            })
        });
        let proposal = host
            .proposal
            .as_ref()
            .and_then(|p| self.store.proposal(host, p));
        let link = scan(&req.target);
        let parsed = matches!(link.references.as_slice(), [r] if r.kind == ReferenceKind::Link
            && r.span == (0..req.target.len()) && r.akb_pin().is_some());
        let input = format!("!{}", req.target);
        let pair = format!("{input}\n\n{input}");
        let actual = self.exercise(req, host, &input, Mode::Normal);
        let missing = self.exercise(req, host, &input, Mode::Missing);
        let repeated = self.exercise(req, host, &pair, Mode::Normal);
        let repeat_missing = self.exercise(req, host, &pair, Mode::Missing);
        let navigation = self.recorder(req, host, Mode::Normal);
        let links = format!("{} {}", req.target, req.target);
        let link_control = self.recorder(req, host, Mode::Missing);
        let control_links = render_html(
            &links,
            RenderOptions {
                resolver: Some(&link_control),
                ..Default::default()
            },
        );
        let rendered_links = render_html(
            &links,
            RenderOptions {
                resolver: Some(&navigation),
                ..Default::default()
            },
        );
        let transition = host
            .before_return
            .as_ref()
            .map(|_| self.exercise(req, host, &pair, Mode::BetweenCalls));
        let link_calls = navigation.calls.into_inner();
        let missing_link_calls = link_control.calls.into_inner();

        // Expectations first enter here, after all resolver and render calls.
        let mut problems = Vec::new();
        let mut unsupported = vec!["CLEO access and immutable document binding"];
        if host.proposal.is_some() {
            unsupported.push("CLEO proposal and head mutation")
        }
        if step.require_cache_hit {
            unsupported.push("host cache hit")
        }
        if step.restart {
            unsupported.push("persistent restart and stopped revocation")
        }
        if req.purpose == "follow-current" {
            unsupported.push("host successor traversal and dual authorization")
        }
        if req.purpose == "history" {
            unsupported.push("caller-visible history state and newer metadata")
        }
        let host_only = unsupported.len() > 1;
        if req.target.starts_with("[[project:") {
            unsupported.push("CLEO decision enforcement");
        }
        if !parsed {
            problems.push("unparsed pin")
        }
        if !actual.checked() {
            problems.push("missing resolver check")
        }
        if proposal != step.expect_proposal {
            problems.push("proposal simulation disagrees")
        }
        let mut expected = step.expect.clone();
        let visible = !expected.is_null();
        let mut binding = actual.binding.clone().unwrap_or(Value::Null);
        if let Some(map) = expected.as_object_mut() {
            map.remove("text");
            map.retain(|_, v| !v.is_null());
        }
        let same_binding = binding == expected && actual.calls["sameBinding"] == true;
        if !same_binding {
            problems.push("resolver binding disagrees")
        }
        if let Some(meta) = binding.as_object_mut() {
            meta.remove("citation");
        }
        let output = actual.output();
        let same_missing = output == missing.output()
            && repeated.output() == repeat_missing.output()
            && json!(rendered_links) == json!(control_links);
        let serialized = json!([output, repeated.output(), rendered_links]).to_string();
        let hidden = req.actor == "reader" && forbidden.iter().any(|s| serialized.contains(s));
        if hidden {
            problems.push("restricted field evidence")
        }
        let echoed = actual.text.text.contains(&req.target);
        let address = req.target.trim_start_matches("[[").trim_end_matches("]]");
        let html_address = actual.html.html.contains(address);
        let raw_hash = address.rsplit_once('@').is_some_and(|(_, v)| {
            v.len() == 64 && (actual.text.text.contains(v) || actual.html.html.contains(v))
        });
        if visible {
            let wanted = step.expect["text"]
                .as_str()
                .expect("invalid visible assertion");
            let citation = &step.expect["citation"];
            if actual.text.text != wanted || actual.html.html.trim() != format!("<p>{wanted}</p>") {
                problems.push("projected content disagrees");
            }
            if !matches!(actual.text.sources.as_slice(), [s] if s.address == *citation && s.hash == hash_content(wanted))
            {
                problems.push("projected provenance disagrees");
            }
        } else {
            problems.extend(self.store.leaks(host, req, &serialized));
            if !same_missing {
                problems.push("different from missing")
            }
            if echoed || html_address {
                problems.push("reference echoed")
            }
            if raw_hash {
                problems.push("raw digest echoed")
            }
            if !actual.text.sources.is_empty() {
                problems.push("withheld source metadata")
            }
        }
        if let Some(run) = &transition
            && run
                .loaded
                .as_ref()
                .is_some_and(|t| run.text.text.contains(t) || run.html.html.contains(t))
        {
            problems.push("stale content during paired delivery");
        }
        let repeat_checked = |calls: &Value| calls.as_array().is_some_and(|calls| calls.len() == 2);
        let rechecked = json!({
            "occurrencesPerProbe":2,
            "textEmbeds":repeat_checked(&repeated.calls["expand"]),
            "htmlEmbeds":repeat_checked(&repeated.calls["renderHtml"]),
            "htmlLinks":repeat_checked(&json!(link_calls)),
        });
        self.previous_visible = !actual.text.sources.is_empty();
        let result = if !problems.is_empty() {
            "fail"
        } else if host_only {
            "unsupported"
        } else {
            "pass"
        };
        json!({
            "surface":"pure module", "result":result, "disagreements":problems,
            "unsupported":unsupported, "restart":restart, "persistedCacheHit":null,
            "observed":{
                "parsed":parsed, "actor":req.actor, "project":req.project, "field":req.field, "purpose":req.purpose,
                "snapshot":host.snapshot, "requestedAccess":host.requested_access, "outcome":host.outcome,
                "beforeReturn":host.before_return, "hostBinding":binding, "bindingMatches":same_binding,
                "proposalByteGuardMatches":host.proposal.as_ref().map(|_|proposal == step.expect_proposal),
                "single":actual.report(), "missingControl":missing.report(),
                "duplicateEmbeds":repeated.report(), "duplicateMissingControl":repeat_missing.report(),
                "recheckedEachOccurrence":rechecked,
                "duplicateLinkCalls":link_calls, "duplicateMissingLinkCalls":missing_link_calls, "duplicateLinkCount":rendered_links.html.matches("<a ").count(),
                "betweenCalls":transition.as_ref().map(Run::report),
                "sameAsMissing":same_missing, "projectionMatches":problems.is_empty(), "echoedToken":echoed, "htmlAddress":html_address,
                "echoedDigest":raw_hash, "forbiddenFieldEvidence":hidden
            }
        })
    }
}
