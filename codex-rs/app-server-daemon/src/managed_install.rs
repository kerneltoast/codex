//! Resolves both package and legacy standalone layouts and compares installed executables.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use serde::Deserialize;
use serde::Serialize;
use tokio::process::Command;

/// New daemons own their packages, regardless of how the calling CLI was installed.
/// Legacy logs identify a stopped standalone daemon only while its selection exists.
pub(crate) fn package_root(codex_home: &Path) -> PathBuf {
    let dedicated = codex_home.join("packages/app-server-daemon");
    let present = |path: PathBuf| !matches!(path.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    let state = codex_home.join("app-server-daemon");
    if present(dedicated.join("current"))
        || present(state.join(crate::DAEMON_PID_FILE_NAME))
        || present(state.join(crate::DAEMON_UPDATE_PID_FILE_NAME))
    {
        return dedicated;
    }
    let standalone = codex_home.join("packages/standalone");
    if present(state.join(crate::LEGACY_PID_FILE_NAME))
        || present(state.join(crate::LEGACY_UPDATE_PID_FILE_NAME))
        || (present(standalone.join("current"))
            && !present(state.join("daemon.stderr.log"))
            && !present(state.join("daemon-updater.stderr.log"))
            && (present(state.join("app-server.stderr.log"))
                || present(state.join("app-server-updater.stderr.log"))))
    {
        return standalone;
    }
    dedicated
}

/// Resolve both packaged and legacy binaries without requiring a valid install.
pub(crate) fn managed_codex_bin(codex_home: &Path) -> PathBuf {
    let root = package_root(codex_home);
    let current = root.join("current");
    let packaged = current.join("bin").join(managed_codex_file_name());
    let legacy = current.join(managed_codex_file_name());
    if packaged.is_file()
        || !legacy.is_file() && (cfg!(windows) || root.ends_with("app-server-daemon"))
    {
        packaged
    } else {
        legacy
    }
}

pub(crate) async fn managed_codex_version(codex_bin: &Path) -> Result<String> {
    let mut command = Command::new(codex_bin);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let output = command
        .arg("--version")
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| {
            format!(
                "failed to invoke managed Codex binary {}",
                codex_bin.display()
            )
        })?;
    if !output.status.success() {
        return Err(anyhow!(
            "managed Codex binary {} exited with status {}",
            codex_bin.display(),
            output.status
        ));
    }

    let stdout = String::from_utf8(output.stdout).with_context(|| {
        format!(
            "managed Codex version was not utf-8: {}",
            codex_bin.display()
        )
    })?;
    parse_codex_version(&stdout)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExecutableIdentity {
    pub(crate) digest: [u8; 32],
    // Distinguish release generations whose executable bytes are identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) path_digest: Option<[u8; 32]>,
}

pub(crate) async fn executable_identity(executable: &Path) -> Result<ExecutableIdentity> {
    let executable = executable.to_path_buf();
    // Debug executables can be hundreds of MB. Stream the digest off the async
    // runtime instead of allocating the whole file and blocking a runtime thread.
    tokio::task::spawn_blocking(move || {
        let executable = std::fs::canonicalize(&executable).unwrap_or(executable);
        let mut identity = std::fs::File::open(&executable)
            .and_then(executable_identity_from_file)
            .with_context(|| format!("failed to read executable {}", executable.display()))?;
        identity.path_digest = Some(path_digest(&executable));
        Ok(identity)
    })
    .await
    .context("executable identity task failed")?
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const PARALLEL_HASH_BUFFER_BYTES: usize = 8 * 1024 * 1024;

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
use self::executable_identity_from_reader as executable_identity_from_file;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn executable_identity_from_file(mut file: std::fs::File) -> std::io::Result<ExecutableIdentity> {
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    if workers == 1
        || !file.metadata().is_ok_and(|metadata| {
            metadata.is_file() && metadata.len() >= PARALLEL_HASH_BUFFER_BYTES as u64
        })
    {
        return executable_identity_from_reader(file);
    }
    // A small, temporary pool leaves CPU available for the rest of startup.
    let Ok(pool) = rayon_core::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
    else {
        return executable_identity_from_reader(file);
    };
    pool.install(|| {
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0_u8; PARALLEL_HASH_BUFFER_BYTES];
        loop {
            match std::io::Read::read(&mut file, &mut buffer) {
                Ok(0) => break,
                Ok(size) => {
                    hasher.update_rayon(&buffer[..size]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(ExecutableIdentity {
            digest: *hasher.finalize().as_bytes(),
            path_digest: None,
        })
    })
}

pub(crate) fn executable_identity_from_reader(
    reader: impl std::io::Read,
) -> std::io::Result<ExecutableIdentity> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(reader)?;
    Ok(ExecutableIdentity {
        digest: *hasher.finalize().as_bytes(),
        path_digest: None,
    })
}

pub(crate) fn path_digest(path: &Path) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        hasher.update(path.as_os_str().as_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        for unit in path.as_os_str().encode_wide() {
            hasher.update(&unit.to_le_bytes());
        }
    }
    *hasher.finalize().as_bytes()
}

fn managed_codex_file_name() -> &'static str {
    if cfg!(windows) { "codex.exe" } else { "codex" }
}

fn parse_codex_version(output: &str) -> Result<String> {
    let version = output
        .split_whitespace()
        .nth(1)
        .filter(|version| !version.is_empty())
        .ok_or_else(|| anyhow!("managed Codex version output was malformed"))?;
    Ok(version.to_string())
}

#[cfg(test)]
#[path = "managed_install_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "managed_install_path_tests.rs"]
mod path_tests;
