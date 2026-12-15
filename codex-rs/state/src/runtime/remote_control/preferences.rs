use super::remote_control_app_server_client_name_key;
use crate::StateRuntime;
use crate::sqlite::SqlitePoolWriteExt;
use chrono::Utc;

impl StateRuntime {
    /// A scoped preference may exist before the first backend enrollment
    pub async fn get_remote_control_preference(
        &self,
        websocket_url: &str,
        account_id: &str,
        app_server_client_name: Option<&str>,
    ) -> anyhow::Result<Option<bool>> {
        Ok(sqlx::query_scalar(
            "SELECT remote_control_enabled FROM remote_control_preferences WHERE websocket_url = ? AND account_id = ? AND app_server_client_name = ?",
        )
        .bind(websocket_url)
        .bind(account_id)
        .bind(remote_control_app_server_client_name_key(app_server_client_name))
        .fetch_optional(self.pool.as_ref())
        .await?)
    }

    /// Persist the preference even if no server exists yet, and atomically
    /// update any current enrollment. Returns the number of enrollment rows
    /// updated, retaining the existing fallback-enrollment contract.
    pub async fn set_remote_control_preference(
        &self,
        websocket_url: &str,
        account_id: &str,
        app_server_client_name: Option<&str>,
        enabled: bool,
    ) -> anyhow::Result<u64> {
        let client_name = remote_control_app_server_client_name_key(app_server_client_name);
        let mut transaction = self.pool.begin_immediate().await?;
        sqlx::query(
            r#"
INSERT INTO remote_control_preferences
    (websocket_url, account_id, app_server_client_name, remote_control_enabled, updated_at)
VALUES (?, ?, ?, ?, ?)
ON CONFLICT(websocket_url, account_id, app_server_client_name) DO UPDATE SET
    remote_control_enabled = excluded.remote_control_enabled,
    updated_at = excluded.updated_at
            "#,
        )
        .bind(websocket_url)
        .bind(account_id)
        .bind(client_name)
        .bind(enabled)
        .bind(Utc::now().timestamp())
        .execute(&mut *transaction)
        .await?;
        let updated = sqlx::query(
            "UPDATE remote_control_enrollments SET remote_control_enabled = ?, updated_at = ? WHERE websocket_url = ? AND account_id = ? AND app_server_client_name = ?",
        )
        .bind(enabled)
        .bind(Utc::now().timestamp())
        .bind(websocket_url)
        .bind(account_id)
        .bind(client_name)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        transaction.commit().await?;
        Ok(updated)
    }
}
