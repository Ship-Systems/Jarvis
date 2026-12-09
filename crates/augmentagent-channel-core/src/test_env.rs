use std::sync::{Mutex, MutexGuard};

static LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn test_env_lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::test_env_lock;
    use std::path::Path;

    fn source_files(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                source_files(&path, files);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }

    #[test]
    fn lock_recovers_from_poisoning() {
        let _ = std::panic::catch_unwind(|| {
            let _env = test_env_lock();
            panic!("poison the test environment lock");
        });

        let _env = test_env_lock();
    }

    #[test]
    fn every_env_mutating_src_file_uses_the_shared_lock() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        source_files(&src, &mut files);

        for path in files {
            let name = path.file_name().and_then(|name| name.to_str()).unwrap();
            if matches!(name, "secret_loader.rs" | "test_env.rs") {
                continue;
            }

            let contents = std::fs::read_to_string(&path).unwrap();
            if (contents.contains("env::set_var") || contents.contains("env::remove_var"))
                && !contents.contains("test_env_lock()")
            {
                panic!(
                    "{} mutates the process environment without test_env_lock()",
                    path.display()
                );
            }
        }
    }
}
