//! JSON bindings for JavaScript hosts. Strings cross the boundary, and an async
//! host answers the `missing` list instead of supplying a resolver callback.
use super::{
    ExpandOptions, LmdDoc, Reference, ReferenceKind, RenderOptions, Resolution, Resolver, Span,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use wasm_bindgen::prelude::*;

/// Scan `source` and return the `LmdDoc` as JSON. `offsets` selects `utf8`
/// bytes or `utf16` code units for every span.
#[wasm_bindgen]
pub fn lmd_scan(source: &str, offsets: &str) -> Result<String, String> {
    let offsets = Offsets::new(source, offsets)?;
    let mut doc = super::scan(source);
    offsets.convert(doc_spans(&mut doc));
    json(&doc)
}

/// Report hidden characters as a JSON array of diagnostics.
#[wasm_bindgen]
pub fn lmd_lint(source: &str, offsets: &str) -> Result<String, String> {
    let offsets = Offsets::new(source, offsets)?;
    let mut diagnostics = super::lint(source);
    offsets.convert(diagnostics.iter_mut().map(|d| &mut d.span));
    json(&diagnostics)
}

/// Expand embeds from the `resolved` map in `options_json`. The result also
/// lists the `missing` references that the map did not mention.
#[wasm_bindgen]
pub fn lmd_expand(source: &str, options_json: &str) -> Result<String, String> {
    let input: ExpandInput = parse(options_json)?;
    let resolver = Supplied::new(input.resolved);
    let result = super::expand(source, &resolver, input.options);
    json(&WithMissing {
        result,
        missing: resolver.missing.into_inner(),
    })
}

/// Render an HTML fragment. Without a `resolved` map, references stay
/// unchecked and embeds are left for the host to load.
#[wasm_bindgen]
pub fn lmd_render_html(source: &str, options_json: &str) -> Result<String, String> {
    let input: RenderInput = parse(options_json)?;
    let resolver = input.resolved.map(Supplied::new);
    let result = super::render_html(
        source,
        RenderOptions {
            resolver: resolver.as_ref().map(|r| r as &dyn Resolver),
            embed_url_template: input.embed_url_template.as_deref(),
            base_url: input.base_url.as_deref(),
            include_toc: input.toc,
        },
    );
    json(&WithMissing {
        result,
        missing: resolver.map_or_else(BTreeSet::new, |r| r.missing.into_inner()),
    })
}

/// Build the corpus map from a JSON array of `[address, source]` pairs.
/// Returns plain text.
#[wasm_bindgen]
pub fn lmd_map(docs_json: &str, token_budget: usize) -> Result<String, String> {
    let docs: Vec<(String, String)> = parse(docs_json)?;
    Ok(super::map(&borrowed(&docs), token_budget))
}

/// Build the link graph from a JSON array of `[address, source]` pairs.
#[wasm_bindgen]
pub fn lmd_graph(docs_json: &str) -> Result<String, String> {
    let docs: Vec<(String, String)> = parse(docs_json)?;
    json(&super::graph(&borrowed(&docs)))
}

#[derive(Deserialize)]
struct Document {
    text: String,
    address: String,
    hash: String,
}

/// A null entry is known to be missing. An absent entry has not been fetched.
type Documents = BTreeMap<String, Option<Document>>;

#[derive(Default, Deserialize)]
#[serde(default)]
struct ExpandInput {
    resolved: Documents,
    #[serde(flatten)]
    options: ExpandOptions,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct RenderInput {
    resolved: Option<Documents>,
    embed_url_template: Option<String>,
    base_url: Option<String>,
    toc: bool,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct MissingReference {
    address: String,
    kind: ReferenceKind,
}

#[derive(Serialize)]
struct WithMissing<T> {
    #[serde(flatten)]
    result: T,
    missing: BTreeSet<MissingReference>,
}

struct Supplied {
    docs: Documents,
    missing: RefCell<BTreeSet<MissingReference>>,
}

impl Supplied {
    fn new(docs: Documents) -> Self {
        Self {
            docs,
            missing: RefCell::default(),
        }
    }
}

impl Resolver for Supplied {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution {
        match self.docs.get(reference.address) {
            Some(Some(doc)) => Resolution::Found {
                text: doc.text.clone(),
                address: doc.address.clone(),
                hash: doc.hash.clone(),
            },
            Some(None) => Resolution::Missing,
            None => {
                self.missing.borrow_mut().insert(MissingReference {
                    address: reference.address.to_owned(),
                    kind: reference.kind,
                });
                Resolution::Missing
            }
        }
    }
}

/// For each non-ASCII character, its end byte and the total number of bytes
/// so far in excess of UTF-16 code units. Empty when spans stay in UTF-8.
struct Offsets(Vec<(usize, usize)>);

impl Offsets {
    fn new(source: &str, unit: &str) -> Result<Self, String> {
        match unit {
            "utf8" => return Ok(Self(Vec::new())),
            "utf16" => {}
            _ => return Err(format!("offsets must be utf8 or utf16, not {unit:?}")),
        }
        let mut excess = 0;
        let ends = source
            .char_indices()
            .filter(|(_, c)| !c.is_ascii())
            .map(|(start, c)| {
                excess += c.len_utf8() - c.len_utf16();
                (start + c.len_utf8(), excess)
            });
        Ok(Self(ends.collect()))
    }

    fn convert<'s>(&self, spans: impl Iterator<Item = &'s mut Span>) {
        for span in spans {
            for offset in [&mut span.start, &mut span.end] {
                let passed = self.0.partition_point(|&(end, _)| end <= *offset);
                if let Some(&(_, excess)) = self.0[..passed].last() {
                    *offset -= excess;
                }
            }
        }
    }
}

fn doc_spans<'s>(doc: &'s mut LmdDoc<'_>) -> impl Iterator<Item = &'s mut Span> {
    let sections = doc.sections.iter_mut().map(|n| &mut n.span);
    let headings = doc.headings.iter_mut().map(|n| &mut n.span);
    let references = doc.references.iter_mut().map(|n| &mut n.span);
    let blocks = doc.block_ids.iter_mut();
    let components = doc.components.iter_mut();
    doc.frontmatter
        .iter_mut()
        .chain(&mut doc.first_paragraph)
        .chain(sections)
        .chain(headings)
        .chain(references)
        .chain(blocks.flat_map(|n| [&mut n.span, &mut n.block]))
        .chain(components.flat_map(|n| [&mut n.span, &mut n.body]))
}

fn borrowed(docs: &[(String, String)]) -> Vec<(&str, &str)> {
    docs.iter()
        .map(|(address, source)| (address.as_str(), source.as_str()))
        .collect()
}

fn parse<'a, T: Deserialize<'a>>(input: &'a str) -> Result<T, String> {
    serde_json::from_str(input).map_err(|e| e.to_string())
}

fn json(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn utf16_converts_every_span() {
        let source = "---\ntitle: é\n---\nintro 🍎 ^b\n\n## 🐋 S\n:::note\n[[a]] 中 @x\n:::\n";
        let units: Vec<u16> = source.encode_utf16().collect();
        fn spans(value: &Value, out: &mut Vec<(usize, usize)>) {
            match value {
                Value::Object(map) => {
                    if let (Some(start), Some(end)) = (map.get("start"), map.get("end")) {
                        out.push((
                            start.as_u64().unwrap() as usize,
                            end.as_u64().unwrap() as usize,
                        ));
                    }
                    map.values().for_each(|v| spans(v, out));
                }
                Value::Array(items) => items.iter().for_each(|v| spans(v, out)),
                _ => {}
            }
        }
        let [bytes, code_units] = ["utf8", "utf16"].map(|unit| {
            let mut out = Vec::new();
            spans(
                &serde_json::from_str(&lmd_scan(source, unit).unwrap()).unwrap(),
                &mut out,
            );
            out
        });
        assert_eq!(bytes.len(), code_units.len());
        // Frontmatter, paragraph, two sections, a heading, two references, a
        // block id with its block, and a component with its body.
        assert_eq!(bytes.len(), 11);
        for (b, u) in bytes.into_iter().zip(code_units) {
            assert_eq!(
                source[b.0..b.1],
                String::from_utf16(&units[u.0..u.1]).unwrap()
            );
        }
        assert!(lmd_scan(source, "bytes").is_err());
    }

    #[test]
    fn unfetched_references_are_missing_and_never_resolved() {
        let run = |options: &str| -> Value {
            serde_json::from_str(&lmd_expand("![[a]] ![[b]]", options).unwrap()).unwrap()
        };
        let result = run(r#"{"resolved":{"b":null}}"#);
        assert_eq!(result["text"], "![[a]] ![[b]]");
        assert_eq!(result["diagnostics"].as_array().unwrap().len(), 2);
        assert_eq!(
            result["missing"],
            serde_json::json!([{"address": "a", "kind": "embed"}])
        );
        let a = r#"{"text":"A","address":"a","hash":"h"}"#;
        let result = run(&format!(r#"{{"resolved":{{"a":{a},"b":null}}}}"#));
        assert_eq!(result["text"], "A ![[b]]");
        assert_eq!(result["missing"], serde_json::json!([]));
        let result = run(&format!(r#"{{"resolved":{{"a":{a}}},"maxDepth":0}}"#));
        assert_eq!(result["diagnostics"][0]["code"], "depthLimit");
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert!(lmd_expand("", "[").is_err());
        assert!(lmd_expand("", r#"{"maxDepth":256}"#).is_err());
        assert!(lmd_render_html("", r#"{"maxDepth":1}"#).is_err());
        assert!(lmd_map("{}", 1).is_err());
        assert!(lmd_graph(r#"[["a"]]"#).is_err());
    }
}
