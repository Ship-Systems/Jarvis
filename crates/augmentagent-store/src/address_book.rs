//! Authoritative address-book phone membership snapshots.

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::store::{now_millis, Store, StoreResult};

pub fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS address_book_phone (             phone_e164 TEXT NOT NULL,             backend TEXT NOT NULL,             updated_at_ms INTEGER NOT NULL,             PRIMARY KEY(phone_e164, backend)         );",
    )?;
    Ok(())
}

impl Store {
    /// Atomically replace one backend's full address-book phone snapshot.
    pub fn replace_address_book(&self, backend: &str, phones: &[String]) -> StoreResult<usize> {
        let now = now_millis();
        let mut unique = std::collections::BTreeSet::new();
        unique.extend(phones.iter().filter(|phone| !phone.is_empty()).cloned());

        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM address_book_phone WHERE backend = ?1", params![backend])?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO address_book_phone (phone_e164, backend, updated_at_ms) VALUES (?1, ?2, ?3)",
            )?;
            for phone in &unique {
                insert.execute(params![phone, backend, now])?;
            }
        }
        tx.commit()?;
        Ok(unique.len())
    }

    /// Whether an E.164 number belongs to at least one address-book backend.
    pub fn address_book_has_phone(&self, phone_e164: &str) -> StoreResult<bool> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT 1 FROM address_book_phone WHERE phone_e164 = ?1 LIMIT 1",
                params![phone_e164],
                |_| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
        })
    }

    /// Number of backend-specific address-book phone rows.
    pub fn address_book_count(&self) -> StoreResult<u64> {
        self.with_conn(|conn| {
            conn.query_row("SELECT COUNT(*) FROM address_book_phone", [], |row| row.get(0))
        })
    }
}
