use crate::fact_versions::{project_current, render_replacement};

fn fact(id: &str, key: &str, previous: Option<&str>, date: &str, value: &str) -> String {
    format!("- {value} (source: [record](https://records.example/fact)) <!-- fact: fact_id={id}; fact_key={key}; valid_from={date}; source=record{} -->\n",
        previous.map(|p| format!("; supersedes={p}")).unwrap_or_default())
}

#[test]
fn current_projection_excludes_history() {
    let old = fact("a", "employer", None, "2025-01-01", "Old value");
    let new = fact("b", "employer", Some("a"), "2026-01-01", "New value");
    for page in [format!("{old}{new}"), format!("## History\n{old}## Current\n{new}")] {
        let result = project_current(&page);
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(!result.text.contains("Old value"));
        assert!(result.text.contains("New value"));
        assert!(result.text.contains("[record](https://records.example/fact)"));
    }
}

#[test]
fn ambiguous_chains_withhold_values() {
    let a = fact("a", "employer", None, "2025-01-01", "Old value");
    let b = fact("b", "employer", Some("a"), "2026-01-01", "New value");
    for page in [
        format!("{a}{a}{b}"),
        fact("b", "employer", Some("missing"), "2026-01-01", "New value"),
        format!("{a}{b}{}", fact("c", "employer", Some("a"), "2027-01-01", "Fork value")),
        format!("{a}{}", fact("b", "title", Some("a"), "2026-01-01", "New value")),
        format!("{a}{}", fact("b", "employer", Some("other/a"), "2026-01-01", "New value")),
        format!("{a}{}", fact("b", "employer", Some("a"), "2024-01-01", "New value")),
        format!("{a}{}", fact("b", "employer", Some("a"), "unknown", "New value")),
        format!("{a}{}", fact("b", "employer", None, "2026-01-01", "New value")),
        format!("{}{}", fact("a", "employer", Some("b"), "2025-01-01", "Old value"), b),
        format!("{a}- New value <!-- fact: broken -->\n"),
    ] {
        let result = project_current(&page);
        assert!(!result.diagnostics.is_empty(), "{page}");
        assert!(!result.text.contains("value"), "{}", result.text);
    }
}

#[test]
fn history_boundaries_fences_and_legacy_are_preserved() {
    let legacy = "---\nkey: employer\n---\nUnicode café [citation](https://records.example)\n## History\nlegacy\n";
    assert_eq!(project_current(legacy).text, legacy);
    let marker = fact("a", "employer", None, "2025-01-01", "Current");
    let page = format!("{marker}~~~md\n## History\nexample\n~~~\n## History\nhidden\n### Detail\nhidden too\n## Notes\nkeep café\n");
    let result = project_current(&page);
    assert!(result.text.contains("example"));
    assert!(result.text.contains("keep café"));
    assert!(!result.text.contains("hidden"));
    assert!(result.diagnostics.is_empty());
}

#[test]
fn replacement_is_lossless_idempotent_and_rejects_late_arrivals() {
    let a = fact("a", "employer", None, "2025-01-01", "Old value");
    let b = fact("b", "employer", Some("a"), "2026-01-01", "New value");
    let page = format!("---\nkey: legacy\n---\n# Contact\n{a}## Notes\ncafé\n");
    let rendered = render_replacement(&page, &b).unwrap();
    assert!(rendered.contains(&a));
    assert!(rendered.contains(&b));
    assert!(rendered.contains("## History"));
    assert!(rendered.contains("café"));
    assert_eq!(render_replacement(&rendered, &b).unwrap(), rendered);
    assert!(!project_current(&rendered).text.contains("Old value"));
    let late = fact("c", "employer", Some("b"), "2024-01-01", "Late value");
    assert!(render_replacement(&rendered, &late).is_err());
    assert!(render_replacement("legacy claim\n", &b).is_err());
}
