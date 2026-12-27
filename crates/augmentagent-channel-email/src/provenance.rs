//! Whose phone number is in this draft? (#1451, #2391, #2392)
//!
//! An agent-written email once listed a stranger's private mobile as the
//! owner's own number: the owner had none on record, and the model filled the
//! gap with one it found elsewhere in the wiki. A prompt rule cannot make that
//! impossible, so every phone number in an outgoing body is checked here
//! against the two places a number can legitimately come from: the wiki's
//! person pages (plus `about/me.md` for the owner) and the contacts sync's
//! phone index in the store.
//!
//! The check never supplies a number and never prints one: a refusal names the
//! line, not the digits or the person they belong to.
//!
//! Limits, pinned by tests below:
//! * A number nobody has on record passes unless
//!   `AUGMENTAGENT_PHONE_PROVENANCE=strict`: a venue's or a support line's
//!   number is ordinary content, and most of them are never stored.
//! * Two people named on one line are not told apart, so swapping their two
//!   numbers within that line goes unnoticed.
//! * Numbers written without `+` are read as US ones, like the rest of the
//!   wiki's identity matching.
//! * Phones only. Street addresses, birthdays and account numbers have no
//!   comparable index yet.

use std::path::Path;
use std::sync::LazyLock;

use augmentagent_store::Store;
use augmentagent_wiki::{normalize_identity, read_person_page, IdentityIndex, WikiLayout};
use regex::Regex;

/// `off` disables the check, `strict` also refuses numbers nobody has on
/// record. Anything else, or unset, is the default described above.
pub const PHONE_PROVENANCE_ENV: &str = "AUGMENTAGENT_PHONE_PROVENANCE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    Stored,
    Strict,
}

impl Mode {
    pub fn from_env() -> Self {
        Self::parse(std::env::var(PHONE_PROVENANCE_ENV).ok().as_deref())
    }

    fn parse(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("off" | "0" | "false") => Self::Off,
            Some("strict") => Self::Strict,
            _ => Self::Stored,
        }
    }
}

/// What the records say about one number in a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    /// On record for the owner, for the person the line names, or for a
    /// participant in the message.
    Verified,
    /// On nobody's record.
    Unresolved,
    /// Presented as one person's number and on record as another's.
    Mismatched,
    /// On record for somebody the message neither names nor goes to.
    NonParticipant,
    /// Presented as the owner's, whose record holds no phone number at all.
    Absent,
}

/// One phone number found in a body. Holds the line, never the digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finding {
    /// 1-based line of the body.
    pub line: usize,
    pub provenance: Provenance,
}

struct Person {
    slug: String,
    names: Vec<String>,
    emails: Vec<String>,
    phones: Vec<String>,
}

impl Person {
    /// The line gives this person's full name, an alias or an address.
    fn fully_named_in(&self, text: &str) -> bool {
        self.names.iter().any(|n| has_words(text, n))
            || self.emails.iter().any(|e| text.contains(e))
    }

    /// As above, or by first or last name alone ("Casey: ...").
    fn named_in(&self, text: &str) -> bool {
        self.fully_named_in(text)
            || self
                .names
                .iter()
                .flat_map(|n| n.split_whitespace())
                .any(|part| part.chars().count() >= 3 && has_words(text, part))
    }
}

/// Everyone whose number is on record.
pub struct PhoneBook<'a> {
    store: &'a Store,
    people: Vec<Person>,
    /// `None` when no owner record could be read, which is not the same as an
    /// owner record without a phone.
    owner: Option<Person>,
    owner_emails: Vec<String>,
}

impl<'a> PhoneBook<'a> {
    pub fn load(store: &'a Store, wiki_root: Option<&Path>) -> anyhow::Result<Self> {
        let owner_emails: Vec<String> = store
            .get_active_gmail_accounts()?
            .into_iter()
            .map(|a| a.email.to_lowercase())
            .collect();
        let mut people = Vec::new();
        let mut owner = None;
        if let Some(root) = wiki_root {
            let index = IdentityIndex::build(&WikiLayout::new(root))?;
            people = index.pages().iter().map(person).collect();
            owner = read_owner(root);
        }
        // The owner may also have an ordinary person page.
        if let Some(owner) = owner.as_mut() {
            for page in people
                .iter()
                .filter(|p| p.emails.iter().any(|e| owner_emails.contains(e)))
            {
                owner.phones.extend(page.phones.iter().cloned());
            }
        }
        Ok(Self {
            store,
            people,
            owner,
            owner_emails,
        })
    }

    /// Check every phone number in `body`. `participants` are the bare
    /// addresses it goes to; `inbound` is the message it answers, whose own
    /// numbers the recipient has already seen.
    pub fn check(
        &self,
        body: &str,
        participants: &[String],
        inbound: Option<&str>,
    ) -> anyhow::Result<Vec<Finding>> {
        let participants: Vec<String> = participants
            .iter()
            .map(|p| p.trim().to_lowercase())
            .collect();
        let already_shared: Vec<String> = inbound
            .into_iter()
            .flat_map(str::lines)
            .flat_map(phones_in)
            .collect();
        let lines: Vec<&str> = body.lines().collect();
        let mut findings = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            for phone in phones_in(line) {
                let provenance = self.judge(
                    &phone,
                    &label_for(&lines, i),
                    &participants,
                    &already_shared,
                )?;
                findings.push(Finding {
                    line: i + 1,
                    provenance,
                });
            }
        }
        Ok(findings)
    }

    fn judge(
        &self,
        phone: &String,
        label: &str,
        participants: &[String],
        already_shared: &[String],
    ) -> anyhow::Result<Provenance> {
        if self
            .owner
            .as_ref()
            .is_some_and(|o| o.phones.contains(phone))
        {
            return Ok(Provenance::Verified);
        }
        let mut holders: Vec<&Person> = self
            .people
            .iter()
            .filter(|p| p.phones.contains(phone))
            .collect();
        let synced = self.store.lookup_person_by_phone(phone)?.map(|row| Person {
            // The page is matched by slug, so a synced contact keeps the
            // addresses its page carries.
            emails: self
                .people
                .iter()
                .find(|p| p.slug == row.person_slug)
                .map(|p| p.emails.clone())
                .unwrap_or_default(),
            names: vec![row
                .display_name
                .unwrap_or_else(|| row.person_slug.replace('-', " "))
                .to_lowercase()],
            slug: row.person_slug,
            phones: Vec::new(),
        });
        holders.extend(
            synced
                .as_ref()
                .filter(|s| holders.iter().all(|h| h.slug != s.slug)),
        );

        let named = holders.iter().any(|p| p.named_in(label));
        if first_person(label) || (!named && self.names_owner(label)) {
            return Ok(match &self.owner {
                _ if !holders.is_empty() => Provenance::Mismatched,
                Some(owner) if owner.phones.is_empty() => Provenance::Absent,
                Some(_) => Provenance::Mismatched,
                None => Provenance::Unresolved,
            });
        }
        if holders.is_empty() {
            return Ok(Provenance::Unresolved);
        }
        if named {
            return Ok(Provenance::Verified);
        }
        let takes_part = holders
            .iter()
            .any(|p| p.emails.iter().any(|e| participants.contains(e)));
        // "Dana said to reach you at ..." names Dana but gives the reader
        // their own number.
        if !second_person(label) && self.people.iter().any(|p| p.fully_named_in(label)) {
            return Ok(Provenance::Mismatched);
        }
        Ok(if takes_part || already_shared.contains(phone) {
            Provenance::Verified
        } else {
            Provenance::NonParticipant
        })
    }

    fn names_owner(&self, label: &str) -> bool {
        if self.owner_emails.iter().any(|e| label.contains(e)) {
            return true;
        }
        self.owner.as_ref().is_some_and(|owner| {
            owner.names.iter().any(|name| {
                // A signature often carries the first name alone on its line.
                let first = name.split_whitespace().next().unwrap_or(name);
                has_words(label, name)
                    || label
                        .lines()
                        .any(|l| l.trim_matches(|c: char| !c.is_alphanumeric()) == first)
            })
        })
    }
}

/// Refuse a body carrying a number that is not its supposed owner's, or that
/// belongs to somebody outside the message.
pub fn refuse_untraceable_phones(
    store: &Store,
    wiki_root: Option<&Path>,
    mode: Mode,
    body: &str,
    participants: &[String],
    inbound: Option<&str>,
) -> anyhow::Result<()> {
    if mode == Mode::Off || body.lines().all(|l| phones_in(l).is_empty()) {
        return Ok(());
    }
    for finding in PhoneBook::load(store, wiki_root)?.check(body, participants, inbound)? {
        let why = match finding.provenance {
            Provenance::Verified => continue,
            Provenance::Unresolved if mode == Mode::Stored => continue,
            Provenance::Unresolved => "is not on record for anyone",
            Provenance::Mismatched => {
                "is not on record for the person it is presented as belonging to"
            }
            Provenance::NonParticipant => {
                "belongs to someone this message neither names nor goes to"
            }
            Provenance::Absent => {
                "is presented as the owner's, who has no phone number on record in about/me.md \
                 (if the owner gave it to you, save it there under identities.phone first)"
            }
        };
        anyhow::bail!(
            "the phone number on line {} of the body {why} (#1451). Leave it out and tell the \
             owner it is missing, or ask them for it; never fill it in from another record",
            finding.line
        );
    }
    Ok(())
}

fn person(page: &augmentagent_wiki::PersonPage) -> Person {
    let of_kind = |kind: &str| -> Vec<String> {
        page.keys
            .iter()
            .filter(|k| k.kind == kind)
            .map(|k| k.value.clone())
            .collect()
    };
    Person {
        slug: page.slug.clone(),
        names: page
            .name
            .iter()
            .chain(&page.aliases)
            .map(|n| n.trim().to_lowercase())
            .filter(|n| !n.is_empty())
            .collect(),
        emails: of_kind("email"),
        phones: of_kind("phone"),
    }
}

/// The owner's record: `about/me.md` front matter, plus the `Name:` and
/// `Phone:` lines its Identity section is written with.
fn read_owner(root: &Path) -> Option<Person> {
    static FIELD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^[\s*_-]*(name|phone|mobile|cell|telephone)\b[^:]{0,20}:[\s*_]*(.+)$")
            .expect("static regex")
    });
    let path = root.join("about").join("me.md");
    let text = std::fs::read_to_string(&path).ok()?;
    let mut owner = read_person_page(&path)
        .map(|p| person(&p))
        .unwrap_or(Person {
            slug: String::new(),
            names: Vec::new(),
            emails: Vec::new(),
            phones: Vec::new(),
        });
    owner
        .names
        .retain(|n| !matches!(n.as_str(), "me" | "about me" | "about" | "owner"));
    for field in text.lines().filter_map(|l| FIELD.captures(l)) {
        if field[1].eq_ignore_ascii_case("name") {
            owner.names.push(
                field[2]
                    .trim_matches(|c: char| !c.is_alphanumeric())
                    .to_lowercase(),
            );
        } else {
            owner.phones.extend(phones_in(&field[2]));
        }
    }
    owner.names.retain(|n| !n.is_empty());
    Some(owner)
}

static PHONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\+?\(?\d[\d ().\u{a0}\u{2010}-\u{2015}-]{6,}\d").expect("static regex")
});

/// Every phone number on a line, in the wiki's canonical form.
fn phones_in(line: &str) -> Vec<String> {
    PHONE
        .find_iter(line)
        .filter(|m| {
            // Digits inside a link or an identifier are not a phone number.
            !line[..m.start()].ends_with(|c: char| c.is_alphanumeric() || "/=_-#".contains(c))
                && !line[m.end()..].starts_with(|c: char| c.is_ascii_digit() || "/_=".contains(c))
        })
        .filter_map(|m| {
            let plain: String = m
                .as_str()
                .chars()
                .map(|c| if c.is_ascii() { c } else { ' ' })
                .collect();
            normalize_identity("phone", &plain).map(|k| k.value)
        })
        .collect()
}

/// The text that says whose number line `i` holds, lowercased: the line
/// itself, and when that is only a number or "Mobile:", the lines above it in
/// the same block up to the first with words of its own.
fn label_for(lines: &[&str], i: usize) -> String {
    static FILLER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\S+@\S+|https?://\S+|\b(?:phone|cell|mobile|tel|telephone|office|direct|work|home|number|email|ph|m|p|t|c|o|e)\b",
        )
        .expect("static regex")
    });
    let mut label = Vec::new();
    for line in lines[..=i]
        .iter()
        .rev()
        .take_while(|l| !l.trim().is_empty())
    {
        label.push(line.to_lowercase());
        if FILLER
            .replace_all(line, "")
            .chars()
            .any(char::is_alphabetic)
        {
            break;
        }
    }
    label.join("\n")
}

fn first_person(label: &str) -> bool {
    static MINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\bmy (?:(?:new|direct|personal|work|own|best) )*(?:phone|cell|mobile|number|line)\b|\b(?:call|text|reach|ring|phone|dial) me (?:directly )?(?:at|on)\b",
        )
        .expect("static regex")
    });
    MINE.is_match(label)
}

fn second_person(label: &str) -> bool {
    has_words(label, "you") || has_words(label, "your")
}

/// `needle` occurs in `text` on word boundaries. Both are lowercase.
fn has_words(text: &str, needle: &str) -> bool {
    text.match_indices(needle).any(|(at, _)| {
        !text[..at].ends_with(char::is_alphanumeric)
            && !text[at + needle.len()..].starts_with(char::is_alphanumeric)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::PhoneIdentity;

    // 555-01xx numbers are reserved for fiction.
    const CASEY: &str = "+1 415-555-0111"; // pii-ok: synthetic
    const DANA: &str = "(415) 555-0122"; // pii-ok: synthetic
    const OWNER: &str = "415.555.0133"; // pii-ok: synthetic
    const UNKNOWN: &str = "415-555-0144"; // pii-ok: synthetic
    const SYNCED: &str = "+14155550155"; // pii-ok: synthetic

    struct World {
        dir: tempfile::TempDir,
        store: Store,
    }

    fn world(me: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["about", "people"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        std::fs::write(dir.path().join("about/me.md"), me).unwrap();
        for (slug, name, phone) in [
            ("casey-kim", "Casey Kim", CASEY),
            ("dana-roe", "Dana Roe", DANA),
        ] {
            std::fs::write(
                dir.path().join(format!("people/{slug}.md")),
                format!("---\nname: {name}\nidentities:\n  email: [\"{slug}@example.test\"]\n  phone: [\"{phone}\"]\n---\n# {name}\n"),
            )
            .unwrap();
        }
        let store = Store::open(dir.path().join("state.db")).unwrap();
        store
            .upsert_phone_identity(&PhoneIdentity {
                phone: SYNCED.into(),
                person_slug: "sam-synced".into(),
                display_name: Some("Sam Synced".into()),
                source: "test".into(),
            })
            .unwrap();
        World { dir, store }
    }

    const NO_PHONE: &str =
        "# About me\n\n## Identity\n\n- **Name:** Robin Owner\n- **Email:** robin@example.test\n";

    impl World {
        fn one(&self, body: &str, to: &[&str], inbound: Option<&str>) -> Provenance {
            let to: Vec<String> = to.iter().map(|t| t.to_string()).collect();
            let found = PhoneBook::load(&self.store, Some(self.dir.path()))
                .unwrap()
                .check(body, &to, inbound)
                .unwrap();
            assert_eq!(found.len(), 1, "{found:?}");
            found[0].provenance
        }

        fn refuse(&self, mode: Mode, body: &str) -> Result<(), String> {
            refuse_untraceable_phones(
                &self.store,
                Some(self.dir.path()),
                mode,
                body,
                &["client@example.test".into()],
                None,
            )
            .map_err(|e| e.to_string())
        }
    }

    #[test]
    fn a_stored_number_on_its_owners_line_is_verified() {
        let w = world(NO_PHONE);
        assert_eq!(
            w.one(
                &format!("Casey Kim, casey-kim@example.test, {CASEY}"),
                &[],
                None
            ),
            Provenance::Verified
        );
        assert_eq!(
            w.one(&format!("Casey: {CASEY}"), &[], None),
            Provenance::Verified
        );
        assert_eq!(
            w.one(
                &format!("Dana Roe\ndana-roe@example.test\nMobile: {DANA}"),
                &[],
                None
            ),
            Provenance::Verified
        );
        assert_eq!(
            w.one(&format!("Sam: {SYNCED}"), &[], None),
            Provenance::Verified
        );
    }

    /// The incident: a team roster whose owner line carried a contact's number.
    #[test]
    fn a_strangers_number_on_the_owners_line_is_mismatched() {
        let w = world(NO_PHONE);
        let roster =
            |n: &str| format!("Casey Kim - {CASEY}\nRobin Owner - robin@example.test - {n}\n");
        for number in [DANA, SYNCED] {
            let err = w.refuse(Mode::Stored, &roster(number)).unwrap_err();
            assert!(err.contains("line 2"), "{err}");
            assert!(
                !err.contains("555") && !err.contains("Dana") && !err.contains("Sam"),
                "{err}"
            );
        }
        for body in [
            format!("Dana, my cell is {DANA}"),
            format!("You can reach me at {DANA}."),
        ] {
            assert_eq!(
                w.one(&body, &["dana-roe@example.test"], None),
                Provenance::Mismatched,
                "{body}"
            );
        }
        assert_eq!(
            w.one(
                &format!("Thanks,\nRobin\n{DANA}"),
                &["dana-roe@example.test"],
                None
            ),
            Provenance::Mismatched
        );
    }

    #[test]
    fn an_owner_without_a_stored_phone_is_absent_not_guessed() {
        let w = world(NO_PHONE);
        assert_eq!(
            w.one(&format!("My number is {UNKNOWN}"), &[], None),
            Provenance::Absent
        );
        let err = w
            .refuse(Mode::Stored, &format!("Thanks,\nRobin Owner\n{UNKNOWN}"))
            .unwrap_err();
        assert!(err.contains("about/me.md") && !err.contains("555"), "{err}");
        // Omitting it is always fine.
        w.refuse(
            Mode::Strict,
            "Casey is on the thread; I don't have a number to share yet.",
        )
        .unwrap();
    }

    #[test]
    fn the_owners_stored_phone_is_verified_from_front_matter_or_the_identity_section() {
        for me in [
            format!("---\nidentities:\n  phone: [\"{OWNER}\"]\n---\n# Robin Owner\n"),
            format!("{NO_PHONE}- **Phone:** {OWNER}\n"),
        ] {
            let w = world(&me);
            assert_eq!(
                w.one(&format!("Call me at {OWNER}"), &[], None),
                Provenance::Verified,
                "{me}"
            );
            assert_eq!(
                w.one(&format!("Call me at {UNKNOWN}"), &[], None),
                Provenance::Mismatched,
                "{me}"
            );
        }
    }

    #[test]
    fn a_nonparticipants_number_is_refused_and_a_participants_is_not() {
        let w = world(NO_PHONE);
        let body = format!("The site contact is on {DANA}.");
        assert_eq!(
            w.one(&body, &["client@example.test"], None),
            Provenance::NonParticipant
        );
        assert_eq!(
            w.one(&body, &["Dana-Roe@example.test"], None),
            Provenance::Verified
        );
        // The recipient sent it to us in the first place.
        assert_eq!(
            w.one(
                &body,
                &["client@example.test"],
                Some(&format!("Is it {DANA}?"))
            ),
            Provenance::Verified
        );
        assert!(w.refuse(Mode::Stored, &body).is_err());
        assert!(w.refuse(Mode::Off, &body).is_ok());
    }

    #[test]
    fn a_number_labelled_with_another_stored_person_is_mismatched_even_for_a_participant() {
        let w = world(NO_PHONE);
        assert_eq!(
            w.one(
                &format!("Casey Kim: {DANA}"),
                &["dana-roe@example.test"],
                None
            ),
            Provenance::Mismatched
        );
        assert_eq!(
            w.one(
                &format!("Casey Kim said I can reach you at {DANA}"),
                &["dana-roe@example.test"],
                None
            ),
            Provenance::Verified
        );
    }

    #[test]
    fn an_unknown_number_passes_by_default_and_is_refused_in_strict_mode() {
        let w = world(NO_PHONE);
        let body = format!("The venue's front desk is {UNKNOWN}.");
        assert_eq!(w.one(&body, &[], None), Provenance::Unresolved);
        w.refuse(Mode::Stored, &body).unwrap();
        assert!(w.refuse(Mode::Strict, &body).is_err());
    }

    /// Without a wiki the contacts index still blocks a leak, and an owner
    /// record nobody could read is not reported as an owner without a phone.
    #[test]
    fn the_store_index_alone_still_blocks_a_leak() {
        let w = world(NO_PHONE);
        let book = PhoneBook::load(&w.store, None).unwrap();
        let of = |body: &str| book.check(body, &[], None).unwrap()[0].provenance;
        assert_eq!(of(&format!("My cell is {SYNCED}")), Provenance::Mismatched);
        assert_eq!(of(&format!("Desk: {SYNCED}")), Provenance::NonParticipant);
        assert_eq!(of(&format!("My cell is {UNKNOWN}")), Provenance::Unresolved);
    }

    /// Known limit: attribution is per line.
    #[test]
    fn numbers_swapped_between_two_people_on_one_line_are_not_caught() {
        let w = world(NO_PHONE);
        w.refuse(Mode::Stored, &format!("Casey Kim {DANA}, Dana Roe {CASEY}"))
            .unwrap();
        assert!(w
            .refuse(Mode::Stored, &format!("Casey Kim {DANA}\nDana Roe {CASEY}"))
            .is_err());
    }

    #[test]
    fn dates_links_and_ids_are_not_phone_numbers() {
        for text in [
            "On 2026-11-28 at 10:30",
            "https://example.test/j/4155550111", // pii-ok: synthetic
            "Meeting ID: 812 3456 7890",
            "Invoice #4155550111", // pii-ok: synthetic
            "$1,250.00 for 12 seats",
        ] {
            assert!(phones_in(text).is_empty(), "{text}");
        }
        assert_eq!(
            phones_in("tel: 415\u{2011}555\u{2011}0111."),
            ["+14155550111"]
        ); // pii-ok: synthetic
    }

    #[test]
    fn the_mode_defaults_to_stored_numbers() {
        assert_eq!(Mode::parse(None), Mode::Stored);
        assert_eq!(Mode::parse(Some("on")), Mode::Stored);
        assert_eq!(Mode::parse(Some(" Strict ")), Mode::Strict);
        assert_eq!(Mode::parse(Some("off")), Mode::Off);
    }
}
