//! #3180 — every person page says who it is about in `name:`, and a page
//! that cannot is easy to find. Synthetic people only.

use augmentagent_wiki::{merge_person_page, IdentityIndex, MergeResult, PersonPatch, WikiLayout};
use serde_yaml_ng::Value;

fn stub(name: Option<&str>) -> MergeResult {
    let mut patch = PersonPatch::new()
        .identity("instagram", "@pat.doe")
        .identity("phone", "+15550000001")
        .source("test");
    patch.display_name = name.map(str::to_string);
    merge_person_page(None, &patch)
}

fn front(page: &str) -> Value {
    let yaml = page.split("---\n").nth(1).unwrap();
    serde_yaml_ng::from_str(yaml).unwrap_or_else(|e| panic!("{e}\n{page}"))
}

fn heading(page: &str) -> &str {
    page.lines().find_map(|l| l.strip_prefix("# ")).unwrap()
}

#[test]
fn new_stub_has_name_in_front_matter() {
    let page = stub(Some("  Pat   Doe "));
    assert_eq!(front(&page.content)["name"], "Pat Doe");
    assert_eq!(heading(&page.content), "Pat Doe");
    assert!(!page.unnamed);
}

#[test]
fn handle_or_phone_is_not_used_as_a_name() {
    for name in [
        None,
        Some(""),
        Some(" \n"),
        Some("+1 (555) 000-0001"),
        Some("29694"),
        Some("pat@example.com"),
        Some("@pat.doe"),
        Some("pat.doe"),
        Some("Unknown"),
    ] {
        let page = stub(name);
        assert!(page.unnamed, "{name:?}");
        assert!(
            front(&page.content).get("name").is_none(),
            "{name:?}\n{}",
            page.content
        );
        assert!(!page.content.contains("Unknown"), "{name:?}");
        assert_eq!(heading(&page.content), "pat.doe", "{name:?}");
    }
    // Written like a name, it is one, even when it is also the handle's text.
    let patch = PersonPatch::new()
        .with_display_name("Madonna")
        .identity("instagram", "madonna");
    assert!(!merge_person_page(None, &patch).unnamed);
}

#[test]
fn name_with_colon_quote_or_hash_round_trips() {
    for name in [
        "Pat: the \"Doe\" #1",
        "O'Neil \\ Sons",
        "yes",
        "- Pat",
        "[Pat]",
        "Zoë Ångström",
        "李雷",
        "null",
        "Pat\tDoe\u{7}",
    ] {
        let page = stub(Some(name));
        let read: String = name
            .replace('\u{7}', "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            front(&page.content)["name"],
            read.as_str(),
            "{}",
            page.content
        );
    }
}

/// Merging into a page that exists never adds or changes a name.
#[test]
fn an_existing_page_keeps_the_name_it_has() {
    let page = stub(Some("Pat Doe")).content;
    let patch = PersonPatch::new()
        .with_display_name("Someone Else")
        .source("more");
    let merged = merge_person_page(Some(&page), &patch);
    assert!(merged.changed && !merged.unnamed);
    assert_eq!(front(&merged.content)["name"], "Pat Doe");
}

#[test]
fn pages_without_a_name_are_listed() {
    let dir = tempfile::TempDir::new().unwrap();
    let layout = WikiLayout::new(dir.path().to_path_buf());
    std::fs::create_dir_all(layout.people_dir()).unwrap();
    for (slug, text) in [
        ("named", "---\nkind: person\nname: Pat Doe\n---\n# x\n"),
        ("heading-only", "---\nkind: person\n---\n# Kit Doe\n"),
        ("blank-name", "---\nkind: person\nname: \"  \"\n---\n# x\n"),
        ("no-front-matter", "# Ari Doe\n"),
        (
            "moved",
            "---\nkind: person\nredirect: people/named.md\n---\n",
        ),
        ("company", "---\nkind: org\n---\n# Example Co\n"),
    ] {
        std::fs::write(layout.people_dir().join(format!("{slug}.md")), text).unwrap();
    }
    let index = IdentityIndex::build(&layout).unwrap();
    let mut slugs = index.unnamed();
    slugs.sort_unstable();
    assert_eq!(slugs, ["blank-name", "heading-only", "no-front-matter"]);
}
