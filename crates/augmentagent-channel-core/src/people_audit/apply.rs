//! `wiki people-audit --list <file>` (#3050): act on a reviewed audit.
//!
//! The list is the audit's own JSON after the owner deleted the rows to keep.
//! Every row is judged again first, and a page whose class changed since, or
//! that has a message from the owner, is left alone. So an old or hand-edited
//! list cannot touch a real contact.
//!
//! | Class | Change |
//! |---|---|
//! | organization | the page moves to `orgs/`; a redirect stays in `people/` |
//! | one-way sender, unnamed | `status: deprecated`, with the reason |
//!
//! Nothing is deleted or merged. Before the first change every page is saved
//! to one undo file outside the wiki; [`undo`] puts back each page that nobody
//! has edited since.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use augmentagent_store::Store;
use augmentagent_wiki::person_save::{check_person_page, save_person_page};
use augmentagent_wiki::WikiLayout;
use serde::{Deserialize, Serialize};

use super::{audit, Class};

/// The part of a [`super::Report`] this step reads.
#[derive(Debug, Deserialize)]
pub struct ReviewedList {
    proposed: Vec<ReviewedRow>,
}

#[derive(Debug, Deserialize)]
struct ReviewedRow {
    slug: String,
    class: Class,
}

/// One file as it was and as this step leaves it. `None`: no file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Change {
    /// Relative to the wiki.
    path: PathBuf,
    before: Option<String>,
    after: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub slug: String,
    pub why: &'static str,
}

#[derive(Debug, Default)]
pub struct Plan {
    /// The changes of one page belong together and are undone together.
    pages: Vec<(String, Vec<Change>)>,
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub changed: usize,
    pub skipped: Vec<Skipped>,
    /// What [`undo`] takes. `None` when nothing was planned.
    pub undo_file: Option<PathBuf>,
}

/// What applying `list` would do now. Reads only.
pub fn plan(store: &Store, wiki_root: &Path, list: &ReviewedList) -> anyhow::Result<Plan> {
    let layout = WikiLayout::new(wiki_root);
    let now = audit(store, wiki_root)?;
    let mut plan = Plan::default();
    for row in &list.proposed {
        match plan_row(&layout, &now, row)? {
            _ if plan.pages.iter().any(|(slug, _)| *slug == row.slug) => {}
            Ok(changes) => plan.pages.push((row.slug.clone(), changes)),
            Err(why) => plan.skipped.push(Skipped { slug: row.slug.clone(), why }),
        }
    }
    Ok(plan)
}

/// Outer error: the disk. Inner error: why this page is left alone.
fn plan_row(layout: &WikiLayout, now: &super::Report, row: &ReviewedRow) -> anyhow::Result<Result<Vec<Change>, &'static str>> {
    // The slug comes from a file. A row the audit just made names a real page.
    let Some(current) = now.proposed.iter().find(|r| r.slug == row.slug) else {
        return Ok(Err("no longer proposed"));
    };
    if current.class != row.class {
        return Ok(Err("classified differently now"));
    }
    if current.counts.from_owner > 0 {
        return Ok(Err("the owner wrote to them"));
    }
    let file = format!("{}.md", row.slug);
    let page = layout.people_dir().join(&file);
    let before = std::fs::read_to_string(&page).with_context(|| format!("read {}", page.display()))?;
    let people = |after: String| Change { path: Path::new("people").join(&file), before: Some(before.clone()), after };
    let changes = match row.class {
        Class::Organization => {
            if layout.orgs_dir().join(&file).symlink_metadata().is_ok() {
                return Ok(Err("orgs/ already has a page with this name"));
            }
            let (Some(org), Some(stub)) = (org_page(&before), redirect_page(&before, &row.slug)) else {
                return Ok(Err("no front matter to edit"));
            };
            // The new page first: a stop in between leaves both, not neither.
            vec![Change { path: Path::new("orgs").join(&file), before: None, after: org }, people(stub)]
        }
        Class::OneWaySender | Class::Unnamed => {
            let why = if row.class == Class::Unnamed { "unnamed" } else { "one-way-sender" };
            let set = [("status", "deprecated".to_string()), ("deprecated_because", why.to_string())];
            let Some(after) = with_front_matter(&before, &set) else {
                return Ok(Err("no front matter to edit"));
            };
            vec![people(after)]
        }
        Class::Contact | Class::NoEvidence => return Ok(Err("nothing is proposed for this class")),
    };
    let saves = |c: &Change| check_person_page(c.before.as_deref(), &c.after, true).is_ok();
    // Undoing is the same save the other way round.
    let undoes = |c: &Change| c.before.as_deref().is_none_or(|before| check_person_page(Some(&c.after), before, true).is_ok());
    if !changes.iter().all(|c| saves(c) && undoes(c)) {
        return Ok(Err("the front matter could not be changed safely"));
    }
    Ok(Ok(changes))
}

/// `(front matter lines, the rest from the closing fence)`.
fn split(page: &str) -> Option<(Vec<&str>, &str)> {
    let rest = page.strip_prefix("---\n")?;
    let end = rest.find("\n---\n")?;
    Some((rest[..end].lines().collect(), &rest[end + 1..]))
}

fn is_key(line: &str, key: &str) -> bool {
    line.strip_prefix(key).is_some_and(|rest| rest.starts_with(':'))
}

/// The page with these top-level scalars set and every other byte as it was.
/// A key goes where it already is, else at the end.
fn with_front_matter(page: &str, set: &[(&str, String)]) -> Option<String> {
    let (lines, rest) = split(page)?;
    let mut out: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
    for (key, value) in set {
        let line = format!("{key}: {value}");
        match out.iter().position(|l| is_key(l, key)) {
            Some(at) => out[at] = line,
            None => out.push(line),
        }
    }
    Some(format!("---\n{}\n{rest}", out.join("\n")))
}

fn org_page(page: &str) -> Option<String> {
    let (lines, _) = split(page)?;
    let mut set = vec![("kind", "org".to_string())];
    if lines.iter().any(|line| is_key(line, "type")) {
        set.push(("type", "Organization".to_string()));
    }
    with_front_matter(page, &set)
}

/// What stays in `people/`, so links and searches still lead to the page.
/// Identity lookup and the dashboard skip a page with `redirect:`.
fn redirect_page(page: &str, slug: &str) -> Option<String> {
    let (lines, _) = split(page)?;
    let kept: Vec<&str> = lines.into_iter().filter(|l| is_key(l, "kind") || is_key(l, "name")).collect();
    let kept: String = kept.iter().map(|line| format!("{line}\n")).collect();
    Some(format!("---\n{kept}status: deprecated\nredirect: /orgs/{slug}.md\n---\n\nMoved to [orgs/{slug}.md](../orgs/{slug}.md).\n"))
}

impl Plan {
    /// Counts only: safe to print where page names are not.
    pub fn summary(&self) -> String {
        let moves = self.pages.iter().filter(|(_, changes)| changes.len() > 1).count();
        format!("{} pages to move to orgs/, {} to mark deprecated, {} left alone.", moves, self.pages.len() - moves, self.skipped.len())
    }

    /// Carry the plan out. `undo_dir` must be outside the wiki, which is synced.
    pub fn apply(self, wiki_root: &Path, undo_dir: &Path) -> anyhow::Result<Outcome> {
        let mut outcome = Outcome { skipped: self.skipped, ..Default::default() };
        if self.pages.is_empty() {
            return Ok(outcome);
        }
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(undo_dir)?;
        anyhow::ensure!(!undo_dir.canonicalize()?.starts_with(wiki_root.canonicalize()?), "the undo file has to be outside the wiki");
        let undo_file = undo_dir.join(format!("{}.json", chrono::Utc::now().format("%Y%m%dT%H%M%S%6fZ")));
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&undo_file)?;
        file.write_all(&serde_json::to_vec_pretty(&self.pages)?)?;
        file.sync_all()?;
        outcome.undo_file = Some(undo_file);
        for (slug, changes) in &self.pages {
            let mut saved = 0;
            let result = changes.iter().try_for_each(|c| {
                save_person_page(&wiki_root.join(&c.path), c.before.as_deref(), &c.after, true).map(|()| saved += 1)
            });
            match result {
                Ok(()) => outcome.changed += 1,
                Err(e) if e.is_page_specific() => {
                    // Someone is writing this page: take back its first half.
                    restore(wiki_root, &changes[..saved])?;
                    outcome.skipped.push(Skipped { slug: slug.clone(), why: "it changed while this ran" });
                }
                Err(e) => return Err(e).with_context(|| format!("stopped after {} pages; undo with the undo file", outcome.changed)),
            }
        }
        Ok(outcome)
    }
}

/// Put back what [`Plan::apply`] changed. A page edited since is left alone.
pub fn undo(wiki_root: &Path, undo_file: &Path) -> anyhow::Result<Outcome> {
    let text = std::fs::read_to_string(undo_file).with_context(|| format!("read {}", undo_file.display()))?;
    let pages: Vec<(String, Vec<Change>)> = serde_json::from_str(&text).context("this is not an undo file")?;
    let plain = |path: &Path| path.components().count() == 2 && (path.starts_with("people") || path.starts_with("orgs"));
    anyhow::ensure!(pages.iter().flat_map(|(_, c)| c).all(|c| plain(&c.path)), "this is not an undo file");
    let mut outcome = Outcome::default();
    for (slug, changes) in &pages {
        if restore(wiki_root, changes)? {
            outcome.changed += 1;
        } else {
            outcome.skipped.push(Skipped { slug: slug.clone(), why: "edited since, or already undone" });
        }
    }
    Ok(outcome)
}

/// Whether the page is back. All of its files have to be as `apply` left them,
/// or already as they were before, or none is touched.
fn restore(wiki_root: &Path, changes: &[Change]) -> anyhow::Result<bool> {
    let read = |path: &Path| match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let mut changed = Vec::new();
    for change in changes {
        let current = read(&wiki_root.join(&change.path))?;
        if current.as_deref() == Some(&change.after) {
            changed.push(change);
        } else if current != change.before {
            return Ok(false);
        }
    }
    // The person page first, so a stop in between never leaves neither.
    for change in changed.iter().rev() {
        let path = wiki_root.join(&change.path);
        match &change.before {
            Some(before) => save_person_page(&path, Some(&change.after), before, true)?,
            None => std::fs::remove_file(&path)?,
        }
    }
    Ok(!changed.is_empty())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fixture, Fixture};
    use super::*;
    use std::collections::BTreeMap;

    fn wiki(f: &Fixture) -> PathBuf {
        f.dir.path().join("wiki")
    }

    fn files(f: &Fixture) -> BTreeMap<PathBuf, String> {
        ["people", "orgs"]
            .iter()
            .filter_map(|dir| std::fs::read_dir(wiki(f).join(dir)).ok())
            .flatten()
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.strip_prefix(wiki(f)).unwrap().to_path_buf(), std::fs::read_to_string(&path).unwrap()))
            .collect()
    }

    /// The report as `--json` writes it, read back as the reviewed list.
    fn reviewed(f: &Fixture) -> ReviewedList {
        serde_json::from_str(&serde_json::to_string(&f.audit()).unwrap()).unwrap()
    }

    fn sample() -> Fixture {
        let f = fixture();
        std::fs::create_dir(wiki(&f).join("orgs")).unwrap();
        f.page("example-club", "type: Person\nkind: org\nname: \"Example Club\"\nidentities:\n  email: [\"info@example.org\"]\n");
        f.person("example-digest", "newsletter@example.com");
        f.person("cold-pitch", "sam@vendor.example");
        f.message("cold-pitch", "email", false);
        f.page("12155550199", "kind: person\nidentities:\n  whatsapp: [\"12155550199\"]\n");
        f.person("friend", "pat@example.com");
        f.message("friend", "email", true);
        f
    }

    #[test]
    fn a_reviewed_list_moves_organizations_and_deprecates_the_rest_and_undoes() {
        let f = sample();
        let before = files(&f);
        let plan = plan(&f.store, &wiki(&f), &reviewed(&f)).unwrap();
        assert_eq!(plan.summary(), "2 pages to move to orgs/, 2 to mark deprecated, 0 left alone.");
        assert_eq!(files(&f), before, "planning is the dry run");
        let done = plan.apply(&wiki(&f), &f.dir.path().join("undo")).unwrap();
        assert_eq!((done.changed, done.skipped.len()), (4, 0));
        let after = files(&f);
        let page = |path: &str| after[Path::new(path)].as_str();
        assert_eq!(page("orgs/example-club.md"), before[Path::new("people/example-club.md")].replace("type: Person", "type: Organization"));
        assert!(page("orgs/example-digest.md").contains("kind: org\n") && page("orgs/example-digest.md").contains("newsletter@example.com"));
        assert!(page("people/example-club.md").contains("redirect: /orgs/example-club.md\n"));
        assert!(page("people/cold-pitch.md").contains("status: deprecated\ndeprecated_because: one-way-sender\n---\n"));
        assert!(page("people/cold-pitch.md").contains("Synthetic."), "the text stays");
        assert!(page("people/12155550199.md").contains("deprecated_because: unnamed\n"));
        assert_eq!(page("people/friend.md"), before[Path::new("people/friend.md")]);
        // Only the friend is a person page now, and nothing is left to propose.
        let index = augmentagent_wiki::IdentityIndex::build(&WikiLayout::new(wiki(&f))).unwrap();
        assert_eq!(index.pages().iter().map(|p| p.slug.as_str()).collect::<Vec<_>>(), ["friend"]);
        assert!(f.audit().proposed.is_empty());

        let undo_file = done.undo_file.unwrap();
        assert_eq!(undo(&wiki(&f), &undo_file).unwrap().changed, 4);
        assert_eq!(files(&f), before);
        assert_eq!(undo(&wiki(&f), &undo_file).unwrap().changed, 0, "a second undo finds nothing");
    }

    #[test]
    fn only_listed_pages_that_are_still_proposed_are_touched() {
        let f = sample();
        let mut list = reviewed(&f);
        list.proposed.retain(|row| row.slug == "cold-pitch");
        let row = |slug: &str, class| ReviewedRow { slug: slug.into(), class };
        list.proposed.push(row("friend", Class::OneWaySender));
        list.proposed.push(row("example-club", Class::Unnamed));
        list.proposed.push(row("../about/me", Class::OneWaySender));
        // The owner answers after the review.
        f.message("cold-pitch", "email", true);
        let before = files(&f);
        let plan = plan(&f.store, &wiki(&f), &list).unwrap();
        assert_eq!(plan.skipped.len(), 4, "{:?}", plan.skipped);
        let done = plan.apply(&wiki(&f), &f.dir.path().join("undo")).unwrap();
        assert_eq!((done.changed, done.undo_file), (0, None));
        assert_eq!(files(&f), before);
        assert!(!f.dir.path().join("undo").exists());
    }

    #[test]
    fn an_organization_the_owner_writes_to_or_that_exists_already_stays() {
        let f = sample();
        f.message("example-club", "email", true);
        std::fs::write(wiki(&f).join("orgs/example-digest.md"), "---\nkind: org\n---\nOther.\n").unwrap();
        let plan = plan(&f.store, &wiki(&f), &reviewed(&f)).unwrap();
        let skipped: Vec<_> = plan.skipped.iter().map(|s| (s.slug.as_str(), s.why)).collect();
        assert_eq!(skipped, [("example-club", "the owner wrote to them"), ("example-digest", "orgs/ already has a page with this name")]);
    }

    #[test]
    fn a_page_edited_in_the_meantime_is_neither_overwritten_nor_undone() {
        let f = sample();
        let list = reviewed(&f);
        let page = wiki(&f).join("people/example-club.md");
        let edited = std::fs::read_to_string(&page).unwrap() + "\nNew.\n";
        // Between the plan and the write.
        let planned = plan(&f.store, &wiki(&f), &list).unwrap();
        std::fs::write(&page, &edited).unwrap();
        let done = planned.apply(&wiki(&f), &f.dir.path().join("undo")).unwrap();
        assert_eq!((done.changed, done.skipped.len()), (3, 1));
        assert_eq!(std::fs::read_to_string(&page).unwrap(), edited);
        assert!(!wiki(&f).join("orgs/example-club.md").exists(), "no half move");
        // Between the write and the undo.
        let pitch = wiki(&f).join("people/cold-pitch.md");
        let edited = std::fs::read_to_string(&pitch).unwrap() + "\nNew.\n";
        std::fs::write(&pitch, &edited).unwrap();
        let undone = undo(&wiki(&f), &done.undo_file.unwrap()).unwrap();
        assert_eq!(undone.changed, 2);
        assert!(undone.skipped.iter().any(|s| s.slug == "cold-pitch"));
        assert_eq!(std::fs::read_to_string(&pitch).unwrap(), edited);
    }

    #[test]
    fn the_undo_file_is_private_outside_the_wiki_and_checked() {
        use std::os::unix::fs::PermissionsExt;
        let f = sample();
        let planned = || plan(&f.store, &wiki(&f), &reviewed(&f)).unwrap();
        let before = files(&f);
        assert!(planned().apply(&wiki(&f), &wiki(&f).join("undo")).is_err());
        assert_eq!(files(&f), before);
        let done = planned().apply(&wiki(&f), &f.dir.path().join("undo")).unwrap();
        let mode = std::fs::metadata(done.undo_file.unwrap()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let forged = f.dir.path().join("forged.json");
        std::fs::write(&forged, r#"[["x",[{"path":"people/../../x","before":null,"after":""}]]]"#).unwrap();
        assert!(undo(&wiki(&f), &forged).is_err());
    }
}
