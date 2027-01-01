//! "Save as rule" on a revised card (#808): the owner's last Revise feedback
//! becomes a standing writing rule in `about/me.md`, where every draft already
//! reads them. Only a click does this; feedback never becomes a rule by itself.

use std::path::Path;

use augmentagent_store::Store;

use super::{
    extract_md_section, owner_rule_sections, render_owner_rules, OWNER_RULES_MAX_CHARS,
    WRITING_RULES_SECTION,
};

pub(super) fn save(
    store: &Store,
    wiki_root: Option<&Path>,
    action_id: &str,
) -> Result<String, String> {
    let root = wiki_root.ok_or("no wiki is configured")?;
    let feedback = store
        .list_revisions_for_action(action_id)
        .map_err(|e| format!("reading the feedback failed: {e}"))?
        .into_iter()
        .rev()
        .filter_map(|r| r.feedback_text)
        .find(|f| !f.trim().is_empty())
        .unwrap_or_default();
    let path = root.join("about").join("me.md");
    let me =
        std::fs::read_to_string(&path).map_err(|e| format!("reading about/me.md failed: {e}"))?;
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let updated = append_writing_rule(&me, &feedback, &today)?;
    let staged = path.with_extension("md.tmp");
    std::fs::write(&staged, updated)
        .and_then(|()| std::fs::rename(&staged, &path))
        .map_err(|e| format!("writing about/me.md failed: {e}"))?;
    Ok("Saved as a writing rule in about/me.md".into())
}

/// `me_md` with `rule` as the last bullet of the writing-style section, and
/// every other byte as it was. `Err` says why there is nothing to write.
fn append_writing_rule(me_md: &str, rule: &str, today: &str) -> Result<String, String> {
    let rule = rule.split_whitespace().collect::<Vec<_>>().join(" ");
    if rule.is_empty() {
        return Err("there is no feedback to save".into());
    }
    let bullet = format!("- {rule} (saved from Revise, {today})\n");
    let updated = match extract_md_section(me_md, WRITING_RULES_SECTION) {
        Some(section) => {
            let known = |line: &str| {
                let line = line.trim().trim_start_matches("- ");
                line.split(" (saved from Revise, ")
                    .next()
                    .unwrap_or(line)
                    .trim()
                    .eq_ignore_ascii_case(&rule)
            };
            if section.lines().any(known) {
                return Err("that rule is already saved".into());
            }
            // After the section's last line of text, before the blank lines
            // that separate it from the next heading.
            let start = section.as_ptr() as usize - me_md.as_ptr() as usize;
            let at = start + section.trim_end().len();
            let after = &me_md[at..];
            let after = after
                .strip_prefix("\r\n")
                .or_else(|| after.strip_prefix('\n'))
                .unwrap_or(after);
            let gap = if section.trim().is_empty() {
                "\n\n"
            } else {
                "\n"
            };
            format!("{}{gap}{bullet}{after}", &me_md[..at])
        }
        None => {
            let gap = if me_md.is_empty() || me_md.ends_with("\n\n") {
                ""
            } else if me_md.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            format!("{me_md}{gap}## {WRITING_RULES_SECTION}\n\n{bullet}")
        }
    };
    // Past the cap, rules are dropped from prompts without a word.
    let rendered: usize = owner_rule_sections(&updated)
        .iter()
        .map(|(section, body)| render_owner_rules(section, body).chars().count())
        .sum();
    if rendered > OWNER_RULES_MAX_CHARS {
        return Err(
            "your rules would pass the 16,000-character cap; trim about/me.md first".into(),
        );
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "# Owner\n\n## Writing style preferences\n\n- No emojis.\n\n## Agent behavior rules\n\n- Ask once.\n";
    const DAY: &str = "2026-12-27";

    #[test]
    fn appends_feedback_rule_once_within_cap() {
        let once = append_writing_rule(ME, "  shorter,\n please ", DAY).unwrap();
        assert_eq!(
            once,
            "# Owner\n\n## Writing style preferences\n\n- No emojis.\n- shorter, please (saved from Revise, 2026-12-27)\n\n## Agent behavior rules\n\n- Ask once.\n"
        );
        for repeat in ["shorter, please", "No emojis."] {
            assert!(append_writing_rule(&once, repeat, "2027-01-01")
                .unwrap_err()
                .contains("already saved"));
        }
        assert!(append_writing_rule(ME, " \n ", DAY)
            .unwrap_err()
            .contains("no feedback"));

        let full = ME.replace("- Ask once.", &format!("- {}", "\u{e9}".repeat(15_900)));
        assert!(append_writing_rule(&full, &"x".repeat(200), DAY)
            .unwrap_err()
            .contains("16,000-character cap"));
        append_writing_rule(&full, "ok", "").expect("characters are counted, not bytes");
    }

    #[test]
    fn a_missing_or_empty_section_is_filled_in() {
        let want = "# Owner\n\n## Writing style preferences\n\n- shorter (saved from Revise, 2026-12-27)\n";
        for me in [
            "# Owner",
            "# Owner\n",
            "# Owner\n\n",
            "# Owner\n\n## Writing style preferences\n",
        ] {
            assert_eq!(
                append_writing_rule(me, "shorter", DAY).unwrap(),
                want,
                "{me:?}"
            );
        }
    }

    #[test]
    fn save_uses_the_newest_feedback_and_leaves_the_file_alone_when_it_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("state.db")).unwrap();
        std::fs::create_dir_all(dir.path().join("about")).unwrap();
        let path = dir.path().join("about/me.md");
        std::fs::write(&path, ME).unwrap();
        let action = store
            .log_action(
                "m-1",
                None,
                "peer@example.test",
                "s",
                None,
                Some("v0"),
                augmentagent_store::ActionStatus::Pending,
            )
            .unwrap();
        let read = || std::fs::read_to_string(&path).unwrap();
        assert!(save(&store, Some(dir.path()), &action)
            .unwrap_err()
            .contains("no feedback"));
        assert_eq!(read(), ME);
        store
            .record_revision_triple(&action, "v0", "warmer", "v1")
            .unwrap();
        store
            .record_revision_triple(&action, "v1", "shorter", "v2")
            .unwrap();
        assert!(save(&store, Some(dir.path()), &action)
            .unwrap()
            .contains("about/me.md"));
        assert!(read().contains("- shorter (saved") && !read().contains("warmer"));
        assert!(save(&store, None, &action).is_err());
    }
}
