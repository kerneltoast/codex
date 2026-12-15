//! Retire obsolete daemon updaters and confirm explicit local replacements

use std::io::IsTerminal;

use anyhow::Result;
use codex_app_server_daemon::InstallRequest;

use crate::AppServerDaemonSubcommand;
use crate::AppServerSubcommand;
use crate::Subcommand;

pub(crate) fn should_retire_updaters(command: Option<&Subcommand>) -> bool {
    if matches!(command, Some(Subcommand::Diagnostics(_))) {
        return false;
    }
    if let Some(Subcommand::AppServer(server)) = command
        && let Some(AppServerSubcommand::Daemon(daemon)) = &server.subcommand
    {
        // Stop must work with malformed settings. The internal updater
        // rejects its own work instead of trying to stop itself.
        return !matches!(
            daemon.subcommand,
            AppServerDaemonSubcommand::PidUpdateLoop { .. } | AppServerDaemonSubcommand::Stop
        );
    }
    true
}

pub(crate) fn confirm_install(request: &InstallRequest, yes: bool) -> Result<bool> {
    eprintln!("{}", describe_install(request));
    if yes {
        return Ok(true);
    }
    anyhow::ensure!(
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        "daemon installation requires confirmation; rerun with --yes to copy this CLI package"
    );
    let confirmed = crate::confirm("Copy this package? [y/N]: ")?;
    if !confirmed {
        eprintln!("Daemon installation cancelled.");
    }
    Ok(confirmed)
}

fn describe_install(request: &InstallRequest) -> String {
    let mut message = format!(
        "Replace installed daemon version {} with CLI version {} from {}.\nThe daemon package will be installed in {}.\nThe selected package will be pinned. Official Codex downloads and installation are disabled in this custom build. Use `codex app-server daemon update --from-cli` to replace it from another local CLI package.",
        request.installed_version.as_deref().unwrap_or("unknown"),
        request.version,
        request.source.display(),
        request.destination.display()
    );
    if request.restart_required {
        message.push_str(
            "\nThe running daemon will restart; active or queued work may be interrupted.",
        );
    }
    message
}

#[cfg(test)]
#[path = "daemon_install_tests.rs"]
mod tests;
