use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, ExitStatus};

use tempfile::TempDir;

use crate::cli::{Backend, Harness, Provider};

// Embed the Docker build context files so the binary is self-contained.
// These paths are relative to the workspace root (i.e. the directory that
// contains Cargo.toml and the Dockerfiles).
const DOCKERFILE: &str = include_str!("../Dockerfile");
const DOCKERFILE_BASE: &str = include_str!("../Dockerfile.base");
const DOCKERFILE_CLAUDE: &str = include_str!("../Dockerfile.claude");
const DOCKERFILE_CODEX: &str = include_str!("../Dockerfile.codex");
const ENTRYPOINT_SH: &str = include_str!("../entrypoint.sh");
const ENTRYPOINT_CLAUDE_SH: &str = include_str!("../entrypoint.claude.sh");
const ENTRYPOINT_CODEX_SH: &str = include_str!("../entrypoint.codex.sh");

const BASE_CONTAINER_NAME: &str = "orka-base";
const PI_CONTAINER_NAME: &str = "orka";
const CLAUDE_CONTAINER_NAME: &str = "orka-claude";
const CODEX_CONTAINER_NAME: &str = "orka-codex";

/// Credential-proxy settings for a run: the container-visible proxy URL, the
/// per-run token standing in for real keys, and which providers are behind it.
pub struct ProxyEnv {
    /// Base URL of the proxy as reachable from inside the sandbox,
    /// e.g. `http://orka-proxy.internal:49152`.
    pub url: String,
    pub token: String,
    /// Providers whose keys are behind the proxy, in `Provider::ALL` order.
    pub providers: Vec<Provider>,
}

impl ProxyEnv {
    /// Env vars the sandbox receives in place of real provider keys.  The
    /// base-URL overrides mirror each SDK's default; providers whose SDK has
    /// no env override (pi's Gemini, Fireworks, OpenRouter) are routed by the
    /// models.json overlay alone.  `ORKA_PROXY` lists the proxied key names,
    /// space-separated, so the entrypoint banner can report each key as
    /// `proxied` rather than `set`.
    pub fn env_pairs(&self) -> Vec<(String, String)> {
        let mut pairs = Vec::new();
        let mut proxied = Vec::new();
        for p in &self.providers {
            pairs.push((s(p.env_key()), self.token.clone()));
            if let Some(var) = p.base_url_env() {
                let (prefix, _, _, _) = p.upstream();
                pairs.push((s(var), format!("{}/{}{}", self.url, prefix, p.pi_base_path())));
            }
            proxied.push(p.env_key());
        }
        pairs.push((s("ORKA_PROXY"), proxied.join(" ")));
        pairs
    }
}

/// Egress settings for a run under `--network proxy`.
pub struct Egress {
    /// Host path of the egress proxy socket, mounted at
    /// [`crate::egress::SANDBOX_SOCKET`].
    pub socket: String,
    /// Allowlist entries as given, for the banner.
    pub hosts: Vec<String>,
}

/// Everything the caller needs to communicate to the build+run sequence.
pub struct RunConfig {
    /// Binary name of the container engine (e.g. "docker", "podman").
    pub engine_binary: String,
    pub backend: Backend,
    pub harness: Harness,
    /// `--provider` selection.  Empty means every provider whose key is set
    /// in the host environment is loaded; otherwise only the named ones.
    pub providers: Vec<Provider>,
    pub no_cache: bool,
    pub dry_run: bool,
    pub verbose: bool,
    pub quiet: bool,
    pub preserve_container: bool,
    pub harness_version: Option<String>,
    /// Host directory to use for the harness's persistent state in place of its
    /// default (`~/.pi`, `~/.claude`, `~/.codex`).
    pub harness_config: Option<String>,
    /// Resolved user volumes, in the order they were requested.
    pub volumes: Vec<Volume>,
    /// Read-only shadow volumes: each is mounted `:ro` over a sensitive path
    /// inside the container so the original file is hidden and writes are refused.
    pub shadow_volumes: Vec<(String, String)>,
    /// Resolved `(key, value)` environment variable pairs.
    pub env_vars: Vec<(String, String)>,
    /// Names of the presets applied to this run, in the order they were applied.
    pub presets: Vec<String>,
    /// Explicit path to the agent binary.  Used only by the bwrap backend;
    /// ignored by all container-engine paths.
    pub harness_binary: Option<String>,
    pub workdir: String,
    pub container_args: Vec<String>,
    /// When set, provider keys are replaced by the per-run proxy token and
    /// base-URL overrides pointing at the credential proxy.
    pub proxy: Option<ProxyEnv>,
    /// `Some` removes the sandbox's network access and routes egress through
    /// the proxy socket; `None` leaves the engine's networking unrestricted.
    pub egress: Option<Egress>,
}

/// A bind mount requested through `--volume`, a preset entry, or one of the
/// paths orka mounts implicitly (the working directory, `~/.agents`, `--file`).
pub struct Volume {
    pub host: String,
    pub container: String,
    /// Set by a trailing `:ro` on the spec.  Writes from inside the sandbox
    /// are refused and never reach the host.
    pub readonly: bool,
}

impl Volume {
    pub fn rw(host: impl Into<String>, container: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            container: container.into(),
            readonly: false,
        }
    }

    /// The `--volume` argument for a container engine.
    fn mount_spec(&self) -> String {
        let Self {
            host,
            container,
            readonly,
        } = self;
        match readonly {
            true => format!("{host}:{container}:ro"),
            false => format!("{host}:{container}"),
        }
    }
}

/// Host and sandbox paths for the harness's persistent state.
///
/// `--harness-config` redirects the host side only: the sandbox always sees
/// the harness's default directory, so the harness itself needs no
/// reconfiguration.  The host directory is created if absent.
pub fn harness_state_dir(
    harness: Harness,
    harness_config: Option<&str>,
    home: &str,
) -> Result<(String, String), String> {
    let container = match harness {
        Harness::Pi => format!("{home}/.pi"),
        Harness::Claude => format!("{home}/.claude"),
        Harness::Codex => format!("{home}/.codex"),
    };
    let host = harness_config.map_or_else(|| container.clone(), str::to_string);
    fs::create_dir_all(&host).map_err(|e| format!("failed to create {host}: {e}"))?;
    Ok((host, container))
}

/// Host and sandbox paths for claude's `claude.json` preferences file.  Under
/// `--harness-config` it lives inside the alternate directory as
/// `claude.json`.  Created if absent: a bind mount of a missing file would
/// otherwise make the engine create a directory in its place.
pub fn claude_json_paths(
    harness_config: Option<&str>,
    home: &str,
) -> Result<(String, String), String> {
    let container = format!("{home}/.claude.json");
    let host = match harness_config {
        Some(dir) => format!("{dir}/claude.json"),
        None => container.clone(),
    };
    if !std::path::Path::new(&host).exists() {
        fs::write(&host, "{}").map_err(|e| format!("failed to create {host}: {e}"))?;
    }
    Ok((host, container))
}

/// Startup banner printed before the image build and container run.
///
/// `label` identifies the harness (and backend, for bwrap).  Presets are listed
/// only when at least one is active, including always-on ones from config.yaml.
/// Mounts list the user volumes followed by the shadow volumes, which are
/// mounted read-only.  Paths under the invoking user's home are shown as `~`,
/// and a mount whose source and target are identical is printed once.
pub fn banner(label: &str, cfg: &RunConfig) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    banner_with_home(label, cfg, &home)
}

fn banner_with_home(label: &str, cfg: &RunConfig, home: &str) -> String {
    const RULE: &str = "=====================";
    let mut out = format!("{RULE}\nOrka: {label}\n");
    if !cfg.presets.is_empty() {
        out.push_str(&format!("Presets: {}\n", cfg.presets.join(", ")));
    }
    if !cfg.volumes.is_empty() || !cfg.shadow_volumes.is_empty() {
        out.push_str("Mounts:\n");
        for v in &cfg.volumes {
            let suffix = if v.readonly { " (read-only)" } else { "" };
            out.push_str(&mount_line(&v.host, &v.container, home, suffix));
        }
        for (source, container) in &cfg.shadow_volumes {
            out.push_str(&mount_line(source, container, home, " (read-only)"));
        }
    }
    match &cfg.egress {
        None => out.push_str("Egress: unrestricted (--network host)\n"),
        Some(e) if e.hosts.is_empty() => out.push_str("Egress: none\n"),
        Some(e) => out.push_str(&format!("Egress: {}\n", e.hosts.join(", "))),
    }
    out.push_str(RULE);
    out
}

fn mount_line(host: &str, container: &str, home: &str, suffix: &str) -> String {
    let host_short = abbreviate_home(host, home);
    if host == container {
        format!("  {host_short} (mirror){suffix}\n")
    } else {
        format!(
            "  {host_short} -> {}{suffix}\n",
            abbreviate_home(container, home)
        )
    }
}

/// Replace a leading home-directory component with `~`.  The container runs as
/// the same user at the same home path, so one prefix covers both sides.
fn abbreviate_home(path: &str, home: &str) -> String {
    if home.is_empty() {
        return path.to_string();
    }
    if path == home {
        return "~".to_string();
    }
    match path.strip_prefix(&format!("{home}/")) {
        Some(rest) => format!("~/{rest}"),
        None => path.to_string(),
    }
}

/// Write all embedded Dockerfiles and entrypoints into a fresh temp directory
/// and return it.  The directory is used as the Docker build context.
///
/// When `~/.config/orka/Dockerfile.base` exists it is used in place of the
/// embedded base.
fn write_build_context() -> Result<TempDir, String> {
    let dir =
        tempfile::tempdir().map_err(|e| format!("failed to create temp build context: {e}"))?;

    fs::write(dir.path().join("Dockerfile"), DOCKERFILE)
        .map_err(|e| format!("failed to write Dockerfile to build context: {e}"))?;

    let custom_base_path = crate::config::custom_dockerfile_base_path();
    let dockerfile_base_content = if custom_base_path.is_file() {
        fs::read_to_string(&custom_base_path)
            .map_err(|e| format!("failed to read {}: {e}", custom_base_path.display()))?
    } else {
        DOCKERFILE_BASE.to_string()
    };
    fs::write(dir.path().join("Dockerfile.base"), dockerfile_base_content)
        .map_err(|e| format!("failed to write Dockerfile.base to build context: {e}"))?;

    fs::write(dir.path().join("Dockerfile.claude"), DOCKERFILE_CLAUDE)
        .map_err(|e| format!("failed to write Dockerfile.claude to build context: {e}"))?;

    let entrypoint = dir.path().join("entrypoint.sh");
    fs::write(&entrypoint, ENTRYPOINT_SH)
        .map_err(|e| format!("failed to write entrypoint.sh to build context: {e}"))?;
    fs::set_permissions(&entrypoint, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("failed to set entrypoint.sh permissions: {e}"))?;

    let claude_entrypoint = dir.path().join("entrypoint.claude.sh");
    fs::write(&claude_entrypoint, ENTRYPOINT_CLAUDE_SH)
        .map_err(|e| format!("failed to write entrypoint.claude.sh to build context: {e}"))?;
    fs::set_permissions(&claude_entrypoint, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("failed to set entrypoint.claude.sh permissions: {e}"))?;

    fs::write(dir.path().join("Dockerfile.codex"), DOCKERFILE_CODEX)
        .map_err(|e| format!("failed to write Dockerfile.codex to build context: {e}"))?;

    let codex_entrypoint = dir.path().join("entrypoint.codex.sh");
    fs::write(&codex_entrypoint, ENTRYPOINT_CODEX_SH)
        .map_err(|e| format!("failed to write entrypoint.codex.sh to build context: {e}"))?;
    fs::set_permissions(&codex_entrypoint, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("failed to set entrypoint.codex.sh permissions: {e}"))?;

    Ok(dir)
}

/// Build both Docker images and, once they are ready, run the container.
///
/// The harness image is always rebuilt so that the baked-in UNAME/UID/GID and
/// home directory stay in sync with the host user running orka.  The base
/// image (apt deps) is only built when it is absent or when `--no-cache` is
/// passed, because its content changes rarely and rebuilding it is slow.
pub fn build_and_run(cfg: &RunConfig) -> Result<(), String> {
    let base_ref = format!("{BASE_CONTAINER_NAME}:latest");
    let uid = current_uid();
    let gid = current_gid();
    let uname = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "appuser".to_string());

    if cfg.backend.is_apple_container() && !cfg.dry_run {
        ensure_apple_container_running(&cfg.engine_binary)?;
    }

    let need_base = cfg.no_cache || !image_exists(&cfg.engine_binary, cfg.backend, &base_ref);

    let tag = match cfg.harness {
        Harness::Pi => cfg
            .harness_version
            .as_deref()
            .unwrap_or("latest")
            .to_string(),
        _ => "latest".to_string(),
    };
    let main_ref = match cfg.harness {
        Harness::Pi => format!("{PI_CONTAINER_NAME}:{tag}"),
        Harness::Claude => format!("{CLAUDE_CONTAINER_NAME}:latest"),
        Harness::Codex => format!("{CODEX_CONTAINER_NAME}:latest"),
    };

    // The harness image is rebuilt on every run, so the build context is always
    // needed.  `ctx` owns the temp directory and must outlive every command that
    // refers to its path.
    let ctx = write_build_context()?;
    let ctx_path = ctx
        .path()
        .to_str()
        .ok_or_else(|| "temp build context path contains non-UTF-8 characters".to_string())?
        .to_string();

    let base_build = need_base.then(|| build_base_command(&base_ref, &ctx_path, cfg));

    let main_build = match cfg.harness {
        Harness::Pi => {
            build_pi_main_command(&main_ref, &base_ref, &uname, uid, gid, &ctx_path, cfg)
        }
        Harness::Claude => {
            build_claude_main_command(&main_ref, &base_ref, &uname, uid, gid, &ctx_path, cfg)
        }
        Harness::Codex => {
            build_codex_main_command(&main_ref, &base_ref, &uname, uid, gid, &ctx_path, cfg)
        }
    };

    let caps = EngineCapabilities::detect(&cfg.engine_binary, cfg.backend);

    let run_cmd = match cfg.harness {
        Harness::Pi => run_pi_command_args(&main_ref, uid, gid, caps, cfg)?,
        Harness::Claude => run_claude_command_args(&main_ref, uid, gid, caps, cfg)?,
        Harness::Codex => run_codex_command_args(&main_ref, uid, gid, caps, cfg)?,
    };

    if cfg.dry_run {
        if let Some(ref cmd) = base_build {
            print_dry_run("base image build", cmd);
        } else {
            println!("[DRY_RUN] base image build: skipped (image exists)");
        }
        print_dry_run("main image build", &main_build);
        print_dry_run("container run", &run_cmd);
        return Ok(());
    }

    if !cfg.verbose {
        let harness_label = match cfg.harness {
            Harness::Pi => "pi",
            Harness::Claude => "claude",
            Harness::Codex => "codex",
        };
        println!("{}", banner(harness_label, cfg));
    }

    if let Some(ref cmd) = base_build {
        exec_build(cmd, cfg.backend)?;
    }
    exec_build(&main_build, cfg.backend)?;
    exec(&run_cmd)?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Command builders — base (shared)
// ---------------------------------------------------------------------------

fn build_base_command(base_ref: &str, ctx_path: &str, cfg: &RunConfig) -> Vec<String> {
    let mut cmd = vec![
        cfg.engine_binary.clone(),
        s("build"),
        s("--tag"),
        s(base_ref),
        s("--file"),
        format!("{ctx_path}/Dockerfile.base"),
    ];
    if cfg.quiet {
        cmd.push(s("--quiet"));
    }
    cmd.push(s(ctx_path));
    cmd
}

// ---------------------------------------------------------------------------
// Command builders — pi harness
// ---------------------------------------------------------------------------

fn build_pi_main_command(
    main_ref: &str,
    base_ref: &str,
    uname: &str,
    uid: u32,
    gid: u32,
    ctx_path: &str,
    cfg: &RunConfig,
) -> Vec<String> {
    let mut cmd = vec![
        cfg.engine_binary.clone(),
        s("build"),
        s("--tag"),
        s(main_ref),
        s("--build-arg"),
        format!("BASE_IMAGE={base_ref}"),
        s("--build-arg"),
        format!("USER_UID={uid}"),
        s("--build-arg"),
        format!("USER_GID={gid}"),
        s("--build-arg"),
        format!("UNAME={uname}"),
        s("--build-arg"),
        format!(
            "USER_HOME={}",
            std::env::var("HOME").unwrap_or_else(|_| "/root".to_string())
        ),
    ];
    if let Some(ref ver) = cfg.harness_version {
        cmd.push(s("--build-arg"));
        cmd.push(format!("VERSION={ver}"));
    }
    if cfg.no_cache {
        cmd.push(s("--no-cache"));
    }
    if cfg.quiet {
        cmd.push(s("--quiet"));
    }
    cmd.push(s(ctx_path));
    cmd
}

fn run_pi_command_args(
    main_ref: &str,
    uid: u32,
    gid: u32,
    caps: EngineCapabilities,
    cfg: &RunConfig,
) -> Result<Vec<String>, String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let (pi_host, pi_container) =
        harness_state_dir(Harness::Pi, cfg.harness_config.as_deref(), &home)?;

    let mut cmd = vec![
        cfg.engine_binary.clone(),
        s("run"),
        s("--interactive"),
        s("--tty"),
    ];
    if !cfg.preserve_container {
        cmd.push(s("--rm"));
    }
    push_isolation_args(&mut cmd, uid, gid, caps, cfg);

    // Pi config/data dir is always mounted so settings persist across runs.
    cmd.push(s("--volume"));
    cmd.push(format!("{pi_host}:{pi_container}"));

    // Podman's --tmpfs defaults to tmpcopyup, which copies the masked
    // directory into the tmpfs: the host's pi install would stay readable and
    // be copied into memory on every start.  Docker has no copy-up and
    // rejects the option.
    let tmpfs_opts = match cfg.backend {
        Backend::Podman => "ro,notmpcopyup",
        _ => "ro",
    };
    for path in pi_managed_install_masks(&pi_host, &pi_container) {
        cmd.push(s("--tmpfs"));
        cmd.push(format!("{path}:{tmpfs_opts}"));
    }

    for v in &cfg.volumes {
        cmd.push(s("--volume"));
        cmd.push(v.mount_spec());
    }
    for (source, container) in &cfg.shadow_volumes {
        cmd.push(s("--volume"));
        cmd.push(format!("{source}:{container}:ro"));
    }
    for (key, val) in &cfg.env_vars {
        cmd.push(s("--env"));
        cmd.push(format!("{key}={val}"));
    }

    push_credential_env(&mut cmd, cfg);

    if cfg.verbose {
        cmd.push(s("--env"));
        cmd.push(s("VERBOSE=1"));
    }

    cmd.push(s("--workdir"));
    cmd.push(cfg.workdir.clone());
    cmd.push(s(main_ref));
    cmd.extend(cfg.container_args.iter().cloned());

    Ok(cmd)
}

/// Subdirectories of pi's state directory that hold pi's managed installation:
/// the launcher (`agent/bin`) and the unpacked releases (`agent/install`).
const PI_MANAGED_INSTALL_DIRS: [&str; 2] = ["agent/bin", "agent/install"];

/// Container paths to cover with an empty read-only tmpfs.
///
/// `~/.pi` is bind-mounted read-write, and since pi's managed installer the
/// directory also contains the pi runtime the user launches on the host, which
/// `pi update` rewrites in place.  Masking those subdirectories keeps the
/// sandboxed agent from reaching that binary.  The container runs its own pi
/// from `/opt/pi-bun` (see `Dockerfile`) and reads nothing under them.
///
/// A path is masked only when it exists on the host: naming a missing path
/// makes the engine create it, leaving an empty directory inside `~/.pi`.
fn pi_managed_install_masks(pi_host: &str, pi_container: &str) -> Vec<String> {
    PI_MANAGED_INSTALL_DIRS
        .iter()
        .filter(|sub| std::path::Path::new(&format!("{pi_host}/{sub}")).is_dir())
        .map(|sub| format!("{pi_container}/{sub}"))
        .collect()
}

// ---------------------------------------------------------------------------
// Command builders — claude harness
// ---------------------------------------------------------------------------

fn build_claude_main_command(
    main_ref: &str,
    base_ref: &str,
    uname: &str,
    uid: u32,
    gid: u32,
    ctx_path: &str,
    cfg: &RunConfig,
) -> Vec<String> {
    let mut cmd = vec![
        cfg.engine_binary.clone(),
        s("build"),
        s("--tag"),
        s(main_ref),
        s("--file"),
        format!("{ctx_path}/Dockerfile.claude"),
        s("--build-arg"),
        format!("BASE_IMAGE={base_ref}"),
        s("--build-arg"),
        format!("USER_UID={uid}"),
        s("--build-arg"),
        format!("USER_GID={gid}"),
        s("--build-arg"),
        format!("UNAME={uname}"),
        s("--build-arg"),
        format!(
            "USER_HOME={}",
            std::env::var("HOME").unwrap_or_else(|_| "/root".to_string())
        ),
    ];
    if cfg.no_cache {
        cmd.push(s("--no-cache"));
    }
    if cfg.quiet {
        cmd.push(s("--quiet"));
    }
    cmd.push(s(ctx_path));
    cmd
}

fn run_claude_command_args(
    main_ref: &str,
    uid: u32,
    gid: u32,
    caps: EngineCapabilities,
    cfg: &RunConfig,
) -> Result<Vec<String>, String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let (claude_host, claude_container) =
        harness_state_dir(Harness::Claude, cfg.harness_config.as_deref(), &home)?;
    let (json_host, json_container) = claude_json_paths(cfg.harness_config.as_deref(), &home)?;

    let mut cmd = vec![
        cfg.engine_binary.clone(),
        s("run"),
        s("--interactive"),
        s("--tty"),
    ];
    if !cfg.preserve_container {
        cmd.push(s("--rm"));
    }
    push_isolation_args(&mut cmd, uid, gid, caps, cfg);

    // Claude config/data dir is always mounted so conversation history persists.
    cmd.push(s("--volume"));
    cmd.push(format!("{claude_host}:{claude_container}"));

    // claude.json holds user preferences (theme, model, etc.) and must be
    // mounted as a file so changes made inside the container are written back.
    cmd.push(s("--volume"));
    cmd.push(format!("{json_host}:{json_container}"));

    for v in &cfg.volumes {
        cmd.push(s("--volume"));
        cmd.push(v.mount_spec());
    }
    for (source, container) in &cfg.shadow_volumes {
        cmd.push(s("--volume"));
        cmd.push(format!("{source}:{container}:ro"));
    }
    for (key, val) in &cfg.env_vars {
        cmd.push(s("--env"));
        cmd.push(format!("{key}={val}"));
    }

    push_credential_env(&mut cmd, cfg);

    cmd.push(s("--workdir"));
    cmd.push(cfg.workdir.clone());
    cmd.push(s(main_ref));
    cmd.extend(cfg.container_args.iter().cloned());

    Ok(cmd)
}

// ---------------------------------------------------------------------------
// Command builders — codex harness
// ---------------------------------------------------------------------------

fn build_codex_main_command(
    main_ref: &str,
    base_ref: &str,
    uname: &str,
    uid: u32,
    gid: u32,
    ctx_path: &str,
    cfg: &RunConfig,
) -> Vec<String> {
    let mut cmd = vec![
        cfg.engine_binary.clone(),
        s("build"),
        s("--tag"),
        s(main_ref),
        s("--file"),
        format!("{ctx_path}/Dockerfile.codex"),
        s("--build-arg"),
        format!("BASE_IMAGE={base_ref}"),
        s("--build-arg"),
        format!("USER_UID={uid}"),
        s("--build-arg"),
        format!("USER_GID={gid}"),
        s("--build-arg"),
        format!("UNAME={uname}"),
        s("--build-arg"),
        format!(
            "USER_HOME={}",
            std::env::var("HOME").unwrap_or_else(|_| "/root".to_string())
        ),
    ];
    if cfg.no_cache {
        cmd.push(s("--no-cache"));
    }
    if cfg.quiet {
        cmd.push(s("--quiet"));
    }
    cmd.push(s(ctx_path));
    cmd
}

fn run_codex_command_args(
    main_ref: &str,
    uid: u32,
    gid: u32,
    caps: EngineCapabilities,
    cfg: &RunConfig,
) -> Result<Vec<String>, String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let (codex_host, codex_container) =
        harness_state_dir(Harness::Codex, cfg.harness_config.as_deref(), &home)?;

    let mut cmd = vec![
        cfg.engine_binary.clone(),
        s("run"),
        s("--interactive"),
        s("--tty"),
    ];
    if !cfg.preserve_container {
        cmd.push(s("--rm"));
    }
    push_isolation_args(&mut cmd, uid, gid, caps, cfg);

    // Codex config/data dir is always mounted so settings and history persist.
    cmd.push(s("--volume"));
    cmd.push(format!("{codex_host}:{codex_container}"));

    for v in &cfg.volumes {
        cmd.push(s("--volume"));
        cmd.push(v.mount_spec());
    }
    for (source, container) in &cfg.shadow_volumes {
        cmd.push(s("--volume"));
        cmd.push(format!("{source}:{container}:ro"));
    }
    for (key, val) in &cfg.env_vars {
        cmd.push(s("--env"));
        cmd.push(format!("{key}={val}"));
    }

    push_credential_env(&mut cmd, cfg);

    cmd.push(s("--workdir"));
    cmd.push(cfg.workdir.clone());
    cmd.push(s(main_ref));
    cmd.extend(cfg.container_args.iter().cloned());

    Ok(cmd)
}

/// Provider credential env vars.  Without the proxy, host keys are forwarded
/// verbatim.  With it, the container gets the per-run token in place of each
/// key plus a base-URL override routing that provider through the proxy.
/// `cfg.providers` narrows both modes; empty means every provider.
fn push_credential_env(cmd: &mut Vec<String>, cfg: &RunConfig) {
    let mut env = |k: String, v: String| {
        cmd.push(s("--env"));
        cmd.push(format!("{k}={v}"));
    };
    match cfg.proxy {
        Some(ref p) => {
            for (key, val) in p.env_pairs() {
                env(key, val);
            }
        }
        None => {
            let selected: Vec<Provider> = if cfg.providers.is_empty() {
                Provider::ALL.to_vec()
            } else {
                cfg.providers.clone()
            };
            for p in &selected {
                env(s(p.env_key()), p.host_key().unwrap_or_default());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Execution helpers
// ---------------------------------------------------------------------------

/// Sandbox flags whose availability varies between engines and, for Apple's
/// `container`, between versions of the same engine.  Unknown flags are a fatal
/// parse error there, so they are probed rather than assumed.
#[derive(Clone, Copy, Debug)]
struct EngineCapabilities {
    cap_drop: bool,
}

impl EngineCapabilities {
    /// Docker and Podman have supported `--cap-drop` for their entire history.
    /// Apple's `container` gained it in 0.12.0, so ask the binary itself.
    fn detect(engine: &str, backend: Backend) -> Self {
        if !backend.is_apple_container() {
            return Self { cap_drop: true };
        }
        Self {
            cap_drop: engine_run_help_mentions(engine, "--cap-drop"),
        }
    }
}

/// Returns true when `<engine> run --help` lists `flag`.  A missing binary or a
/// failed invocation reports false, which drops the flag: an over-permissive
/// container beats one that refuses to start.
fn engine_run_help_mentions(engine: &str, flag: &str) -> bool {
    Command::new(engine)
        .args(["run", "--help"])
        .output()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout).contains(flag)
                || String::from_utf8_lossy(&out.stderr).contains(flag)
        })
        .unwrap_or(false)
}

/// Push the sandbox and user-identity flags shared by every harness run
/// command.
fn push_isolation_args(
    cmd: &mut Vec<String>,
    uid: u32,
    gid: u32,
    caps: EngineCapabilities,
    cfg: &RunConfig,
) {
    if caps.cap_drop {
        cmd.push(s("--cap-drop=ALL"));
    }

    match cfg.egress {
        // No interfaces but loopback.  The entrypoint relays the sandbox's
        // 127.0.0.1:SANDBOX_PORT to the mounted socket, and the credential
        // proxy is reached through that same relay.
        Some(ref e) => {
            cmd.push(s("--network=none"));
            cmd.push(s("--volume"));
            cmd.push(format!("{}:{}", e.socket, crate::egress::SANDBOX_SOCKET));
            for (k, v) in crate::egress::sandbox_env(&e.hosts) {
                cmd.push(s("--env"));
                cmd.push(format!("{k}={v}"));
            }
        }
        // The credential proxy listens on the host; `host-gateway` makes the
        // engine resolve this name to its own gateway so the container can
        // reach it without orka knowing the address in advance.
        None if cfg.proxy.is_some() => {
            cmd.push(s("--add-host=orka-proxy.internal:host-gateway"));
        }
        None => {}
    }

    // Apple's `container` has no --security-opt and rejects unknown flags.
    if !cfg.backend.is_apple_container() {
        cmd.push(s("--security-opt=no-new-privileges"));
    }

    if matches!(cfg.backend, Backend::Podman) {
        // --userns=keep-id maps the host user into the container at the same
        // UID without a name lookup.  Passing --user uid:gid on top would
        // make Podman reverse-resolve the numeric UID to a username, which
        // fails for LDAP/sssd users that are absent from /etc/passwd.
        cmd.push(s("--userns=keep-id"));
    } else {
        cmd.push(s("--user"));
        cmd.push(format!("{uid}:{gid}"));
    }
}

/// Returns true when the image `image_ref` is already present in the local
/// store of the given container engine.  A non-zero exit code (image not
/// found) is silently treated as `false`; actual execution errors (engine
/// binary missing, etc.) also return `false` so the caller falls back to a
/// normal build.
fn image_exists(engine: &str, backend: Backend, image_ref: &str) -> bool {
    let mut args = vec!["image", "inspect"];
    // Apple's `container image inspect` has no --format; it always emits JSON
    // and the exit status alone answers the question.
    if !backend.is_apple_container() {
        args.extend(["--format", "{{.Id}}"]);
    }
    args.push(image_ref);

    Command::new(engine)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Apple's `container` CLI talks to a launchd-managed API server; every
/// subcommand fails with a low-level XPC error when it is not running.  Probe
/// it once so the user gets an actionable message instead.
fn ensure_apple_container_running(engine: &str) -> Result<(), String> {
    let status = Command::new(engine)
        .args(["system", "status"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| {
            format!(
                "failed to launch `{engine}`: {e}\n\
                 note: --engine container requires Apple's container CLI \
                 (https://github.com/apple/container) on macOS 26 or later"
            )
        })?;

    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "`{engine} system status` reports the container services are not running\n\
             note: start them with `{engine} system start`"
        ))
    }
}

fn exec(args: &[String]) -> Result<(), String> {
    let (program, rest) = args
        .split_first()
        .ok_or_else(|| "attempted to run empty command".to_string())?;

    let status: ExitStatus = Command::new(program)
        .args(rest)
        .status()
        .map_err(|e| format!("failed to launch `{program}`: {e}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "`{program}` exited with status {}",
            status.code().unwrap_or(-1)
        ))
    }
}

/// Run an image build, adding a backend-specific note when it fails.
fn exec_build(args: &[String], backend: Backend) -> Result<(), String> {
    exec(args).map_err(|e| match build_failure_hint(backend) {
        Some(hint) => format!("{e}\n{hint}"),
        None => e,
    })
}

/// Apple's builder runs from an image in the same store as user images, so
/// `container image prune` can delete what the running builder is backed by;
/// subsequent builds fail reading the builder's scratch files.  The engine
/// reports this as an I/O error on a `/tmp` path with no further context, and
/// build output is streamed straight to the terminal rather than captured, so
/// the note is attached to every failed build on this backend.
fn build_failure_hint(backend: Backend) -> Option<String> {
    backend.is_apple_container().then(|| {
        "note: if the failure above is an input/output error on a /tmp path, the \
         builder was likely removed by `container image prune`; recreate it with \
         `container builder delete --force && container builder start`"
            .to_string()
    })
}

fn print_dry_run(label: &str, args: &[String]) {
    println!("[DRY_RUN] {label}:");
    let line = args
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let prev_is_env = i > 0 && args[i - 1] == "--env";
            if prev_is_env {
                if let Some(eq) = a.find('=') {
                    return format!("{}=<redacted>", &a[..eq]);
                }
            }
            shell_quote(a)
        })
        .collect::<Vec<_>>()
        .join(" \\\n  ");
    println!("  {line}");
    println!();
}

/// Minimal shell quoting: wrap in single quotes when the value contains
/// characters that would be interpreted by a shell.
fn shell_quote(s: &str) -> String {
    if s.chars().any(|c| {
        matches!(
            c,
            ' ' | '\t'
                | '\n'
                | '"'
                | '\''
                | '\\'
                | '$'
                | '!'
                | '&'
                | '|'
                | ';'
                | '('
                | ')'
                | '<'
                | '>'
        )
    }) {
        format!("'{}'", s.replace('\'', "'\\''"))
    } else {
        s.to_owned()
    }
}

// ---------------------------------------------------------------------------
// Unix identity helpers
// ---------------------------------------------------------------------------

fn current_uid() -> u32 {
    // SAFETY: getuid() has no preconditions and always succeeds.
    unsafe { libc::getuid() }
}

fn current_gid() -> u32 {
    // SAFETY: getgid() has no preconditions and always succeeds.
    unsafe { libc::getgid() }
}

/// Convenience so every string literal doesn't need `.to_string()`.
fn s(lit: &str) -> String {
    lit.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_plain() {
        assert_eq!(shell_quote("hello"), "hello");
    }

    #[test]
    fn shell_quote_with_spaces() {
        assert_eq!(shell_quote("hello world"), "'hello world'");
    }

    #[test]
    fn shell_quote_with_dollar() {
        assert_eq!(shell_quote("$HOME"), "'$HOME'");
    }

    #[test]
    fn shell_quote_with_single_quote() {
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn uid_and_gid_are_nonzero_for_normal_user() {
        let uid = current_uid();
        let gid = current_gid();
        assert!(uid < u32::MAX);
        assert!(gid < u32::MAX);
    }

    #[test]
    fn banner_without_presets_or_mounts_omits_those_lines() {
        assert_eq!(
            banner_with_home("pi", &make_cfg(Harness::Pi), "/home/u"),
            "=====================\nOrka: pi\nEgress: unrestricted (--network host)\n====================="
        );
    }

    #[test]
    fn banner_lists_active_presets_in_order() {
        let mut cfg = make_cfg(Harness::Pi);
        cfg.presets = vec!["jira".to_string(), "rust".to_string()];
        assert_eq!(
            banner_with_home("pi (bwrap)", &cfg, "/home/u"),
            "=====================\nOrka: pi (bwrap)\nPresets: jira, rust\nEgress: unrestricted (--network host)\n====================="
        );
    }

    #[test]
    fn banner_marks_shadow_mounts_read_only() {
        let mut cfg = make_cfg(Harness::Pi);
        cfg.volumes = vec![Volume::rw("/src/proj", "/work")];
        cfg.shadow_volumes = vec![("/tmp/empty".to_string(), "/work/.env".to_string())];
        assert_eq!(
            banner_with_home("pi", &cfg, "/home/u"),
            "=====================\nOrka: pi\nMounts:\n  /src/proj -> /work\n  /tmp/empty -> /work/.env (read-only)\nEgress: unrestricted (--network host)\n====================="
        );
    }

    #[test]
    fn banner_abbreviates_home_and_collapses_mirrored_mounts() {
        let mut cfg = make_cfg(Harness::Pi);
        cfg.volumes = vec![
            Volume::rw("/home/u/src/proj", "/home/u/src/proj"),
            Volume::rw("/home/u", "/work"),
        ];
        cfg.shadow_volumes = vec![(
            "/tmp/x/models.json".to_string(),
            "/home/u/.pi/agent/models.json".to_string(),
        )];
        assert_eq!(
            banner_with_home("pi", &cfg, "/home/u"),
            "=====================\nOrka: pi\nMounts:\n  ~/src/proj (mirror)\n  ~ -> /work\n  /tmp/x/models.json -> ~/.pi/agent/models.json (read-only)\nEgress: unrestricted (--network host)\n====================="
        );
    }

    fn make_cfg(harness: Harness) -> RunConfig {
        RunConfig {
            engine_binary: "docker".to_string(),
            backend: Backend::Docker,
            harness,
            providers: vec![],
            no_cache: false,
            dry_run: false,
            verbose: false,
            quiet: false,
            preserve_container: false,
            harness_version: None,
            harness_config: None,
            volumes: vec![],
            shadow_volumes: vec![],
            env_vars: vec![],
            presets: vec![],
            harness_binary: None,
            workdir: "/work".to_string(),
            container_args: vec![],
            proxy: None,
            egress: None,
        }
    }

    #[test]
    fn pi_build_command_uses_pi_image_name() {
        let cfg = make_cfg(Harness::Pi);
        let cmd = build_pi_main_command(
            "orka:latest",
            "orka-base:latest",
            "user",
            1000,
            1000,
            "/ctx",
            &cfg,
        );
        assert_eq!(cmd[0], "docker");
        assert_eq!(cmd[1], "build");
        assert!(cmd.contains(&"orka:latest".to_string()));
        assert!(!cmd.contains(&"--file".to_string()));
    }

    #[test]
    fn build_commands_pass_host_home() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        let arg = format!("USER_HOME={home}");
        let (pi, claude, codex) = (
            make_cfg(Harness::Pi),
            make_cfg(Harness::Claude),
            make_cfg(Harness::Codex),
        );
        for cmd in [
            build_pi_main_command("img", "base", "user", 1000, 1000, "/ctx", &pi),
            build_claude_main_command("img", "base", "user", 1000, 1000, "/ctx", &claude),
            build_codex_main_command("img", "base", "user", 1000, 1000, "/ctx", &codex),
        ] {
            assert!(cmd.contains(&arg), "{cmd:?}");
        }
    }

    #[test]
    fn engine_binary_is_used_as_first_token() {
        let mut cfg = make_cfg(Harness::Pi);
        cfg.engine_binary = "podman".to_string();
        let cmd = build_pi_main_command(
            "orka:latest",
            "orka-base:latest",
            "user",
            1000,
            1000,
            "/ctx",
            &cfg,
        );
        assert_eq!(cmd[0], "podman");
    }

    #[test]
    fn claude_build_command_uses_claude_dockerfile() {
        let cfg = make_cfg(Harness::Claude);
        let cmd = build_claude_main_command(
            "orka-claude:latest",
            "orka-base:latest",
            "user",
            1000,
            1000,
            "/ctx",
            &cfg,
        );
        assert_eq!(cmd[0], "docker");
        assert_eq!(cmd[1], "build");
        assert!(cmd.contains(&"orka-claude:latest".to_string()));
        // Must specify --file pointing at Dockerfile.claude
        let file_idx = cmd.iter().position(|a| a == "--file").unwrap();
        assert!(cmd[file_idx + 1].ends_with("Dockerfile.claude"));
    }

    #[test]
    fn podman_run_adds_userns_keep_id() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        let pi_dir = format!("{home}/.pi");
        std::fs::create_dir_all(&pi_dir).unwrap();

        let mut cfg = make_cfg(Harness::Pi);
        cfg.engine_binary = "podman".to_string();
        cfg.backend = Backend::Podman;
        let cmd = run_pi_command_args("orka:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();
        assert!(cmd.contains(&"--userns=keep-id".to_string()));
    }

    #[test]
    fn docker_run_omits_userns_keep_id() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        let pi_dir = format!("{home}/.pi");
        std::fs::create_dir_all(&pi_dir).unwrap();

        let cfg = make_cfg(Harness::Pi);
        let cmd = run_pi_command_args("orka:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();
        assert!(!cmd.contains(&"--userns=keep-id".to_string()));
    }

    /// `--harness-config` redirects the host side of the state mount while the
    /// container path stays at the harness default, and creates the directory.
    #[test]
    fn harness_config_redirects_host_side_of_state_mount() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        let alt = tempfile::tempdir().unwrap();
        let alt_pi = alt.path().join("pi-fizz").to_string_lossy().into_owned();

        let mut cfg = make_cfg(Harness::Pi);
        cfg.harness_config = Some(alt_pi.clone());
        let cmd = run_pi_command_args("orka:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();

        assert!(std::path::Path::new(&alt_pi).is_dir());
        assert!(
            cmd.contains(&format!("{alt_pi}:{home}/.pi")),
            "expected redirected pi mount: {cmd:?}"
        );
    }

    /// Claude's preferences file follows the alternate directory and is mounted
    /// back over the default `~/.claude.json` path.
    #[test]
    fn harness_config_moves_claude_json_into_the_alternate_dir() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        let alt = tempfile::tempdir().unwrap();
        let alt_claude = alt
            .path()
            .join("claude-fizz")
            .to_string_lossy()
            .into_owned();

        let mut cfg = make_cfg(Harness::Claude);
        cfg.harness_config = Some(alt_claude.clone());
        let cmd =
            run_claude_command_args("orka-claude:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();

        assert!(
            cmd.contains(&format!("{alt_claude}/claude.json:{home}/.claude.json")),
            "expected redirected claude.json mount: {cmd:?}"
        );
    }

    /// An engine that accepts every optional sandbox flag.
    const ALL_CAPS: EngineCapabilities = EngineCapabilities { cap_drop: true };

    /// Building a run command for `harness` under `backend`, with the
    /// per-harness home directories pre-created so the builders succeed.
    fn run_args_for(harness: Harness, backend: Backend) -> Vec<String> {
        run_args_with_caps(harness, backend, ALL_CAPS)
    }

    fn run_args_with_caps(
        harness: Harness,
        backend: Backend,
        caps: EngineCapabilities,
    ) -> Vec<String> {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        for sub in [".pi", ".claude", ".codex"] {
            std::fs::create_dir_all(format!("{home}/{sub}")).unwrap();
        }

        let mut cfg = make_cfg(harness);
        cfg.backend = backend;
        cfg.engine_binary = backend.binary().to_string();

        match harness {
            Harness::Pi => run_pi_command_args("orka:latest", 1000, 1000, caps, &cfg),
            Harness::Claude => {
                run_claude_command_args("orka-claude:latest", 1000, 1000, caps, &cfg)
            }
            Harness::Codex => run_codex_command_args("orka-codex:latest", 1000, 1000, caps, &cfg),
        }
        .unwrap()
    }

    /// Podman resolves a numeric `--user` back to a username, which fails for
    /// LDAP/sssd accounts missing from /etc/passwd.  `--userns=keep-id`
    /// already pins the container UID to the host UID, so `--user` must be
    /// omitted entirely under Podman.
    #[test]
    fn podman_run_omits_user_flag_for_every_harness() {
        for harness in [Harness::Pi, Harness::Claude, Harness::Codex] {
            let cmd = run_args_for(harness, Backend::Podman);
            assert!(
                !cmd.contains(&"--user".to_string()),
                "podman command must not pass --user: {cmd:?}"
            );
            assert!(
                cmd.contains(&"--userns=keep-id".to_string()),
                "podman command must pass --userns=keep-id: {cmd:?}"
            );
        }
    }

    #[test]
    fn docker_run_passes_user_flag_for_every_harness() {
        for harness in [Harness::Pi, Harness::Claude, Harness::Codex] {
            let cmd = run_args_for(harness, Backend::Docker);
            let idx = cmd
                .iter()
                .position(|a| a == "--user")
                .unwrap_or_else(|| panic!("docker command must pass --user: {cmd:?}"));
            assert_eq!(cmd[idx + 1], "1000:1000");
            assert!(!cmd.contains(&"--userns=keep-id".to_string()));
        }
    }

    /// The image reference must remain the final token before any trailing
    /// container arguments; reordering the flag block must not disturb it.
    #[test]
    fn image_ref_precedes_container_args() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        std::fs::create_dir_all(format!("{home}/.pi")).unwrap();

        let mut cfg = make_cfg(Harness::Pi);
        cfg.backend = Backend::Podman;
        cfg.engine_binary = "podman".to_string();
        cfg.container_args = vec!["--help".to_string()];

        let cmd = run_pi_command_args("orka:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();
        let img = cmd.iter().position(|a| a == "orka:latest").unwrap();
        assert_eq!(cmd[img + 1], "--help");
        assert_eq!(cmd[img - 1], cfg.workdir);
    }

    #[test]
    fn image_exists_returns_false_for_nonexistent_image() {
        // Use a tag that cannot exist in any real registry to guarantee absence.
        assert!(!image_exists(
            "docker",
            Backend::Docker,
            "orka-test-does-not-exist:__never__"
        ));
    }

    /// `container` rejects unknown flags outright, and `--security-opt` is not
    /// part of its surface.  Every harness must omit it while still dropping
    /// capabilities, on the versions that accept `--cap-drop`, and pinning the
    /// user.
    #[test]
    fn apple_container_run_omits_security_opt_for_every_harness() {
        for harness in [Harness::Pi, Harness::Claude, Harness::Codex] {
            let cmd = run_args_for(harness, Backend::Container);
            assert_eq!(cmd[0], "container");
            assert!(
                !cmd.iter().any(|a| a.starts_with("--security-opt")),
                "container command must not pass --security-opt: {cmd:?}"
            );
            assert!(
                cmd.contains(&"--cap-drop=ALL".to_string()),
                "container command must drop capabilities: {cmd:?}"
            );
            assert!(!cmd.contains(&"--userns=keep-id".to_string()));
            let idx = cmd
                .iter()
                .position(|a| a == "--user")
                .unwrap_or_else(|| panic!("container command must pass --user: {cmd:?}"));
            assert_eq!(cmd[idx + 1], "1000:1000");
        }
    }

    /// `container` only learned `--cap-drop` in 0.12.0 and treats unknown flags
    /// as a fatal parse error, so older versions must get a command without it.
    #[test]
    fn run_omits_cap_drop_when_engine_lacks_it() {
        let caps = EngineCapabilities { cap_drop: false };
        for harness in [Harness::Pi, Harness::Claude, Harness::Codex] {
            let cmd = run_args_with_caps(harness, Backend::Container, caps);
            assert!(
                !cmd.iter().any(|a| a.starts_with("--cap-drop")),
                "command must omit --cap-drop when unsupported: {cmd:?}"
            );
            let idx = cmd
                .iter()
                .position(|a| a == "--user")
                .unwrap_or_else(|| panic!("container command must pass --user: {cmd:?}"));
            assert_eq!(cmd[idx + 1], "1000:1000");
        }
    }

    /// Docker and Podman are never probed; the flag is assumed present.
    #[test]
    fn cap_drop_detection_assumes_support_for_docker_and_podman() {
        for backend in [Backend::Docker, Backend::Podman] {
            assert!(EngineCapabilities::detect("orka-no-such-engine", backend).cap_drop);
        }
    }

    /// A `container` binary that cannot be executed reports no support, which
    /// yields a runnable command rather than one rejected at parse time.
    #[test]
    fn cap_drop_detection_reports_false_for_missing_apple_container() {
        assert!(!EngineCapabilities::detect("orka-no-such-engine", Backend::Container).cap_drop);
    }

    /// Docker and Podman keep `--security-opt=no-new-privileges`; only the
    /// Apple backend drops it.
    #[test]
    fn docker_and_podman_keep_security_opt() {
        for backend in [Backend::Docker, Backend::Podman] {
            let cmd = run_args_for(Harness::Pi, backend);
            assert!(
                cmd.contains(&"--security-opt=no-new-privileges".to_string()),
                "{backend:?} command must pass --security-opt: {cmd:?}"
            );
        }
    }

    /// Build commands are flag-compatible with `container build`, so the same
    /// argv shape is emitted for every engine apart from the leading binary.
    #[test]
    fn apple_container_build_matches_docker_argv_shape() {
        let mut docker_cfg = make_cfg(Harness::Pi);
        docker_cfg.harness_version = Some("1.2.3".to_string());
        let mut container_cfg = make_cfg(Harness::Pi);
        container_cfg.harness_version = Some("1.2.3".to_string());
        container_cfg.backend = Backend::Container;
        container_cfg.engine_binary = "container".to_string();

        let docker_cmd = build_pi_main_command(
            "orka:1.2.3",
            "orka-base:latest",
            "user",
            1000,
            1000,
            "/ctx",
            &docker_cfg,
        );
        let container_cmd = build_pi_main_command(
            "orka:1.2.3",
            "orka-base:latest",
            "user",
            1000,
            1000,
            "/ctx",
            &container_cfg,
        );

        assert_eq!(container_cmd[0], "container");
        assert_eq!(docker_cmd[1..], container_cmd[1..]);
    }

    #[test]
    fn managed_install_dirs_masked_only_when_present() {
        let tmp = tempfile::tempdir().unwrap();
        let host = tmp.path().to_str().unwrap();
        std::fs::create_dir_all(format!("{host}/agent/install")).unwrap();

        assert_eq!(
            pi_managed_install_masks(host, "/home/u/.pi"),
            vec!["/home/u/.pi/agent/install".to_string()],
        );
    }

    /// Podman's `--tmpfs` copies the directory underneath into the tmpfs
    /// unless told otherwise, which exposes the host's pi install read-only
    /// and copies it into memory on every start.  Docker has no copy-up and
    /// rejects the option.
    #[test]
    fn managed_install_mask_disables_podman_copy_up() {
        let tmp = tempfile::tempdir().unwrap();
        let host = tmp.path().join("pi").to_string_lossy().into_owned();
        std::fs::create_dir_all(format!("{host}/agent/install")).unwrap();
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        let mask = format!("{home}/.pi/agent/install");

        for (backend, expected) in [
            (Backend::Podman, format!("{mask}:ro,notmpcopyup")),
            (Backend::Docker, format!("{mask}:ro")),
        ] {
            let mut cfg = make_cfg(Harness::Pi);
            cfg.backend = backend;
            cfg.engine_binary = backend.binary().to_string();
            cfg.harness_config = Some(host.clone());
            let cmd = run_pi_command_args("img", 1000, 1000, ALL_CAPS, &cfg).unwrap();
            let idx = cmd.iter().position(|a| a == "--tmpfs").unwrap();
            assert_eq!(cmd[idx + 1], expected, "{backend:?}");
        }
    }

    /// A read-only volume carries `:ro` into the engine argument and is marked
    /// in the banner; a read-write one gets neither.
    #[test]
    fn readonly_volume_rendered_with_ro() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        std::fs::create_dir_all(format!("{home}/.pi")).unwrap();

        let mut cfg = make_cfg(Harness::Pi);
        cfg.volumes = vec![
            Volume {
                host: "/etc/mise".to_string(),
                container: "/etc/mise".to_string(),
                readonly: true,
            },
            Volume::rw("/src/proj", "/work"),
        ];
        let cmd = run_pi_command_args("orka:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();

        assert!(cmd.contains(&"/etc/mise:/etc/mise:ro".to_string()));
        assert!(cmd.contains(&"/src/proj:/work".to_string()));
        assert!(banner_with_home("pi", &cfg, "/home/u")
            .contains("  /etc/mise (mirror) (read-only)\n  /src/proj -> /work\n"));
    }

    #[test]
    fn shadow_volumes_rendered_with_ro() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        let pi_dir = format!("{home}/.pi");
        // Ensure ~/.pi exists so run_pi_command_args doesn't fail.
        std::fs::create_dir_all(&pi_dir).unwrap();

        let mut cfg = make_cfg(Harness::Pi);
        cfg.shadow_volumes = vec![("/tmp/empty".to_string(), "/project/.env".to_string())];
        let cmd = run_pi_command_args("orka:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();
        let joined = cmd.join(" ");
        assert!(joined.contains("/tmp/empty:/project/.env:ro"));
        // Regular volumes must not get :ro.
        assert!(!joined.contains(&format!("{pi_dir}:{pi_dir}:ro")));
    }

    /// With the proxy active, the container must see the token and base-URL
    /// overrides for configured providers only, no raw host keys, and the
    /// engine-side host alias for reaching the proxy.
    #[test]
    fn proxy_replaces_credentials_and_adds_host_alias() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        std::fs::create_dir_all(format!("{home}/.pi")).unwrap();

        let mut cfg = make_cfg(Harness::Pi);
        cfg.proxy = Some(ProxyEnv {
            url: "http://orka-proxy.internal:5000".to_string(),
            token: "tok".to_string(),
            providers: vec![Provider::Anthropic],
        });
        let cmd = run_pi_command_args("orka:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();

        assert!(cmd.contains(&"--add-host=orka-proxy.internal:host-gateway".to_string()));
        assert!(cmd.contains(&"ANTHROPIC_API_KEY=tok".to_string()));
        assert!(cmd
            .contains(&"ANTHROPIC_BASE_URL=http://orka-proxy.internal:5000/anthropic".to_string()));
        assert!(!cmd.iter().any(|a| a.starts_with("OPENAI_API_KEY=")));
        assert!(!cmd.iter().any(|a| a.starts_with("OPENROUTER_API_KEY=")));
        assert!(cmd.contains(&"ORKA_PROXY=ANTHROPIC_API_KEY".to_string()));
    }

    /// In direct mode, `--provider` narrows the forwarded keys to the named
    /// providers; without it, every known key is forwarded.
    #[test]
    fn direct_mode_forwards_only_selected_providers() {
        let mut cfg = make_cfg(Harness::Pi);
        cfg.providers = vec![Provider::Gemini];
        let cmd = run_pi_command_args("orka:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();
        assert!(cmd.iter().any(|a| a.starts_with("GEMINI_API_KEY=")));
        assert!(!cmd.iter().any(|a| a.starts_with("ANTHROPIC_API_KEY=")));
        assert!(!cmd.iter().any(|a| a.starts_with("OPENAI_API_KEY=")));
        assert!(!cmd.iter().any(|a| a.starts_with("FIREWORKS_API_KEY=")));
        assert!(!cmd.iter().any(|a| a.starts_with("OPENROUTER_API_KEY=")));

        let cfg = make_cfg(Harness::Pi);
        let cmd = run_pi_command_args("orka:latest", 1000, 1000, ALL_CAPS, &cfg).unwrap();
        for key in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "GEMINI_API_KEY",
            "FIREWORKS_API_KEY",
        ] {
            assert!(
                cmd.iter().any(|a| a.starts_with(&format!("{key}="))),
                "missing {key} in {cmd:?}"
            );
        }
    }

    fn egress(hosts: &[&str]) -> Egress {
        Egress {
            socket: "/tmp/orka-egress-x/egress.sock".to_string(),
            hosts: hosts.iter().map(|h| h.to_string()).collect(),
        }
    }

    /// Under egress every harness runs without a network, with the socket
    /// mounted and the proxy env set.  The credential proxy is reached through
    /// the same relay, so the host-gateway alias must be absent.
    #[test]
    fn egress_removes_network_and_mounts_the_socket_for_every_harness() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        for sub in [".pi", ".claude", ".codex"] {
            std::fs::create_dir_all(format!("{home}/{sub}")).unwrap();
        }
        for harness in [Harness::Pi, Harness::Claude, Harness::Codex] {
            let mut cfg = make_cfg(harness);
            cfg.egress = Some(egress(&[]));
            cfg.proxy = Some(ProxyEnv {
                url: "http://127.0.0.1:3128".to_string(),
                token: "tok".to_string(),
                providers: vec![Provider::Anthropic, Provider::Openai],
            });
            let cmd = match harness {
                Harness::Pi => run_pi_command_args("img", 1000, 1000, ALL_CAPS, &cfg),
                Harness::Claude => run_claude_command_args("img", 1000, 1000, ALL_CAPS, &cfg),
                Harness::Codex => run_codex_command_args("img", 1000, 1000, ALL_CAPS, &cfg),
            }
            .unwrap();

            assert!(cmd.contains(&"--network=none".to_string()), "{cmd:?}");
            assert!(cmd.contains(&format!(
                "/tmp/orka-egress-x/egress.sock:{}",
                crate::egress::SANDBOX_SOCKET
            )));
            assert!(cmd.contains(&"HTTPS_PROXY=http://127.0.0.1:3128".to_string()));
            assert!(!cmd.iter().any(|a| a.starts_with("--add-host")), "{cmd:?}");
            assert!(cmd.contains(&"ANTHROPIC_BASE_URL=http://127.0.0.1:3128/anthropic".to_string()));
        }
    }

    /// The live engine tests exercise the pi image only; every entrypoint
    /// must start the same relay for the other harnesses to have a network.
    #[test]
    fn every_entrypoint_starts_the_egress_relay() {
        for (name, script) in [
            ("entrypoint.sh", ENTRYPOINT_SH),
            ("entrypoint.claude.sh", ENTRYPOINT_CLAUDE_SH),
            ("entrypoint.codex.sh", ENTRYPOINT_CODEX_SH),
        ] {
            assert!(
                script.contains(
                    "socat TCP-LISTEN:\"$ORKA_EGRESS_PORT\",bind=127.0.0.1,fork,reuseaddr \\\n    UNIX-CONNECT:\"$ORKA_EGRESS_SOCKET\" &"
                ),
                "{name} does not start the egress relay"
            );
            let relay = script.find("socat TCP-LISTEN").unwrap();
            let harness = script.rfind("\"$@\"").unwrap();
            assert!(relay < harness, "{name} starts the relay after the harness");
        }
    }

    #[test]
    fn without_egress_the_network_is_left_alone() {
        let cmd = run_args_for(Harness::Pi, Backend::Docker);
        assert!(!cmd.iter().any(|a| a.starts_with("--network")), "{cmd:?}");
        assert!(!cmd.iter().any(|a| a.contains("_PROXY=")), "{cmd:?}");
    }

    #[test]
    fn banner_reports_egress_allowlist() {
        let mut cfg = make_cfg(Harness::Pi);
        cfg.egress = Some(egress(&["api.anthropic.com", "github.com:22"]));
        assert!(banner_with_home("pi", &cfg, "/home/u")
            .contains("\nEgress: api.anthropic.com, github.com:22\n"));
        cfg.egress = Some(egress(&[]));
        assert!(banner_with_home("pi", &cfg, "/home/u").contains("\nEgress: none\n"));
    }

    #[test]
    fn pi_build_passes_version_when_set() {
        let mut cfg = make_cfg(Harness::Pi);
        cfg.harness_version = Some("1.2.3".to_string());
        let cmd = build_pi_main_command(
            "orka:1.2.3",
            "orka-base:latest",
            "user",
            1000,
            1000,
            "/ctx",
            &cfg,
        );
        let joined = cmd.join(" ");
        assert!(joined.contains("VERSION=1.2.3"));
    }
}
