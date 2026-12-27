//! #3319 — `augmentagent person consolidate`: fold `## Merged from` blocks on
//! person pages back into one section per heading
//! ([`augmentagent_wiki::person_consolidate`]). Dry-run report by default;
//! `--apply` rewrites each changed page under its wiki page lock, re-reading
//! it inside the lock so a concurrent ingest write is never lost.
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use augmentagent_wiki::person_consolidate::consolidate_person_page;
use augmentagent_wiki::person_save::save_person_page_locked;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PageChange {
    pub slug: String,
    pub folded: Vec<String>,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct ConsolidateReport {
    pub scanned: usize,
    pub changed: Vec<PageChange>,
    pub applied: bool,
}

fn pages(people: &Path, slug: Option<&str>) -> Result<Vec<(String, PathBuf)>> {
    if let Some(slug) = slug {
        if slug.is_empty() || !slug.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) || slug.contains("..") {
            bail!("not a person slug: {slug}");
        }
        let path = people.join(format!("{slug}.md"));
        if !path.is_file() {
            bail!("no person page {}", path.display());
        }
        return Ok(vec![(slug.to_string(), path)]);
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(people).with_context(|| format!("reading {}", people.display()))? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") || !path.is_file() {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            out.push((stem.to_string(), path));
        }
    }
    out.sort();
    Ok(out)
}

pub async fn consolidate_people(wiki: &Path, slug: Option<&str>, apply: bool) -> Result<ConsolidateReport> {
    let people = wiki.join("people");
    let mut report = ConsolidateReport { applied: apply, ..Default::default() };
    for (slug, path) in pages(&people, slug)? {
        report.scanned += 1;
        let src = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let dry = consolidate_person_page(&src);
        if !dry.changed {
            continue;
        }
        let folded = if apply {
            let p = path.clone();
            let saved = augmentagent_wiki::with_page_lock(&path, move || async move {
                let src = std::fs::read_to_string(&p)?;
                let r = consolidate_person_page(&src);
                if r.changed {
                    if let Err(e) = save_person_page_locked(&p, Some(&src), &r.content, false) {
                        return if e.is_page_specific() { Ok(Err(e)) } else { Err(e.into()) };
                    }
                }
                Ok::<_, anyhow::Error>(Ok(r.folded))
            })
            .await?;
            match saved {
                Ok(folded) => folded,
                Err(e) => {
                    tracing::warn!(slug = %slug, problem = %e, "person consolidate: page skipped");
                    continue;
                }
            }
        } else {
            dry.folded
        };
        report.changed.push(PageChange { slug, folded });
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESSY: &str = "---\nkind: person\nname: Jane Doe\n---\n\n## Identity\n\nJane.\n\n## Merged from jdoe\n\n# J Doe\n\n## Identity\n\nJD.\n";
    const CLEAN: &str = "---\nkind: person\nname: Sam Roe\n---\n\n## Identity\n\nSam.\n";

    fn wiki() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("people")).unwrap();
        std::fs::write(d.path().join("people/jane-doe.md"), MESSY).unwrap();
        std::fs::write(d.path().join("people/sam-roe.md"), CLEAN).unwrap();
        std::fs::write(d.path().join("people/notes.txt"), MESSY).unwrap();
        d
    }

    #[tokio::test]
    async fn dry_run_reports_and_writes_nothing() {
        let d = wiki();
        let r = consolidate_people(d.path(), None, false).await.unwrap();
        assert_eq!(r.scanned, 2, "only .md pages");
        assert_eq!(r.changed, vec![PageChange { slug: "jane-doe".into(), folded: vec!["jdoe".into()] }]);
        assert!(!r.applied);
        assert_eq!(std::fs::read_to_string(d.path().join("people/jane-doe.md")).unwrap(), MESSY);
    }

    #[tokio::test]
    async fn apply_rewrites_only_changed_pages_and_a_rerun_finds_nothing() {
        let d = wiki();
        let r = consolidate_people(d.path(), None, true).await.unwrap();
        assert!(r.applied);
        assert_eq!(r.changed.len(), 1);
        let page = std::fs::read_to_string(d.path().join("people/jane-doe.md")).unwrap();
        assert_eq!(page.matches("## Identity").count(), 1, "{page}");
        assert!(page.contains("- Merged from jdoe"), "{page}");
        assert_eq!(std::fs::read_to_string(d.path().join("people/sam-roe.md")).unwrap(), CLEAN);
        let again = consolidate_people(d.path(), None, true).await.unwrap();
        assert!(again.changed.is_empty());
    }

    #[tokio::test]
    async fn one_slug_limits_the_run_and_a_missing_one_is_an_error() {
        let d = wiki();
        let r = consolidate_people(d.path(), Some("sam-roe"), true).await.unwrap();
        assert_eq!(r.scanned, 1);
        assert!(r.changed.is_empty());
        assert_eq!(std::fs::read_to_string(d.path().join("people/jane-doe.md")).unwrap(), MESSY);
        assert!(consolidate_people(d.path(), Some("nobody"), false).await.is_err());
        assert!(consolidate_people(d.path(), Some("../etc/passwd"), false).await.is_err());
    }
}
