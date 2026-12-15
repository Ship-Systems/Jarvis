use std::sync::{Mutex, MutexGuard};

static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn test_env_lock() -> MutexGuard<'static, ()> {
    TEST_ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_env_mutating_files_use_the_shared_lock() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for file in [
            "doctor.rs",
            "env_cfg.rs",
            "log_rotate.rs",
            "build_volume_relocation_tests.rs",
            "main.rs",
        ] {
            let contents = std::fs::read_to_string(src.join(file)).unwrap();
            assert!(contents.contains("test_env_lock()"), "{file} must use the shared lock");
            assert!(!contents.contains("static ENV_GUARD"), "{file} must not declare ENV_GUARD");
        }
    }

    #[test]
    fn test_env_lock_recovers_after_poisoning() {
        let _ = std::thread::spawn(|| {
            let _lock = TEST_ENV_LOCK.lock().unwrap();
            panic!("poison the test environment lock");
        })
        .join();

        let _lock = test_env_lock();
    }
}
