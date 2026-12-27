//! `doc render-pdf` runs the managed interpreter, never the host's `python3`
//! (#1433). Offline: both interpreters are shell stand-ins. The environment is
//! process-wide, so this file holds exactly one test.
#![cfg(unix)]
use augmentagent_docs::pdf::render_pdf;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn script(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn render_uses_the_managed_runtime_and_names_the_repair_when_it_is_missing() {
    let home = tempfile::tempdir().unwrap();
    let wiki = home.path().join("wiki");
    std::fs::create_dir(&wiki).unwrap();
    std::fs::write(wiki.join("brief.md"), "# Brief\n").unwrap();

    // The host python3 cannot import the renderer packages, as after the
    // October 2026 package removal. Using it would leave this marker.
    let host_ran = home.path().join("host-python-ran");
    let host_bin = home.path().join("bin");
    script(
        &host_bin.join("python3"),
        &format!(
            "/usr/bin/touch '{}'\necho \"ModuleNotFoundError: No module named 'markdown'\" >&2\nexit 1",
            host_ran.display()
        ),
    );
    let data = home.path().join("data");
    std::env::remove_var("AUGMENTAGENT_PDF_PYTHON");
    std::env::set_var("PATH", &host_bin);
    std::env::set_var("HOME", home.path());
    std::env::set_var("XDG_DATA_HOME", &data);
    std::env::set_var("XDG_STATE_HOME", home.path().join("state"));

    // Runtime missing: an actionable error, no PDF and no host fallback.
    let failure = render_pdf(&wiki, Path::new("brief.md"), None)
        .await
        .unwrap_err();
    assert!(
        format!("{failure:#}").contains("python3 scripts/pdf-runtime.py"),
        "{failure:#}"
    );
    assert!(!wiki.join("brief.pdf").exists());
    assert!(!host_ran.exists(), "the host python3 must never be tried");

    // Runtime provisioned: the same host now renders.
    script(
        &data.join("augmentagent/pdf-runtime/bin/python3"),
        "/bin/cat >/dev/null\nprintf '%%PDF-1.7\\nmanaged\\n%%%%EOF\\n'",
    );
    let receipt = render_pdf(&wiki, Path::new("brief.md"), None)
        .await
        .unwrap();
    assert_eq!(receipt.attach, "ATTACH: brief.pdf");
    assert_eq!(
        std::fs::read(wiki.join("brief.pdf")).unwrap(),
        b"%PDF-1.7\nmanaged\n%%EOF\n"
    );
    assert!(!host_ran.exists(), "the host python3 must never be tried");
}
