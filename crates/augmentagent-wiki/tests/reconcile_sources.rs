//! #3660 — wiki sync restores the `sources:` entries the daemon added to a
//! page when an owner edit won the rebase, in whatever shape the page uses.

use augmentagent_wiki::crm::reconcile_rebased_page;
use serde_yaml_ng::Value;

const A: &str =
    "  - id: source-1\n    resource: \"jarvis:source/msg-1\"\n    x-jarvis-message-id: \"msg-1\"\n";
const B: &str =
    "  - id: source-2\n    resource: \"jarvis:source/msg-2\"\n    x-jarvis-message-id: \"msg-2\"\n";
const TAIL: &str =
    "identities:\n  email: [a@x.example]\nupdated: 2026-11-02\n---\n\n# Jane\n\n- not a source\n";

fn page(sources: &str) -> String {
    format!("---\nkind: person\n{sources}{TAIL}")
}

fn block(entries: &str) -> String {
    page(&format!("sources:\n{entries}"))
}

/// The page's sources, read as YAML.
fn sources(page: &str) -> Vec<Value> {
    let front = page.split("---\n").nth(1).unwrap();
    let front: Value = serde_yaml_ng::from_str(front).unwrap_or_else(|e| panic!("{e}\n{page}"));
    front["sources"].as_sequence().cloned().unwrap_or_default()
}

fn ids(page: &str) -> Vec<String> {
    sources(page)
        .iter()
        .map(|s| s.get("id").unwrap_or(s).as_str().unwrap().to_string())
        .collect()
}

/// Reconciles, and checks that a second pass finds nothing to do.
fn reconcile(base: &str, daemon: &str, rebased: &str) -> String {
    let first = reconcile_rebased_page(Some(base), daemon, rebased);
    let second = reconcile_rebased_page(Some(base), daemon, &first.content);
    assert!(!second.changed, "not idempotent:\n{}", second.content);
    first.content
}

#[test]
fn appended_map_source_is_restored() {
    let got = reconcile(&block(A), &block(&format!("{A}{B}")), &block(A));
    assert_eq!(got, block(&format!("{A}{B}")));
    assert_eq!(sources(&got)[1]["resource"], "jarvis:source/msg-2");
}

#[test]
fn new_first_map_source_keeps_yaml_valid() {
    let got = reconcile(&block(A), &block(&format!("{B}{A}")), &block(A));
    assert_eq!(ids(&got), ["source-1", "source-2"]);
    assert_eq!(got, block(&format!("{A}{B}")), "only `sources:` changes");
}

#[test]
fn missing_sources_key_is_created_with_map_entries() {
    let owner = page("");
    let got = reconcile(&owner, &block(&format!("{A}{B}")), &owner);
    assert_eq!(ids(&got), ["source-1", "source-2"]);
    let created = format!("sources:\n{A}{B}");
    assert!(got.contains(&created), "{got}");
    assert_eq!(got.replace(&created, ""), owner, "nothing else changed");
}

/// The owner's indentation wins, also for the continuation lines.
#[test]
fn entries_take_the_lists_own_indentation() {
    let flush = A.replace("\n  ", "\n").replacen("  - ", "- ", 1);
    let got = reconcile(&block(&flush), &block(&format!("{A}{B}")), &block(&flush));
    assert_eq!(ids(&got), ["source-1", "source-2"]);
    assert!(got.contains("\n- id: source-2\n  resource:"), "{got}");
}

#[test]
fn empty_and_mixed_lists_are_extended() {
    for empty in ["sources: []\n", "sources:\n"] {
        let got = reconcile(&page(empty), &block(A), &page(empty));
        assert_eq!(ids(&got), ["source-1"], "{empty}");
    }
    // A plain string and a map are both entries; either can be the new one.
    let plain = "  - \"imessage:+15550000001:0\"\n";
    let got = reconcile(&block(A), &block(&format!("{A}{plain}")), &block(A));
    assert_eq!(ids(&got), ["source-1", "imessage:+15550000001:0"]);
    let flow = page("sources: [old-1, old-2]\n");
    let got = reconcile(&flow, &block(&format!("  - old-1\n  - old-2\n{B}")), &flow);
    assert_eq!(ids(&got), ["old-1", "old-2", "source-2"]);
    let inline = page("sources: [{id: source-1, resource: \"jarvis:source/msg-1\"}]\n");
    let got = reconcile(&inline, &block(&format!("{A}{B}")), &inline);
    assert_eq!(ids(&got), ["source-1", "source-2"]);
    assert_eq!(sources(&got)[0]["resource"], "jarvis:source/msg-1");
}

#[test]
fn a_source_the_owner_removed_stays_removed() {
    let both = block(&format!("{A}{B}"));
    assert_eq!(reconcile(&both, &both, &block(A)), block(A));
}

/// Known limit: ids such as `source-2` are only unique within a page. When
/// both sides used one for different messages, the owner's entry stays and
/// the daemon's is not restored: two entries with one id would make every
/// citation of it ambiguous.
#[test]
fn an_id_used_by_both_sides_keeps_the_owners_entry() {
    let owners = B.replace("msg-2", "msg-9");
    let rebased = block(&format!("{A}{owners}"));
    let got = reconcile(&block(A), &block(&format!("{A}{B}")), &rebased);
    assert_eq!(got, rebased);
}
