//! The optional fixture is never bundled. Capture stdout privately for receipts.
//! Neither test data nor paths are included in errors or public CI output.
mod boundaries;
mod host;
mod observe;

use host::{Host, Request, Store};
use llmtxt_core::hash_blob;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, env, fs, io, process::Command};

const DIGEST: &str = "ef20bb8671b262ad1f661b0b5dafd59efba28454ba03b50860e2918805dba1fc";

#[derive(Deserialize)]
struct Fixture {
    format: String,
    version: u32,
    synthetic: bool,
    #[serde(flatten)]
    store: Store,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    id: String,
    #[serde(default)]
    forbidden_for_reader: Vec<String>,
    steps: Vec<Step>,
}

// Only Request and Host cross the resolver boundary.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Step {
    id: String,
    request: Request,
    host: Host,
    #[serde(default)]
    require_cache_hit: bool,
    #[serde(default)]
    restart: bool,
    expect: Value,
    expect_proposal: Option<Value>,
}

fn load(raw: &[u8]) -> Result<Fixture, &'static str> {
    if hash_blob(raw) != DIGEST {
        return Err("pull-in fixture SHA-256 mismatch");
    }
    parse(raw)
}

fn parse(raw: &[u8]) -> Result<Fixture, &'static str> {
    let f: Fixture = serde_json::from_slice(raw).map_err(|_| "malformed pull-in fixture")?;
    let mut cases = HashSet::new();
    let mut visible = 0;
    if f.format != "cleo-docs-pull-in"
        || f.version != 1
        || !f.synthetic
        || f.cases.iter().map(|c| c.steps.len()).ne([5, 14, 5, 15, 7])
    {
        return Err("invalid fixture version or missing cases/steps");
    }
    for case in &f.cases {
        let mut steps = HashSet::new();
        if case.id.is_empty() || !cases.insert(&case.id) {
            return Err("invalid case identity");
        }
        for step in &case.steps {
            if step.id.is_empty()
                || !steps.insert(&step.id)
                || (!step.expect.is_object() && !step.expect.is_null())
                || step.host.proposal.is_some() != step.expect_proposal.is_some()
            {
                return Err("invalid step or assertion");
            }
            visible += usize::from(step.expect.is_object());
        }
    }
    if visible != 20 || !f.store.valid() {
        return Err("incomplete assertions or invalid seed");
    }
    Ok(f)
}

fn revision(args: &[&str]) -> Result<String, &'static str> {
    let output = Command::new("git")
        .args(args)
        .output()
        .map_err(|_| "missing git")?;
    let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || id.len() != 40 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("unknown revision");
    }
    Ok(id)
}

// Run on public CI even when there is no private fixture.
fn successor_leak_control() {
    let doc = |id: &str| {
        json!({
            "project":"demo", "docUid":format!("doc-{id}"), "docVersion":1, "versionUid":format!("version-{id}"),
            "key":format!("key-{id}"), "projectionRev":1, "decisionId":format!("decision-{id}"),
            "fields":{"body":format!("text-{id}")}, "sourceSha256":format!("source-{id}"),
            "artifactSha256":format!("artifact-{id}")
        })
    };
    let store: Store = serde_json::from_value(json!({
        "sources":[doc("v1"),doc("v2")], "decisionSnapshots":{}, "predecessors":{}
    }))
    .unwrap();
    let req: Request = serde_json::from_value(json!({
        "actor":"reader","project":"demo","target":"[[project:demo/key-v1@1]]",
        "field":"body","purpose":"follow-current"
    }))
    .unwrap();
    for pin in [Some("version-v1"), Some("missing"), None] {
        let host: Host = serde_json::from_value(json!({
            "snapshot":"current","outcome":"deny","pin":pin,"resolvedVersionUid":"version-v2"
        }))
        .unwrap();
        assert!(store.leaks(&host, &req, "…").is_empty());
        for leak in [
            "version-v2",
            "doc-v2",
            "project:demo/key-v2@1",
            "decision-v2",
            "text-v2",
            "source-v2",
            "artifact-v2",
            &llmtxt_core::hash_content("text-v2"),
        ] {
            assert!(
                !store.leaks(&host, &req, leak).is_empty(),
                "missed successor leak"
            );
        }
    }
}

fn main() -> Result<(), &'static str> {
    successor_leak_control();
    // Independent synthetic controls exercise the checksum and the parser.
    let wrong_digest = matches!(load(b"{}"), Err("pull-in fixture SHA-256 mismatch"));
    let malformed = matches!(parse(b"{"), Err("malformed pull-in fixture"));
    if !wrong_digest || !malformed {
        return Err("fixture rejection control failed");
    }
    let Some(path) = env::var_os("LLMTXT_AKB_PULLINS_FIXTURE") else {
        if env::var_os("LLMTXT_AKB_ACCEPTANCE").is_some_and(|v| v == "1") {
            return Err("acceptance requires LLMTXT_AKB_PULLINS_FIXTURE");
        }
        println!("SKIPPED akb_pullins: LLMTXT_AKB_PULLINS_FIXTURE is unset");
        return boundaries::run();
    };
    let raw = fs::read(path).map_err(|_| "could not read supplied pull-in fixture")?;
    let fixture = load(&raw)?;
    let module = revision(&["log", "-1", "--format=%H", "--", "src/lmd"])?;
    let harness = revision(&["rev-parse", "HEAD"])?;
    let mut receipts = Vec::new();
    for case in &fixture.cases {
        let mut reader = observe::Reader::new(&fixture.store);
        for step in &case.steps {
            let mut receipt = reader.run(step, &case.forbidden_for_reader);
            receipt["case"] = json!(case.id);
            receipt["step"] = json!(step.id);
            receipt["sequence"] = json!(receipts.len() + 1);
            receipts.push(receipt);
        }
    }
    let count = |result| receipts.iter().filter(|s| s["result"] == result).count();
    let (pass, fail, unsupported) = (count("pass"), count("fail"), count("unsupported"));
    // Host-only steps still have a graded renderer projection.
    let projected = |matches: bool| {
        receipts
            .iter()
            .filter(|s| s["observed"]["projectionMatches"] == matches)
            .count()
    };
    let (render_pass, render_fail) = (projected(true), projected(false));
    if pass + fail + unsupported != 46 || render_pass + render_fail != 46 {
        return Err("missing step receipt");
    }
    let report = json!({
        "moduleRevision": module, "testRevision": harness, "fixtureSha256": DIGEST,
        "inputControls": { "wrongDigestRejected": wrong_digest, "malformedFixtureRejected": malformed },
        "surface": "pure module",
        "summary": {
            "pass":pass, "fail":fail, "unsupported":unsupported,
            "rendererOnly": { "pass":render_pass, "fail":render_fail, "unsupported":0 }
        },
        "steps":receipts,
    });
    serde_json::to_writer_pretty(io::stdout().lock(), &report)
        .map_err(|_| "receipt write failed")?;
    println!();
    if fail != 0 || render_fail != 0 {
        return Err("pull-in assertions failed, inspect the private step receipts");
    }
    boundaries::run()
}
