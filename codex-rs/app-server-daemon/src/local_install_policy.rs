//! Local installation policy and retirement of obsolete official updaters

use std::path::Path;

use anyhow::Context;
use anyhow::Result;

use super::DAEMON_UPDATE_PID_FILE_NAME;
use super::Daemon;
use super::LEGACY_UPDATE_PID_FILE_NAME;
use super::backend;
use super::settings;
use super::settings::DaemonSettings;
use super::try_lock_file;

/// Retires verified updater processes left by older builds without stopping
/// their app servers or active threads. Called before dispatching this CLI.
pub async fn retire_official_updaters() -> Result<()> {
    if codex_install_context::OFFICIAL_CODEX_UPDATES_ENABLED {
        return Ok(());
    }
    let daemon = Daemon::from_environment()?;
    if !daemon.settings_file.parent().is_some_and(Path::is_dir) {
        // There are no managed PID records to retire. Preserve --no-daemon
        // and bare-binary launches without creating daemon state.
        return Ok(());
    }
    // Process retirement must not depend on being able to parse or rewrite an
    // older settings file. Report persistence failures only after stopping it.
    daemon.retire_managed_updaters().await?;
    let persistence: Result<()> = async {
        let operation_lock = daemon.open_operation_lock_file().await?;
        if try_lock_file(&operation_lock)? {
            settings::disable_official_updates(&daemon.settings_file).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = persistence {
        // Official updater code is not compiled and verified old workers are already
        // stopped. Keep diagnostics/stop usable; lifecycle starts persist under
        // their operation lock and report their own settings errors.
        eprintln!(
            "warning: official updaters were stopped, but their disabled setting could not be saved: {error:#}"
        );
    }
    Ok(())
}

impl Daemon {
    pub(super) async fn disable_official_updates_locked(&self) -> Result<()> {
        self.retire_managed_updaters().await?;
        settings::disable_official_updates(&self.settings_file).await
    }

    pub(super) async fn retire_managed_updaters(&self) -> Result<()> {
        // Do not acquire daemon.lock here. The CLI parent can hold it while a
        // newly spawned app server performs its own startup retirement. PID
        // identity checks and PID reservation locks protect process ownership.
        // Check both namespaces: migration can leave an older updater behind.
        let settings = DaemonSettings::default();
        for name in [LEGACY_UPDATE_PID_FILE_NAME, DAEMON_UPDATE_PID_FILE_NAME] {
            let mut paths = self.backend_paths(&settings);
            paths.update_pid_file = paths.update_pid_file.with_file_name(name);
            backend::pid_update_loop_backend(paths)
                .stop_with_grace(5)
                .await
                .with_context(|| format!("failed to retire official updater {name}"))?;
        }
        Ok(())
    }
}
