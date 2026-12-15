# Local packages and remote control

## Custom build update policy

This custom build permanently disables official Codex release downloads and
installation. This policy is compiled into `codex-install-context`; configuration
files, environment variables, feature flags, saved updater preferences, and
`auto-update-version` channel markers cannot enable it.

This build does not compile the official daemon updater, installer download and launch code, release restoration, or updater migration. `codex update`,
`codex app-server daemon update` without `--from-cli`, and the internal updater
worker command reject the operation. The TUI does not advertise or execute an
official update. Automatic desktop-app installation is also disabled.

Explicitly copying a complete local custom CLI package remains supported:

```sh
codex app-server daemon update --from-cli
```

Use `--yes` to confirm that explicit local replacement without an interactive
prompt. It can interrupt an active daemon, so the command retains its confirmation
and managed-policy checks. A successful local replacement pins the selected
package. The repository's standalone installer scripts remain development and
release infrastructure; this binary does not download or invoke them.

On startup, this CLI retires verified updater processes from both the legacy and
dedicated daemon PID namespaces while preserving the app-server process and its
threads. An updater identity or shutdown failure is reported as an error, rather
than claiming protected startup. Existing `autoUpdateEnabled: true` settings are
read as disabled and are rewritten to false when the lifecycle lock is available.
Start, restart, and bootstrap persist the disabled setting while holding that
lock. Unrelated settings and unknown fields are preserved.

This policy cannot change a binary that was already running before the custom
build was launched. Retirement applies to managed updater PID records in this
`CODEX_HOME`; a separately launched older CLI, an independently run installer, or
another installation has its own behavior. No running app-server is replaced just
to retire an updater.

Managed requirements can additionally prohibit local package replacement:

```toml
[features]
daemon_updates = false
```

This requirement may come from local `requirements.toml` or MDM policy;
cloud-delivered requirements cannot set that flag. Setting it to true does not
override the permanent official-update prohibition.

## Bootstrap and local packages

Run `codex app-server daemon bootstrap --remote-control` from a complete local
custom CLI package. If no daemon package is installed, bootstrap copies the
invoking package into `CODEX_HOME/packages/app-server-daemon` and pins it.
Existing daemon packages are reused, including retained legacy installations;
a broken selection is not silently replaced. A bare executable cannot supply a
new managed installation.

New daemon selections use
`CODEX_HOME/packages/app-server-daemon/current/bin/codex` (`codex.exe` on Windows).
The package contains the executable and its helpers. Existing legacy selections
under `CODEX_HOME/packages/standalone/current` continue to work. Explicit local
`--from-cli` replacement can migrate a legacy daemon to the dedicated package
root while preserving the original CLI package and selection.

| Action | Running app-server | Package selection | Official downloads |
| --- | --- | --- | --- |
| `start` | Reused if already running | Existing selection, or initial local copy | Disabled |
| `bootstrap` | Restarted with requested remote-control setting | Existing selection, or initial local copy | Disabled |
| `restart` | Restarted | Existing selection | Disabled |
| `update --from-cli` | Restarted if it was running | Explicit local package copy, pinned | Disabled |
| `update` without `--from-cli` | Unchanged | Unchanged | Rejected |

The daemon does not watch arbitrary executable files for replacement. If another
tool changes the selected executable, use an explicit restart to load it. A
normal start reuses the existing runtime and its active work.
