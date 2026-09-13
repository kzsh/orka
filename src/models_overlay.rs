//! Container-scoped `models.json` overlay for the pi harness.
//!
//! Pi never consults `ANTHROPIC_BASE_URL`/`OPENAI_BASE_URL`: it constructs
//! each SDK client with an explicit `baseURL` from its built-in model catalog,
//! which overrides the env-var default those SDKs would otherwise read.  The
//! only supported route to the credential proxy is a provider-level `baseUrl`
//! in `~/.pi/agent/models.json`.
//!
//! The user's file is never modified.  A merged copy is written to a temp dir
//! and bind-mounted read-only over the container path, so only the sandboxed
//! pi sees the proxy routing.

use std::fs;

use crate::docker::ProxyEnv;

/// Why the overlay could not be built.  The distinction decides whether the
/// run may continue: only a configuration conflict is something the user
/// authored, and continuing past it forwards the real provider keys into the
/// sandbox.
#[derive(Debug)]
pub enum BuildError {
    /// The user's own `models.json` blocks proxy routing.
    Config(String),
    /// The pi state directory cannot be read or written — ownership,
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

/// Build the overlay file for `proxy`.  Returns the temp dir that owns it
/// (keep alive until the container exits), the overlay's host path, and the
/// container path to mount it over.
///
/// Errors describe why the proxied keys cannot reach the proxy — an existing
/// user route or an unreadable file — so the caller can warn and fall back to
/// direct key forwarding.
///
/// `pi_host_dir` is the host directory holding pi's state (`~/.pi` unless
/// `--harness-config` redirects it); `pi_sandbox_dir` is where that directory
/// appears inside the sandbox.
pub fn build(
    pi_host_dir: &str,
    pi_sandbox_dir: &str,
    proxy: &ProxyEnv,
) -> Result<(tempfile::TempDir, String, String), BuildError> {
    let host_path = format!("{pi_host_dir}/agent/models.json");
    let host_json = read_host_models(&host_path)?;
    let merged = merge(host_json.as_deref(), proxy).map_err(BuildError::Config)?;

    // The mount destination and its parent must exist inside the mounted pi
    // dir; pre-create both host-side (pi creates the directory itself anyway).
    // The empty file matters because the state directory is itself a bind
    // mount: an absent destination is created by the OCI runtime as root
    // inside the user namespace, which writes a subuid-owned 0700 file back
    // onto the host.  Creating it here keeps it owned by the invoking user,
    // and a zero-byte file is read back as no configuration at all.
    fs::create_dir_all(format!("{pi_host_dir}/agent")).map_err(|e| {
        BuildError::Environment(format!("failed to create {pi_host_dir}/agent: {e}"))
    })?;
    if !std::path::Path::new(&host_path).exists() {
        fs::write(&host_path, "")
            .map_err(|e| BuildError::Environment(format!("failed to create {host_path}: {e}")))?;
    }

    let tmp = tempfile::tempdir().map_err(|e| {
        BuildError::Environment(format!(
            "failed to create temp dir for models.json overlay: {e}"
        ))
    })?;
    let overlay = tmp.path().join("models.json");
    fs::write(&overlay, merged).map_err(|e| {
        BuildError::Environment(format!("failed to write models.json overlay: {e}"))
    })?;
    let overlay = overlay.to_string_lossy().into_owned();

    Ok((tmp, overlay, format!("{pi_sandbox_dir}/agent/models.json")))
}

/// Read the user's `models.json`, returning `None` when there is nothing to
/// merge.
///
/// An empty file counts as nothing, including one orka cannot read: the OCI
/// runtime creates a missing bind-mount destination as root inside the user
/// namespace before the container starts, so a previous run leaves a zero-byte
/// stub owned by a subuid at this path.  `stat` still succeeds on it because
/// the parent directory belongs to the invoking user, which distinguishes the
/// stub from a real file whose contents are being withheld.
fn read_host_models(host_path: &str) -> Result<Option<String>, BuildError> {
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

/// Merge proxy routes into the user's `models.json` content (`None` when the
/// file does not exist).  Everything the user configured is preserved; only
/// `providers.<name>.baseUrl` is added for each proxied provider.
///
/// Pi parses this file with a JSON-repair pass, so strict JSON is too narrow;
/// JSON5 covers the tolerated forms seen in practice (trailing commas,
/// comments).  The merged output is always strict JSON, which pi accepts.
fn merge(host_json: Option<&str>, proxy: &ProxyEnv) -> Result<String, String> {
    use serde_json::{json, Value};

    let mut root: Value = match host_json {
        Some(s) => json5::from_str(s)
            .map_err(|e| format!("~/.pi/agent/models.json cannot be parsed ({e})"))?,
        None => json!({}),
    };
    let obj = root
        .as_object_mut()
        .ok_or("~/.pi/agent/models.json is not a JSON object")?;

    let providers = obj
        .entry("providers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("~/.pi/agent/models.json: 'providers' is not a JSON object")?;

    for (name, url) in routes(proxy) {
        let entry = providers
            .entry(name)
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                format!("~/.pi/agent/models.json: provider '{name}' is not a JSON object")
            })?;
        if let Some(existing) = entry.get("baseUrl") {
            return Err(format!(
                "~/.pi/agent/models.json already routes provider '{name}' to {existing}, \
                 which would bypass the credential proxy"
            ));
        }
        entry.insert("baseUrl".to_string(), json!(url));
    }

    serde_json::to_string_pretty(&root)
        .map_err(|e| format!("failed to serialize models.json overlay: {e}"))
}

/// Proxied provider names with their proxy base URLs, mirroring pi's built-in
/// catalog values: anthropic's excludes `/v1`, openai's includes it.
fn routes(proxy: &ProxyEnv) -> Vec<(&'static str, String)> {
    let mut routes = Vec::new();
    if proxy.anthropic {
        routes.push(("anthropic", format!("{}/anthropic", proxy.url)));
    }
    if proxy.openai {
        routes.push(("openai", format!("{}/openai/v1", proxy.url)));
    }
    routes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy(anthropic: bool, openai: bool) -> ProxyEnv {
        ProxyEnv {
            url: "http://orka-proxy.internal:5000".to_string(),
            token: "tok".to_string(),
            anthropic,
            openai,
        }
    }

    fn parse(s: &str) -> serde_json::Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn missing_file_yields_minimal_overlay() {
        let out = parse(&merge(None, &proxy(true, true)).unwrap());
        assert_eq!(
            out["providers"]["anthropic"]["baseUrl"],
            "http://orka-proxy.internal:5000/anthropic"
        );
        assert_eq!(
            out["providers"]["openai"]["baseUrl"],
            "http://orka-proxy.internal:5000/openai/v1"
        );
    }

    #[test]
    fn only_proxied_providers_are_routed() {
        let out = parse(&merge(None, &proxy(true, false)).unwrap());
        assert!(out["providers"].get("openai").is_none());
    }

    #[test]
    fn user_configuration_is_preserved() {
        let user = r#"{
            "providers": {
                "ollama": {"baseUrl": "http://localhost:11434/v1"},
                "anthropic": {"modelOverrides": {"claude-x": {"name": "X"}}}
            }
        }"#;
        let out = parse(&merge(Some(user), &proxy(true, false)).unwrap());
        assert_eq!(
            out["providers"]["ollama"]["baseUrl"],
            "http://localhost:11434/v1"
        );
        assert_eq!(
            out["providers"]["anthropic"]["modelOverrides"]["claude-x"]["name"],
            "X"
        );
        assert_eq!(
            out["providers"]["anthropic"]["baseUrl"],
            "http://orka-proxy.internal:5000/anthropic"
        );
    }

    #[test]
    fn existing_user_route_on_a_proxied_provider_is_an_error() {
        let user = r#"{"providers": {"anthropic": {"baseUrl": "https://gateway.corp/v1"}}}"#;
        let err = merge(Some(user), &proxy(true, false)).unwrap_err();
        assert!(err.contains("anthropic"), "{err}");
        assert!(err.contains("gateway.corp"), "{err}");
    }

    #[test]
    fn user_route_on_an_unproxied_provider_is_fine() {
        let user = r#"{"providers": {"openai": {"baseUrl": "https://gateway.corp/v1"}}}"#;
        let out = parse(&merge(Some(user), &proxy(true, false)).unwrap());
        assert_eq!(
            out["providers"]["openai"]["baseUrl"],
            "https://gateway.corp/v1"
        );
    }

    #[test]
    fn trailing_commas_and_comments_are_tolerated() {
        let user = r#"{
            // local models
            "providers": {
                "ollama": {"baseUrl": "http://localhost:11434/v1"},
            },
        }"#;
        let out = parse(&merge(Some(user), &proxy(true, false)).unwrap());
        assert_eq!(
            out["providers"]["ollama"]["baseUrl"],
            "http://localhost:11434/v1"
        );
        assert_eq!(
            out["providers"]["anthropic"]["baseUrl"],
            "http://orka-proxy.internal:5000/anthropic"
        );
    }

    /// A state directory orka cannot traverse is an environment fault, not a
    /// configuration conflict: the caller aborts on the former and forwards
    /// raw provider keys on the latter.
    #[test]
    fn unreadable_state_dir_is_an_environment_error() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_dir = dir.path().join("pi");
        fs::write(&not_a_dir, "").unwrap();
        let pi_dir = not_a_dir.to_string_lossy().into_owned();

        let err = build(&pi_dir, "/home/u/.pi", &proxy(true, false)).unwrap_err();
        assert!(
            matches!(err, BuildError::Environment(_)),
            "expected environment error, got {err:?}"
        );
    }

    /// The OCI runtime's zero-byte, subuid-owned bind-mount stub must not
    /// abort the next run: it carries no configuration, so it is treated as an
    /// absent file.
    #[test]
    fn unreadable_empty_stub_is_treated_as_absent() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        fs::create_dir_all(&agent).unwrap();
        let stub = agent.join("models.json");
        fs::write(&stub, "").unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o000)).unwrap();

        // Running as root defeats the permission bits; the case under test
        // cannot occur there.
        if fs::read_to_string(&stub).is_ok() {
            return;
        }

        let pi_dir = dir.path().to_string_lossy().into_owned();
        let (_tmp, overlay, _container) =
            build(&pi_dir, "/home/u/.pi", &proxy(true, false)).unwrap();
        let out = parse(&fs::read_to_string(overlay).unwrap());
        assert_eq!(
            out["providers"]["anthropic"]["baseUrl"],
            "http://orka-proxy.internal:5000/anthropic"
        );
    }

    /// The mount destination is created host-side so the OCI runtime does not
    /// create it as root inside the user namespace.
    #[test]
    fn missing_destination_is_created_as_an_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let pi_dir = dir.path().to_string_lossy().into_owned();

        build(&pi_dir, "/home/u/.pi", &proxy(true, false)).unwrap();

        let dest = dir.path().join("agent/models.json");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "");
    }

    #[test]
    fn unparseable_content_is_an_error() {
        let err = merge(Some("{nope::"), &proxy(true, true)).unwrap_err();
        assert!(err.contains("cannot be parsed"), "{err}");
    }
}
