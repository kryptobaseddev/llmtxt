//! Optional reader-boundary scenarios. Only setup and documents reach the host.
use llmtxt_core::{hash_blob, hash_content, lmd::*};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{cell::RefCell, collections::HashSet, env, fs, io};

const DIGEST: &str = "e37c19d19d26700db6dcc0921541f810a01253b0ee96e90614b44cd109fbcaf3";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    version: u32,
    synthetic: bool,
    baseline_sha256: String,
    documents: Vec<Document>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    doc_uid: String,
    version_uid: String,
    addresses: Vec<String>,
    body: String,
    source_sha256: String,
    access: String,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    source: Input,
    setup: Setup,
    expect: Value,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Input {
    Literal(String),
    Repeat {
        repeat: String,
        separator: String,
        count: usize,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Setup {
    #[serde(default)]
    allow: Vec<String>,
    after_load: Option<String>,
    verified_outer_version: Option<String>,
    start_byte: Option<usize>,
    end_byte: Option<usize>,
    passage_sha256: Option<String>,
}

struct Host<'a> {
    docs: &'a [Document],
    setup: &'a Setup,
    missing: bool,
    calls: RefCell<Vec<Option<&'a str>>>,
}

impl<'a> Host<'a> {
    fn load(&self, r: &Reference<'_>) -> Option<&Document> {
        let mut calls = self.calls.borrow_mut();
        let found = self.docs.iter().find(|d| {
            let shared = self.setup.after_load.is_some() && d.addresses.len() > 1;
            let allowed = d.access == "allow" || self.setup.allow.contains(&d.doc_uid);
            if self.missing && (!allowed || shared) {
                return false;
            }
            // Both alias loads and the first delivery probe succeed.
            let revoked = shared
                && calls
                    .iter()
                    .flatten()
                    .filter(|v| **v == d.version_uid)
                    .count()
                    >= 3;
            d.addresses.iter().any(|a| a == r.address) && allowed && !revoked
        });
        calls.push(found.map(|d| d.version_uid.as_str()));
        found
    }
}

impl Resolver for Host<'_> {
    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        let Some(doc) = self.load(r) else {
            return Resolution::Missing;
        };
        Resolution::Found {
            text: doc.body.clone(),
            address: doc.addresses[0].clone(),
            hash: doc.source_sha256.clone(),
        }
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        let doc = self.load(r)?;
        let passage = r.passage.as_ref()?;
        let setup = self.setup;
        if setup.verified_outer_version.as_ref()? != &doc.version_uid
            || passage.bytes != (setup.start_byte?..setup.end_byte?)
            || passage.sha256 != setup.passage_sha256.as_deref()?
            || hash_content(doc.body.get(passage.bytes.clone())?) != passage.sha256
        {
            return None;
        }
        Some(CitationTarget {
            address: doc.addresses[0].clone(),
            text: doc.body.clone(),
            revision: r.revision?.into(),
            state: RevisionState::Current,
        })
    }
}

struct Run<'a> {
    text: Expanded,
    page: Rendered,
    graph: LinkGraph<'a>,
    map: Expanded,
    calls: [Vec<Option<&'a str>>; 4],
}

impl Run<'_> {
    fn visible(&self) -> Value {
        json!([self.text, self.page, self.graph, self.map])
    }
}

fn exercise<'a>(docs: &'a [Document], input: &'a str, setup: &'a Setup, missing: bool) -> Run<'a> {
    let hosts = std::array::from_fn(|_| Host {
        docs,
        setup,
        missing,
        calls: RefCell::default(),
    });
    let roots = [("root", input)];
    Run {
        text: expand(input, &hosts[0], Default::default()),
        page: render_html(
            input,
            RenderOptions {
                resolver: Some(&hosts[1]),
                include_toc: true,
                ..Default::default()
            },
        ),
        graph: reader_graph(&roots, &hosts[2]),
        map: reader_map(&roots, usize::MAX, &hosts[3]),
        calls: hosts.map(|host| host.calls.into_inner()),
    }
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn grade(docs: &[Document], case: &Case) -> Value {
    let source = match &case.source {
        Input::Literal(s) => s.clone(),
        Input::Repeat {
            repeat,
            separator,
            count,
        } => vec![repeat.as_str(); *count].join(separator),
    };
    let run = exercise(docs, &source, &case.setup, false);
    let expect = &case.expect;
    let mut failures = Vec::new();
    let mut check = |ok: bool, reason| {
        if !ok {
            failures.push(reason)
        }
    };
    let visible = run.visible();
    let serialized = visible.to_string();
    let html = &run.page.html;
    let text = &run.text.text;
    let nav = html.matches("data-target=").count();
    let edges = run.graph.edges.len();
    let sources = &run.text.sources;
    let limited = [
        run.text.incomplete.is_some(),
        run.page.incomplete.is_some(),
        run.graph.truncated,
        run.map.incomplete.is_some(),
    ];
    let any_limit = limited.contains(&true);
    if expect["compareMissing"] == true {
        check(
            visible == exercise(docs, &source, &case.setup, true).visible(),
            "missing comparison",
        );
    }
    for hidden in strings(&expect["absent"]) {
        check(!serialized.contains(hidden), "restricted output");
    }
    for field in ["title", "summary"] {
        if let Some(value) = expect.get(field) {
            check(visible[1][field] == *value, "metadata");
        }
    }
    for value in strings(&expect["textIncludes"]) {
        check(
            text.contains(value) && html.contains(value),
            "visible content",
        );
    }
    if let Some(value) = expect["textExact"].as_str() {
        check(text == value && html.contains(value.trim()), "passage");
    }
    if let Some(id) = expect["source"].as_str() {
        // The host binds the version. The reader can verify only the delivered bytes.
        check(
            docs.iter().any(|d| {
                let view = expect["textExact"].as_str().unwrap_or(&d.body);
                d.version_uid == id
                    && run
                        .calls
                        .iter()
                        .all(|calls| calls.iter().filter(|v| **v == Some(id)).count() == 2)
                    && matches!(sources.as_slice(), [s]
                        if s.address == d.addresses[0] && s.hash == hash_content(view))
                    && (view == d.body || !serialized.contains(&d.source_sha256))
            }),
            "source binding",
        );
    }
    if expect["withholdPassage"] == true {
        check(text == "…" && html.trim() == "<p>…</p>", "unsafe passage");
    }
    if expect["noPassageMetadata"] == true {
        check(
            sources.is_empty()
                && edges == 0
                && !serialized.contains("passage")
                && !serialized.contains(case.setup.passage_sha256.as_deref().unwrap_or_default()),
            "passage metadata",
        );
    }
    if expect["noNavigation"] == true {
        check(
            nav == 0 && edges == 0 && !html.contains("<a "),
            "unexpected navigation",
        );
    }
    if let Some(target) = expect["noDerivedTarget"].as_str() {
        check(
            !html.contains(&format!("data-target=\"{target}\"")),
            "derived target",
        );
    }
    if let Some(count) = expect["edgeCount"].as_u64() {
        check(nav == count as usize && edges == nav, "navigation count");
    }
    for address in strings(&expect["navigation"]) {
        let target = address.trim_start_matches(['@', '#']);
        check(
            html.contains(&format!("data-target=\"{target}\""))
                && run.graph.edges.iter().any(|e| e.to == address),
            "authorized navigation",
        );
    }
    if let Some(copies) = expect["bodyCopies"].as_object() {
        for (body, count) in copies {
            check(
                text.matches(body).count() == *count && html.matches(body).count() == *count,
                "body copies",
            );
        }
    }
    for id in strings(&expect["noProvenance"]) {
        check(
            docs.iter().any(|d| {
                d.version_uid == id
                    && !sources.iter().any(|s| d.addresses.contains(&s.address))
                    && !serialized.contains(id)
                    && !serialized.contains(&d.source_sha256)
            }),
            "revoked provenance",
        );
    }
    if let Some(complete) = expect.get("complete") {
        let bound = complete["allBoundTo"].as_str();
        let n = complete["navigationCount"].as_u64().unwrap_or_default() as usize;
        check(
            run.calls
                .iter()
                .all(|calls| calls.len() == 2 * nav && calls.iter().all(|v| *v == bound)),
            "capacity binding",
        );
        check(
            edges == nav && !html.contains('…') && !text.contains('…'),
            "capacity denial",
        );
        if any_limit {
            check(
                expect.get("onLimit").is_some()
                    && limited.iter().all(|x| *x)
                    && [run.text.incomplete, run.page.incomplete, run.map.incomplete]
                        .iter()
                        .all(|code| *code == Some(DiagnosticCode::ResolutionLimit))
                    && text.contains("incomplete")
                    && html.contains("incomplete")
                    && nav < n,
                "implicit truncation",
            );
        } else {
            check(
                nav == n && complete["edgeCount"] == edges && text == &source,
                "incomplete retrieval",
            );
        }
    } else {
        check(!any_limit, "unexpected limit");
    }
    let status = if !failures.is_empty() {
        "fail"
    } else if any_limit {
        "explicitLimit"
    } else {
        "pass"
    };
    let mut routes = json!({"hostPreviews":{"status":"unsupported"}});
    for (i, name) in ["expand", "renderHtml", "readerGraph", "readerMap"]
        .iter()
        .enumerate()
    {
        let route_status = if !failures.is_empty() {
            "seeDisagreements"
        } else if limited[i] {
            "explicitLimit"
        } else {
            "pass"
        };
        routes[*name] = json!({"calls":run.calls[i].len(), "status":route_status});
    }
    json!({"id":case.id,"moduleStatus":status,"routes":routes,"disagreements":failures,
        "navigation":nav,"edges":edges,"sources":sources.len()})
}

pub(super) fn run() -> Result<(), &'static str> {
    let Some(path) = env::var_os("LLMTXT_AKB_BOUNDARIES_FIXTURE") else {
        eprintln!("SKIPPED akb_boundaries: LLMTXT_AKB_BOUNDARIES_FIXTURE is unset");
        return Ok(());
    };
    let raw = fs::read(path).map_err(|_| "could not read supplied boundary fixture")?;
    if hash_blob(&raw) != DIGEST {
        return Err("boundary fixture SHA-256 mismatch");
    }
    let f: Fixture = serde_json::from_slice(&raw).map_err(|_| "malformed boundary fixture")?;
    let mut ids = HashSet::new();
    if !f.synthetic
        || f.version != 1
        || f.baseline_sha256 != super::DIGEST
        || f.cases.len() != 17
        || !f.cases.iter().all(|c| ids.insert(&c.id))
        || !f
            .documents
            .iter()
            .all(|d| !d.addresses.is_empty() && hash_content(&d.body) == d.source_sha256)
    {
        return Err("invalid boundary fixture");
    }
    let cases: Vec<_> = f
        .cases
        .iter()
        .map(|case| grade(&f.documents, case))
        .collect();
    let count = |status| cases.iter().filter(|c| c["moduleStatus"] == status).count();
    let failed = count("fail");
    let report = json!({
        "moduleRevision":super::revision(&["log","-1","--format=%H","--","src/lmd"])?,
        "testRevision":super::revision(&["rev-parse","HEAD"])?,
        "fixtureSha256":DIGEST, "cases":cases,
        "summary":{"moduleOnly":{"pass":count("pass"),"explicitLimit":count("explicitLimit"),"fail":failed},
                   "hostPreviews":{"unsupported":cases.len()}}
    });
    serde_json::to_writer_pretty(io::stdout().lock(), &report)
        .map_err(|_| "boundary receipt write failed")?;
    println!();
    if failed != 0 {
        return Err("inspect private boundary disagreements");
    }
    Ok(())
}
