//! JSON bindings for JavaScript hosts. The host supplies its resolver as a
//! synchronous callback, so the engine repeats every check before delivery.
use super::offsets::Offsets;
use super::{
    AgentViewOptions, BlockIdMap, CitationTarget, CiteError, Diagnostic, DigestTarget,
    EditConflict, ExpandOptions, Leaf, Reference, ReferenceKind, RenderOptions, Resolution,
    Resolver, Rewrite, SectionEdit, Span, SubjectRecord, TrackedEdit, citations,
};
use js_sys::Function;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use wasm_bindgen::prelude::*;

/// Scan `source` into an `LmdDoc`. `offsets` selects `utf8` bytes or `utf16`
/// code units here and in every other function that takes it.
#[wasm_bindgen]
pub fn lmd_scan(source: &str, offsets: &str) -> Result<String, String> {
    json(&if Unit::parse(offsets)? == Unit::Utf16 {
        super::scan_utf16(source)
    } else {
        super::scan(source)
    })
}

/// Report hidden characters as an array of diagnostics.
#[wasm_bindgen]
pub fn lmd_lint(source: &str, offsets: &str) -> Result<String, String> {
    let offsets = Unit::parse(offsets)?.of(source);
    let mut diagnostics = super::lint(source);
    for d in &mut diagnostics {
        offsets.span(&mut d.span);
    }
    json(&diagnostics)
}

/// List components, references and provenance without resolving anything.
#[wasm_bindgen]
pub fn lmd_component_manifest(source: &str, offsets: &str) -> Result<String, String> {
    let offsets = Unit::parse(offsets)?.of(source);
    let mut manifest = super::component_manifest(source);
    for c in &mut manifest.components {
        offsets.component(c);
    }
    for r in &mut manifest.unresolved_references {
        offsets.reference(r);
    }
    json(&manifest)
}

/// Expand embeds. Returns the reader-safe `result` and, separately, the
/// editor-only `diagnostics` in UTF-8 bytes.
#[wasm_bindgen]
pub fn lmd_expand(source: &str, options_json: &str, resolver: &Function) -> Result<String, String> {
    let options: ExpandOptions = parse(options_json)?;
    let host = Host::new(resolver);
    let mut result = super::expand(source, &host, options);
    let diagnostics = std::mem::take(&mut result.diagnostics);
    host.finish(&Reader {
        result,
        diagnostics,
    })
}

/// Render an HTML fragment, in the same envelope as `lmd_expand`. Without a
/// resolver, references stay unchecked for an authorized author.
#[wasm_bindgen]
pub fn lmd_render_html(
    source: &str,
    options_json: &str,
    resolver: Option<Function>,
) -> Result<String, String> {
    let input: RenderInput = parse(options_json)?;
    let host = resolver.as_ref().map(Host::new);
    let defaults = RenderOptions::default();
    let options = RenderOptions {
        resolver: host.as_ref().map(|h| h as &dyn Resolver),
        embed_url_template: input.embed_url_template.as_deref(),
        base_url: input.base_url.as_deref(),
        include_toc: input.toc,
        max_source_bytes: input.max_bytes.unwrap_or(defaults.max_source_bytes),
    };
    let mut result = super::render_html(source, options);
    let diagnostics = std::mem::take(&mut result.diagnostics);
    let output = Reader {
        result,
        diagnostics,
    };
    match host {
        Some(host) => host.finish(&output),
        None => json(&output),
    }
}

/// Check every citation in `source` once. For editors only.
#[wasm_bindgen]
pub fn lmd_check_citations(
    source: &str,
    offsets: &str,
    resolver: &Function,
) -> Result<String, String> {
    let offsets = Unit::parse(offsets)?.of(source);
    let host = Host::new(resolver);
    let mut checked: Vec<_> = super::check_citations(source, &host).collect();
    for c in &mut checked {
        offsets.span(&mut c.span);
    }
    host.finish(&checked)
}

/// Write a checked citation of a `{start, end}` range of `target_source`.
#[wasm_bindgen]
pub fn lmd_cite(
    address: &str,
    target_source: &str,
    span_json: &str,
    offsets: &str,
) -> Result<String, String> {
    Unit::parse(offsets)?
        .bytes(target_source, parse(span_json)?)
        .ok_or(CiteError::InvalidSpan)
        .and_then(|span| super::cite(address, target_source, span))
        .map_err(|e| match e {
            CiteError::InvalidSpan => "invalidSpan".into(),
            CiteError::InvalidAddress => "invalidAddress".into(),
        })
}

/// Recognize a complete AKB address. Returns `null` for any other address.
#[wasm_bindgen]
pub fn lmd_akb_pin(address: &str) -> Result<String, String> {
    json(&citations::pin(address))
}

/// Find the single current record for a subject in an authorized snapshot.
#[wasm_bindgen]
pub fn lmd_lookup_subject(
    records_json: &str,
    subject: &str,
    scope: &str,
) -> Result<String, String> {
    let input: Vec<SubjectInput> = parse(records_json)?;
    let records: Vec<_> = input
        .iter()
        .map(|r| SubjectRecord {
            subject: &r.subject,
            scope: &r.scope,
            address: &r.address,
            target: &r.target,
        })
        .collect();
    json(&super::lookup_subject(&records, subject, scope))
}

/// Unfiltered authoring map of `[address, source]` pairs, as plain text.
#[wasm_bindgen]
pub fn lmd_map(docs_json: &str, token_budget: usize) -> Result<String, String> {
    let docs: Docs = parse(docs_json)?;
    Ok(super::map(&borrowed(&docs), token_budget))
}

/// Map with every reference checked, in the same envelope as `lmd_expand`.
#[wasm_bindgen]
pub fn lmd_reader_map(
    docs_json: &str,
    token_budget: usize,
    resolver: &Function,
) -> Result<String, String> {
    let docs: Docs = parse(docs_json)?;
    let host = Host::new(resolver);
    let mut result = super::reader_map(&borrowed(&docs), token_budget, &host);
    let diagnostics = std::mem::take(&mut result.diagnostics);
    host.finish(&Reader {
        result,
        diagnostics,
    })
}

/// Unfiltered authoring graph of `[address, source]` pairs.
#[wasm_bindgen]
pub fn lmd_graph(docs_json: &str, offsets: &str) -> Result<String, String> {
    let unit = Unit::parse(offsets)?;
    let docs: Docs = parse(docs_json)?;
    let mut graph = super::graph(&borrowed(&docs));
    let tables: BTreeMap<_, _> = docs
        .iter()
        .map(|(address, source)| (address.as_str(), unit.of(source)))
        .collect();
    for edge in &mut graph.edges {
        if let Some(offsets) = tables.get(edge.from) {
            offsets.span(&mut edge.span);
        }
    }
    json(&graph)
}

/// Graph with every reference checked. Spans are UTF-8 bytes of the redacted
/// sources, which are not returned.
#[wasm_bindgen]
pub fn lmd_reader_graph(docs_json: &str, resolver: &Function) -> Result<String, String> {
    let docs: Docs = parse(docs_json)?;
    let host = Host::new(resolver);
    let graph = super::reader_graph(&borrowed(&docs), &host);
    host.finish(&graph)
}

/// Read a map address verbatim. Returns `undefined` when it does not exist.
#[wasm_bindgen]
pub fn lmd_read(docs_json: &str, address: &str) -> Result<Option<String>, String> {
    let docs: Docs = parse(docs_json)?;
    Ok(super::read(&borrowed(&docs), address).map(str::to_owned))
}

/// Replace a section. With an ID map, also carry its IDs over the edit.
#[wasm_bindgen]
pub fn lmd_edit_section(
    source: &str,
    section_id: &str,
    new_text: &str,
    expected_sha256: &str,
    ids_json: Option<String>,
    offsets: &str,
) -> Result<String, String> {
    let unit = Unit::parse(offsets)?;
    match id_map(ids_json)? {
        Some(ids) => edited(
            source,
            unit,
            ids.edit_section(source, section_id, new_text, expected_sha256),
        ),
        None => edited(
            source,
            unit,
            super::edit_section(source, section_id, new_text, expected_sha256),
        ),
    }
}

/// Replace a block by its scanned ID or, with an ID map, by its caller ID.
#[wasm_bindgen]
pub fn lmd_edit_block(
    source: &str,
    block_id: &str,
    new_text: &str,
    expected_sha256: &str,
    ids_json: Option<String>,
    offsets: &str,
) -> Result<String, String> {
    let unit = Unit::parse(offsets)?;
    match id_map(ids_json)? {
        Some(ids) => edited(
            source,
            unit,
            ids.edit_block(source, block_id, new_text, expected_sha256),
        ),
        None => edited(
            source,
            unit,
            super::edit_block(source, block_id, new_text, expected_sha256),
        ),
    }
}

/// Replace the block that occupies exactly `span_json`.
#[wasm_bindgen]
pub fn lmd_edit_block_at(
    source: &str,
    span_json: &str,
    new_text: &str,
    expected_sha256: &str,
    offsets: &str,
) -> Result<String, String> {
    let unit = Unit::parse(offsets)?;
    let result = unit
        .bytes(source, parse(span_json)?)
        .ok_or(EditConflict::UnknownBlock)
        .and_then(|span| super::edit_block_at(source, span, new_text, expected_sha256));
    edited(source, unit, result)
}

/// Replace the local targets of one reference kind and scheme.
#[wasm_bindgen]
pub fn lmd_rewrite_references(
    source: &str,
    input_json: &str,
    ids_json: Option<String>,
    offsets: &str,
) -> Result<String, String> {
    let unit = Unit::parse(offsets)?;
    let input: RewriteInput = parse(input_json)?;
    let (kind, scheme) = (input.kind, input.scheme.as_deref());
    match id_map(ids_json)? {
        Some(ids) => edited(
            source,
            unit,
            ids.rewrite_references_in(source, kind, scheme, &input.mapping),
        ),
        None => edited(
            source,
            unit,
            super::rewrite_references_in(source, kind, scheme, &input.mapping),
        ),
    }
}

/// Import a revision as leaves. The map needs an ID for every block.
#[wasm_bindgen]
pub fn lmd_leaves(source: &str, ids_json: &str) -> Result<String, String> {
    outcome(super::leaves(source, &parse(ids_json)?))
}

/// Create a record leaf from a JSON object.
#[wasm_bindgen]
pub fn lmd_record_leaf(id: &str, fields_json: &str) -> Result<String, String> {
    let fields: Map<String, Value> = parse(fields_json)?;
    json(&Leaf::record(id.into(), fields))
}

/// Concatenate leaves into Markdown.
#[wasm_bindgen]
pub fn lmd_human_view(leaves_json: &str) -> Result<String, String> {
    Ok(super::human_view(&verified(parse(leaves_json)?)?))
}

/// Emit the agent view of `{leaves}`, or of `{source, ids}` without a
/// round trip of the leaves through JavaScript numbers.
#[wasm_bindgen]
pub fn lmd_agent_view(input_json: &str, options_json: &str) -> Result<String, String> {
    let options: AgentInput = parse(options_json)?;
    let leaves = match parse(input_json)? {
        AgentSource::Leaves { leaves } => verified(leaves)?,
        AgentSource::Source { source, ids } => match super::leaves(&source, &ids) {
            Ok(leaves) => leaves,
            Err(conflict) => return outcome::<String>(Err(conflict)),
        },
    };
    let leaf_ids: Option<Vec<&str>> = options
        .leaf_ids
        .as_ref()
        .map(|ids| ids.iter().map(String::as_str).collect());
    outcome(super::agent_view(
        &leaves,
        AgentViewOptions {
            leaf_ids: leaf_ids.as_deref(),
            section: options.section.as_deref(),
            cursor: options.cursor,
            max_bytes: options.max_bytes,
            max_tokens: options.max_tokens,
        },
    ))
}

/// Apply an edited agent view to the revision it was made from.
#[wasm_bindgen]
pub fn lmd_from_agent_view(
    base_source: &str,
    ids_json: &str,
    edited_view: &str,
    offsets: &str,
) -> Result<String, String> {
    let unit = Unit::parse(offsets)?;
    let ids: BlockIdMap = parse(ids_json)?;
    edited(
        base_source,
        unit,
        super::from_agent_view(base_source, &ids, edited_view),
    )
}

type Docs = Vec<(String, String)>;

#[derive(Deserialize)]
struct Document {
    text: String,
    address: String,
    hash: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct RenderInput {
    embed_url_template: Option<String>,
    base_url: Option<String>,
    max_bytes: Option<usize>,
    toc: bool,
}

#[derive(Deserialize)]
struct SubjectInput {
    subject: String,
    scope: String,
    address: String,
    target: CitationTarget,
}

#[derive(Deserialize)]
struct RewriteInput {
    mapping: BTreeMap<String, String>,
    kind: ReferenceKind,
    scheme: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct AgentInput {
    leaf_ids: Option<Vec<String>>,
    section: Option<String>,
    cursor: usize,
    max_bytes: Option<usize>,
    max_tokens: Option<usize>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AgentSource {
    Leaves { leaves: Vec<Leaf> },
    Source { source: String, ids: BlockIdMap },
}

/// Diagnostics name withheld references, so they never join the result.
#[derive(Serialize)]
struct Reader<T> {
    result: T,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Serialize)]
struct Outcome<T> {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conflict: Option<EditConflict>,
}

/// What a host needs to find and authorize a target. Source offsets are left
/// out because the reference can come from an embedded document.
#[derive(Serialize)]
struct Request<'a> {
    kind: ReferenceKind,
    address: &'a str,
    scheme: Option<&'a str>,
    target: &'a str,
    revision: Option<&'a str>,
    fragment: Option<&'a str>,
    view: Option<&'a str>,
    relation: Option<&'a str>,
}

/// Calls the host with a method name and a JSON request, for a JSON answer.
/// After the first failure every lookup is refused and the call returns it.
struct Host<'a> {
    call: &'a Function,
    error: RefCell<Option<String>>,
}

impl<'a> Host<'a> {
    fn new(call: &'a Function) -> Self {
        Self {
            call,
            error: RefCell::default(),
        }
    }

    fn ask<T: DeserializeOwned>(&self, method: &str, r: &Reference<'_>) -> Option<T> {
        if self.error.borrow().is_some() {
            return None;
        }
        self.request(method, r).unwrap_or_else(|e| {
            *self.error.borrow_mut() = Some(format!("{method}: {e}"));
            None
        })
    }

    fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        r: &Reference<'_>,
    ) -> Result<Option<T>, String> {
        let request = json(&Request {
            kind: r.kind,
            address: r.address,
            scheme: r.scheme,
            target: r.target,
            revision: r.revision,
            fragment: r.fragment,
            view: r.view,
            relation: r.relation,
        })?;
        let answer = self
            .call
            .call2(&JsValue::NULL, &method.into(), &request.into())
            .map_err(|_| "the resolver threw")?;
        if answer.is_null() || answer.is_undefined() {
            return Ok(None);
        }
        parse(&answer.as_string().ok_or("the answer is not JSON")?)
    }

    fn finish(&self, output: &impl Serialize) -> Result<String, String> {
        match self.error.borrow().as_ref() {
            Some(error) => Err(error.clone()),
            None => json(output),
        }
    }
}

impl Resolver for Host<'_> {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution {
        self.ask("resolve", reference)
            .map_or(Resolution::Missing, |doc: Document| Resolution::Found {
                text: doc.text,
                address: doc.address,
                hash: doc.hash,
            })
    }

    fn resolve_citation(&self, reference: &Reference<'_>) -> Option<CitationTarget> {
        self.ask("resolveCitation", reference)
    }

    fn resolve_digest(&self, reference: &Reference<'_>) -> Option<DigestTarget> {
        self.ask("resolveDigest", reference)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Unit {
    Utf8,
    Utf16,
}

impl Unit {
    fn parse(unit: &str) -> Result<Self, String> {
        match unit {
            "utf8" => Ok(Self::Utf8),
            "utf16" => Ok(Self::Utf16),
            _ => Err(format!("offsets must be utf8 or utf16, not {unit:?}")),
        }
    }

    fn of(self, source: &str) -> Offsets {
        match self {
            Self::Utf8 => Offsets::default(),
            Self::Utf16 => Offsets::utf16(source),
        }
    }

    /// Convert a caller's span to bytes. Offsets inside a character have none.
    fn bytes(self, source: &str, span: Span) -> Option<Span> {
        if self == Self::Utf8 {
            return Some(span);
        }
        let byte = |offset| {
            let mut units = 0;
            for (at, c) in source.char_indices() {
                if units >= offset {
                    return (units == offset).then_some(at);
                }
                units += c.len_utf16();
            }
            (units == offset).then_some(source.len())
        };
        Some(byte(span.start)?..byte(span.end)?)
    }
}

/// Old spans index the source before the edit, new spans the edited source.
trait Edited {
    fn convert(&mut self, before: &Offsets, unit: Unit);
}

impl Edited for SectionEdit {
    fn convert(&mut self, before: &Offsets, unit: Unit) {
        before.span(&mut self.old_span);
        unit.of(&self.source).span(&mut self.new_span);
    }
}

impl Edited for Rewrite {
    fn convert(&mut self, before: &Offsets, unit: Unit) {
        let after = unit.of(&self.source);
        for change in &mut self.changes {
            before.span(&mut change.old_span);
            after.span(&mut change.new_span);
        }
    }
}

/// The preserved map stays in bytes, ready to be passed back in.
impl<T: Edited> Edited for TrackedEdit<T> {
    fn convert(&mut self, before: &Offsets, unit: Unit) {
        self.edit.convert(before, unit);
    }
}

fn edited<T: Edited + Serialize>(
    source: &str,
    unit: Unit,
    mut result: Result<T, EditConflict>,
) -> Result<String, String> {
    let before = unit.of(source);
    match &mut result {
        Ok(edit) => edit.convert(&before, unit),
        Err(EditConflict::InvalidTarget { span }) => before.span(span),
        Err(_) => {}
    }
    outcome(result)
}

fn outcome<T: Serialize>(result: Result<T, EditConflict>) -> Result<String, String> {
    let ok = result.is_ok();
    let (value, conflict) = match result {
        Ok(value) => (Some(value), None),
        Err(conflict) => (None, Some(conflict)),
    };
    json(&Outcome {
        ok,
        value,
        conflict,
    })
}

/// JavaScript turns `1.0` into `1` and rounds large integers. Refuse a leaf
/// whose content no longer has the bytes that its hash and guard promise.
fn verified(leaves: Vec<Leaf>) -> Result<Vec<Leaf>, String> {
    match leaves
        .iter()
        .find(|leaf| crate::hash_content(&leaf.markdown()) != leaf.sha256)
    {
        Some(leaf) => Err(format!("leaf {:?} does not match its sha256", leaf.id)),
        None => Ok(leaves),
    }
}

fn id_map(ids_json: Option<String>) -> Result<Option<BlockIdMap>, String> {
    ids_json.map(|ids| parse(&ids)).transpose()
}

fn borrowed(docs: &[(String, String)]) -> Vec<(&str, &str)> {
    docs.iter()
        .map(|(address, source)| (address.as_str(), source.as_str()))
        .collect()
}

fn parse<T: DeserializeOwned>(input: &str) -> Result<T, String> {
    serde_json::from_str(input).map_err(|e| e.to_string())
}

fn json(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn value(result: Result<String, String>) -> Value {
        serde_json::from_str(&result.unwrap()).unwrap()
    }

    #[test]
    fn utf16_spans_go_in_and_out_of_edits() {
        let source = "🍎 é\n\n🐋 x\n";
        let doc = value(lmd_scan(source, "utf16"));
        let block = &doc["blocks"][2];
        assert_eq!(block["span"], json!({"start": 6, "end": 11}));
        let sha = block["sha256"].as_str().unwrap();
        let span = block["span"].to_string();
        let result = value(lmd_edit_block_at(source, &span, "中\n", sha, "utf16"));
        assert_eq!(result["value"]["source"], "🍎 é\n\n中\n");
        assert_eq!(result["value"]["oldSpan"], block["span"]);
        assert_eq!(result["value"]["newSpan"], json!({"start": 6, "end": 8}));
        // An offset inside a surrogate pair cannot name a block.
        let split = r#"{"start":7,"end":11}"#;
        let result = value(lmd_edit_block_at(source, split, "", sha, "utf16"));
        assert_eq!(result["conflict"]["kind"], "unknownBlock");
        assert_eq!(result["ok"], false);
    }

    #[test]
    fn changed_leaves_are_refused() {
        let leaf = value(lmd_record_leaf("r", r#"{"n":1.0}"#));
        let text = lmd_human_view(&json!([leaf]).to_string()).unwrap();
        assert_eq!(text, ":::record\n{\"n\":1.0}\n:::\n");
        let mut rounded = leaf;
        rounded["value"]["n"] = json!(1);
        assert!(lmd_human_view(&json!([rounded]).to_string()).is_err());
        let input = json!({"leaves": [rounded]}).to_string();
        assert!(lmd_agent_view(&input, "{}").is_err());
    }

    #[test]
    fn a_null_section_title_is_refused() {
        let section = |title| {
            json!({"kind": "section", "address": "a", "id": "a", "text": "", "title": title,
                "state": {"kind": "replaced", "successor": "b"}})
            .to_string()
        };
        assert!(parse::<DigestTarget>(&section(json!(""))).is_ok());
        assert!(parse::<DigestTarget>(&section(Value::Null)).is_err());
    }

    #[test]
    fn malformed_input_is_an_error() {
        assert!(lmd_scan("", "bytes").is_err());
        assert!(lmd_map("{}", 1).is_err());
        assert!(lmd_graph(r#"[["a"]]"#, "utf8").is_err());
        assert!(lmd_leaves("", "{}").is_err());
        assert!(lmd_agent_view(r#"{"leaves":[]}"#, r#"{"maxByte":1}"#).is_err());
    }
}
