//! End-to-end checks against a live Docker or Podman engine.
//!
//! Opt-in, because the first run builds orka's images (several minutes, and
//! network access for the build):
//!
//! ```sh
//! ORKA_E2E_ENGINE=docker cargo test --test engines -- --ignored
//! ORKA_E2E_ENGINE=podman cargo test --test engines -- --ignored
//! ```
//!
//! The pi harness binary inside the image is replaced by a bind-mounted shim
//! that execs its arguments, so `orka -- sh -c '<probe>'` runs the probe
//! through the image's real entrypoint, with the flags orka emits.  `orka`
//! passes `--tty`, so each run is wrapped in `script` for a pseudo-terminal.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where the pi image installs its launcher; the shim is mounted over it.
const PI_IN_IMAGE: &str = "/opt/pi-bun/bin/pi";

struct Env {
    engine: String,
    root: tempfile::TempDir,
    project: PathBuf,
    xdg: PathBuf,
    shim: PathBuf,
}

fn setup() -> Env {
    let engine = std::env::var("ORKA_E2E_ENGINE")
        .expect("set ORKA_E2E_ENGINE=docker or ORKA_E2E_ENGINE=podman");
    assert!(
        matches!(engine.as_str(), "docker" | "podman"),
        "ORKA_E2E_ENGINE must be docker or podman, got {engine:?}"
    );

    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let xdg = root.path().join("xdg");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(xdg.join("orka")).unwrap();

    // The entrypoint calls `pi --version` before `pi "$@"`.
    let shim = root.path().join("pi-shim");
    std::fs::write(
        &shim,
        "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\nexec \"$@\"\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

    Env {
        engine,
        root,
        project,
        xdg,
        shim,
    }
}

/// Fresh directory for `--harness-config`, so the user's `~/.pi` is neither
/// mounted nor consulted for the credential-proxy overlay.
fn harness_dir(env: &Env, name: &str) -> PathBuf {
    let dir = env.root.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Run {
    status: std::process::ExitStatus,
    /// Terminal output with CRLF normalized.
    out: String,
}

/// Run orka under a pseudo-terminal.  The user's environment is inherited so
/// the engine stays reachable (`DOCKER_HOST`, `XDG_RUNTIME_DIR`, ...), minus
/// provider keys and with a private config directory.
fn orka(env: &Env, args: &[&str], extra_env: &[(&str, &str)], probe: &str) -> Run {
    let harness = harness_dir(env, &format!("pi-{}", rand_suffix()));
    orka_with_harness(env, &harness, args, extra_env, probe)
}

fn orka_with_harness(
    env: &Env,
    harness: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    probe: &str,
) -> Run {
    let shim_mount = format!("{}:{PI_IN_IMAGE}:ro", env.shim.display());
    let mut argv: Vec<String> = vec![
        env!("CARGO_BIN_EXE_orka").into(),
        "--engine".into(),
        env.engine.clone(),
        "--quiet".into(),
        "--harness-config".into(),
        harness.to_string_lossy().into_owned(),
        "--volume".into(),
        shim_mount,
    ];
    argv.extend(args.iter().map(|a| a.to_string()));
    argv.extend(["--".into(), "sh".into(), "-c".into(), probe.into()]);
    let line = argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ");

    let mut cmd = Command::new("script");
    cmd.args(["-q", "-e", "-c", &line, "/dev/null"])
        .current_dir(&env.project)
        .env("XDG_CONFIG_HOME", &env.xdg);
    for key in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "OPEN_ROUTER_KEY"] {
        cmd.env_remove(key);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("failed to run `script` (util-linux)");
    Run {
        status: output.status,
        out: String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n"),
    }
}

fn rand_suffix() -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// HTTP server on host loopback answering every request with `hello`.
fn host_stub() -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
            );
        }
    });
    port
}

fn closed_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn host_uid() -> String {
    let out = Command::new("id").arg("-u").output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
#[ignore = "needs ORKA_E2E_ENGINE=docker|podman"]
fn egress_admits_allowed_hosts_only() {
    let env = setup();
    let port = host_stub();
    let denied = closed_port();
    let probe = format!(
        "printf 'allowed='; curl -s http://127.0.0.1:{port}/ --noproxy '' -x \"$HTTP_PROXY\"; echo; \
         printf 'denied='; curl -s -o /dev/null -w '%{{http_code}}' --noproxy '' -x \"$HTTP_PROXY\" \
           http://127.0.0.1:{denied}/; echo; \
         printf 'body='; curl -s --noproxy '' -x \"$HTTP_PROXY\" http://127.0.0.1:{denied}/; \
         printf 'allow=%s\\n' \"$ORKA_EGRESS_ALLOW\""
    );
    let run = orka(
        &env,
        &["--allow-host", &format!("127.0.0.1:{port}")],
        &[],
        &probe,
    );
    let out = &run.out;
    assert!(out.contains("allowed=hello\n"), "{out}");
    assert!(out.contains("denied=403\n"), "{out}");
    assert!(
        out.contains(&format!("--allow-host 127.0.0.1:{denied}")),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "allow=api.anthropic.com,api.openai.com,127.0.0.1:{port}\n"
        )),
        "{out}"
    );
}

/// Under the proxy the container has loopback only and nothing resolves
/// directly.  The `--network host` control shows the probe can see an
/// interface and reach the internet when the restriction is off.
#[test]
#[ignore = "needs ORKA_E2E_ENGINE=docker|podman"]
fn container_has_no_network_of_its_own() {
    let env = setup();
    let probe = "printf 'ifaces='; ls /sys/class/net | tr '\\n' ' '; echo; \
                 printf 'direct='; curl -s -o /dev/null -w '%{http_code}' --noproxy '*' --max-time 10 \
                   https://example.com || printf 'failed'; echo";

    let fenced = orka(&env, &[], &[], probe).out;
    assert!(fenced.contains("ifaces=lo \n"), "{fenced}");
    assert!(
        fenced.contains("direct=000failed\n") || fenced.contains("direct=failed\n"),
        "{fenced}"
    );

    let open = orka(&env, &["--network", "host"], &[], probe).out;
    assert!(!open.contains("ifaces=lo \n"), "{open}");
    assert!(
        !open.contains("failed"),
        "control run needs internet access: {open}"
    );
}

#[test]
#[ignore = "needs ORKA_E2E_ENGINE=docker|podman"]
fn credential_proxy_is_reached_through_the_relay() {
    let env = setup();
    let probe =
        "printf 'key=%s\\n' \"$ANTHROPIC_API_KEY\"; printf 'url=%s\\n' \"$ANTHROPIC_BASE_URL\"; \
                 printf 'status='; curl -s -o /dev/null -w '%{http_code}' -H 'x-api-key: wrong' \
                   \"$ANTHROPIC_BASE_URL/v1/models\"; echo";
    let out = orka(
        &env,
        &[],
        &[("ANTHROPIC_API_KEY", "real-secret-key")],
        probe,
    )
    .out;
    assert!(!out.contains("real-secret-key"), "{out}");
    assert!(
        out.contains("url=http://127.0.0.1:3128/anthropic\n"),
        "{out}"
    );
    assert!(out.contains("status=401\n"), "{out}");
}

/// The kernel-level effect of orka's isolation flags: no capabilities,
/// no-new-privileges, and the host user's UID.
#[test]
#[ignore = "needs ORKA_E2E_ENGINE=docker|podman"]
fn process_runs_unprivileged_as_the_host_user() {
    let env = setup();
    let probe =
        "grep -E '^(CapEff|CapPrm|NoNewPrivs):' /proc/self/status; printf 'uid=%s\\n' \"$(id -u)\"";
    let out = orka(&env, &[], &[], probe).out;
    assert!(out.contains("CapEff:\t0000000000000000"), "{out}");
    assert!(out.contains("CapPrm:\t0000000000000000"), "{out}");
    assert!(out.contains("NoNewPrivs:\t1"), "{out}");
    assert!(out.contains(&format!("uid={}\n", host_uid())), "{out}");
}

/// Shadowed files read as empty and refuse writes; a `:ro` volume refuses
/// writes; the workdir accepts them and they reach the host.
#[test]
#[ignore = "needs ORKA_E2E_ENGINE=docker|podman"]
fn mounts_enforce_shadowing_and_read_only() {
    let env = setup();
    std::fs::write(env.project.join(".orkashadow"), "secret.txt\n").unwrap();
    std::fs::write(env.project.join("secret.txt"), "hunter2").unwrap();
    let ro = env.root.path().join("ro");
    std::fs::create_dir_all(&ro).unwrap();
    std::fs::write(ro.join("f"), "x").unwrap();

    let probe = format!(
        "printf 'secret=%s|\\n' \"$(cat secret.txt)\"; \
         (echo leak > secret.txt) 2>/dev/null && echo secret-write=ok || echo secret-write=refused; \
         (echo y > {ro}/f) 2>/dev/null && echo ro-write=ok || echo ro-write=refused; \
         echo written > out.txt && echo work-write=ok",
        ro = ro.display()
    );
    let ro_spec = format!("{}:ro", ro.display());
    let out = orka(&env, &["--volume", &ro_spec], &[], &probe).out;
    assert!(out.contains("secret=|\n"), "{out}");
    assert!(out.contains("secret-write=refused"), "{out}");
    assert!(out.contains("ro-write=refused"), "{out}");
    assert!(out.contains("work-write=ok"), "{out}");
    assert_eq!(
        std::fs::read_to_string(env.project.join("secret.txt")).unwrap(),
        "hunter2"
    );
    assert_eq!(std::fs::read_to_string(ro.join("f")).unwrap(), "x");
    assert_eq!(
        std::fs::read_to_string(env.project.join("out.txt")).unwrap(),
        "written\n"
    );
}

/// Pi's managed installation under the state directory is covered by an empty
/// read-only tmpfs, so the agent cannot replace the host's pi.
#[test]
#[ignore = "needs ORKA_E2E_ENGINE=docker|podman"]
fn pi_managed_install_is_masked() {
    let env = setup();
    let harness = harness_dir(&env, "pi-managed");
    let install = harness.join("agent/install");
    std::fs::create_dir_all(&install).unwrap();
    std::fs::write(install.join("pi.js"), "host binary").unwrap();

    // The mount table goes into the failure output: the order in which the
    // engine stacked the state-dir bind and the tmpfs decides the result.
    let probe = "printf 'listing=%s|\\n' \"$(ls -A ~/.pi/agent/install)\"; \
                 touch ~/.pi/agent/install/x 2>&1 && echo write=ok || echo write=refused; \
                 grep '/\\.pi' /proc/self/mountinfo";
    let out = orka_with_harness(&env, &harness, &[], &[], probe).out;
    assert!(out.contains("listing=|\n"), "{out}");
    assert!(out.contains("write=refused"), "{out}");
    assert_eq!(
        std::fs::read_to_string(install.join("pi.js")).unwrap(),
        "host binary"
    );
}

/// The bundled skill is mounted read-only over pi's skills directory and
/// hides a host copy without modifying it.
#[test]
#[ignore = "needs ORKA_E2E_ENGINE=docker|podman"]
fn bundled_skill_replaces_the_host_copy_read_only() {
    let env = setup();
    let harness = harness_dir(&env, "pi-skill");
    let host_copy = harness.join("agent/skills/orka");
    std::fs::create_dir_all(&host_copy).unwrap();
    std::fs::write(host_copy.join("SKILL.md"), "stale host copy\n").unwrap();

    let probe = "d=~/.pi/agent/skills/orka; printf 'head=%s\\n' \"$(sed -n 2p $d/SKILL.md)\"; \
                 ls $d/references/egress.md >/dev/null && echo refs=ok; \
                 (echo x > $d/SKILL.md) 2>/dev/null && echo write=ok || echo write=refused";
    let out = orka_with_harness(&env, &harness, &[], &[], probe).out;
    assert!(out.contains("head=name: orka\n"), "{out}");
    assert!(out.contains("refs=ok\n"), "{out}");
    assert!(out.contains("write=refused\n"), "{out}");
    assert_eq!(
        std::fs::read_to_string(host_copy.join("SKILL.md")).unwrap(),
        "stale host copy\n"
    );
}

#[test]
#[ignore = "needs ORKA_E2E_ENGINE=docker|podman"]
fn agent_exit_status_propagates() {
    let env = setup();
    let run = orka(&env, &[], &[], "exit 7");
    assert!(!run.status.success(), "{}", run.out);
    assert!(run.out.contains("exited with status 7"), "{}", run.out);
}

#[test]
fn shim_target_matches_the_pi_image() {
    let dockerfile = include_str!("../Dockerfile");
    let bin_dir = Path::new(PI_IN_IMAGE).parent().unwrap().to_str().unwrap();
    assert!(
        dockerfile.contains(&format!("ENV BUN_INSTALL_BIN=\"{bin_dir}\"")),
        "Dockerfile no longer installs pi into {bin_dir}; update PI_IN_IMAGE"
    );
}
