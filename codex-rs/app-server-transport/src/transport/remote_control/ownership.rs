//! Coordinate updated CLI relays without changing the Desktop enrollment identity.
//!
//! Desktop establishes the remote host for this Codex home. The managed CLI must
//! continue using that home's installation ID and existing enrollment. The local
//! lock only coordinates updated CLI processes; older Desktop helpers do not
//! participate in it, so backend ownership responses remain authoritative.

use super::RemoteControlDesiredState;
use super::desired_state::desired_state_from_persisted_enrollment;
use codex_diagnostics::harness::DiagnosticsLog;
use codex_state::StateRuntime;
use serde_json::json;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use tokio::sync::Mutex;

pub(super) fn server_name() -> String {
    gethostname::gethostname()
        .to_string_lossy()
        .trim()
        .to_string()
}

#[derive(Clone)]
pub(super) struct RemoteControlRuntime {
    pub(super) codex_home: PathBuf,
    pub(super) managed_daemon: bool,
    pub(super) diagnostics: DiagnosticsLog,
    owner: Arc<Mutex<Weak<ManagedOwner>>>,
}

impl RemoteControlRuntime {
    pub(super) fn new(codex_home: &Path, managed_daemon: bool) -> Self {
        Self {
            codex_home: codex_home.to_path_buf(),
            managed_daemon,
            diagnostics: DiagnosticsLog::new(codex_home),
            owner: Arc::default(),
        }
    }

    /// Relay and enrollment RPCs share a lease for this authentication session.
    /// A weak slot does not retain ownership after both have stopped. Separate
    /// authentication sessions must use separate runtime instances.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "concurrent relay and RPC callers must share the first file lock"
    )]
    pub(super) async fn acquire_shared_owner(
        &self,
        installation_id: &str,
    ) -> io::Result<Arc<ManagedOwner>> {
        let mut current = self.owner.lock().await;
        if let Some(owner) = current.upgrade() {
            return Ok(owner);
        }
        let owner = Arc::new(self.acquire_owner(installation_id).await?);
        *current = Arc::downgrade(&owner);
        Ok(owner)
    }

    pub(super) async fn acquire_owner(&self, installation_id: &str) -> io::Result<ManagedOwner> {
        let directory = self.codex_home.join("app-server-control");
        codex_uds::prepare_private_socket_directory(&directory).await?;
        let path = directory.join(format!("remote-control-{installation_id}.lock"));
        let diagnostics = self.diagnostics.clone();
        let installation_id = installation_id.to_owned();
        tokio::task::spawn_blocking(move || {
            acquire_owner_file(&path, &installation_id, diagnostics)
        })
        .await
        .map_err(io::Error::other)?
    }
}

impl super::RemoteControlSession {
    pub(super) async fn acquire_managed_owner(&self) -> io::Result<Option<Arc<ManagedOwner>>> {
        match self
            .runtime
            .as_ref()
            .filter(|runtime| runtime.managed_daemon)
        {
            Some(runtime) => runtime
                .acquire_shared_owner(&self.status().installation_id)
                .await
                .map(Some),
            None => Ok(None),
        }
    }
}

pub(super) struct ManagedOwner {
    file: Option<File>,
    installation_id: String,
    diagnostics: DiagnosticsLog,
}

impl Drop for ManagedOwner {
    fn drop(&mut self) {
        // Closing the descriptor releases ownership, including after crashes.
        // Never unlink the lock: another process may already have opened it.
        drop(self.file.take());
        self.diagnostics.record(
            "remote_control_owner_released",
            json!({"installation_id": self.installation_id}),
        );
    }
}

fn acquire_owner_file(
    path: &Path,
    installation_id: &str,
    diagnostics: DiagnosticsLog,
) -> io::Result<ManagedOwner> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(
            "remote-control owner lock is not a regular file",
        ));
    }
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut owner = String::new();
            let _ = (&file).take(4096).read_to_string(&mut owner);
            let owner_pid = serde_json::from_str::<serde_json::Value>(&owner)
                .ok()
                .and_then(|owner| owner.get("pid").and_then(serde_json::Value::as_u64));
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "another managed CLI app server owns this remote-control enrollment (pid {owner_pid:?}); attach to the existing daemon"
                ),
            ));
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    file.set_len(0)?;
    serde_json::to_writer(
        &mut file,
        &json!({"pid": std::process::id(), "installation_id": installation_id}),
    )?;
    file.sync_data()?;
    diagnostics.record(
        "remote_control_owner_acquired",
        json!({"installation_id": installation_id, "lock_path": path}),
    );
    Ok(ManagedOwner {
        file: Some(file),
        installation_id: installation_id.to_owned(),
        diagnostics,
    })
}

/// An explicit CLI preference can precede enrollment. Otherwise preserve the
/// existing enrollment's preference, using the same lookup key as older builds.
pub(super) async fn persisted_desired_state(
    state_db: &StateRuntime,
    websocket_url: &str,
    account_id: &str,
    client_name: Option<&str>,
    managed_daemon: bool,
) -> io::Result<RemoteControlDesiredState> {
    if managed_daemon
        && let Some(enabled) = state_db
            .get_remote_control_preference(websocket_url, account_id, client_name)
            .await
            .map_err(io::Error::other)?
    {
        return Ok(if enabled {
            RemoteControlDesiredState::Enabled {
                persistence_preference: Some(true),
            }
        } else {
            RemoteControlDesiredState::Disabled
        });
    }
    let enrollment = state_db
        .get_remote_control_enrollment(websocket_url, account_id, client_name)
        .await
        .map_err(io::Error::other)?;
    Ok(desired_state_from_persisted_enrollment(enrollment))
}
