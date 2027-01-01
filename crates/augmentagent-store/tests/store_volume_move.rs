//! #3498 (D11 of docs/resource-protection.md): `data.db` moves to another
//! volume and a permanent symlink stays at the old path. So every opener has to
//! follow a symlink, and one drop-in names the new path for every unit that
//! opens the database.
use augmentagent_store::Store;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const DROP_IN: &str = "scripts/systemd/10-store-db.conf";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path.as_ref()).unwrap_or_else(|e| panic!("{}: {e}", path.as_ref().display()))
}

#[cfg(unix)]
#[test]
fn a_symlinked_database_opens_and_keeps_its_wal_beside_the_real_file() {
    let dir = tempfile::tempdir().unwrap();
    let (volume, repo) = (dir.path().join("volume"), dir.path().join("repo"));
    std::fs::create_dir(&volume).unwrap();
    std::fs::create_dir(&repo).unwrap();
    let (real, link) = (volume.join("data.db"), repo.join("data.db"));
    drop(Store::open(&real).unwrap());
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let store = Store::open(&link).unwrap();
    let writer = augmentagent_store::rusqlite::Connection::open(&link).unwrap();
    writer.execute_batch("CREATE TABLE moved (x); INSERT INTO moved VALUES (1);").unwrap();
    assert!(volume.join("data.db-wal").exists());
    let left: Vec<_> = std::fs::read_dir(&repo).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["data.db"], "nothing but the link stays at the old path");
    Store::open_read_only(&link).unwrap();
    drop(store);
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// SQLite refuses a symlink only when it is asked to, with this flag. A plain
/// `O_NOFOLLOW` open is not how any code reads the database.
#[test]
fn only_autoships_own_databases_are_opened_without_following_links() {
    let flag = concat!("SQLITE_OPEN_NO", "FOLLOW");
    let crates = root().join("crates");
    let mut sources = Vec::new();
    rust_sources(&crates, &mut sources);
    assert!(sources.len() > 100, "the scan found the workspace");
    let found: BTreeSet<String> = sources
        .iter()
        .filter(|path| read(path).lines().any(|l| !l.trim_start().starts_with("//") && l.contains(flag)))
        .map(|path| path.strip_prefix(&crates).unwrap().display().to_string())
        .collect();
    // Autoship's workflow and review canary databases, which do not move.
    let expected = ["autoship_workflow.rs", "self_improve_review_canary.rs"]
        .map(|name| format!("augmentagent-cli/src/{name}"));
    assert_eq!(found, BTreeSet::from(expected), "data.db sits behind a symlink; open it without {flag}");
}

/// Units named in the drop-in's `# Units:` block.
fn listed_units(conf: &str) -> BTreeSet<String> {
    conf.lines()
        .skip_while(|line| *line != "# Units:")
        .skip(1)
        .map_while(|line| line.strip_prefix("#   "))
        .flat_map(|line| line.split_whitespace().map(str::to_string).collect::<Vec<_>>())
        .collect()
}

#[test]
fn the_drop_in_names_the_moved_database_and_waits_for_its_volume() {
    let conf = read(root().join(DROP_IN));
    let settings: Vec<&str> = conf.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    assert_eq!(settings, [
        "[Unit]",
        "RequiresMountsFor=/mnt/store",
        "[Service]",
        "Environment=AUGMENTAGENT_DB=/mnt/store/augmentagent/data.db",
    ]);
}

/// A new unit that runs the CLI has to be added to the list or, if it must run
/// while the volume is missing, to the exceptions here.
#[test]
fn every_unit_that_opens_the_database_is_listed_except_watch_and_prune() {
    let listed = listed_units(&read(root().join(DROP_IN)));
    let exempt = ["augmentagent-resource-watch.service", "augmentagent-disk-prune.service"];
    for unit in exempt {
        assert!(!listed.contains(unit), "{unit} must still run to report a missing volume");
    }
    let mut checked = 0;
    for dir in ["systemd", "scripts/systemd"] {
        for entry in std::fs::read_dir(root().join(dir)).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".service") || exempt.contains(&name.as_str()) {
                continue;
            }
            let runs_cli = read(&path).lines().any(|line| {
                line.starts_with("ExecStart=")
                    && (line.contains("target/release/augmentagent") || line.contains("auto-pr-worker"))
            });
            assert_eq!(listed.contains(&name), runs_cli, "{name}: opens the database = {runs_cli}");
            checked += 1;
        }
    }
    assert!(checked > 10, "the unit templates were read");
    // Written by the installers, so there is no template to read.
    for unit in ["augmentagent", "augmentagent-dashboard", "augmentagent-digest", "augmentagent-research",
        "augmentagent-calendar", "augmentagent-stale-prs", "augmentagent-update"] {
        assert!(listed.contains(&format!("{unit}.service")), "{unit}");
    }
    assert!(!listed.iter().any(|unit| unit.contains("tenant")), "tenants have their own database");
}
