/// A row supplied to the digest reasoner in an exhaustive section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestRow {
    pub section: &'static str,
    pub from: String,
    pub subject: String,
}

/// The omitted count represented by an input `(+N more)` marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overflow {
    pub section: &'static str,
    pub count: usize,
}

/// Appends a deterministic correction for exhaustive digest input omitted by the
/// composed summary.
pub fn ensure_coverage(digest: &str, rows: &[DigestRow], overflows: &[Overflow]) -> String {
    let normalized = digest.to_lowercase();
    let mut missing = Vec::new();

    for row in rows {
        if !row_is_covered(&normalized, row) {
            missing.push(format!("- {}: {} — {}", row.section, row.from, row.subject));
        }
    }

    for overflow in overflows {
        let marker = format!("{} more", overflow.count);
        if !normalized.contains(&marker) {
            missing.push(format!("- {}: (+{} more)", overflow.section, overflow.count));
        }
    }

    if missing.is_empty() {
        return digest.to_owned();
    }

    format!("{}\n\nMissing from summary:\n{}", digest.trim_end(), missing.join("\n"))
}

fn row_is_covered(digest: &str, row: &DigestRow) -> bool {
    let (display_name, email) = sender_parts(&row.from);
    email.is_some_and(|email| digest.contains(&email))
        || display_name
            .filter(|name| name.chars().count() >= 3)
            .is_some_and(|name| digest.contains(&name))
        || {
            let subject_prefix = row.subject.chars().take(30).collect::<String>().to_lowercase();
            !subject_prefix.is_empty() && digest.contains(&subject_prefix)
        }
}

fn sender_parts(from: &str) -> (Option<String>, Option<String>) {
    if let Some((name, rest)) = from.split_once('<') {
        let email = rest
            .split_once('>')
            .map_or(rest, |(email, _)| email)
            .trim();
        return (
            Some(name.trim().trim_matches('"').to_lowercase()).filter(|name| !name.is_empty()),
            Some(email.to_lowercase()).filter(|email| email.contains('@')),
        );
    }

    let trimmed = from.trim();
    if trimmed.contains('@') {
        (None, Some(trimmed.to_lowercase()))
    } else {
        (Some(trimmed.to_lowercase()).filter(|name| !name.is_empty()), None)
    }
}

#[cfg(test)]
mod tests {
    use super::{ensure_coverage, DigestRow, Overflow};

    fn row(section: &'static str, from: &str, subject: &str) -> DigestRow {
        DigestRow {
            section,
            from: from.to_owned(),
            subject: subject.to_owned(),
        }
    }

    #[test]
    fn appends_rows_the_digest_omitted() {
        let rows = vec![
            row("Flagged", "Ada Example <ada@example.com>", "Flagged one"),
            row("Flagged", "Bea Example <bea@example.com>", "Flagged two"),
            row("Flagged", "Cy Example <cy@example.com>", "Flagged three"),
            row("Flagged", "Dee Example <dee@example.com>", "Flagged four"),
            row("Flagged", "Eve Example <eve@example.com>", "Flagged five"),
            row("Flagged", "Fay Example <fay@example.com>", "Flagged six"),
            row("Flagged", "Gil Example <gil@example.com>", "Flagged seven"),
            row("Pending", "Hal Example <hal@example.com>", "Pending one"),
            row("Pending", "Ivy Example <ivy@example.com>", "Pending two"),
        ];
        let digest = "Flagged: ada@example.com, bea@example.com, cy@example.com, dee@example.com, eve@example.com. Pending: hal@example.com."; // pii-ok: synthetic RFC 2606 addresses exercise sender coverage.

        assert_eq!(
            ensure_coverage(digest, &rows, &[]),
            "Flagged: ada@example.com, bea@example.com, cy@example.com, dee@example.com, eve@example.com. Pending: hal@example.com.\n\nMissing from summary:\n- Flagged: Fay Example <fay@example.com> — Flagged six\n- Flagged: Gil Example <gil@example.com> — Flagged seven\n- Pending: Ivy Example <ivy@example.com> — Pending two" // pii-ok: synthetic RFC 2606 addresses exercise sender coverage.
        );
    }

    #[test]
    fn complete_digest_is_unchanged_and_overflow_is_checked() {
        let rows = vec![
            row("Flagged", "Ada Example <ada@example.com>", "A subject"),
            row("Pending", "Bea Example <bea@example.com>", "A different subject"),
        ];
        let digest = "Ada Example reviewed A different subject.\n";
        assert_eq!(ensure_coverage(digest, &rows, &[]), digest);
        let digest_with_overflow = "Ada Example reviewed A different subject and 3 more.\n";
        assert_eq!(
            ensure_coverage(
                digest_with_overflow,
                &rows,
                &[Overflow {
                    section: "Flagged",
                    count: 3,
                }],
            ),
            digest_with_overflow
        );

        assert_eq!(
            ensure_coverage(digest, &rows, &[Overflow { section: "Flagged", count: 3 }]),
            "Ada Example reviewed A different subject.\n\nMissing from summary:\n- Flagged: (+3 more)"
        );
    }
}
