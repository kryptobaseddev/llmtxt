#[path = "../examples/npm_agent_view/measure.rs"]
mod measure;

#[test]
fn measures_blank_and_multiline_defaults_with_checked_evidence() {
    let source = "### Config\n\n#### `blank`\n\n* Default:\n* Type: String\n\n#### `wrapped`\n\n* Default: first\n  second\n* Type: String\n";
    let report = measure::benchmark(source).unwrap();
    assert!(report.contains("questions=2"));
    assert!(report.contains("TSV 43 11"));
}

#[test]
fn public_npm_docs_when_installed() {
    use std::io::Write;
    if let Some(path) = measure::installed() {
        let source = std::fs::read_to_string(path).unwrap();
        let report = measure::benchmark(&source).unwrap();
        std::io::stdout().write_all(report.as_bytes()).unwrap();
    }
}

#[test]
fn synthetic_record_view_fits_every_baseline() {
    let mut source = String::new();
    for i in 0..120 {
        let value = if i % 2 == 0 { "false" } else { "null" };
        source.push_str(&format!(
            "#### \x60option-{i}\x60\n\n* Default: {value}\n* Type: String\n\n"
        ));
    }
    let report = measure::benchmark(&source).unwrap();
    let (_, formats) = report
        .split_once("format bytes estimated_tokens\n")
        .unwrap();
    let sizes: std::collections::BTreeMap<_, _> = formats
        .lines()
        .map(|row| {
            let mut fields = row.split_whitespace();
            (
                fields.next().unwrap(),
                fields.next().unwrap().parse::<usize>().unwrap(),
            )
        })
        .collect();
    for baseline in ["Markdown", "JSON", "YAML", "TSV"] {
        assert!(sizes["agent"] <= sizes[baseline], "{report}");
    }
}
