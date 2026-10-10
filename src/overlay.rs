//! Shared machinery for container-scoped harness config overlays.
//!
//! An overlay is a merged copy of a harness config file, written to a temp dir
//! and bind-mounted read-only over the harness's own path inside the sandbox.
//! The host file is never modified.

use std::fs;
use std::path::Path;

/// Why an overlay could not be built.  The distinction decides whether the
/// run may continue: only a configuration conflict is something the user
/// authored, and continuing past it forwards the real provider keys into the
/// sandbox.
#[derive(Debug)]
pub enum BuildError {
    /// The user's own config blocks proxy routing.
    Config(String),
    /// The harness state directory cannot be read or written — ownership,
    /// permissions, or a path that is not a directory.
    Environment(String),
}

impl BuildError {
    pub fn message(&self) -> &str {
        match self {
            BuildError::Config(m) | BuildError::Environment(m) => m,
        }
    }
}

/// Read the user's config file, returning `None` when there is nothing to
/// merge.
///
/// An empty file counts as nothing, including one orka cannot read: the OCI
/// runtime creates a missing bind-mount destination as root inside the user
/// namespace before the container starts, so a previous run leaves a zero-byte
/// stub owned by a subuid at this path.  `stat` still succeeds on it because
/// the parent directory belongs to the invoking user, which distinguishes the
/// stub from a real file whose contents are being withheld.
pub fn read_host_config(host_path: &str) -> Result<Option<String>, BuildError> {
    match fs::read_to_string(host_path) {
        Ok(s) if s.trim().is_empty() => Ok(None),
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => match fs::metadata(host_path) {
            Ok(m) if m.len() == 0 => Ok(None),
            _ => Err(BuildError::Environment(format!(
                "cannot read {host_path}: {e}"
            ))),
        },
    }
}

/// Write `contents` to a temp file named `file_name` and make sure the mount
/// destination `host_path` exists.  Returns the temp dir that owns the overlay
/// (keep alive until the container exits) and the overlay's host path.
///
/// The destination and its parent must exist inside the mounted state dir.
/// The empty file matters because the state directory is itself a bind mount:
/// an absent destination is created by the OCI runtime as root inside the user
/// namespace, which writes a subuid-owned 0700 file back onto the host.
/// Creating it here keeps it owned by the invoking user, and a zero-byte file
/// is read back as no configuration at all.
pub fn stage(
    host_path: &str,
    file_name: &str,
    contents: &str,
) -> Result<(tempfile::TempDir, String), BuildError> {
    if let Some(parent) = Path::new(host_path).parent() {
        fs::create_dir_all(parent).map_err(|e| {
            BuildError::Environment(format!("failed to create {}: {e}", parent.display()))
        })?;
    }
    if !Path::new(host_path).exists() {
        fs::write(host_path, "")
            .map_err(|e| BuildError::Environment(format!("failed to create {host_path}: {e}")))?;
    }

    let tmp = tempfile::tempdir().map_err(|e| {
        BuildError::Environment(format!("failed to create temp dir for {file_name}: {e}"))
    })?;
    let overlay = tmp.path().join(file_name);
    fs::write(&overlay, contents).map_err(|e| {
        BuildError::Environment(format!("failed to write {file_name} overlay: {e}"))
    })?;

    Ok((tmp, overlay.to_string_lossy().into_owned()))
}
