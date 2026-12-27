use super::*;

const ID: &str = "C0AB:1700000000.000100";
const SLACK: Source<'static> = Source {
    id: ID,
    platform: "slack",
};
const NOTE: Source<'static> = Source {
    id: "apple-notes:AAAA-01",
    platform: "apple_notes",
};

fn texts(page: &str, source: Source<'_>) -> Vec<String> {
    find_claims(page, source)
        .into_iter()
        .map(|c| c.text)
        .collect()
}

fn cited(text: &str) -> bool {
    !find_claims(text, SLACK).is_empty()
}

#[test]
fn a_bullet_is_a_claim_with_its_place_and_no_neighbours() {
    let page = "---\nkind: person\nsources: [C0AB:1700000000.000100]\n---\n\n# Ada\n\n## Commitments\n\n- Send the deck (m: C0AB:1700000000.000100)\n- Call Bob (m: other-message)\n";
    let claims = find_claims(page, SLACK);
    assert_eq!(claims.len(), 1);
    let c = &claims[0];
    assert_eq!(c.kind, ClaimKind::Text);
    assert_eq!(c.text, "- Send the deck (m: C0AB:1700000000.000100)");
    assert_eq!(
        (c.section, c.line, c.other_sources, c.removable),
        (Some("Commitments"), 10, 0, true)
    );
    let left = remove_claim(page, SLACK, &c.hash).unwrap();
    assert!(!left.contains("Send the deck"));
    assert!(left.contains("- Call Bob (m: other-message)\n"));
    assert!(
        left.starts_with("---\nkind: person\n"),
        "frontmatter untouched: {left}"
    );
}

#[test]
fn every_written_citation_form_is_matched() {
    for form in [
        "- X (m: C0AB:1700000000.000100)",
        "- X (m:C0AB:1700000000.000100)",
        "- X | m: C0AB:1700000000.000100",
        "| 2026-11-01 | X | m: C0AB:1700000000.000100 |",
        "X (source: messageId C0AB:1700000000.000100).",
        "X, per C0AB:1700000000.000100.",
        "X (messageId:C0AB:1700000000.000100)",
        "X [source](jarvis:source/C0AB%3A1700000000.000100)",
        "X `C0AB:1700000000.000100`: noted",
    ] {
        assert!(cited(form), "{form}");
    }
}

/// Exact ids only: never a prefix, a suffix or a part of a longer id.
#[test]
fn a_longer_or_shorter_id_is_a_different_source() {
    for other in [
        "- X (m: C0AB:1700000000.0001001)",
        "- X (m: C0AB:1700000000.0001)",
        "- X (m: ZC0AB:1700000000.000100)",
        "- X (m: C0AB:1700000000.000100:batch:4)",
        "- X (m: C0AB:1700000000.000100.2)",
        "- X (m: C0AB:1700000000.000100-reply)",
        "- X (m: C0AB:1700000000.000200)",
        "X [s](jarvis:source/C0AB%3A1700000000.0001001)",
        "X [s](jarvis:source/C0AB%3A1700000000.000100%3Abatch%3A4)",
        "- X (user said, 2026-11-01)",
    ] {
        assert!(!cited(other), "{other}");
    }
}

/// Documented limits: forms no writer is told to use are missed, never
/// guessed at.
#[test]
fn unmatched_forms_are_pinned() {
    // The schema's tag_evidence example shows a team-prefixed Slack id; the
    // classifier is only given, and only accepts, the stored id.
    assert!(!cited("- X (m: slack:T0:C0AB:1700000000.000100)"));
    // Slack's permalink spelling of the same message.
    assert!(!cited(
        "- X (https://example.slack.com/archives/C0AB/p1700000000000100)"
    ));
    // A batch covers several messages, so one deletion cannot name it.
    let message = Source {
        id: "imessage:+15555550100:7",
        platform: "imessage",
    };
    assert!(find_claims("- X (m: imessage:+15555550100:batch:7)", message).is_empty());
}

#[test]
fn an_apple_note_matches_its_own_captures_only() {
    let cite = |id: &str| !find_claims(&format!("- X (m: {id})"), NOTE).is_empty();
    assert!(cite("apple-notes:AAAA-01"));
    assert!(cite(
        "apple-notes:AAAA-01:capture:2026-11-28T10:00:00-05:00"
    ));
    assert!(!cite(
        "apple-notes:AAAA-012:capture:2026-11-28T10:00:00-05:00"
    ));
    assert!(!cite("apple-notes:AAAA-01:other:1"));
    assert!(!cite(
        "apple-notes:BBBB-01:capture:2026-11-28T10:00:00-05:00"
    ));
    let uri = "X [n](jarvis:source/apple-notes%3AAAAA-01%3Acapture%3A2026-11-28T10%3A00%3A00Z)";
    assert_eq!(find_claims(uri, NOTE).len(), 1);
    // The capture rule is Apple Notes' own.
    assert!(!cited("- X (m: C0AB:1700000000.000100:capture:2026)"));
}

const FOOTNOTES: &str = "---\nkind: org\nsources:\n  - id: source-1\n    resource: \"jarvis:source/C0AB%3A1700000000.000100\"\n    x-jarvis-message-id: \"C0AB:1700000000.000100\"\n  - id: source-10\n    x-jarvis-message-id: other-message\n---\n\n# Org\n\nMoved offices.[^source-1]\n\nHired a designer.[^source-10]\n\nRaised a round.[^source-1][^source-10]\n\n[^source-1]: Slack, 2026-11-01\n[^source-10]: Mail\n";

#[test]
fn footnotes_resolve_through_the_sources_list() {
    let claims = find_claims(FOOTNOTES, SLACK);
    let got: Vec<(&str, usize)> = claims
        .iter()
        .map(|c| (c.text.as_str(), c.other_sources))
        .collect();
    assert_eq!(
        got,
        [
            ("Moved offices.[^source-1]", 0),
            ("Raised a round.[^source-1][^source-10]", 1)
        ]
    );
    // The definition stays while another claim uses it, then goes with the last.
    let once = remove_claim(FOOTNOTES, SLACK, &claims[0].hash).unwrap();
    assert!(once.contains("[^source-1]: Slack"));
    // Two sources support this one, so it has to lose the other first.
    assert_eq!(
        remove_claim(&once, SLACK, &claims[1].hash),
        Err(Refusal::NotRemovable)
    );
    let once = once.replace("round.[^source-1][^source-10]", "round.[^source-1]");
    let last = find_claims(&once, SLACK)[0].hash.clone();
    let twice = remove_claim(&once, SLACK, &last).unwrap();
    assert!(!twice.contains("[^source-1]"), "{twice}");
    assert!(
        twice.contains("Hired a designer.[^source-10]") && twice.contains("[^source-10]: Mail")
    );
}

#[test]
fn a_footnote_definition_can_name_the_source() {
    let page = "Moved offices.[^a]\n\n[^a]: m: C0AB:1700000000.000100\n";
    assert_eq!(texts(page, SLACK), ["Moved offices.[^a]"]);
}

/// Listed as a source, cited by no claim: the page is flagged, and there is
/// nothing to remove.
#[test]
fn a_page_that_only_lists_the_source_is_one_page_entry() {
    let page = "---\nkind: person\nsources: [C0AB:1700000000.000100, other-message, third-message]\n---\n\n## Identity\n\nAda.\n";
    let claims = find_claims(page, SLACK);
    assert_eq!(claims.len(), 1);
    assert_eq!(
        (claims[0].kind, claims[0].other_sources, claims[0].removable),
        (ClaimKind::Page, 2, false)
    );
    assert_eq!(
        remove_claim(page, SLACK, &claims[0].hash),
        Err(Refusal::NotRemovable)
    );
    assert_eq!(
        replace_claim(page, SLACK, &claims[0].hash, "x").unwrap_err(),
        Refusal::NotEditable
    );
}

#[test]
fn a_frontmatter_event_is_removed_whole_and_the_rest_still_parses() {
    let page = "---\nkind: person\nevents:\n  - date: 2026-11-01\n    kind: moved\n    source_message_id: C0AB:1700000000.000100\n  - date: 2026-11-02\n    kind: new_job\n    source_message_id: other-message\nintroduced_by: bob\n---\n\nBody.\n";
    let claims = find_claims(page, SLACK);
    assert_eq!(
        (claims.len(), claims[0].kind, claims[0].line),
        (1, ClaimKind::Field, 4)
    );
    let left = remove_claim(page, SLACK, &claims[0].hash).unwrap();
    assert_eq!(left, "---\nkind: person\nevents:\n  - date: 2026-11-02\n    kind: new_job\n    source_message_id: other-message\nintroduced_by: bob\n---\n\nBody.\n");
    let claims = find_claims(&left.replace("other-message", ID), SLACK);
    let left = remove_claim(&left.replace("other-message", ID), SLACK, &claims[0].hash).unwrap();
    assert_eq!(
        left,
        "---\nkind: person\nintroduced_by: bob\n---\n\nBody.\n"
    );
}

#[test]
fn a_heading_or_a_bullet_with_children_is_not_removed() {
    let page = "## Trip (m: C0AB:1700000000.000100)\n\nPlan.\n\n- Parent (m: C0AB:1700000000.000100)\n  - child stays\n";
    let claims = find_claims(page, SLACK);
    assert_eq!(claims.len(), 2);
    for c in &claims {
        assert!(!c.removable, "{}", c.text);
        assert_eq!(
            remove_claim(page, SLACK, &c.hash),
            Err(Refusal::NotRemovable)
        );
    }
}

/// A heading the schema does not name may quote the message.
#[test]
fn an_unknown_heading_is_not_reported() {
    let page = "## Surgery on Monday\n\n- X (m: C0AB:1700000000.000100)\n";
    assert_eq!(find_claims(page, SLACK)[0].section, None);
}

#[test]
fn other_support_in_the_claim_is_counted() {
    let page = "- X (m: C0AB:1700000000.000100) (m: other-message) (user said, 2026-11-01)\n";
    assert_eq!(find_claims(page, SLACK)[0].other_sources, 2);
}

/// Text that cites something else too may state a fact the deleted message
/// never held, so it can be edited but not removed whole.
#[test]
fn a_claim_that_also_cites_another_source_is_edited_not_removed() {
    for page in [
        "Ada is CTO at Acme (m: other-message). She moved to Paris (m: C0AB:1700000000.000100).\n",
        "Ada is CTO (m: other-message)\nShe moved to Paris (m: C0AB:1700000000.000100)\n",
        "- X (m: C0AB:1700000000.000100) (user said, 2026-11-01)\n",
    ] {
        let claims = find_claims(page, SLACK);
        assert_eq!((claims.len(), claims[0].removable), (1, false), "{page}");
        assert_eq!(
            remove_claim(page, SLACK, &claims[0].hash),
            Err(Refusal::NotRemovable)
        );
        assert!(replace_claim(page, SLACK, &claims[0].hash, "Ada is CTO.").is_ok());
    }
}

/// Without its closing line a code block runs to the end of the page.
#[test]
fn an_unclosed_code_block_is_not_removed() {
    let page = "```\nrun (m: C0AB:1700000000.000100)\n\n## Identity\n\nAda.\n";
    let claims = find_claims(page, SLACK);
    assert_eq!((claims.len(), claims[0].removable), (1, false));
    let closed = "```\nrun (m: C0AB:1700000000.000100)\n```\n\nAda.\n";
    let claims = find_claims(closed, SLACK);
    assert!(claims[0].removable);
    assert_eq!(
        remove_claim(closed, SLACK, &claims[0].hash).unwrap(),
        "\nAda.\n"
    );
}

/// A line that opens and closes its own code is a sentence, not a block.
#[test]
fn a_line_with_inline_triple_backticks_does_not_open_a_code_block() {
    let page = "```deploy.sh``` is the entry point\n\n- X (m: C0AB:1700000000.000100)\n\nAda.\n";
    assert_eq!(
        texts(page, SLACK),
        ["- X (m: C0AB:1700000000.000100)"]
    );
}

#[test]
fn a_multi_line_claim_is_one_claim_and_identical_copies_are_one_review() {
    let page = "- Send the\n  deck soon (m: C0AB:1700000000.000100)\n- keep\n\nIntro line\nmore (m: C0AB:1700000000.000100)\n\nEnd.\n- Send the\n  deck soon (m: C0AB:1700000000.000100)\n";
    let claims = find_claims(page, SLACK);
    assert_eq!(claims.len(), 2);
    assert_eq!(
        claims[0].text,
        "- Send the\n  deck soon (m: C0AB:1700000000.000100)"
    );
    let left = remove_claim(page, SLACK, &claims[0].hash).unwrap();
    assert_eq!(
        left,
        "- keep\n\nIntro line\nmore (m: C0AB:1700000000.000100)\n\nEnd.\n"
    );
}

#[test]
fn an_edit_replaces_the_claim_only_and_is_recognised_afterwards() {
    let page = "- a\n  - Send the deck (m: C0AB:1700000000.000100)\n- b\n";
    let hash = find_claims(page, SLACK)[0].hash.clone();
    // Discord trims the indent of a prefilled value; the claim keeps its own.
    let (next, new_hash) = replace_claim(
        page,
        SLACK,
        &hash,
        "- Deck was sent (m: C0AB:1700000000.000100)\n",
    )
    .unwrap();
    assert_eq!(
        next,
        "- a\n  - Deck was sent (m: C0AB:1700000000.000100)\n- b\n"
    );
    assert_eq!(find_claims(&next, SLACK)[0].hash, new_hash);
    assert_eq!(
        replace_claim(page, SLACK, &hash, " \n").unwrap_err(),
        Refusal::Empty
    );
    assert_eq!(
        replace_claim(&next, SLACK, &hash, "x").unwrap_err(),
        Refusal::Missing
    );
}

/// Frontmatter this parser cannot delimit is never treated as body text.
#[test]
fn a_page_with_unreadable_frontmatter_is_flagged_but_never_edited() {
    let page = "---\r\nkind: person\r\nsources: [C0AB:1700000000.000100]\r\n---\r\n\r\n- X (m: C0AB:1700000000.000100)\r\n";
    let claims = find_claims(page, SLACK);
    assert_eq!(
        (claims.len(), claims[0].kind, claims[0].removable),
        (1, ClaimKind::Page, false)
    );
}
