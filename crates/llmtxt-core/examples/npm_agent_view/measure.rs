use llmtxt_core::{hash_content, lmd::*};
use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;

pub const CONFIG: &str = "content/using-npm/config.md";

pub fn installed() -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for bin in env::split_paths(&path) {
        let npm = bin.join("npm");
        if !npm.is_file() {
            continue;
        }
        if let Ok(real) = npm.canonicalize()
            && let Some(root) = real.parent().and_then(|p| p.parent())
        {
            let doc = root.join("docs").join(CONFIG);
            if doc.is_file() {
                return Some(doc);
            }
        }
        for root in [
            "../lib/node_modules/npm",
            "node_modules/npm",
            "../share/nodejs/npm",
        ] {
            let doc = bin.join(root).join("docs").join(CONFIG);
            if doc.is_file() {
                return Some(doc);
            }
        }
    }
    None
}

struct Snapshot<'a> {
    source: &'a str,
    hash: &'a str,
}

impl Resolver for Snapshot<'_> {
    fn resolve(&self, _: &Reference<'_>) -> Resolution {
        Resolution::Missing
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        (r.target == "npm-config" && r.akb_pin() == Some(AkbPin::Digest(self.hash))).then(|| {
            CitationTarget {
                address: "npm-config".into(),
                revision: self.hash.to_owned(),
                text: self.source.to_owned(),
                state: RevisionState::Current,
            }
        })
    }
}

struct Fact {
    section: Span,
    evidence: Span,
    value: String,
}

// Preserve explicit empty defaults and every indented continuation.
fn default_item(section: &str) -> Option<(Span, String)> {
    let mut offset = 0;
    let mut lines = section.split_inclusive('\n');
    while let Some(line) = lines.next() {
        let start = offset;
        offset += line.len();
        if let Some(first) = line
            .strip_prefix("* Default:")
            .or_else(|| line.strip_prefix("- Default:"))
        {
            let mut value = first.trim().to_owned();
            for extra in lines.take_while(|s| s.starts_with("  ") || s.starts_with('\t')) {
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(extra.trim());
                offset += extra.len();
            }
            return Some((start..offset, value));
        }
    }
    None
}

fn formats(values: &BTreeMap<&str, &str>) -> Result<String, String> {
    let mut markdown = String::new();
    let mut yaml = String::new();
    let mut rows = String::from("option\tdefault\n");
    let mut records = Vec::new();
    for (&key, &value) in values {
        markdown.push_str(&format!("- `{key}`: {value}\n"));
        let key_json = serde_json::json!(key);
        let value_json = serde_json::json!(value);
        yaml.push_str(&format!("{key_json}: {value_json}\n"));
        if value.contains(['\n', '\t']) || key.contains(['\n', '\t']) {
            return Err("unescaped TSV field".into());
        }
        rows.push_str(&format!("{key}\t{value}\n"));
        records.push(Leaf::record(
            key.to_string(),
            [("default".to_string(), value_json)].into_iter().collect(),
        ));
    }
    let agent = agent_view(&records, Default::default()).map_err(|e| format!("{e:?}"))?;
    let base = human_view(&records);
    let blocks = scan(&base).blocks;
    let ids = BlockIdMap {
        base_sha256: hash_content(&base),
        blocks: records
            .iter()
            .zip(&blocks)
            .map(|(r, b)| (r.id.clone(), b.into()))
            .collect(),
    };
    let restored = from_agent_view(&base, &ids, &agent).map_err(|e| format!("{e:?}"))?;
    if restored.edit.source != base || blocks.len() != records.len() {
        return Err("record view changed an option or default".into());
    }
    let json = serde_json::to_string(values).map_err(|e| e.to_string())?;
    let mut report = String::from("format bytes estimated_tokens\n");
    for (name, data) in [
        ("Markdown", markdown),
        ("JSON", json),
        ("YAML", yaml),
        ("TSV", rows),
        ("agent", agent),
    ] {
        report.push_str(&format!(
            "{name} {} {}\n",
            data.len(),
            data.len().div_ceil(4)
        ));
    }
    Ok(report)
}

pub fn benchmark(source: &str) -> Result<String, String> {
    let hash = hash_content(source);
    let snapshot = Snapshot {
        source,
        hash: &hash,
    };
    let address = format!("ref:npm-config@{hash}");
    let doc = scan(source);
    let mut ids = BlockIdMap {
        base_sha256: hash.clone(),
        blocks: BTreeMap::new(),
    };
    let mut outline = String::new();
    let mut spine = BTreeMap::new();
    let mut names = BTreeMap::new();

    for (i, heading) in doc.headings.iter().enumerate() {
        outline.push_str(&source[heading.span.clone()]);
        outline.push('\n');
        let Some(key) = heading
            .title
            .strip_prefix('`')
            .and_then(|s| s.strip_suffix('`'))
        else {
            continue;
        };
        let start = heading.span.start;
        let end = doc.headings[i + 1..]
            .iter()
            .find(|h| h.level <= heading.level)
            .map_or(source.len(), |h| h.span.start);
        let Some((local, value)) = default_item(&source[start..end]) else {
            continue;
        };
        let evidence = start + local.start..start + local.end;
        let index = doc.blocks.partition_point(|b| b.span.end <= evidence.start);
        let block = doc.blocks.get(index).ok_or("default has no leaf")?;
        if block.kind != BlockKind::List
            || block.span.end < evidence.end
            || names.insert(index, key).is_some()
            || spine
                .insert(
                    key,
                    Fact {
                        section: start..end,
                        evidence,
                        value,
                    },
                )
                .is_some()
        {
            return Err(format!("ambiguous or split default for {key}"));
        }
    }
    let expected = source
        .lines()
        .filter(|s| s.starts_with("* Default:") || s.starts_with("- Default:"))
        .count();
    if spine.is_empty() || spine.len() != expected {
        return Err(format!("matched {} of {expected} defaults", spine.len()));
    }
    for (index, b) in doc.blocks.iter().enumerate() {
        let id = names
            .get(&index)
            .map_or_else(|| format!(":{index}"), |key| key.to_string());
        ids.blocks.insert(id, b.into());
    }
    let document = leaves(source, &ids).map_err(|e| format!("{e:?}"))?;
    let mut sizes = [Vec::new(), Vec::new(), Vec::new()];
    let mut pairs = BTreeMap::new();
    for (&key, fact) in &spine {
        let section = &source[fact.section.clone()];
        let anchor = &ids.blocks[key];
        let raw = &source[anchor.span.clone()];
        let citation =
            cite(&address, source, fact.evidence.clone()).map_err(|e| format!("{e:?}"))?;
        let check = check_citations(&citation, &snapshot)
            .next()
            .ok_or("unrecognized citation")?;
        let evidence = &source[fact.evidence.clone()];
        if check.status != CitationStatus::Current
            || check.text.as_deref() != Some(evidence)
            || !section.contains(evidence)
            || !raw.contains(evidence)
            || default_item(raw).is_none_or(|(_, value)| value != fact.value)
        {
            return Err(format!("evidence mismatch for {key}"));
        }
        let response = agent_view(
            &document,
            AgentViewOptions {
                leaf_ids: Some(&[key]),
                ..Default::default()
            },
        )
        .map_err(|e| format!("{e:?}"))?;
        if response.is_empty() {
            return Err(format!("empty response for {key}"));
        }
        // The map routes an exact option key server-side. Its returned ID,
        // the expected-hash guard and every handle declaration count.
        for (sample, bytes) in
            sizes
                .iter_mut()
                .zip([source.len(), outline.len() + section.len(), response.len()])
        {
            sample.push(bytes + citation.len() + 1);
        }
        pairs.insert(key, fact.value.as_str());
    }
    let mut report = format!(
        "config.md sha256={hash} source={} questions={} outline={}\n",
        source.len(),
        spine.len(),
        outline.len()
    );
    report.push_str("read p50_bytes p95_bytes p50_est p95_est whole/p50 whole/p95\n");
    let mut baseline = [0; 2];
    for (name, mut data) in ["whole", "outline+section", "leaf"].into_iter().zip(sizes) {
        data.sort_unstable();
        let [p50, p95] = [50, 95].map(|q| data[(data.len() * q).div_ceil(100) - 1]);
        if name == "whole" {
            baseline = [p50, p95];
        }
        report.push_str(&format!(
            "{name} {p50} {p95} {} {} {:.2} {:.2}\n",
            p50.div_ceil(4),
            p95.div_ceil(4),
            baseline[0] as f64 / p50 as f64,
            baseline[1] as f64 / p95 as f64
        ));
    }
    report.push_str(&formats(&pairs)?);
    Ok(report)
}
