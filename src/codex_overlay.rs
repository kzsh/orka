//! Container-scoped `config.toml` overlay for the codex harness.
//!
//! Codex never consults `OPENAI_BASE_URL`: the built-in `openai` provider's
//! base URL is the `openai_base_url` key of `~/.codex/config.toml`, falling
//! back to a hardcoded `https://api.openai.com/v1`.  Custom entries under
//! `model_providers` cannot override built-in provider ids, so that key is the
//! only route to the credential proxy.
//!
//! The user's file is never modified; only the sandboxed codex sees the merged
//! copy.

use toml_edit::{value, DocumentMut};

use crate::docker::ProxyEnv;
use crate::overlay::{self, BuildError};

/// Build the overlay file for `proxy`.  Returns the temp dir that owns it
/// (keep alive until the container exits), the overlay's host path, and the
/// container path to mount it over.
///
/// `codex_host_dir` is the host directory holding codex's state (`~/.codex`
/// unless `--harness-config` redirects it); `codex_sandbox_dir` is where that
/// directory appears inside the sandbox.
pub fn build(
    codex_host_dir: &str,
    codex_sandbox_dir: &str,
    proxy: &ProxyEnv,
) -> Result<(tempfile::TempDir, String, String), BuildError> {
    let host_path = format!("{codex_host_dir}/config.toml");
    let host_toml = overlay::read_host_config(&host_path)?;
    let merged = merge(host_toml.as_deref(), proxy).map_err(BuildError::Config)?;
    let (tmp, overlay) = overlay::stage(&host_path, "config.toml", &merged)?;

    Ok((tmp, overlay, format!("{codex_sandbox_dir}/config.toml")))
}

/// Merge the proxy route into the user's `config.toml` content (`None` when
/// the file does not exist).  Comments, formatting, and every other key are
/// preserved; only `openai_base_url` is set.
fn merge(host_toml: Option<&str>, proxy: &ProxyEnv) -> Result<String, String> {
    let mut doc: DocumentMut = match host_toml {
        Some(s) => s
            .parse()
            .map_err(|e| format!("~/.codex/config.toml cannot be parsed ({e})"))?,
        None => DocumentMut::new(),
    };

    // Codex ignores an empty `openai_base_url`, so only a non-empty one is a
    // route the user chose.
    if let Some(existing) = doc.get("openai_base_url").and_then(|v| v.as_str()) {
        if !existing.is_empty() {
            return Err(format!(
                "~/.codex/config.toml already routes the openai provider to {existing}, \
                 which would bypass the credential proxy"
            ));
        }
    }
    if let Some(provider) = doc.get("model_provider").and_then(|v| v.as_str()) {
        if provider != "openai" {
            return Err(format!(
                "~/.codex/config.toml selects model_provider '{provider}', \
                 whose endpoint the credential proxy does not cover"
            ));
        }
    }

    doc["openai_base_url"] = value(format!("{}/openai/v1", proxy.url));
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy() -> ProxyEnv {
        ProxyEnv {
            url: "http://orka-proxy.internal:5000".to_string(),
            token: "tok".to_string(),
            anthropic: false,
            openai: true,
            gemini: false,
            fireworks: false,
        }
    }

    fn base_url(toml: &str) -> String {
        toml.parse::<DocumentMut>().unwrap()["openai_base_url"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn missing_file_yields_minimal_overlay() {
        let out = merge(None, &proxy()).unwrap();
        assert_eq!(base_url(&out), "http://orka-proxy.internal:5000/openai/v1");
    }

    #[test]
    fn user_configuration_and_comments_are_preserved() {
        let user = "# my settings\nmodel = \"gpt-5.5\"\n\n[tui]\ntheme = \"dark\"\n";
        let out = merge(Some(user), &proxy()).unwrap();
        assert!(out.contains("# my settings"), "{out}");
        assert!(out.contains("model = \"gpt-5.5\""), "{out}");
        assert!(out.contains("theme = \"dark\""), "{out}");
        assert_eq!(base_url(&out), "http://orka-proxy.internal:5000/openai/v1");
    }

    #[test]
    fn existing_user_route_is_an_error() {
        let user = "openai_base_url = \"https://gateway.corp/v1\"\n";
        let err = merge(Some(user), &proxy()).unwrap_err();
        assert!(err.contains("gateway.corp"), "{err}");
    }

    #[test]
    fn a_third_party_model_provider_is_an_error() {
        let user = "model_provider = \"mistral\"\n";
        let err = merge(Some(user), &proxy()).unwrap_err();
        assert!(err.contains("mistral"), "{err}");
    }

    #[test]
    fn unparseable_content_is_an_error() {
        let err = merge(Some("model = ["), &proxy()).unwrap_err();
        assert!(err.contains("cannot be parsed"), "{err}");
    }

    #[test]
    fn build_writes_the_overlay_and_creates_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let codex_dir = dir.path().to_string_lossy().into_owned();

        let (_tmp, overlay, container) = build(&codex_dir, "/home/u/.codex", &proxy()).unwrap();

        assert_eq!(container, "/home/u/.codex/config.toml");
        assert_eq!(
            base_url(&std::fs::read_to_string(overlay).unwrap()),
            "http://orka-proxy.internal:5000/openai/v1"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.toml")).unwrap(),
            ""
        );
    }
}
