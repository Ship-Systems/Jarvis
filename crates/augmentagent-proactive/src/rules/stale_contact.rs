//! Stale-contact rule.
//!
//! Walks `wiki/people/*.md`, resolves each page's contact cadence and emits
//! one signal per person whose last touch is older than their cadence.
//! "Last touch" is the newest stored contact in either direction
//! (`Store::last_contacts`) or logged `## Interactions` entry. Only when there
//! is neither does the page's `updated:` (fallback `created:`) date decide
//! whether to nudge, and the nudge then says no contact is on record. Pages
//! with no explicit cadence are skipped — the engine only enforces cadences
//! the user configured via the CRM form.

use std::collections::BTreeMap;

use async_trait::async_trait;
use augmentagent_wiki::crm_contacts::load_contacts;
use chrono::{DateTime, NaiveDate, Utc};

use crate::person::parse_people_dir;
use crate::scan::{
    Cadence, ProactiveSignal, ScanCtx, ScheduledScan, SignalKind, SuggestedAction, Urgency,
};

pub struct StaleContactScan;

#[async_trait]
impl ScheduledScan for StaleContactScan {
    fn id(&self) -> &'static str {
        "stale_contact"
    }

    fn cadence(&self) -> Cadence {
        Cadence::Daily
    }

    async fn scan(&self, ctx: &ScanCtx) -> anyhow::Result<Vec<ProactiveSignal>> {
        let now = Utc::now();
        let today = now.date_naive();
        let mut out = Vec::new();
        let messages = ctx.store.last_contacts(now.timestamp_millis())?;
        let logged: BTreeMap<String, NaiveDate> = load_contacts(&ctx.wiki.people_dir())
            .into_iter()
            .filter_map(|c| Some((c.slug, c.last_interaction?)))
            .collect();

        for page in parse_people_dir(&ctx.wiki.people_dir()) {
            if !page.cadence_explicit {
                continue;
            }
            let contact = messages
                .get(&page.slug)
                .and_then(|c| DateTime::from_timestamp_millis(c.any_contact()?))
                .map(|at| at.date_naive())
                .max(logged.get(&page.slug).copied());
            let Some(last) = contact.or(page.last_touch) else {
                continue;
            };
            let age_days = (today - last).num_days();
            if age_days <= page.cadence_days {
                continue;
            }

            let overdue_by = age_days - page.cadence_days;
            let name = page.display_name();
            let urgency = if overdue_by >= page.cadence_days {
                Urgency::High
            } else {
                Urgency::Normal
            };

            let headline = format!("Reconnect with {name}");
            // The page's edit date is no contact, so its age is never shown.
            let (detail, gap) = if contact.is_some() {
                (
                    format!(
                        "Last interaction {age_days}d ago; your cadence for this contact is \
                         {cadence}d (overdue by {overdue_by}d). Source: `people/{slug}.md`.",
                        cadence = page.cadence_days,
                        slug = page.slug,
                    ),
                    format!("It's been {age_days} days since the last contact."),
                )
            } else {
                (
                    format!(
                        "No recorded contact; your cadence for this contact is {cadence}d. \
                         Source: `people/{slug}.md`.",
                        cadence = page.cadence_days,
                        slug = page.slug,
                    ),
                    "There is no recorded contact with them, so don't say how long it has been."
                        .to_string(),
                )
            };
            let dedup = format!("stale_contact:{}", page.slug);

            out.push(
                ProactiveSignal::new(
                    SignalKind::StaleContact,
                    urgency,
                    headline,
                    detail,
                    dedup,
                )
                .with_person(&page.slug)
                .with_action(SuggestedAction {
                    label: format!("Draft a check-in to {name}"),
                    draft_prompt: Some(format!(
                        "Write a short, warm check-in message to {name}. {gap} Keep it \
                         light and low-pressure. Ground any specifics in `people/{slug}.md`.",
                        slug = page.slug,
                    )),
                }),
            );
        }

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_wiki::WikiLayout;

    fn ctx_with_pages(
        pages: &[(&str, &str)],
    ) -> (tempfile::TempDir, tempfile::TempDir, ScanCtx) {
        let (dbd, store) = crate::testutil::test_store();
        let wd = tempfile::tempdir().unwrap();
        let layout = WikiLayout::new(wd.path().to_path_buf());
        layout.bootstrap().unwrap();
        for (slug, body) in pages {
            std::fs::write(layout.person_page(&format!("{slug}@x.example.com")), body).unwrap();
        }
        let ctx = ScanCtx::new(store, wd.path().to_path_buf(), 0);
        (dbd, wd, ctx)
    }

    #[tokio::test]
    async fn fires_for_overdue_explicit_cadence() {
        let old = (Utc::now().date_naive() - chrono::Duration::days(60))
            .format("%Y-%m-%d")
            .to_string();
        let body =
            format!("---\nname: Jane\ncadence: weekly\nupdated: {old}\n---\n\n# Jane\n");
        let (_a, _b, ctx) = ctx_with_pages(&[("jane", &body)]);
        let sigs = StaleContactScan.scan(&ctx).await.unwrap();
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].kind, SignalKind::StaleContact);
        assert!(sigs[0].headline.contains("Jane"));
        assert!(sigs[0].suggested_action.is_some());
    }

    #[tokio::test]
    async fn silent_for_recent_contact() {
        let recent = Utc::now().date_naive().format("%Y-%m-%d").to_string();
        let body =
            format!("---\nname: Jane\ncadence: monthly\nupdated: {recent}\n---\n# Jane\n");
        let (_a, _b, ctx) = ctx_with_pages(&[("jane", &body)]);
        assert!(StaleContactScan.scan(&ctx).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn skips_pages_without_explicit_cadence() {
        let old = (Utc::now().date_naive() - chrono::Duration::days(400))
            .format("%Y-%m-%d")
            .to_string();
        let body = format!("---\nname: NoCad\nupdated: {old}\n---\n# NoCad\n");
        let (_a, _b, ctx) = ctx_with_pages(&[("nocad", &body)]);
        assert!(StaleContactScan.scan(&ctx).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn escalates_when_far_overdue() {
        let old = (Utc::now().date_naive() - chrono::Duration::days(40))
            .format("%Y-%m-%d")
            .to_string();
        let body = format!("---\nname: J\ncadence: weekly\nupdated: {old}\n---\n# J\n");
        let (_a, _b, ctx) = ctx_with_pages(&[("j", &body)]);
        let sigs = StaleContactScan.scan(&ctx).await.unwrap();
        assert_eq!(sigs[0].urgency, Urgency::High);
    }

    fn day(ago: i64) -> String {
        (Utc::now().date_naive() - chrono::Duration::days(ago)).format("%Y-%m-%d").to_string()
    }

    /// A weekly contact whose page was edited `edited` days ago.
    fn weekly_page(edited: i64, body: &str) -> String {
        format!("---\nname: Sam\ncadence: weekly\nupdated: {}\n---\n\n# Sam\n{body}", day(edited))
    }

    /// Runs the rule for one page and one DM with them `days` ago, if any.
    async fn scan_with_dm(page: &str, dm: Option<(bool, i64)>) -> Vec<ProactiveSignal> {
        let (_a, _b, ctx) = ctx_with_pages(&[("sam", page)]);
        let path = ctx.wiki.person_page("sam@x.example.com");
        let slug = path.file_stem().unwrap().to_str().unwrap().to_string();
        if let Some((from_me, days)) = dm {
            let at = (Utc::now() - chrono::Duration::days(days)).timestamp_millis();
            ctx.store
                .with_conn(|c| {
                    c.execute(
                        "INSERT INTO message_people(handle, person_key) VALUES ('phone:+15550000001', ?1)",
                        [&slug],
                    )?;
                    c.execute(
                        "INSERT INTO message_index(message_id, platform, conv_kind, conversation_id, \
                         sender_handle, counterpart_handle, from_me, ts_ms, has_attachment, extractor_version) \
                         VALUES ('m1', 'imessage', 'dm', 'imessage:+15550000001', \
                         CASE WHEN ?1 THEN 'me' ELSE 'phone:+15550000001' END, 'phone:+15550000001', ?1, ?2, 0, 4)",
                        augmentagent_store::rusqlite::params![from_me, at],
                    )
                })
                .unwrap();
        }
        StaleContactScan.scan(&ctx).await.unwrap()
    }

    #[tokio::test]
    async fn recent_page_edit_does_not_hide_an_old_last_message() {
        let sigs = scan_with_dm(&weekly_page(0, ""), Some((false, 30))).await;
        assert_eq!(sigs.len(), 1);
        assert!(sigs[0].detail.contains("30d ago"), "{}", sigs[0].detail);
    }

    #[tokio::test]
    async fn recent_message_silences_an_old_page() {
        assert!(scan_with_dm(&weekly_page(60, ""), Some((false, 1))).await.is_empty());
    }

    #[tokio::test]
    async fn logged_interaction_silences_the_rule() {
        let log = |ago| format!("\n## Interactions\n\n- {}: coffee\n", day(ago));
        let page = weekly_page(60, &log(1));
        assert!(scan_with_dm(&page, None).await.is_empty());
        // The newer of the log and the messages counts.
        assert!(scan_with_dm(&page, Some((false, 30))).await.is_empty());
        let sigs = scan_with_dm(&weekly_page(0, &log(20)), None).await;
        assert!(sigs[0].detail.contains("20d ago"), "{}", sigs[0].detail);
    }

    #[tokio::test]
    async fn owner_message_without_an_answer_counts_as_contact() {
        assert!(scan_with_dm(&weekly_page(60, ""), Some((true, 1))).await.is_empty());
    }

    #[tokio::test]
    async fn no_recorded_contact_is_worded_honestly() {
        let sigs = scan_with_dm(&weekly_page(60, ""), None).await;
        let detail = &sigs[0].detail;
        assert!(detail.contains("No recorded contact"), "{detail}");
        let prompt = sigs[0].suggested_action.as_ref().unwrap().draft_prompt.as_ref().unwrap();
        for text in [detail, prompt] {
            assert!(!text.contains("60") && !text.contains("53"), "{text}");
        }
        assert!(!prompt.contains("days since"), "{prompt}");
    }
}
