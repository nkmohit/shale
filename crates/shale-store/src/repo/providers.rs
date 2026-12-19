//! Provider configuration CRUD.

use rusqlite::{Connection, params};
use shale_core::{ProviderConfig, ProviderId};

use crate::db::Store;
use crate::error::StoreResult;

use super::{enum_from_string, enum_to_string, next_sort, parse_id};

pub(crate) fn upsert_provider_config_tx(
    conn: &Connection,
    cfg: &ProviderConfig,
    sort_order: i64,
) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO provider_configs (id, kind, display_name, base_url, enabled, keychain_account, sort_order)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
             kind = excluded.kind, display_name = excluded.display_name, base_url = excluded.base_url,
             enabled = excluded.enabled, keychain_account = excluded.keychain_account",
        params![
            cfg.id.to_string(),
            enum_to_string(&cfg.kind)?,
            cfg.display_name,
            cfg.base_url,
            cfg.enabled,
            cfg.keychain_account,
            sort_order
        ],
    )?;
    Ok(())
}

/// Provider configurations. These hold endpoints and the *name* of the
/// keychain account; API keys themselves live only in the secret store.
impl Store {
    /// Lists provider configurations in display order.
    pub fn list_provider_configs(&self) -> StoreResult<Vec<ProviderConfig>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, kind, display_name, base_url, enabled, keychain_account
                 FROM provider_configs ORDER BY sort_order, display_name, id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, bool>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter()
                .map(
                    |(id, kind, display_name, base_url, enabled, keychain_account)| {
                        Ok(ProviderConfig {
                            id: parse_id::<ProviderId>("provider id", &id)?,
                            kind: enum_from_string("provider kind", &kind)?,
                            display_name,
                            base_url,
                            enabled,
                            keychain_account,
                        })
                    },
                )
                .collect()
        })
    }

    /// Inserts or updates a provider configuration.
    pub fn upsert_provider_config(&self, cfg: &ProviderConfig) -> StoreResult<()> {
        self.with_tx(|tx| {
            let order = next_sort(tx, "provider_configs")?;
            upsert_provider_config_tx(tx, cfg, order)
        })
    }

    /// Deletes a provider configuration (the keychain entry is untouched).
    pub fn delete_provider_config(&self, id: ProviderId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM provider_configs WHERE id = ?1",
                params![id.to_string()],
            )? > 0)
        })
    }
}
