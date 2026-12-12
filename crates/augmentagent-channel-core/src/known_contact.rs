use augmentagent_store::Store;

/// A sender that exactly matches a phone in the address book.
#[derive(Debug)]
pub struct KnownContact {
    channel: &'static str,
    sender: String,
}

impl KnownContact {
    pub fn channel(&self) -> &'static str {
        self.channel
    }

    pub fn sender(&self) -> &str {
        &self.sender
    }
}

#[derive(Debug)]
pub enum ContactStatus {
    Known(KnownContact),
    Unknown,
    NotApplicable,
}

/// Resolve a supported channel sender against the address book.
///
/// Phone values are already E.164 when written to the table. This resolver
/// intentionally performs no normalization so ambiguous identifiers fail
/// closed.
pub fn known_contact(channel: &str, sender: &str, store: &Store) -> ContactStatus {
    let phone = match channel {
        "imessage" if sender.starts_with('+') => sender,
        "imessage" => return ContactStatus::Unknown,
        "whatsapp" => match sender.strip_suffix("@s.whatsapp.net") {
            Some(user) => {
                let (phone, device) =
                    user.split_once(':')
                        .map_or((user, None), |(phone, device)| (phone, Some(device)));
                if phone.is_empty()
                    || !phone.bytes().all(|byte| byte.is_ascii_digit())
                    || device.is_some_and(|device| {
                        device.is_empty() || !device.bytes().all(|byte| byte.is_ascii_digit())
                    })
                {
                    return ContactStatus::Unknown;
                }
                return lookup(channel, sender, &format!("+{phone}"), store);
            }
            None => return ContactStatus::Unknown,
        },
        _ => return ContactStatus::NotApplicable,
    };
    lookup(channel, sender, phone, store)
}

fn lookup(channel: &str, sender: &str, phone: &str, store: &Store) -> ContactStatus {
    let known = store.address_book_has_phone(phone);
    match known {
        Ok(true) => ContactStatus::Known(KnownContact {
            channel: match channel {
                "imessage" => "imessage",
                "whatsapp" => "whatsapp",
                _ => unreachable!("only supported channels reach lookup"),
            },
            sender: sender.to_string(),
        }),
        Ok(false) | Err(_) => ContactStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn store() -> (Store, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = Store::open(file.path()).unwrap();
        store
            .with_conn(|conn| {
                conn.execute(
                    "CREATE TABLE IF NOT EXISTS address_book_phone (phone TEXT PRIMARY KEY)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        (store, file)
    }

    fn add_phone(store: &Store, phone: &str) {
        store
            .with_conn(|conn| {
                conn.execute("INSERT INTO address_book_phone (phone) VALUES (?1)", [phone])?;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn imessage_e164_handle_known_and_email_handle_unknown() {
        let (store, _file) = store();
        add_phone(&store, "+15551234567");

        assert!(matches!(
            known_contact("imessage", "+15551234567", &store),
            ContactStatus::Known(_)
        ));
        assert!(matches!(
            known_contact("imessage", "person@example.com", &store),
            ContactStatus::Unknown
        ));
    }

    #[test]
    fn whatsapp_device_suffix_stripped_and_lid_unknown() {
        let (store, _file) = store();
        add_phone(&store, "+15551234567");

        assert!(matches!(
            known_contact("whatsapp", "15551234567:12@s.whatsapp.net", &store),
            ContactStatus::Known(_)
        ));
        assert!(matches!(
            known_contact("whatsapp", "123@lid", &store),
            ContactStatus::Unknown
        ));
    }

    #[test]
    fn other_channels_not_applicable_and_lookup_error_unknown() {
        let (store, _file) = store();
        assert!(matches!(
            known_contact("slack", "U123", &store),
            ContactStatus::NotApplicable
        ));
        store
            .with_conn(|conn| {
                conn.execute("DROP TABLE address_book_phone", [])?;
                Ok(())
            })
            .unwrap();
        assert!(matches!(
            known_contact("imessage", "+15551234567", &store),
            ContactStatus::Unknown
        ));
    }
}
