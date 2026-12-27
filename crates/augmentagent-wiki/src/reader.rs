//! Hint strings for drafting-time wiki navigation.
//!
//! The drafting Claude call gets `--add-dir wiki/` + Read/Grep/Glob tools, so
//! it can open any page it wants. `WikiReader` doesn't do the reading — it
//! just produces a short hint string that points at likely-relevant pages, so
//! Claude doesn't have to guess file paths.

use std::path::Path;

use augmentagent_store::Email;

use crate::layout::WikiLayout;
use crate::touch::{emit, TouchEvent, TouchKind, TouchSink};

/// Read one page's text and report a `read` touch for its wiki-relative
/// `relative` path (#3094). Only a successful read is reported, and the sink
/// can never turn a successful read into a failure.
pub fn read_page(
    path: &Path,
    relative: &str,
    actor: &str,
    touch: TouchSink,
) -> std::io::Result<String> {
    let text = std::fs::read_to_string(path)?;
    emit(touch, TouchEvent::new(relative, TouchKind::Read, actor));
    Ok(text)
}

/// Opening line of [`WikiReader::draft_hint`]. A constant so an outbound
/// guard can recognise an echo of the hint in a generated body without a
/// retyped copy that could drift from the generator (#1579).
pub const DRAFT_HINT_PREAMBLE: &str = "Relevant wiki pages (you MAY open these with the Read tool; you may also Grep/Glob the wiki for additional context):";
/// Closing instruction of [`WikiReader::draft_hint`]. See [`DRAFT_HINT_PREAMBLE`].
pub const DRAFT_HINT_PREFER_WIKI: &str = "Always prefer wiki facts over assumptions.";

/// Ends every meeting line of [`WikiReader::draft_hint`] (#921). A meeting's
/// file name carries its title, so an echo has to be recognisable per line.
pub const MEETING_HINT_SUFFIX: &str = "(recent meeting naming this person)";
const MEETINGS_SCANNED: usize = 20;
const MEETINGS_LISTED: usize = 3;
const MEETING_HINT_MAX_CHARS: usize = 400;

pub struct WikiReader<'a> {
    pub layout: &'a WikiLayout,
    transcripts: Option<&'a Path>,
}

impl<'a> WikiReader<'a> {
    pub fn new(layout: &'a WikiLayout) -> Self {
        Self { layout, transcripts: None }
    }

    /// Also point [`Self::draft_hint`] at recent meetings from the transcript
    /// repository at `dir`.
    pub fn with_transcripts(mut self, dir: Option<&'a Path>) -> Self {
        self.transcripts = dir;
        self
    }

    /// Produce a hint string describing which wiki pages the drafting call
    /// should consider opening for this email. Empty-string return means "no
    /// prior context yet — rely on the raw email only".
    pub fn draft_hint(&self, email: &Email) -> String {
        let mut lines: Vec<String> = Vec::new();

        let person_page = self.layout.person_page(&email.from);
        if exists(&person_page) {
            lines.push(format!(
                "- {} (sender history + preferred tone)",
                relative_to_root(&self.layout.root, &person_page)
            ));
        }

        if let Some(tid) = &email.thread_id {
            let thread_page = self.layout.thread_page(tid);
            if exists(&thread_page) {
                lines.push(format!(
                    "- {} (prior messages in this thread)",
                    relative_to_root(&self.layout.root, &thread_page)
                ));
            }
        }

        let meetings = self.meeting_hint(&email.from);
        if lines.is_empty() {
            return meetings;
        }
        let gap = if meetings.is_empty() { "" } else { "\n\n" };

        format!(
            "{DRAFT_HINT_PREAMBLE}\n{}\n\n{DRAFT_HINT_PREFER_WIKI} If the wiki contradicts the email, trust the email and flag the contradiction in your reasoning.{gap}{meetings}",
            lines.join("\n")
        )
    }

    /// The newest meetings whose title or summary names the sender, so a draft
    /// can know a conversation happened. Empty without a match.
    fn meeting_hint(&self, from: &str) -> String {
        let name = from.split('<').next().unwrap_or_default().trim_matches(|c: char| c.is_whitespace() || c == '"');
        let Some(dir) = self.transcripts.filter(|_| name.chars().count() >= 3 && !name.contains('@')) else {
            return String::new();
        };
        let name = name.to_lowercase();
        // File names lead with the date.
        let mut files: Vec<String> = std::fs::read_dir(dir.join("meetings"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|f| f.ends_with(".md"))
            .collect();
        files.sort_unstable_by(|a, b| b.cmp(a));
        let mut hint = String::from("Recent meetings mentioning this person:");
        let mut listed = 0;
        for file in files.iter().take(MEETINGS_SCANNED) {
            let named = std::fs::read_to_string(dir.join("meetings").join(file))
                .is_ok_and(|text| names(&title_and_summary(&text).to_lowercase(), &name));
            let line = format!("\n- meetings/{file} {MEETING_HINT_SUFFIX}");
            if !named || hint.chars().count() + line.chars().count() > MEETING_HINT_MAX_CHARS {
                continue;
            }
            hint.push_str(&line);
            listed += 1;
            if listed == MEETINGS_LISTED {
                break;
            }
        }
        if listed == 0 { String::new() } else { hint }
    }

    /// Produce a short nudge for the triage call. Single-line-per-page, no
    /// prose — triage is cost-sensitive so we keep the token footprint under
    /// 100 chars. Empty string when no relevant wiki page exists.
    pub fn triage_hint(&self, email: &Email) -> String {
        let mut lines: Vec<String> = Vec::new();

        let person_page = self.layout.person_page(&email.from);
        if exists(&person_page) {
            lines.push(format!(
                "- Sender has a wiki page ({}) — open with Read; weight importance by Relationship/Tone.",
                relative_to_root(&self.layout.root, &person_page)
            ));
        }

        if let Some(tid) = &email.thread_id {
            let thread_page = self.layout.thread_page(tid);
            if exists(&thread_page) {
                lines.push(format!(
                    "- Prior thread context at {} — open with Read if the email is a follow-up.",
                    relative_to_root(&self.layout.root, &thread_page)
                ));
            }
        }

        if lines.is_empty() {
            String::new()
        } else {
            lines.join("\n")
        }
    }
}

/// A transcript's `# Title` and the summary under it. What follows the first
/// `## ` heading (the operator's own notes, the raw transcript) is not read.
fn title_and_summary(text: &str) -> &str {
    let body = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map_or(text, |(_, body)| body);
    body.split("\n## ").next().unwrap_or(body)
}

/// `name` occurs in `text` as whole words, so "Sam" is not in "same".
fn names(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        !text[..at].ends_with(char::is_alphanumeric)
            && !text[at + name.len()..].starts_with(char::is_alphanumeric)
    })
}

fn exists(p: &Path) -> bool {
    p.is_file()
}

fn relative_to_root(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_else(|_| p.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn email(from: &str, thread_id: Option<&str>) -> Email {
        Email {
            attachments: Vec::new(),
            to: String::new(),
            cc: String::new(),
            message_id: "m1".into(),
            thread_id: thread_id.map(str::to_string),
            from: from.into(),
            subject: "s".into(),
            body: "b".into(),
            date: "2026-04-14".into(),
            account_entity_id: None,
            platform: "gmail".into(),
            kind: "dm".into(),
        }
    }

    #[test]
    fn empty_hint_when_no_pages_exist() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        let r = WikiReader::new(&layout);
        assert_eq!(r.draft_hint(&email("a@b.example.com", Some("t1"))), "");
    }

    #[test]
    fn references_existing_person_page() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.person_page("a@b.example.com"), "# A\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.draft_hint(&email("a@b.example.com", None));
        assert!(hint.contains("people/a_at_b_example_com.md"));
    }

    #[test]
    fn references_existing_thread_page() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.thread_page("t1"), "# t1\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.draft_hint(&email("a@b.example.com", Some("t1")));
        assert!(hint.contains("threads/t1.md"));
    }

    /// A wiki with a page for Dana, and a transcript repository.
    fn with_meetings(meetings: &[(String, String)]) -> (TempDir, WikiLayout, std::path::PathBuf) {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().join("wiki"));
        layout.bootstrap().unwrap();
        std::fs::write(layout.person_page(DANA), "# Dana Reyes\n").unwrap();
        let transcripts = d.path().join("transcripts");
        std::fs::create_dir_all(transcripts.join("meetings")).unwrap();
        for (name, text) in meetings {
            std::fs::write(transcripts.join("meetings").join(name), text).unwrap();
        }
        (d, layout, transcripts)
    }

    const DANA: &str = "Dana Reyes <dana@example.org>";

    fn meeting(title: &str, summary: &str, rest: &str) -> String {
        format!("---\ntitle: \"{title}\"\n---\n\n# {title}\n\n{summary}\n\n{rest}")
    }

    #[test]
    fn draft_hint_names_meetings_that_mention_the_counterpart() {
        let (_d, layout, dir) = with_meetings(&[
            ("2026-12-01-venue.md".into(), meeting("Venue", "DANA REYES offered the hall.", "")),
            ("2026-12-02-dana.md".into(), meeting("Dana Reyes 1:1", "Plans.", "")),
            ("2026-12-03-other.md".into(), meeting("Budget", "Sam and Dana Reyesberg spoke.", "## Transcript\n\nDana Reyes: hi")),
        ]);
        let plain = WikiReader::new(&layout).draft_hint(&email(DANA, None));
        let hint = WikiReader::new(&layout).with_transcripts(Some(&dir)).draft_hint(&email(DANA, None));
        assert_eq!(
            hint.strip_prefix(&plain).unwrap(),
            "\n\nRecent meetings mentioning this person:\n\
             - meetings/2026-12-02-dana.md (recent meeting naming this person)\n\
             - meetings/2026-12-01-venue.md (recent meeting naming this person)"
        );
        // Someone without a page is still placed by their meetings.
        let stranger = WikiReader::new(&layout)
            .with_transcripts(Some(&dir))
            .draft_hint(&email("\"Dana Reyes\" <dana@other.example>", None));
        assert!(stranger.starts_with("Recent meetings mentioning this person:"), "{stranger}");
    }

    #[test]
    fn draft_hint_meeting_list_is_bounded() {
        let named = |name: String| (name, meeting("Sync", "With Dana Reyes.", ""));
        let short: Vec<_> = (0..40).map(|i| named(format!("2026-10-{:02}-{i:02}.md", i / 2 + 1))).collect();
        let long: Vec<_> = (0..9).map(|i| named(format!("2026-11-0{i}-{}.md", "t".repeat(150)))).collect();
        for (meetings, want) in [(short, 3), (long, 1)] {
            let (_d, layout, dir) = with_meetings(&meetings);
            let plain = WikiReader::new(&layout).draft_hint(&email(DANA, None));
            let hint = WikiReader::new(&layout).with_transcripts(Some(&dir)).draft_hint(&email(DANA, None));
            let added = hint.strip_prefix(&plain).unwrap().trim_start();
            assert!(added.chars().count() <= 400, "{}", added.len());
            assert_eq!(added.matches("- meetings/").count(), want, "{added}");
            let newest = &meetings.iter().map(|m| &m.0).max().unwrap();
            assert!(added.lines().nth(1).unwrap().contains(newest.as_str()), "{added}");
        }
    }

    #[test]
    fn no_meeting_match_leaves_the_draft_hint_unchanged() {
        let (_d, layout, dir) =
            with_meetings(&[("2026-12-01-x.md".into(), meeting("Budget", "The same samples as Sam.", ""))]);
        for from in [DANA, "dana@example.org", "Al <al@example.org>", "sample <s@example.org>"] {
            let plain = WikiReader::new(&layout).draft_hint(&email(from, None));
            for transcripts in [None, Some(dir.as_path()), Some(Path::new("/nonexistent"))] {
                let hint = WikiReader::new(&layout).with_transcripts(transcripts).draft_hint(&email(from, None));
                assert_eq!(hint, plain, "{from}");
            }
        }
    }

    #[test]
    fn triage_hint_empty_when_no_pages_exist() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        let r = WikiReader::new(&layout);
        assert_eq!(r.triage_hint(&email("a@b.example.com", Some("t1"))), "");
    }

    #[test]
    fn triage_hint_references_person_page() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.person_page("a@b.example.com"), "# A\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.triage_hint(&email("a@b.example.com", None));
        assert!(hint.contains("people/a_at_b_example_com.md"));
        assert!(hint.contains("Relationship"));
    }

    #[test]
    fn triage_hint_includes_thread_when_present() {
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.thread_page("t1"), "# t1\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.triage_hint(&email("a@b.example.com", Some("t1")));
        assert!(hint.contains("threads/t1.md"));
    }

    #[test]
    fn triage_hint_stays_short() {
        // Token cost sanity — hint should fit inside ~200 chars per page so
        // triage prompts don't balloon. Two pages max = 400 chars.
        let d = TempDir::new().unwrap();
        let layout = WikiLayout::new(d.path().to_path_buf());
        layout.bootstrap().unwrap();
        std::fs::write(layout.person_page("a@b.example.com"), "# A\n").unwrap();
        std::fs::write(layout.thread_page("t1"), "# t1\n").unwrap();
        let r = WikiReader::new(&layout);
        let hint = r.triage_hint(&email("a@b.example.com", Some("t1")));
        assert!(hint.len() < 400, "triage hint too long: {} chars", hint.len());
    }
}
