use crate::sigextract::is_human_sender;

const SUBJECT_MARKERS: &[&str] = &[
    "verification code",
    "security code",
    "sign-in code",
    "sign in code",
    "login code",
    "one-time",
    "one time pass",
    "confirmation code",
    "magic link",
    "sign in to",
    "verify your",
];

pub fn is_verification_code_email(from: &str, subject: &str, body: &str) -> bool {
    if is_human_sender(from, body) {
        return false;
    }

    let subject = subject.to_ascii_lowercase();
    if !SUBJECT_MARKERS.iter().any(|marker| subject.contains(marker)) {
        return false;
    }
    if subject.contains("magic link") || subject.contains("sign in to") {
        return true;
    }

    body.split(|character: char| !character.is_ascii_digit())
        .any(|token| (4..=8).contains(&token.len()))
}

#[cfg(test)]
mod tests {
    use super::is_verification_code_email;

    #[test]
    fn detects_automated_codes_and_ignores_humans() {
        assert!(is_verification_code_email(
            "noreply@accounts.example.com",
            "Your sign-in code",
            "123456",
        ));
        assert!(!is_verification_code_email(
            "Jane Doe <jane@example.com>",
            "the verification code for the door",
            "123456",
        ));
        assert!(!is_verification_code_email(
            "noreply@news.example.com",
            "Weekly update",
            "Read the latest news.",
        ));
        assert!(!is_verification_code_email(
            "noreply@accounts.example.com",
            "Your verification code",
            "Use the code in the app.",
        ));
        assert!(is_verification_code_email(
            "noreply@accounts.example.com",
            "Magic link for your account",
            "Open this link.",
        ));
        assert!(is_verification_code_email(
            "noreply@accounts.example.com",
            "Security code",
            "Use code (1234).",
        ));
        assert!(!is_verification_code_email(
            "noreply@accounts.example.com",
            "Security code",
            "123456789",
        ));
    }
}
