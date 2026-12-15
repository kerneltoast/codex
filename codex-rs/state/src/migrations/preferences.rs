//! Keep the remote control preference table out of the upstream migration sequence

use super::matches_checksum;
use sqlx::migrate::MigrateError;
use sqlx::migrate::Migration;
use sqlx::migrate::Migrator;
use sqlx_sqlite::SqliteConnection;
use std::borrow::Cow;
use std::collections::HashMap;

const LEGACY_VERSION: i64 = 65;
static PREFERENCES: Migrator = sqlx_macros::migrate!("./remote_control_migrations");

fn preferences() -> &'static Migration {
    &PREFERENCES.migrations[0]
}

pub(super) fn include_in(mut state: Migrator) -> Migrator {
    // Keep the old number as long as it's free. Older clients would otherwise
    // try to create the same table again when reopening a shared database.
    let mut migration = preferences().clone();
    if !state.iter().any(|m| m.version == LEGACY_VERSION) {
        migration.version = LEGACY_VERSION;
    }
    let migrations = state.migrations.to_mut();
    migrations.push(migration);
    migrations.sort();
    state
}

// Once upstream uses 65, move only the record for our original SQL. The
// preference table and its rows stay put. The caller runs the new upstream
// migration in the same transaction and rolls back both changes on error.
pub(super) async fn reconcile(
    conn: &mut SqliteConnection,
    migrator: &Migrator,
    applied: &mut HashMap<i64, Cow<'static, [u8]>>,
) -> Result<(), MigrateError> {
    let local = preferences();
    if migrator
        .iter()
        .any(|m| m.version == local.version && m.checksum == local.checksum)
        && !applied.contains_key(&local.version)
        && let Some(checksum) = applied.get(&LEGACY_VERSION)
        && matches_checksum(local, checksum)
    {
        sqlx::query("UPDATE _sqlx_migrations SET version = ? WHERE version = ?")
            .bind(local.version)
            .bind(LEGACY_VERSION)
            .execute(conn)
            .await?;
        applied.insert(local.version, checksum.clone());
        applied.remove(&LEGACY_VERSION);
    }
    Ok(())
}
