//! #3659 — undo a model edit that broke a person page.
//!
//! Ingest lets the model edit YAML by hand. One bad line makes
//! [`IdentityIndex`](augmentagent_wiki::IdentityIndex) skip the page, and the
//! person silently stops resolving. Code that writes a page checks it first
//! ([`augmentagent_wiki::person_save`]); a model writes the file directly, so
//! its pages are checked after the turn and a broken one is put back.
//!
//! Accepted limits: wiki sync may commit a broken page in the seconds before
//! it is restored, and a valid edit made during the same turn is lost with
//! the broken one. The rejected text is kept in [`rejected_dir`].

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};

use augmentagent_wiki::person_save::{check_person_page, PageProblem};
use augmentagent_wiki::{with_page_lock, WikiLayout};
use tracing::warn;

/// Rejected pages kept, newest first.
pub const MAX_REJECTED: usize = 50;

type Pages = BTreeMap<PathBuf, Vec<u8>>;

/// Where rejected page text is kept, outside the wiki. `None` without a
/// state directory; the page is restored all the same.
pub fn rejected_dir() -> Option<PathBuf> {
    Some(crate::state_dir::state_dir()?.join("rejected-person-pages"))
}

/// The rejected pages kept in `dir`, oldest first: names start with the time.
pub fn rejected_pages(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut pages: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| is_page(p)).collect();
    pages.sort();
    pages
}

/// Run `turn`, a model call that may write the wiki, then restore every
/// person page it left broken. Runs whatever the turn returned: a turn that
/// failed half-way may already have written.
pub async fn guard_person_pages<T>(wiki_root: &Path, turn: impl Future<Output = T>) -> T {
    guard_with(wiki_root, rejected_dir(), turn).await
}

async fn guard_with<T>(
    wiki_root: &Path,
    rejected: Option<PathBuf>,
    turn: impl Future<Output = T>,
) -> T {
    let people = WikiLayout::new(wiki_root.to_path_buf()).people_dir();
    let before = read_pages(people.clone()).await;
    let out = turn.await;
    let Some(before) = before else {
        return out;
    };
    let after = read_pages(people).await.unwrap_or_default();
    for (path, text) in after {
        let earlier = before.get(&path);
        if earlier == Some(&text) || check(earlier, &text).is_ok() {
            continue;
        }
        let undone = with_page_lock(&path, || async {
            undo_broken_edit(&path, earlier, rejected.as_deref()).map_err(anyhow::Error::from)
        });
        let slug = path.file_stem().unwrap_or_default().to_string_lossy();
        match undone.await {
            Ok(Some(problem)) => {
                warn!(slug = %slug, %problem, "wiki: undid a model edit that broke a person page")
            }
            Ok(None) => {}
            Err(e) => warn!(slug = %slug, "wiki: could not restore a broken person page: {e}"),
        }
    }
    out
}

/// Check the page as it is now, not as it was listed: whoever changed it since
/// may have repaired it. `None` when there was nothing to undo.
fn undo_broken_edit(
    path: &Path,
    earlier: Option<&Vec<u8>>,
    rejected: Option<&Path>,
) -> io::Result<Option<PageProblem>> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        // A person merge deletes stubs.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let Err(problem) = check(earlier, &text) else {
        return Ok(None);
    };
    if let Some(dir) = rejected {
        if let Err(e) = keep_rejected(dir, path, &text) {
            warn!("wiki: could not keep a rejected person page: {e}");
        }
    }
    match earlier {
        Some(earlier) => {
            let tmp = path.with_extension(format!("md.restore-{}.tmp", std::process::id()));
            std::fs::write(&tmp, earlier)?;
            std::fs::rename(&tmp, path)?;
        }
        None => std::fs::remove_file(path)?,
    }
    Ok(Some(problem))
}

fn check(before: Option<&Vec<u8>>, after: &[u8]) -> Result<(), PageProblem> {
    let after = std::str::from_utf8(after).map_err(|_| PageProblem::Unparseable { line: None })?;
    // A page that was not text before protects nothing.
    let before = match before.map(|b| std::str::from_utf8(b)) {
        Some(Err(_)) => return Ok(()),
        Some(Ok(text)) => Some(text),
        None => None,
    };
    // A missing name is not breakage.
    check_person_page(before, after, true)
}

fn is_page(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "md")
        && !matches!(path.file_name().and_then(|n| n.to_str()), Some("index.md" | "log.md"))
}

/// Every person page. `None` when the directory is there but unreadable:
/// without a baseline, every page would look new and could be removed.
async fn read_pages(people: PathBuf) -> Option<Pages> {
    let read = move || -> io::Result<Pages> {
        let entries = match std::fs::read_dir(&people) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Pages::new()),
            Err(e) => return Err(e),
        };
        let mut pages = Pages::new();
        for entry in entries {
            let path = entry?.path();
            if !is_page(&path) || !path.is_file() {
                continue;
            }
            match std::fs::read(&path) {
                Ok(text) => pages.insert(path, text),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
        }
        Ok(pages)
    };
    match tokio::task::spawn_blocking(read).await {
        Ok(Ok(pages)) => Some(pages),
        Ok(Err(e)) => {
            warn!("wiki: person pages are not checked after this turn: {e}");
            None
        }
        Err(_) => None,
    }
}

fn keep_rejected(dir: &Path, page: &Path, text: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let slug = page.file_stem().unwrap_or_default().to_string_lossy();
    let now = chrono::Utc::now().timestamp_micros();
    let name = format!("{now:020}-{slug}.md");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600).open(dir.join(name))?.write_all(text)?;
    let kept = rejected_pages(dir);
    for old in &kept[..kept.len().saturating_sub(MAX_REJECTED)] {
        std::fs::remove_file(old)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_wiki::IdentityIndex;

    const PAGE: &str = "---\nkind: person\nname: Pat Doe\nidentities:\n  email: [pat@example.com]\nupdated: 2026-11-02\n---\n\n# Pat Doe\n";

    fn broken() -> String {
        PAGE.replace("2026-11-02\n", "2026-11-02\n- id: source-fotw-1\n")
    }

    struct Wiki {
        dir: tempfile::TempDir,
    }

    impl Wiki {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("wiki/people")).unwrap();
            let wiki = Self { dir };
            wiki.write("pat-doe", PAGE);
            wiki
        }

        fn root(&self) -> PathBuf {
            self.dir.path().join("wiki")
        }

        fn page(&self, slug: &str) -> PathBuf {
            self.root().join(format!("people/{slug}.md"))
        }

        fn write(&self, slug: &str, text: &str) {
            std::fs::write(self.page(slug), text).unwrap();
        }

        fn read(&self, slug: &str) -> String {
            std::fs::read_to_string(self.page(slug)).unwrap()
        }

        fn rejected(&self) -> PathBuf {
            self.dir.path().join("state/rejected")
        }

        /// The text of every page kept aside.
        fn kept(&self) -> Vec<String> {
            let pages = rejected_pages(&self.rejected());
            pages.iter().map(|p| std::fs::read_to_string(p).unwrap()).collect()
        }

        async fn turn<T>(&self, edit: impl FnOnce(&Self) -> T) -> T {
            guard_with(&self.root(), Some(self.rejected()), async { edit(self) }).await
        }
    }

    #[tokio::test]
    async fn broken_model_edit_is_restored() {
        let wiki = Wiki::new();
        wiki.turn(|w| w.write("pat-doe", &broken())).await;
        assert_eq!(wiki.read("pat-doe"), PAGE);
        assert_eq!(wiki.kept(), [broken()]);
        let index = IdentityIndex::build(&WikiLayout::new(wiki.root())).unwrap();
        assert!(index.lookup("email", "pat@example.com").is_some());
        // Parses, but the person would no longer resolve.
        wiki.turn(|w| w.write("pat-doe", &PAGE.replace("pat@example.com", ""))).await;
        assert_eq!(wiki.read("pat-doe"), PAGE);
        // Not even text.
        wiki.turn(|w| std::fs::write(w.page("pat-doe"), [0xff, 0xfe]).unwrap()).await;
        assert_eq!(wiki.read("pat-doe"), PAGE);
    }

    #[tokio::test]
    async fn broken_new_page_is_removed_and_kept_aside() {
        let wiki = Wiki::new();
        wiki.turn(|w| w.write("new-one", &broken())).await;
        assert!(!wiki.page("new-one").exists());
        assert_eq!(wiki.kept(), [broken()]);
        assert_eq!(wiki.read("pat-doe"), PAGE);
    }

    #[tokio::test]
    async fn failed_turn_is_still_checked() {
        let wiki = Wiki::new();
        let out: anyhow::Result<String> = wiki
            .turn(|w| {
                w.write("pat-doe", &broken());
                anyhow::bail!("provider went away")
            })
            .await;
        assert_eq!(out.unwrap_err().to_string(), "provider went away");
        assert_eq!(wiki.read("pat-doe"), PAGE);
    }

    #[tokio::test]
    async fn good_edit_and_nameless_page_are_left_alone() {
        let wiki = Wiki::new();
        let edited = format!("{PAGE}\n## Tone\n\nShort.\n");
        let nameless = "---\nkind: person\nidentities:\n  slack: U00000001\n---\n# U00000001\n";
        // These two are not person pages.
        let derived = "- not a page\n";
        wiki.turn(|w| {
            w.write("pat-doe", &edited);
            w.write("nameless", nameless);
            w.write("index", derived);
            w.write("log", derived);
        })
        .await;
        assert_eq!(wiki.read("pat-doe"), edited);
        assert_eq!(wiki.read("nameless"), nameless);
        assert_eq!((wiki.read("index"), wiki.read("log")), (derived.into(), derived.into()));
        assert!(wiki.kept().is_empty());
    }

    /// The page is checked again under its lock, so an edit that repaired it
    /// after the turn is kept, not overwritten with the older text.
    #[test]
    fn restore_does_not_overwrite_a_newer_valid_edit() {
        let wiki = Wiki::new();
        let repaired = format!("{PAGE}\nrepaired\n");
        wiki.write("pat-doe", &repaired);
        let earlier = PAGE.as_bytes().to_vec();
        let undone =
            undo_broken_edit(&wiki.page("pat-doe"), Some(&earlier), Some(&wiki.rejected()));
        assert_eq!(undone.unwrap(), None);
        assert_eq!(wiki.read("pat-doe"), repaired);
        assert!(wiki.kept().is_empty());
    }

    #[tokio::test]
    async fn stub_merged_away_during_the_turn_stays_deleted() {
        let wiki = Wiki::new();
        wiki.write("pat_at_contact", PAGE);
        wiki.turn(|w| std::fs::remove_file(w.page("pat_at_contact")).unwrap()).await;
        assert!(!wiki.page("pat_at_contact").exists());
        assert!(wiki.kept().is_empty());
        let gone = undo_broken_edit(&wiki.page("pat_at_contact"), None, None);
        assert_eq!(gone.unwrap(), None);
    }

    #[tokio::test]
    async fn only_the_newest_rejected_pages_are_kept() {
        let wiki = Wiki::new();
        for i in 0..MAX_REJECTED + 2 {
            keep_rejected(&wiki.rejected(), &wiki.page("pat-doe"), i.to_string().as_bytes()).unwrap();
        }
        let kept = wiki.kept();
        assert_eq!(kept.len(), MAX_REJECTED);
        assert_eq!((kept[0].as_str(), kept.last().unwrap().as_str()), ("2", "51"));
    }
}
