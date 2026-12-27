//! #3296 — words from a message are never stored as someone's handle.

use augmentagent_wiki::{merge_person_page, PersonPatch};

fn identities(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    let patch = pairs.iter().fold(PersonPatch::new(), |p, (kind, id)| p.identity(*kind, *id));
    patch.identities
}

#[test]
fn message_text_is_not_stored_as_a_handle() {
    let text = "joined the user's server";
    for kind in ["discord", "twitter", "instagram", "telegram", "linkedin", "slack", "whatsapp", "phone", "email"] {
        assert_eq!(identities(&[(kind, text)]), [], "{kind}");
    }
    // One word of that text looks like a handle anywhere but on Discord,
    // whose ids are numbers.
    for id in ["joined", "4242"] {
        assert_eq!(identities(&[("discord", id)]), [], "{id}");
    }
    let page = merge_person_page(None, &PersonPatch::new().with_display_name("Pat Doe").identity("discord", "joined"));
    assert!(!page.content.contains("joined"), "{}", page.content);
}

#[test]
fn real_handles_are_still_stored() {
    let snowflake = "1".repeat(18);
    let pairs = [
        ("discord", snowflake.as_str()),
        ("slack", "U01ABC"),
        ("linkedin", "urn:li:fsd_profile:ACoAAB"),
        ("instagram", "pat.doe"),
        ("address", "1 Main St"),
    ];
    let want: Vec<(String, String)> =
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    assert_eq!(identities(&pairs), want);
}
