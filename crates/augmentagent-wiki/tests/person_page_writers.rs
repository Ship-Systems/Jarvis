//! #3658 — person pages are written only through
//! `augmentagent_wiki::person_save`, so none is saved unchecked.
//!
//! A source scan over every crate. It looks at a module as a whole, except in
//! the CLI's `main.rs`, where it looks at one top-level item at a time. It
//! reads text, not types: a write through a helper in a module that never
//! mentions person pages is not seen.

use std::path::{Path, PathBuf};

/// A module that contains one of these handles person pages.
const PEOPLE: &[&str] =
    &["people/", "people_dir(", "\"people\"", "person_page(", "IdentityIndex", "page_path("];

const WRITES: &[&str] = &[
    "fs::write(",
    "fs::rename(",
    "fs::copy(",
    "File::create",
    "OpenOptions",
    ".persist(",
    "write_atomic(",
];

/// `(file, number of write lines, why they are not person pages)`.
const ALLOWED: &[(&str, usize, &str)] = &[
    ("augmentagent-wiki/src/person_save.rs", 2, "the checked save itself"),
    ("augmentagent-wiki/src/index.rs", 2, "index.md, derived from the pages"),
    ("augmentagent-wiki/src/layout.rs", 2, "bootstrap of index.md and log.md"),
    ("augmentagent-wiki/src/source_review.rs", 2, "every page but person pages, which it saves checked"),
    ("augmentagent-wiki/src/bin/autoship_case.rs", 2, "a test fixture binary"),
    ("augmentagent-channel-instagram/src/bin/autoship_case.rs", 1, "a test fixture binary"),
    ("augmentagent-channel-core/src/reasoner.rs", 2, "a temporary MCP config and a provider session copy"),
    (
        "augmentagent-channel-core/src/page_guard.rs",
        4,
        "puts back the exact bytes a page held, and keeps the rejected text outside the wiki",
    ),
    ("augmentagent-channel-core/src/people_audit/apply.rs", 2, "the undo file, outside the wiki, and its import"),
    ("augmentagent-channel-email/src/owner_alert_gate.rs", 1, "a database row, not a file"),
    ("augmentagent-channel-discord-dm/src/channel.rs", 1, "a downloaded attachment"),
    ("augmentagent-cli/src/owner_alert_calibration.rs", 1, "a report outside the wiki"),
];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The file's top-level items, without its inline test modules. An item
/// starts at an unindented line and ends at the unindented `}` or `;`, not
/// counting the text of a raw string.
fn items(text: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let (mut test_only, mut in_raw_string) = (false, false);
    for line in text.lines() {
        let item = out.last_mut().unwrap();
        item.push_str(line);
        item.push('\n');
        let was_raw = in_raw_string;
        in_raw_string = match line.rfind("r#\"") {
            Some(open) => !line[open + 3..].contains("\"#"),
            None => in_raw_string && !line.contains("\"#"),
        };
        if was_raw || in_raw_string {
            continue;
        }
        test_only |= line == "#[cfg(test)]";
        let ends = line == "}" || (!line.starts_with([' ', '\t']) && line.ends_with(';'));
        if ends {
            if test_only {
                out.pop();
            }
            test_only = false;
            out.push(String::new());
        }
    }
    out
}

fn write_lines(text: &str) -> Vec<&str> {
    let code = text.lines().map(str::trim).filter(|l| !l.starts_with("//"));
    code.filter(|l| WRITES.iter().any(|w| l.contains(w))).collect()
}

#[test]
fn person_pages_are_written_only_through_save_person_page() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            sources(&src, &mut files);
        }
    }
    assert!(files.len() > 100, "scanned only {} files", files.len());

    let handles_people = |text: &str| PEOPLE.iter().any(|p| text.contains(p));
    let mut problems = Vec::new();
    let mut used = Vec::new();
    for path in files {
        let name = path.strip_prefix(crates).unwrap().to_string_lossy().replace('\\', "/");
        if name.ends_with("tests.rs") {
            continue;
        }
        let items = items(&std::fs::read_to_string(&path).unwrap());
        let units =
            if name == "augmentagent-cli/src/main.rs" { items } else { vec![items.concat()] };
        for unit in units.iter().filter(|u| handles_people(u)) {
            let writes = write_lines(unit);
            let allowed = ALLOWED.iter().find(|(file, ..)| *file == name);
            used.extend(allowed.map(|(file, ..)| *file));
            let expected = allowed.map_or(0, |(_, count, _)| *count);
            if writes.len() != expected {
                problems.push(format!("{name}: expected {expected}, found {writes:#?}"));
            }
        }
    }
    for (file, ..) in ALLOWED {
        assert!(used.contains(file), "{file} needs no exception any more");
    }
    assert!(
        problems.is_empty(),
        "write person pages with augmentagent_wiki::person_save, or add an exception with its \
         reason:\n{}",
        problems.join("\n")
    );
}
