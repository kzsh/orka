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

use crate::docker::ProxyEnv;
use crate::overlay::{self, BuildError};

/// Build the overlay file for `proxy`.  Returns the temp dir that owns it
/// (keep alive until the container exits), the overlay's host path, and the
/// container path to mount it over.
///
/// Errors describe why the proxied keys cannot reach the proxy — an existing
/// user route or an unreadable file — so the caller can abort with a reason.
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
    let host_json = overlay::read_host_config(&host_path)?;
    let merged = merge(host_json.as_deref(), proxy).map_err(BuildError::Config)?;
    let (tmp, overlay) = overlay::stage(&host_path, "models.json", &merged)?;

    Ok((tmp, overlay, format!("{pi_sandbox_dir}/agent/models.json")))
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
/// catalog values exactly (anthropic's excludes `/v1`, openai's includes it,
/// google's includes `/v1beta`, fireworks' `/inference`, openrouter's
/// `/api/v1`).
fn routes(proxy: &ProxyEnv) -> Vec<(&'static str, String)> {
    proxy
        .providers
        .iter()
        .map(|p| {
            let (prefix, _, _, _) = p.upstream();
            (p.pi_id(), format!("{}/{}{}", proxy.url, prefix, p.pi_base_path()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn proxy(anthropic: bool, openai: bool) -> ProxyEnv {
        let mut providers = Vec::new();
        if anthropic {
            providers.push(crate::cli::Provider::Anthropic);
        }
        if openai {
            providers.push(crate::cli::Provider::Openai);
        }
        ProxyEnv {
            url: "http://orka-proxy.internal:5000".to_string(),
            token: "tok".to_string(),
            providers,
        }
    }

    #[test]
    fn routes_mirror_pi_catalog_base_urls() {
        let p = ProxyEnv {
            url: "http://orka-proxy.internal:5000".to_string(),
            token: "tok".to_string(),
            providers: crate::cli::Provider::ALL.to_vec(),
        };
        let out = parse(&merge(None, &p).unwrap());
        let expected = [
            ("anthropic", "/anthropic"),
            ("openai", "/openai/v1"),
            ("google", "/google/v1beta"),
            ("fireworks", "/fireworks/inference"),
            ("openrouter", "/openrouter/api/v1"),
        ];
        for (id, path) in expected {
            assert_eq!(
                out["providers"][id]["baseUrl"],
                format!("http://orka-proxy.internal:5000{path}"),
                "{id}"
            );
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
