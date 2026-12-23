//! End-to-end checks against a real bubblewrap sandbox.
//!
//! The harness binary is a shim that execs its arguments, so
//! `orka --engine bubblewrap -- sh -c '<probe>'` runs the probe inside the
//! sandbox orka builds.  Skipped when bwrap cannot create a network namespace
//! on this machine.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env {
    _root: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
    xdg: PathBuf,
}

fn setup() -> Option<Env> {
    let usable = Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--unshare-net", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !usable {
        eprintln!("skipping: bwrap cannot create a network namespace here");
        return None;
    }

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let project = root.path().join("project");
    let xdg = root.path().join("xdg");
    let bin = root.path().join("bin");
    for d in [&home, &project, &xdg.join("orka"), &bin] {
        std::fs::create_dir_all(d).unwrap();
    }
    let shim = bin.join("pi");
    std::fs::write(&shim, "#!/bin/sh\nexec \"$@\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        xdg.join("orka/config.yaml"),
        format!("engine: bubblewrap\npi-path: {}\n", shim.display()),
    )
    .unwrap();

    Some(Env {
        _root: root,
        home,
        project,
        xdg,
    })
}

/// Run orka with a clean environment plus `extra_env`, then the probe.
fn orka(env: &Env, args: &[&str], extra_env: &[(&str, &str)], probe: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_orka"));
    cmd.current_dir(&env.project)
        .env_clear()
        .env("HOME", &env.home)
        .env("XDG_CONFIG_HOME", &env.xdg)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .args(args)
        .args(["--", "sh", "-c", probe]);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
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

fn has_curl() -> bool {
    Path::new("/usr/bin/curl").exists()
}

#[test]
fn allowed_host_is_reached_through_the_proxy_and_others_are_refused() {
    let Some(env) = setup() else { return };
    if !has_curl() {
        return;
    }
    let port = host_stub();
    let denied = closed_port();
    let probe = format!(
        "printf 'allowed='; curl -s --noproxy '' -x \"$HTTP_PROXY\" http://127.0.0.1:{port}/; echo; \
         printf 'denied='; curl -s -o /dev/null -w '%{{http_code}}' --noproxy '' -x \"$HTTP_PROXY\" \
           http://127.0.0.1:{denied}/; echo; \
         printf 'body='; curl -s --noproxy '' -x \"$HTTP_PROXY\" http://127.0.0.1:{denied}/; \
         printf 'allow=%s\\n' \"$ORKA_EGRESS_ALLOW\""
    );
    let out = orka(
        &env,
        &["--allow-host", &format!("127.0.0.1:{port}")],
        &[],
        &probe,
    );
    let text = stdout(&out);
    assert!(
        text.contains("allowed=hello\n"),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("denied=403\n"), "{text}");
    assert!(
        text.contains(&format!("--allow-host 127.0.0.1:{denied}")),
        "refusal must name the fix: {text}"
    );
    assert!(
        text.contains(&format!(
            "allow=api.anthropic.com,api.openai.com,generativelanguage.googleapis.com,api.fireworks.ai,openrouter.ai,127.0.0.1:{port}\n"
        )),
        "{text}"
    );
}

/// The host's loopback is unreachable directly: the sandbox has its own
/// network namespace.  The control run under `--network host` shows the same
/// probe succeeds when the namespace is shared, so the assertion can fail.
#[test]
fn direct_connections_bypassing_the_proxy_fail() {
    let Some(env) = setup() else { return };
    if !has_curl() {
        return;
    }
    let port = host_stub();
    let probe = format!(
        "printf 'direct='; curl -s --noproxy '*' --max-time 5 http://127.0.0.1:{port}/ || printf 'failed'; echo"
    );

    let fenced = stdout(&orka(&env, &[], &[], &probe));
    assert!(fenced.contains("direct=failed\n"), "{fenced}");

    let open = stdout(&orka(&env, &["--network", "host"], &[], &probe));
    assert!(open.contains("direct=hello\n"), "{open}");
}

/// Base-URL traffic reaches the credential proxy through the forwarder, which
/// answers a wrong token with its own 401 without contacting the upstream.
/// The real key is never in the sandbox.
#[test]
fn credential_proxy_is_reached_through_the_forwarder() {
    let Some(env) = setup() else { return };
    if !has_curl() {
        return;
    }
    let probe =
        "printf 'key=%s\\n' \"$ANTHROPIC_API_KEY\"; printf 'url=%s\\n' \"$ANTHROPIC_BASE_URL\"; \
                 printf 'status='; curl -s -o /dev/null -w '%{http_code}' -H 'x-api-key: wrong' \
                   \"$ANTHROPIC_BASE_URL/v1/models\"; echo";
    let out = orka(
        &env,
        &[],
        &[("ANTHROPIC_API_KEY", "real-secret-key")],
        probe,
    );
    let text = stdout(&out);
    assert!(!text.contains("real-secret-key"), "{text}");
    assert!(
        text.contains("url=http://127.0.0.1:3128/anthropic\n"),
        "{text}"
    );
    assert!(
        text.contains("status=401\n"),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn agent_exit_status_propagates_through_the_forwarder() {
    let Some(env) = setup() else { return };
    let out = orka(&env, &[], &[], "exit 7");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("exited with status 7"), "{err}");
}

#[test]
fn malformed_allowed_host_aborts_before_the_sandbox_starts() {
    let Some(env) = setup() else { return };
    let out = orka(&env, &["--allow-host", "http://x"], &[], "echo ran");
    assert!(!out.status.success());
    assert!(!stdout(&out).contains("ran"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid allowed host"));
}

/// The bundled skill is visible at pi's skills directory and read-only; a
/// host copy there, and one in ~/.agents/skills, are hidden and untouched.
#[test]
fn bundled_skill_replaces_host_copies_read_only() {
    let Some(env) = setup() else { return };
    let own = env.home.join(".pi/agent/skills/orka");
    let agents = env.home.join(".agents/skills/orka");
    for dir in [&own, &agents] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "stale host copy\n").unwrap();
    }
    let probe = "for d in ~/.pi/agent/skills/orka ~/.agents/skills/orka; do \
                   printf 'head=%s\\n' \"$(sed -n 2p $d/SKILL.md)\"; \
                   ls $d/references/egress.md >/dev/null && echo refs=ok; \
                   (echo x > $d/SKILL.md) 2>/dev/null && echo write=ok || echo write=refused; \
                 done";
    let out = orka(&env, &[], &[], probe);
    let text = stdout(&out);
    assert_eq!(text.matches("head=name: orka\n").count(), 2, "{text}");
    assert_eq!(text.matches("refs=ok\n").count(), 2, "{text}");
    assert_eq!(text.matches("write=refused\n").count(), 2, "{text}");
    assert!(!text.contains("stale host copy"), "{text}");
    for dir in [&own, &agents] {
        assert_eq!(
            std::fs::read_to_string(dir.join("SKILL.md")).unwrap(),
            "stale host copy\n"
        );
    }
}
