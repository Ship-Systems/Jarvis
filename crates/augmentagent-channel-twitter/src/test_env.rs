//! One lock for every test that changes the process environment (#709).
//! `cargo test` runs a crate's tests on several threads, and the environment
//! belongs to all of them.
use std::sync::{Mutex, MutexGuard};

static LOCK: Mutex<()> = Mutex::new(());

/// Hold this for as long as a changed variable matters. A test that panicked
/// while holding it does not fail the next one.
pub(crate) fn test_env_lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Every function in `src/` that changes the environment holds the lock.
#[test]
fn every_env_mutation_holds_the_lock() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in std::fs::read_dir(src).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|name| name == "test_env.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for call in ["env::set_var(", "env::remove_var("] {
            for (at, _) in text.match_indices(call) {
                let function = &text[text[..at].rfind("fn ").unwrap_or(0)..at];
                assert!(
                    function.contains("test_env_lock()"),
                    "{}: {} changes the environment without test_env_lock()",
                    path.display(),
                    function.lines().next().unwrap_or_default()
                );
            }
        }
    }
}
