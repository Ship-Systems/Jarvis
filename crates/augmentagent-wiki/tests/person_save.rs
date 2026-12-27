//! #3658 — a person page is checked before code saves it. Synthetic people.

use augmentagent_wiki::person_save::{
    check_person_page, save_person_page, save_person_page_locked, PageProblem, SaveError,
};
use augmentagent_wiki::{with_page_lock, IdentityIndex, WikiLayout};

const PAGE: &str = "---\nkind: person\nname: Pat Doe\nidentities:\n  email: [pat@example.com]\n  phone: [\"+15550000001\"]\nupdated: 2026-11-02\n---\n\n# Pat Doe\n";

fn check(before: &str, after: &str) -> Result<(), PageProblem> {
    check_person_page(Some(before), after, false)
}

/// The shape reported in #3296: a source item after the last scalar key.
#[test]
fn list_item_after_last_scalar_is_rejected() {
    let broken = PAGE.replace("2026-11-02\n", "2026-11-02\n- id: source-fotw-1\n");
    let problem = check(PAGE, &broken).unwrap_err();
    assert!(matches!(problem, PageProblem::Unparseable { .. }), "{problem}");
    assert!(!problem.to_string().contains("fotw"), "quotes the page: {problem}");
    let wrong_type = PAGE.replace("[pat@example.com]", "{a: secret}");
    let problem = check(PAGE, &wrong_type).unwrap_err();
    assert!(!problem.to_string().contains("secret"), "quotes the page: {problem}");
}

#[test]
fn dropping_an_identity_or_kind_is_rejected() {
    let no_phone = PAGE.replace("  phone: [\"+15550000001\"]\n", "");
    assert_eq!(check(PAGE, &no_phone), Err(PageProblem::LostIdentity(vec!["phone"])));
    assert_eq!(check(PAGE, &PAGE.replace("kind: person\n", "")), Err(PageProblem::LostKind));
    // Losing the closing `---` loses the whole block without a YAML error.
    assert!(check(PAGE, &PAGE.replace("\n---\n\n#", "\n\n#")).is_err());
    // The same number in another spelling is the same identity.
    let respelled = PAGE.replace("[\"+15550000001\"]", "\"(555) 000-0001\"");
    assert_eq!(check(PAGE, &respelled), Ok(()));
}

#[test]
fn a_new_page_needs_a_kind_and_a_name() {
    let new = |page: &str, unnamed| check_person_page(None, page, unnamed);
    assert_eq!(new(PAGE, false), Ok(()));
    assert_eq!(new("---\nname: Pat Doe\n---\n", false), Err(PageProblem::MissingKind));
    assert_eq!(new("# Pat Doe\n", true), Err(PageProblem::MissingKind));
    let nameless = PAGE.replace("name: Pat Doe\n", "");
    assert_eq!(new(&nameless, false), Err(PageProblem::MissingName));
    assert_eq!(new(&nameless, true), Ok(()));
    // Only new pages: most existing ones predate `name:`.
    assert_eq!(check(&nameless, &nameless.replace("11-02", "11-03")), Ok(()));
}

#[test]
fn old_page_without_kind_can_still_be_updated() {
    let old = "---\nidentities:\n  email: [pat@example.com]\n---\n# Pat\n";
    assert_eq!(check(old, &format!("{old}\n## Source\n\n- x\n")), Ok(()));
    assert_eq!(check("# Pat\n", "# Pat\n\nmore\n"), Ok(()));
}

#[test]
fn repairing_a_broken_page_is_accepted() {
    let broken = PAGE.replace("2026-11-02\n", "2026-11-02\n- id: source-fotw-1\n");
    assert_eq!(check(&broken, PAGE), Ok(()));
    assert_eq!(check(&broken, "---\nname: Pat Doe\n---\n"), Ok(()));
    assert!(check(&broken, &format!("{broken}\nmore\n")).is_err());
}

#[test]
fn page_turned_into_a_redirect_is_accepted() {
    let moved = "---\nkind: redirect\nredirect: people/pat-doe.md\n---\n";
    assert_eq!(check(PAGE, moved), Ok(()));
    // An existing redirect is no licence to drop identities later.
    let held = "---\nkind: person\nredirect: people/x.md\nidentities:\n  phone: [\"+15550000001\"]\n---\n";
    assert!(check(held, moved).is_err());
}

struct Wiki {
    _dir: tempfile::TempDir,
    layout: WikiLayout,
}

impl Wiki {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        Self { _dir: dir, layout }
    }

    fn page(&self) -> std::path::PathBuf {
        self.layout.people_dir().join("pat-doe.md")
    }

    fn files(&self) -> Vec<String> {
        std::fs::read_dir(self.layout.people_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

#[test]
fn rejected_save_leaves_the_file_untouched() {
    let w = Wiki::new();
    save_person_page(&w.page(), None, PAGE, false).unwrap();
    let broken = PAGE.replace("2026-11-02\n", "2026-11-02\n- id: x\n");
    let error = save_person_page(&w.page(), Some(PAGE), &broken, false).unwrap_err();
    assert!(matches!(error, SaveError::Rejected(_)) && error.is_page_specific(), "{error}");
    assert_eq!(std::fs::read_to_string(w.page()).unwrap(), PAGE);
    assert_eq!(w.files(), ["pat-doe.md"], "no temporary file is left");
    assert!(IdentityIndex::build(&w.layout).unwrap().lookup("email", "pat@example.com").is_some());
}

#[test]
fn save_is_refused_when_the_file_changed_since_it_was_read() {
    let w = Wiki::new();
    save_person_page(&w.page(), None, PAGE, false).unwrap();
    let theirs = format!("{PAGE}\ntheirs\n");
    save_person_page(&w.page(), Some(PAGE), &theirs, false).unwrap();
    let mine = format!("{PAGE}\nmine\n");
    for before in [Some(PAGE), None] {
        let error = save_person_page(&w.page(), before, &mine, false).unwrap_err();
        assert!(matches!(error, SaveError::Changed), "{error}");
    }
    assert_eq!(std::fs::read_to_string(w.page()).unwrap(), theirs);
    // A page deleted meanwhile, by a person merge, is not brought back.
    std::fs::remove_file(w.page()).unwrap();
    let error = save_person_page(&w.page(), Some(&theirs), &mine, false).unwrap_err();
    assert!(matches!(error, SaveError::Changed), "{error}");
    assert!(!w.page().exists());
}

#[cfg(unix)]
#[test]
fn a_save_keeps_the_files_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let w = Wiki::new();
    save_person_page(&w.page(), None, PAGE, false).unwrap();
    std::fs::set_permissions(w.page(), std::fs::Permissions::from_mode(0o600)).unwrap();
    save_person_page(&w.page(), Some(PAGE), &format!("{PAGE}\nmore\n"), false).unwrap();
    assert_eq!(std::fs::metadata(w.page()).unwrap().permissions().mode() & 0o777, 0o600);
}

#[tokio::test]
async fn a_save_waits_for_the_page_lock() {
    let w = Wiki::new();
    let path = w.page();
    save_person_page(&path, None, PAGE, false).unwrap();
    let next = format!("{PAGE}\nmore\n");
    let waiting = with_page_lock(&path, || async {
        let (p, n) = (path.clone(), next.clone());
        let task = tokio::task::spawn_blocking(move || save_person_page(&p, Some(PAGE), &n, false));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(std::fs::read_to_string(&path)?, PAGE, "saved under someone else's lock");
        Ok(task)
    })
    .await
    .unwrap();
    waiting.await.unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), next);
    // The holder itself saves without taking the lock again.
    with_page_lock(&path, || async {
        save_person_page_locked(&path, Some(&next), PAGE, false).map_err(anyhow::Error::from)
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), PAGE);
}
