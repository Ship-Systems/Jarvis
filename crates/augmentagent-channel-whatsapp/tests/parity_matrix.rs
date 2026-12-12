use std::path::PathBuf;

use augmentagent_channel_whatsapp::parity::{check, load, ParityError};

fn matrix_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("docs/whatsapp-parity-matrix.json")
}

#[test]
fn checked_in_matrix_passes_the_check() {
    let matrix = load(&matrix_path()).unwrap();
    assert_eq!(check(&matrix), Ok(()));
}

#[test]
fn dropping_an_owner_command_or_issue_row_fails_the_check() {
    let mut matrix = load(&matrix_path()).unwrap();
    matrix.owner_commands.remove("help");
    matrix.rows.retain(|row| row.issue != 1233);

    let errors = check(&matrix).unwrap_err();
    assert!(errors.contains(&ParityError::MissingOwnerCommand("help".into())));
    assert!(errors.contains(&ParityError::MissingIssueRow(1233)));
}

#[test]
fn supported_row_on_an_unsupported_capability_or_unknown_test_fails() {
    let mut matrix = load(&matrix_path()).unwrap();
    matrix.rows[0].status = augmentagent_channel_whatsapp::parity::Status::Supported;
    matrix.rows[0].tests = vec!["parses_approve".into(), "ignored_parity_fixture".into()];
    matrix.rows[1].blocker_issue = None;
    let help = matrix.owner_commands.get_mut("help").unwrap();
    help.status = augmentagent_channel_whatsapp::parity::MappingStatus::Mapped;
    help.test = Some("parses_approve".into());
    help.blocker_issue = None;

    let errors = check(&matrix).unwrap_err();
    assert!(errors.iter().any(|error| matches!(error, ParityError::UnsupportedCapability { .. })));
    assert!(errors.iter().any(|error| matches!(error, ParityError::TestNotFound { .. })));
    assert!(errors.iter().any(|error| matches!(error, ParityError::TestIgnored { .. })));
    assert!(errors.contains(&ParityError::IncompleteBlocker(1227)));
    assert!(errors.contains(&ParityError::InvalidMapping("help".into())));
}

#[test]
#[ignore]
fn ignored_parity_fixture() {}
