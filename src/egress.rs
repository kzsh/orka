//! Egress proxy: the sandbox's only route off the machine.
//!
//! The sandbox runs without network access of its own (`--network=none` for
//! container engines, an unshared network namespace for bubblewrap).  Its
//! loopback interface is private, so a host-side listener on `127.0.0.1` is
//! unreachable from inside.  The crossing point is a Unix socket: orka serves
//! an HTTP forward proxy on a socket in a private temp directory and
//! bind-mounts that socket into the sandbox, where a forwarder listening on
//! the sandbox's `127.0.0.1:SANDBOX_PORT` relays each TCP connection to it.
//! Clients find the forwarder through `HTTP(S)_PROXY`.
//!
//! The proxy admits:
//! - `CONNECT host:port` and absolute-form `http://` requests whose
//!   destination matches the allowlist;
//! - origin-form requests (and absolute-form requests addressed to the
//!   forwarder itself), which are the credential proxy's base-URL traffic and
//!   are relayed to its host-side listener.
//!
//! Everything else is answered with 403.  The proxy sees the CONNECT
//! authority, not the TLS payload, so a tunnel to an allowed host can still
//! carry a different `Host` header (domain fronting through a shared CDN).

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::time::Duration;

use crate::cli::Harness;

/// Port the in-sandbox forwarder listens on.  Each sandbox has its own network
/// namespace, so a fixed port cannot collide with anything on the host.
pub const SANDBOX_PORT: u16 = 3128;

/// Path at which the egress socket appears inside the sandbox.
pub const SANDBOX_SOCKET: &str = "/run/orka/egress.sock";

/// Upper bound on a request head.  Larger heads are refused rather than
/// buffered without limit.
const MAX_HEAD: usize = 64 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Hosts each harness needs when it talks to its provider directly: OAuth
/// logins, or `--no-proxy`.  Traffic through the credential proxy is pinned
/// to its upstream and does not consult this list.  Claude and codex mirror
/// OpenShell's example provider profiles.
pub fn default_hosts(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Pi => &[
            "api.anthropic.com",
            "api.openai.com",
            "generativelanguage.googleapis.com",
            "api.fireworks.ai",
            "openrouter.ai",
        ],
        Harness::Claude => &["api.anthropic.com", "statsig.anthropic.com", "sentry.io"],
        Harness::Codex => &[
            "api.openai.com",
            "auth.openai.com",
            "chatgpt.com",
            "ab.chatgpt.com",
        ],
    }
}

/// Destinations the sandbox may reach through the proxy.
#[derive(Debug, Default, Clone)]
pub struct Allowlist {
    rules: Vec<Rule>,
}

#[derive(Debug, Clone)]
struct Rule {
    host: HostPattern,
    /// `None` admits ports 80 and 443 only.
    port: Option<u16>,
}

#[derive(Debug, Clone)]
enum HostPattern {
    Exact(String),
    /// `*.example.com`, stored as `.example.com`.  Matches subdomains only,
    /// not the apex, so `example.com` needs its own entry.
    Suffix(String),
}

impl Allowlist {
    /// Parse `HOST` or `HOST:PORT` entries.  `HOST` may start with `*.`.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self, String> {
        let rules = entries
            .iter()
            .map(|e| parse_rule(e.as_ref()))
            .collect::<Result<_, _>>()?;
        Ok(Self { rules })
    }

    pub fn allows(&self, host: &str, port: u16) -> bool {
        let host = normalize_host(host);
        self.rules.iter().any(|r| {
            let port_ok = match r.port {
                Some(p) => p == port,
                None => port == 80 || port == 443,
            };
            let host_ok = match &r.host {
                HostPattern::Exact(h) => *h == host,
                HostPattern::Suffix(s) => host.ends_with(s.as_str()) && host.len() > s.len(),
            };
            port_ok && host_ok
        })
    }
}

fn parse_rule(entry: &str) -> Result<Rule, String> {
    let invalid = || format!("invalid allowed host: {entry:?} (expected HOST or HOST:PORT)");
    let (host, port) = match entry.rsplit_once(':') {
        Some((h, p)) => (h, Some(p.parse::<u16>().map_err(|_| invalid())?)),
        None => (entry, None),
    };
    if host.is_empty() || host.contains(['/', ':', ' ', '@']) {
        return Err(invalid());
    }
    let host = normalize_host(host);
    let pattern = match host.strip_prefix("*.") {
        Some("") => return Err(invalid()),
        Some(rest) if rest.contains('*') => return Err(invalid()),
        Some(rest) => HostPattern::Suffix(format!(".{rest}")),
        None if host.contains('*') => return Err(invalid()),
        None => HostPattern::Exact(host),
    };
    Ok(Rule {
        host: pattern,
        port,
    })
}

fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// A running egress proxy.  Dropping it removes the socket directory; the
/// accept thread lives until the process exits, like the credential proxy.
pub struct EgressProxy {
    _dir: tempfile::TempDir,
    /// Host path of the socket, to be bind-mounted at [`SANDBOX_SOCKET`].
    pub socket_path: String,
}

/// Serve the proxy on a socket in a fresh private temp directory.
/// `credential_port` is the host-loopback port of the credential proxy, if one
/// is running.
pub fn start(allow: Allowlist, credential_port: Option<u16>) -> Result<EgressProxy, String> {
    // 0700 keeps other host users from connecting; the sandbox sees only the
    // socket file itself.  tempfile follows the umask, so set it explicitly,
    // before the socket exists.
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .prefix("orka-egress-")
        .tempdir()
        .map_err(|e| format!("egress proxy: failed to create socket directory: {e}"))?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("egress proxy: failed to restrict socket directory: {e}"))?;
    let path = dir.path().join("egress.sock");
    let listener = UnixListener::bind(&path)
        .map_err(|e| format!("egress proxy: failed to bind {}: {e}", path.display()))?;
    let socket_path = path
        .to_str()
        .ok_or("egress proxy: socket path is not UTF-8")?
        .to_string();

    let allow = Arc::new(allow);
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let allow = Arc::clone(&allow);
            std::thread::spawn(move || handle(client, &allow, credential_port));
        }
    });

    Ok(EgressProxy {
        _dir: dir,
        socket_path,
    })
}

/// Environment the sandbox needs to route through the forwarder.  Loopback is
/// excluded from proxying so base-URL traffic to the credential proxy goes
/// straight to the forwarder; it arrives in origin form and is routed there.
/// `ORKA_EGRESS_ALLOW` lists the allowlist, comma-separated, so an agent that
/// inspects its environment can see the policy and what controls it.
pub fn sandbox_env(hosts: &[String]) -> Vec<(String, String)> {
    let url = format!("http://127.0.0.1:{SANDBOX_PORT}");
    let mut env: Vec<(String, String)> = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .iter()
    .map(|k| (k.to_string(), url.clone()))
    .collect();
    for k in ["NO_PROXY", "no_proxy"] {
        env.push((k.to_string(), "localhost,127.0.0.1".to_string()));
    }
    // Node's fetch ignores the proxy variables unless told otherwise
    // (Node 22.21+/24.5+).
    env.push(("NODE_USE_ENV_PROXY".to_string(), "1".to_string()));
    env.push(("ORKA_EGRESS_PORT".to_string(), SANDBOX_PORT.to_string()));
    env.push(("ORKA_EGRESS_SOCKET".to_string(), SANDBOX_SOCKET.to_string()));
    env.push(("ORKA_EGRESS_ALLOW".to_string(), hosts.join(",")));
    env
}

fn handle(mut client: UnixStream, allow: &Allowlist, credential_port: Option<u16>) {
    let Some((head, rest)) = read_head(&mut client) else {
        return;
    };
    let Some(req) = parse_head(&head) else {
        respond(&mut client, 400, "malformed request");
        return;
    };

    if req.method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = split_authority(&req.target, None) else {
            respond(&mut client, 400, "malformed CONNECT authority");
            return;
        };
        if !allow.allows(&host, port) {
            respond(&mut client, 403, &refusal(&host, port));
            return;
        }
        let Some(mut upstream) = dial(&mut client, &host, port) else {
            return;
        };
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .is_err()
            || upstream.write_all(&rest).is_err()
        {
            return;
        }
        splice(client, upstream);
        return;
    }

    if let Some(after_scheme) = req.target.strip_prefix("http://") {
        let (authority, path) = match after_scheme.find(['/', '?']) {
            Some(i) => (&after_scheme[..i], &after_scheme[i..]),
            None => (after_scheme, "/"),
        };
        let path = if path.starts_with('?') {
            format!("/{path}")
        } else {
            path.to_string()
        };
        let Some((host, port)) = split_authority(authority, Some(80)) else {
            respond(&mut client, 400, "malformed request target");
            return;
        };
        if is_forwarder(&host, port) {
            relay_credential(client, credential_port, &req.with_target(&path), &rest);
            return;
        }
        if !allow.allows(&host, port) {
            respond(&mut client, 403, &refusal(&host, port));
            return;
        }
        let Some(mut upstream) = dial(&mut client, &host, port) else {
            return;
        };
        // Close after one response: a kept-alive connection would carry later
        // absolute-form requests for other hosts to this upstream unchecked.
        let head = req.with_target(&path).forwardable(true);
        if upstream.write_all(&head).is_err() || upstream.write_all(&rest).is_err() {
            return;
        }
        splice(client, upstream);
        return;
    }

    if req.target.starts_with('/') {
        relay_credential(client, credential_port, &req, &rest);
        return;
    }

    respond(&mut client, 400, "unsupported request target");
}

/// Refusal text naming the allowlist entry that would admit the destination.
/// The sandbox cannot change its own allowlist; the agent relays this to the
/// user, who restarts orka with it.
fn refusal(host: &str, port: u16) -> String {
    let entry = match port {
        80 | 443 => host.to_string(),
        _ => format!("{host}:{port}"),
    };
    format!(
        "{host}:{port} is not allowed. To allow it, restart orka with \
         --allow-host {entry} or add {entry} to a preset's allow-host list."
    )
}

/// The credential proxy's base URL points at the forwarder itself.
fn is_forwarder(host: &str, port: u16) -> bool {
    port == SANDBOX_PORT && matches!(normalize_host(host).as_str(), "127.0.0.1" | "localhost")
}

fn relay_credential(
    mut client: UnixStream,
    credential_port: Option<u16>,
    req: &Request,
    rest: &[u8],
) {
    let Some(port) = credential_port else {
        respond(&mut client, 403, "no credential proxy is running");
        return;
    };
    let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", port)) else {
        respond(&mut client, 502, "credential proxy unreachable");
        return;
    };
    if upstream.write_all(&req.forwardable(false)).is_err() || upstream.write_all(rest).is_err() {
        return;
    }
    splice(client, upstream);
}

/// Resolve on the host and connect, answering 502 on failure.
fn dial(client: &mut UnixStream, host: &str, port: u16) -> Option<TcpStream> {
    let addrs = match (host, port).to_socket_addrs() {
        Ok(a) => a,
        Err(e) => {
            respond(client, 502, &format!("cannot resolve {host}: {e}"));
            return None;
        }
    };
    let mut last = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => return Some(s),
            Err(e) => last = Some(e),
        }
    }
    let reason = last.map_or_else(|| "no addresses".to_string(), |e| e.to_string());
    respond(
        client,
        502,
        &format!("cannot connect to {host}:{port}: {reason}"),
    );
    None
}

struct Request {
    method: String,
    target: String,
    version: String,
    /// Header lines without their CRLF terminators.
    headers: Vec<String>,
}

impl Request {
    fn with_target(&self, target: &str) -> Request {
        Request {
            method: self.method.clone(),
            target: target.to_string(),
            version: self.version.clone(),
            headers: self.headers.clone(),
        }
    }

    /// Serialize for the next hop, dropping proxy-only headers.  With
    /// `close`, any `Connection` header is replaced by `Connection: close`.
    fn forwardable(&self, close: bool) -> Vec<u8> {
        let mut out = format!("{} {} {}\r\n", self.method, self.target, self.version);
        for h in &self.headers {
            let name = h
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let hop = name == "proxy-connection" || name == "proxy-authorization";
            if hop || (close && name == "connection") {
                continue;
            }
            out.push_str(h);
            out.push_str("\r\n");
        }
        if close {
            out.push_str("Connection: close\r\n");
        }
        out.push_str("\r\n");
        out.into_bytes()
    }
}

/// Read until the end of the request head.  Returns the head (without the
/// blank line) and any bytes already received past it, which a client may
/// send immediately after a CONNECT.
fn read_head(stream: &mut UnixStream) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            buf.truncate(end);
            return Some((buf, rest));
        }
        if buf.len() > MAX_HEAD {
            respond(stream, 431, "request head too large");
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_head(head: &[u8]) -> Option<Request> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut parts = lines.next()?.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !version.starts_with("HTTP/") {
        return None;
    }
    Some(Request {
        method: method.to_string(),
        target: target.to_string(),
        version: version.to_string(),
        headers: lines.map(str::to_string).collect(),
    })
}

/// Split `host:port`, or `[v6]:port`.  `default_port` applies when the port is
/// absent; CONNECT passes `None` because its authority must carry one.
fn split_authority(authority: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    if authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        match after.strip_prefix(':') {
            Some(p) => (h, Some(p)),
            None if after.is_empty() => (h, None),
            None => return None,
        }
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(p) => p.parse().ok()?,
        None => default_port?,
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

fn respond(stream: &mut impl Write, status: u16, message: &str) {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        431 => "Request Header Fields Too Large",
        _ => "Bad Gateway",
    };
    let body = format!("orka egress: {message}\n");
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Copy both directions until each side reaches EOF.
fn splice<A, B>(a: A, b: B)
where
    A: Duplex,
    B: Duplex,
{
    let (Ok(mut a_read), Ok(mut b_read)) = (a.dup(), b.dup()) else {
        return;
    };
    let (mut a_write, mut b_write) = (a, b);
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut a_read, &mut b_write);
        b_write.close_write();
    });
    let _ = std::io::copy(&mut b_read, &mut a_write);
    a_write.close_write();
    let _ = up.join();
}

/// A full-duplex stream that can be split into an independently owned reader
/// and half-closed for writing.
trait Duplex: Read + Write + Send + Sized + 'static {
    fn dup(&self) -> std::io::Result<Self>;
    fn close_write(&self);
}

impl Duplex for TcpStream {
    fn dup(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
    fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

impl Duplex for UnixStream {
    fn dup(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
    fn close_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

/// In-sandbox forwarder for the bubblewrap backend: listen on the sandbox's
/// loopback, relay each connection to the egress socket, and run `command` as
/// a child.  Returns the child's exit code.
pub fn run_forwarder(port: u16, socket: &str, command: &[String]) -> Result<i32, String> {
    let (program, args) = command.split_first().ok_or("forwarder: no command given")?;

    // Bound before the agent starts, so its first connection cannot race the
    // listener.
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("forwarder: failed to listen on 127.0.0.1:{port}: {e}"))?;
    let socket = socket.to_string();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let socket = socket.clone();
            std::thread::spawn(move || {
                if let Ok(upstream) = UnixStream::connect(&socket) {
                    splice(client, upstream);
                }
            });
        }
    });

    let mut child = std::process::Command::new(program)
        .args(args)
        .spawn()
        .map_err(|e| format!("failed to launch `{program}`: {e}"))?;

    // The terminal delivers Ctrl-C and Ctrl-\ to the whole foreground process
    // group.  The agent handles them itself; the forwarder dying would cut the
    // agent's network mid-session.  Ignored only after the spawn, because
    // ignored dispositions survive exec and the agent must keep the default.
    // SAFETY: signal(2) with SIG_IGN has no preconditions.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }

    let status = child
        .wait()
        .map_err(|e| format!("failed to wait for `{program}`: {e}"))?;
    use std::os::unix::process::ExitStatusExt;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    fn allow(entries: &[&str]) -> Allowlist {
        Allowlist::parse(entries).unwrap()
    }

    #[test]
    fn bare_host_admits_only_http_and_https_ports() {
        let a = allow(&["api.example.com"]);
        assert!(a.allows("api.example.com", 443));
        assert!(a.allows("api.example.com", 80));
        assert!(!a.allows("api.example.com", 22));
        assert!(!a.allows("example.com", 443));
        assert!(!a.allows("evil-api.example.com", 443));
    }

    #[test]
    fn explicit_port_admits_only_that_port() {
        let a = allow(&["github.com:22"]);
        assert!(a.allows("github.com", 22));
        assert!(!a.allows("github.com", 443));
    }

    #[test]
    fn wildcard_matches_subdomains_but_not_the_apex() {
        let a = allow(&["*.example.com"]);
        assert!(a.allows("a.example.com", 443));
        assert!(a.allows("a.b.example.com", 443));
        assert!(!a.allows("example.com", 443));
        assert!(!a.allows("badexample.com", 443));
    }

    #[test]
    fn matching_ignores_case_and_a_trailing_dot() {
        let a = allow(&["API.Example.com"]);
        assert!(a.allows("api.example.COM.", 443));
    }

    #[test]
    fn malformed_entries_are_rejected() {
        for bad in [
            "",
            "host:notaport",
            "host:70000",
            "http://host",
            "*.",
            "a.*.com",
            "*",
            "user@host",
            "::1",
        ] {
            assert!(
                Allowlist::parse(&[bad]).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn empty_allowlist_admits_nothing() {
        assert!(!Allowlist::default().allows("api.anthropic.com", 443));
    }

    #[test]
    fn authority_parsing() {
        assert_eq!(split_authority("h:443", None), Some(("h".into(), 443)));
        assert_eq!(split_authority("h", Some(80)), Some(("h".into(), 80)));
        assert_eq!(split_authority("h", None), None);
        assert_eq!(split_authority("[::1]:8", None), Some(("::1".into(), 8)));
        assert_eq!(split_authority("u@h:443", None), None);
        assert_eq!(split_authority(":443", None), None);
    }

    /// One-shot TCP server on host loopback.  Records the request head it
    /// receives and answers `reply`.
    fn stub(reply: &'static [u8]) -> (u16, std::thread::JoinHandle<String>) {
        let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            s.write_all(reply).unwrap();
            head
        });
        (port, h)
    }

    /// Port that refuses connections: a 403 against it proves nothing dialed.
    fn closed_port() -> u16 {
        TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn send(proxy: &EgressProxy, request: &[u8]) -> String {
        let mut s = UnixStream::connect(&proxy.socket_path).unwrap();
        s.write_all(request).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn connect_to_an_allowed_host_tunnels_including_early_bytes() {
        let (port, upstream) = stub(b"pong");
        let proxy = start(allow(&[&format!("127.0.0.1:{port}")]), None).unwrap();

        // The tunnelled bytes arrive in the same write as the CONNECT head.
        let req =
            format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: x\r\n\r\nPING / HTTP/1.1\r\n\r\n");
        let out = send(&proxy, req.as_bytes());

        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        assert!(out.ends_with("pong"), "{out}");
        assert!(upstream.join().unwrap().starts_with("PING / HTTP/1.1"));
    }

    #[test]
    fn connect_to_a_disallowed_host_is_refused_without_dialing() {
        let port = closed_port();
        let proxy = start(allow(&["example.com"]), None).unwrap();
        let out = send(
            &proxy,
            format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").as_bytes(),
        );
        assert!(out.starts_with("HTTP/1.1 403"), "{out}");
        assert!(
            out.contains(&format!("127.0.0.1:{port} is not allowed")),
            "{out}"
        );
        // A non-default port must be named in the suggested entry.
        assert!(
            out.contains(&format!("--allow-host 127.0.0.1:{port}")),
            "{out}"
        );
    }

    /// The refusal names the fix, so an agent can relay it to the user.  The
    /// default ports need no port in the entry.
    #[test]
    fn refusal_suggests_the_allow_host_entry() {
        let proxy = start(Allowlist::default(), None).unwrap();
        let out = send(&proxy, b"CONNECT google.com:443 HTTP/1.1\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 403"), "{out}");
        assert!(out.contains("--allow-host google.com "), "{out}");
        assert!(out.contains("allow-host list"), "{out}");
    }

    #[test]
    fn plain_http_is_rewritten_to_origin_form_and_closed() {
        let (port, upstream) = stub(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let proxy = start(allow(&[&format!("127.0.0.1:{port}")]), None).unwrap();
        let req = format!(
            "GET http://127.0.0.1:{port}/a?b=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Proxy-Authorization: Basic eA==\r\nProxy-Connection: keep-alive\r\n\
             Connection: keep-alive\r\n\r\n"
        );
        let out = send(&proxy, req.as_bytes());
        let head = upstream.join().unwrap();

        assert!(out.ends_with("ok"), "{out}");
        assert!(head.starts_with("GET /a?b=1 HTTP/1.1\r\n"), "{head}");
        assert!(head.contains("Connection: close\r\n"), "{head}");
        assert!(!head.to_ascii_lowercase().contains("proxy-"), "{head}");
        assert!(!head.contains("keep-alive"), "{head}");
    }

    #[test]
    fn plain_http_to_a_disallowed_host_is_refused() {
        let port = closed_port();
        let proxy = start(Allowlist::default(), None).unwrap();
        let out = send(
            &proxy,
            format!("GET http://127.0.0.1:{port}/ HTTP/1.1\r\n\r\n").as_bytes(),
        );
        assert!(out.starts_with("HTTP/1.1 403"), "{out}");
    }

    #[test]
    fn origin_form_goes_to_the_credential_proxy() {
        let (port, upstream) = stub(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ncred");
        let proxy = start(Allowlist::default(), Some(port)).unwrap();
        let out = send(
            &proxy,
            b"POST /anthropic/v1/messages HTTP/1.1\r\nx-api-key: tok\r\nContent-Length: 0\r\n\r\n",
        );
        let head = upstream.join().unwrap();
        assert!(out.ends_with("cred"), "{out}");
        assert!(
            head.starts_with("POST /anthropic/v1/messages HTTP/1.1\r\n"),
            "{head}"
        );
        assert!(head.contains("x-api-key: tok"), "{head}");
    }

    /// A client that proxies loopback anyway sends absolute form addressed to
    /// the forwarder; that is still credential-proxy traffic.
    #[test]
    fn absolute_form_addressed_to_the_forwarder_goes_to_the_credential_proxy() {
        let (port, upstream) = stub(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ncred");
        let proxy = start(Allowlist::default(), Some(port)).unwrap();
        let req = format!("GET http://localhost:{SANDBOX_PORT}/openai/v1/models HTTP/1.1\r\n\r\n");
        let out = send(&proxy, req.as_bytes());
        assert!(out.ends_with("cred"), "{out}");
        assert!(upstream
            .join()
            .unwrap()
            .starts_with("GET /openai/v1/models HTTP/1.1"));
    }

    #[test]
    fn origin_form_without_a_credential_proxy_is_refused() {
        let proxy = start(Allowlist::default(), None).unwrap();
        let out = send(&proxy, b"GET /anthropic/v1/models HTTP/1.1\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 403"), "{out}");
    }

    /// Loopback on the host is not the sandbox's loopback; reaching host
    /// services needs an explicit allowlist entry like any other destination.
    #[test]
    fn host_loopback_is_not_implicitly_allowed() {
        let port = closed_port();
        let proxy = start(allow(&["localhost"]), Some(1)).unwrap();
        let out = send(
            &proxy,
            format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").as_bytes(),
        );
        assert!(out.starts_with("HTTP/1.1 403"), "{out}");
    }

    #[test]
    fn malformed_heads_are_rejected() {
        let proxy = start(Allowlist::default(), None).unwrap();
        for req in [
            &b"garbage\r\n\r\n"[..],
            b"CONNECT example.com HTTP/1.1\r\n\r\n",
            b"GET ftp://example.com/ HTTP/1.1\r\n\r\n",
            b"GET http://u@example.com/ HTTP/1.1\r\n\r\n",
        ] {
            let out = send(&proxy, req);
            assert!(out.starts_with("HTTP/1.1 400"), "{out}");
        }
    }

    #[test]
    fn oversized_head_is_refused() {
        let proxy = start(Allowlist::default(), None).unwrap();
        let mut req = b"GET / HTTP/1.1\r\n".to_vec();
        req.extend(std::iter::repeat_n(b'a', MAX_HEAD + 10));
        let mut s = UnixStream::connect(&proxy.socket_path).unwrap();
        let _ = s.write_all(&req);
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        assert!(out.starts_with("HTTP/1.1 431"), "{out}");
    }

    /// The socket must not be reachable by other host users.
    #[test]
    fn socket_directory_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let proxy = start(Allowlist::default(), None).unwrap();
        let dir = std::path::Path::new(&proxy.socket_path).parent().unwrap();
        let mode = std::fs::metadata(dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "mode {mode:o}");
    }

    #[test]
    fn sandbox_env_points_clients_at_the_forwarder() {
        let hosts = ["api.anthropic.com".to_string(), "github.com:22".to_string()];
        let env: std::collections::HashMap<_, _> = sandbox_env(&hosts).into_iter().collect();
        assert_eq!(env["ORKA_EGRESS_ALLOW"], "api.anthropic.com,github.com:22");
        let url = format!("http://127.0.0.1:{SANDBOX_PORT}");
        for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            assert_eq!(env[k], url, "{k}");
        }
        assert!(env["NO_PROXY"].contains("127.0.0.1"));
        assert_eq!(env["ORKA_EGRESS_SOCKET"], SANDBOX_SOCKET);
    }
}
