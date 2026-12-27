//! Full address-book snapshots, independent of delta contact sync.

use anyhow::Result;
use augmentagent_channel_contacts::{phone, ContactsSource};
use augmentagent_store::Store;
use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SnapshotResult {
    pub backend: String,
    pub rows: usize,
}

/// Fetch a complete listing and replace only this source's membership rows.
pub async fn snapshot_source(store: &Store, source: &dyn ContactsSource) -> Result<SnapshotResult> {
    let pull = source.list_contacts(None).await?;
    let phones = pull
        .cards
        .iter()
        .flat_map(|card| card.phones.iter())
        .filter_map(|raw| phone::to_e164(raw, phone::default_region()))
        .collect::<Vec<_>>();
    let rows = store.replace_address_book(source.backend_id(), &phones)?;
    Ok(SnapshotResult {
        backend: source.backend_id().to_string(),
        rows,
    })
}

/// Pure UTC calendar-day rate limit for the inactive-link-reading warning.
#[derive(Default)]
pub struct EmptyBookWarning {
    last_day: Option<NaiveDate>,
}

impl EmptyBookWarning {
    pub fn due(&mut self, now: DateTime<Utc>, count: u64) -> bool {
        if count != 0 {
            return false;
        }
        let day = now.date_naive();
        if self.last_day == Some(day) {
            return false;
        }
        self.last_day = Some(day);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use augmentagent_channel_contacts::{ContactsError, ContactsPull, VCard};
    use std::sync::Mutex;

    struct FakeSource {
        calls: Mutex<Vec<Option<String>>>,
        cards: Vec<VCard>,
    }

    #[async_trait]
    impl ContactsSource for FakeSource {
        fn backend_id(&self) -> &'static str { "fake" }

        async fn list_contacts(
            &self,
            token: Option<&str>,
        ) -> std::result::Result<ContactsPull, ContactsError> {
            self.calls.lock().unwrap().push(token.map(str::to_string));
            Ok(ContactsPull { cards: self.cards.clone(), next_sync_token: Some("ignored".into()) })
        }
    }

    #[tokio::test]
    async fn numbers_failing_to_e164_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("data.db")).unwrap();
        let source = FakeSource {
            calls: Mutex::new(Vec::new()),
            cards: vec![VCard { phones: vec!["+1 415 555 0101".into(), "not a phone".into()], ..VCard::default() }],
        };

        let result = snapshot_source(&store, &source).await.unwrap();
        assert_eq!(result.rows, 1);
        assert!(store.address_book_has_phone("+14155550101").unwrap());
        assert_eq!(*source.calls.lock().unwrap(), vec![None]);
    }

    #[test]
    fn empty_book_warning_fires_once_per_day() {
        let mut warning = EmptyBookWarning::default();
        let first = "2026-12-03T01:00:00Z".parse::<DateTime<Utc>>().unwrap();
        assert!(warning.due(first, 0));
        assert!(!warning.due(first + chrono::Duration::hours(2), 0));
        assert!(!warning.due(first + chrono::Duration::hours(3), 1));
        assert!(warning.due(first + chrono::Duration::days(1), 0));
    }
}
