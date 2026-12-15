# codex-app-server-daemon

> `codex-app-server-daemon` is experimental and its lifecycle contract may
> change while the remote-management flow is still being developed.

`codex-app-server-daemon` backs the machine-readable `codex app-server`
lifecycle commands used by remote clients such as the desktop and mobile apps.
It is intended for Codex instances launched over SSH, including fresh developer
machines that should expose app-server with `remote_control` enabled.

This build disables official Codex updates. Eligible packaged launches share a daemon by default, so a phone can control a running thread without moving it to another server. See
[local packages and remote control](LOCAL_INSTALL.md) for installation,
replacement, and updater retirement.

## Platform support

The daemon supports Linux, macOS, and Windows using platform-specific process
and file-locking primitives. Windows startup requires a non-elevated terminal
whose host permits detached child processes.

Windows automatic attachment requires the canonical socket address to fit the
108-byte AF_UNIX limit (including its terminator). A short junction alias whose
resolved address exceeds that limit falls back to the embedded server. Use a
shorter `CODEX_HOME` to share the daemon; discovery does not trust a mutable alias.

Shared clients use the environment inherited when the daemon started. Opening a
new terminal or clearing variables there does not clear the running daemon's
environment; per-client environment isolation is not provided.
An invocation that sets `CODEX_EXEC_SERVER_URL` skips implicit daemon attachment
so its executor selection is preserved. If an implicitly discovered daemon cannot
initialize the connection, the TUI starts an embedded server instead. Explicit
`--remote` endpoints remain authoritative and report connection failures.

`--no-daemon` forces an embedded launch. An explicit
`features.daemon_auto_start=false` prevents automatic startup; an existing
compatible daemon can still be discovered. A bare executable that cannot supply
a complete initial daemon package retains a working embedded TUI. An existing
broken package selection or failed daemon connection is not silently replaced
with a new installation.

## Commands

```sh
codex app-server daemon start
codex app-server daemon restart
codex app-server daemon update --from-cli
codex app-server daemon enable-remote-control
codex app-server daemon disable-remote-control
codex app-server daemon stop
codex app-server daemon version
codex app-server daemon bootstrap --remote-control
```

On success, lifecycle commands write one JSON object to stdout. Consumers
should parse that JSON rather than relying on human-readable text. Lifecycle
responses report the resolved backend, socket path, local CLI version, and
running app-server version when applicable.

Bootstrap reports `autoUpdateEnabled: false`. Use `daemon update --from-cli`
to copy a local CLI package explicitly. This can restart the daemon and
interrupt active work. Managed policy can prohibit local replacement, too.

For managed shutdowns, `shutdownGraceSeconds` defaults to 60 and accepts an integer from 0 through 300. Zero forces shutdown immediately after requesting a graceful exit. The five-minute maximum bounds the wait even if a turn is still running.

## Bootstrap flow

Run `codex app-server daemon bootstrap --remote-control` from a complete local
CLI package. On Windows, use a non-elevated terminal that permits breakaway.

`bootstrap` can use any complete CLI package. If no daemon package is installed,
it copies the invoking package into `CODEX_HOME/packages/app-server-daemon` and
prints an installation message without asking for confirmation. Existing daemon
packages are reused, including legacy installations; a broken selection is not
silently replaced. A bare executable cannot supply a new installation.

New daemons use `CODEX_HOME/packages/app-server-daemon/current/bin/codex`
(`codex.exe` on Windows). The package contains the executable and its helpers.
Bootstrap starts the app-server as a detached process without an updater.

## Lifecycle semantics

`start` is idempotent and returns after app-server is ready to answer the normal
JSON-RPC initialize handshake on the Unix control socket.

`restart` stops any managed daemon and starts it again.

`enable-remote-control` and `disable-remote-control` persist the launch preference
for future starts. For an already-running daemon, they change its remote transport
in place, preserving the PID, active threads, and local clients. A stopped daemon
remains stopped. A rejected RPC leaves the saved preference unchanged. If saving
fails after a live transition, the caller attempts to restore the previous live
remote-control state and reports any failure.

Top-level `codex remote-control start` enables and persists remote control for
the managed daemon, overriding a saved disabled value. It starts or bootstraps
the daemon as needed. Plain `codex remote-control` uses the managed daemon when
eligible; `codex remote-control --no-daemon` runs a separate foreground server.
`codex remote-control stop` stops the managed daemon without clearing its saved
remote-control preference.
`daemon start` and `daemon restart` use that saved preference. `daemon bootstrap`
sets it according to `--remote-control` (disabled when omitted).

`stop` sends a graceful termination request first, then force-terminates the
process after the configured grace window if it is still alive.

All mutating lifecycle commands are serialized per `CODEX_HOME`, so a concurrent
`start`, `restart`, `enable-remote-control`, `disable-remote-control`, `stop`,
or `bootstrap` does not race another in-flight lifecycle operation. A newly
started child retires verified updater processes without waiting for its
parent's lifecycle lock. Stop still works with malformed settings.

## State

The daemon stores state under `CODEX_HOME/app-server-daemon/`:

- `settings.json`: remote-control preferences, launch features, shutdown grace,
  and the permanently disabled updater preference.
- `daemon.pid`: the dedicated app-server process record.
- `app-server.pid`: the retained legacy app-server process record.
- `daemon.lock`: daemon-wide lifecycle serialization.
- Legacy `app-server-updater.pid` and dedicated `daemon-updater.pid`: recognized
  only to retire updater processes left by older builds.
