//! Address-book snapshot storage tests.

use augmentagent_store::Store;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.db");
    let store = Store::open(&path).unwrap();
    (dir, store)
}

#[test]
fn snapshot_replaces_only_that_backends_rows() {
    let (_dir, store) = store();
    store.replace_address_book("carddav", &["+14155550101".into()]).unwrap();
    store.replace_address_book("google_people", &["+14155550102".into()]).unwrap();
    store.replace_address_book("google_people", &["+14155550103".into()]).unwrap();

    assert!(store.address_book_has_phone("+14155550101").unwrap());
    assert!(!store.address_book_has_phone("+14155550102").unwrap());
    assert!(store.address_book_has_phone("+14155550103").unwrap());
    assert_eq!(store.address_book_count().unwrap(), 2);
}

#[test]
fn removed_contact_disappears_on_next_snapshot() {
    let (_dir, store) = store();
    store.replace_address_book("carddav", &["+14155550101".into(), "+14155550102".into()]).unwrap();
    store.replace_address_book("carddav", &["+14155550102".into()]).unwrap();

    assert!(!store.address_book_has_phone("+14155550101").unwrap());
    assert!(store.address_book_has_phone("+14155550102").unwrap());
}

#[test]
fn only_address_book_module_writes_the_table() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
    let files = std::fs::read_dir(root.join("crates")).unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("src"))
        .filter(|path| path.is_dir())
        .flat_map(|path| walk_rs(&path))
        .collect::<Vec<_>>();
    for entry in files {
        let text = std::fs::read_to_string(&entry).unwrap();
        if ["INSERT INTO address_book_phone", "DELETE FROM address_book_phone", "UPDATE address_book_phone"]
            .iter().any(|needle| text.contains(needle))
        {
            assert_eq!(
                entry,
                root.join("crates/augmentagent-store/src/address_book.rs"),
                "only address_book.rs may write address_book_phone"
            );
        }
    }
}

fn walk_rs(path: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            files.extend(walk_rs(&path));
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
    files
}
