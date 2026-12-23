use clap::{Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use serde::Deserialize;

/// Isolation backend to use for sandboxing the agent.
///
/// Container engines (docker, podman, container) build an OCI image and run it.
/// Bubblewrap skips the image entirely and directly namespaces the host
/// filesystem — lighter weight but Linux-only.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Backend {
    #[default]
    Docker,
    Podman,
    /// Apple's `container` CLI (alpha).  Requires macOS 26 on Apple silicon;
    /// each container runs in its own lightweight VM.
    Container,
    /// Lightweight Linux-only sandbox; no image build step required.
    Bubblewrap,
}

impl Backend {
    /// Returns the binary name for container-engine backends.
    /// Not meaningful for [`Backend::Bubblewrap`].
    pub fn binary(self) -> &'static str {
        match self {
            Backend::Docker => "docker",
            Backend::Podman => "podman",
            Backend::Container => "container",
            Backend::Bubblewrap => "bwrap",
        }
    }

    /// Returns true for Apple's `container` CLI, whose flag set diverges from
    /// the Docker/Podman surface in ways orka has to account for: it has no
    /// `--security-opt`, and `image inspect` takes no `--format`.
    pub fn is_apple_container(self) -> bool {
        self == Backend::Container
    }

    /// Returns true when the backend is bubblewrap (no container image needed).
    pub fn is_bwrap(self) -> bool {
        self == Backend::Bubblewrap
    }
}

/// Which agent harness to launch inside the container.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Harness {
    #[default]
    Pi,
    /// Anthropic claude-code
    Claude,
    /// OpenAI codex
    Codex,
}

impl Harness {
    /// The single provider this harness talks to.  `None` is pi, which takes
    /// `--provider` or loads every provider whose key is set; the other
    /// harnesses imply their provider and reject `--provider`.
    pub fn sole_provider(self) -> Option<Provider> {
        match self {
            Harness::Pi => None,
            Harness::Claude => Some(Provider::Anthropic),
            Harness::Codex => Some(Provider::Openai),
        }
    }
}

/// A hosted provider whose API key orka can load into the sandbox.  This is
/// the single table of per-provider facts: the host env var holding the key,
/// the credential-proxy upstream, and the shape of pi's built-in catalog
/// entry, which the models.json overlay must mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Provider {
    Anthropic,
    Openai,
    Gemini,
    Fireworks,
    Openrouter,
}

impl Provider {
    /// The value `--provider` accepts for this variant.
    pub fn flag_name(self) -> String {
        self.to_possible_value().expect("all variants have values").get_name().to_string()
    }

    /// Every provider, in a stable order.
    pub const ALL: &'static [Provider] = &[
        Provider::Anthropic,
        Provider::Openai,
        Provider::Gemini,
        Provider::Fireworks,
        Provider::Openrouter,
    ];

    /// Host env var holding this provider's API key.
    pub fn env_key(self) -> &'static str {
        match self {
            Provider::Anthropic => "ANTHROPIC_API_KEY",
            Provider::Openai => "OPENAI_API_KEY",
            Provider::Gemini => "GEMINI_API_KEY",
            Provider::Fireworks => "FIREWORKS_API_KEY",
            Provider::Openrouter => "OPENROUTER_API_KEY",
        }
    }

    /// This provider's key from the host environment, or `None` when unset
    /// or empty.
    pub fn host_key(self) -> Option<String> {
        let non_empty =
            |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let key = non_empty(self.env_key());
        if key.is_none() && self == Provider::Openrouter {
            // OPEN_ROUTER_KEY is orka's original name for the same key;
            // pi reads OPENROUTER_API_KEY.
            return non_empty("OPEN_ROUTER_KEY");
        }
        key
    }

    /// Provider id in pi's `models.json`, which differs from the flag value
    /// for Gemini.
    pub fn pi_id(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::Openai => "openai",
            Provider::Gemini => "google",
            Provider::Fireworks => "fireworks",
            Provider::Openrouter => "openrouter",
        }
    }

    /// Path pi's built-in catalog includes in the provider's base URL, so
    /// proxy routes mirror the catalog exactly.
    pub fn pi_base_path(self) -> &'static str {
        match self {
            Provider::Anthropic => "",
            Provider::Openai => "/v1",
            Provider::Gemini => "/v1beta",
            Provider::Fireworks => "/inference",
            Provider::Openrouter => "/api/v1",
        }
    }

    /// Env var overriding this provider's base URL, when its SDK reads one.
    /// Only claude and codex take that route; pi uses the models.json
    /// overlay instead.
    pub fn base_url_env(self) -> Option<&'static str> {
        match self {
            Provider::Anthropic => Some("ANTHROPIC_BASE_URL"),
            Provider::Openai => Some("OPENAI_BASE_URL"),
            _ => None,
        }
    }

    /// Credential-proxy upstream: path prefix (leading slash, the form
    /// `route()` matches against), origin, credential header, and whether
    /// the key is sent Bearer-prefixed.
    pub fn upstream(self) -> (&'static str, &'static str, &'static str, bool) {
        match self {
            Provider::Anthropic => ("/anthropic", "https://api.anthropic.com", "x-api-key", false),
            Provider::Openai => ("/openai", "https://api.openai.com", "authorization", true),
            Provider::Gemini => (
                "/google",
                "https://generativelanguage.googleapis.com",
                "x-goog-api-key",
                false,
            ),
            Provider::Fireworks => ("/fireworks", "https://api.fireworks.ai", "x-api-key", false),
            Provider::Openrouter => ("/openrouter", "https://openrouter.ai", "authorization", true),
        }
    }
}

/// How the sandbox reaches the network.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkMode {
    /// No direct network; egress only through orka's allowlisting proxy.
    #[default]
    Proxy,
    /// The engine's default networking: unrestricted egress.
    Host,
}

#[derive(Parser, Debug)]
#[command(name = "orka", about = "Agent harness container wrapper", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Isolation backend.  Container engines (docker/podman/container) build an OCI image;
    /// bubblewrap sandboxes the host filesystem directly (Linux only, no image
    /// build required).  Support for `container` is alpha.
    #[arg(long, value_enum, default_value = "docker", global = true)]
    pub engine: Backend,

    /// Agent harness to use inside the container.
    #[arg(long, value_enum, default_value = "pi", global = true)]
    pub harness: Harness,

    /// Select a named preset from environments.yaml. Repeatable.
    /// Use `--preset list` to print available preset names.
    #[arg(long, value_name = "NAME", global = true)]
    pub preset: Vec<String>,

    /// Inject an arbitrary env var into the container (KEY=VALUE). Repeatable.
    #[arg(long, value_name = "KEY=VALUE", global = true)]
    pub env: Vec<String>,

    /// Mount an extra host path into the container. Repeatable.
    /// Given a bare path it is mounted at the same absolute path inside the
    /// container; `HOST:CONTAINER` sets the container path explicitly.
    #[arg(long, value_name = "PATH[:CONTAINER_PATH]", global = true)]
    pub volume: Vec<String>,

    /// Force a rebuild of the agent image, ignoring the layer cache.
    /// The base image (apt deps) is always built with cache to keep rebuilds fast.
    #[arg(long, global = true)]
    pub no_cache: bool,

    /// Print the commands to be run instead of executing them.
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// Pass VERBOSE=1 into the container environment.
    #[arg(long, global = true)]
    pub verbose: bool,

    /// Suppress image build output.
    #[arg(long, global = true)]
    pub quiet: bool,

    /// Set the LLM agent version to install (default: latest).
    /// Applies to --harness pi only.
    #[arg(long, short = 'v', value_name = "VERSION", global = true)]
    pub harness_version: Option<String>,

    /// Use DIR on the host for the harness's persistent state instead of its
    /// default (`~/.pi`, `~/.claude`, `~/.codex`).  Created if absent.  Inside
    /// the sandbox the harness still sees its default location.
    #[arg(long, value_name = "DIR", global = true)]
    pub harness_config: Option<String>,

    /// Keep the container after it exits instead of removing it automatically.
    #[arg(long, global = true)]
    pub preserve_container: bool,

    /// Load only the named providers' API keys into the container.  Repeatable.
    /// Pi-only: the claude and codex harnesses each assume their own provider
    /// and reject this flag.  Without this flag, every provider key present
    /// in the host environment is loaded.
    #[arg(long, value_name = "PROVIDER", value_enum, global = true)]
    pub provider: Vec<Provider>,

    /// Forward provider API keys directly into the container instead of
    /// concealing them behind the per-run credential proxy.
    #[arg(long, global = true)]
    pub no_proxy: bool,

    /// Network access for the sandbox.  `proxy` removes direct network access
    /// and routes egress through orka's proxy, which admits only allowed
    /// hosts; `host` leaves egress unrestricted.
    #[arg(long, value_enum, default_value = "proxy", global = true)]
    pub network: NetworkMode,

    /// Allow egress to HOST (ports 80 and 443) or HOST:PORT.  `*.example.com`
    /// matches subdomains.  Repeatable.
    #[arg(long, value_name = "HOST[:PORT]", global = true)]
    pub allow_host: Vec<String>,

    /// Mount only specific files into the container instead of the entire working
    /// directory. Repeatable. Each file is mounted at the same absolute path it
    /// has on the host. The container workdir is set to the invoking directory.
    #[arg(long, short = 'f', value_name = "FILE", global = true)]
    pub file: Vec<std::path::PathBuf>,

    /// Print the license text and exit.
    #[arg(long, global = true)]
    pub print_license: bool,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Configuration and shell integration helpers.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },

    /// Run the agent in a named persistent scratch directory
    /// (`$XDG_DATA_HOME/orka/scratch/<NAME>`, created on demand).
    ///
    /// Without NAME, existing scratchpads are listed in an interactive
    /// fuzzy selector.
    #[command(visible_alias = "scratch")]
    Scratchpad {
        /// Scratchpad name. Omit to choose one interactively.
        #[arg(value_name = "NAME")]
        name: Option<String>,

        /// List scratchpad names and exit.
        #[arg(long, short = 'l')]
        list: bool,
    },

    /// Run the agent in a fresh temporary directory created with `mktemp -d`.
    ///
    /// The directory persists after the container exits so any output can be
    /// retrieved.
    Tmp,

    /// Internal: in-sandbox egress forwarder for the bubblewrap backend.
    /// Relays 127.0.0.1:PORT to SOCKET and runs the command after `--`.
    #[command(name = "__forward", hide = true)]
    Forward {
        #[arg(long)]
        port: u16,
        #[arg(long)]
        socket: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    /// Write default config files to ~/.config/orka/.
    /// Skips any file that already exists.
    Init,

    /// Print a shell completion script to stdout.
    ///
    /// bash:       orka config completions bash > ~/.local/share/bash-completion/completions/orka
    /// zsh:        orka config completions zsh  > "${fpath[1]}/_orka"
    /// fish:       orka config completions fish > ~/.config/fish/completions/orka.fish
    /// elvish:     orka config completions elvish
    /// powershell: orka config completions powershell
    #[command(verbatim_doc_comment)]
    Completions {
        /// Shell dialect to emit.
        #[arg(value_enum)]
        shell: Shell,
    },

    /// Print the paths orka reads configuration from.
    Path,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// route() strips the prefix from request paths, which always begin with
    /// '/'; a prefix without the leading slash never matches, and every
    /// request for that provider 404s at the proxy.
    #[test]
    fn upstream_prefixes_are_rooted() {
        for p in Provider::ALL {
            let (prefix, _, _, _) = p.upstream();
            assert!(prefix.starts_with('/'), "{p:?} prefix {prefix:?}");
        }
    }
}
