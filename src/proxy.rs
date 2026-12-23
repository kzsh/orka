//! Per-run credential-injecting reverse proxy.
//!
//! Started before the container and dropped with the process, the proxy is the
//! only holder of real provider API keys.  The container receives a random
//! per-run token in place of each key plus a base-URL override pointing at the
//! proxy.  The agent's SDK sends the token back in its usual credential header
//! (`x-api-key` or `Authorization`); the proxy verifies it, swaps in the real
//! key, and forwards the request over TLS to the pinned upstream host.

use std::io::Read;
use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;

use crate::cli::Backend;

/// One provider behind the proxy: requests whose path starts with `prefix`
/// are forwarded to `base` with `header: value` injected.
pub struct Upstream {
    /// Path prefix inside the proxy, e.g. `/anthropic`.
    pub prefix: &'static str,
    /// Upstream origin, e.g. `https://api.anthropic.com`.  No trailing slash.
    pub base: String,
    /// Credential header to inject, lowercase.
    pub header: &'static str,
    /// Full header value, e.g. the raw key or `Bearer {key}`.
    pub value: String,
}

/// A running proxy.  The listener stays open for the lifetime of the process;
/// dropping this handle does not stop it, which is fine because orka exits as
/// soon as the container does.
pub struct Proxy {
    pub port: u16,
}

/// 32 bytes from /dev/urandom, hex-encoded.
pub fn generate_token() -> Result<String, String> {
    let mut buf = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("failed to read /dev/urandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// The narrowest bind address from which the container can still reach the
/// host, per backend.
pub fn resolve_bind_ip(engine: &str, backend: Backend) -> String {
    match backend {
        Backend::Bubblewrap => "127.0.0.1".to_string(),
        Backend::Docker => match docker_bridge_gateway(engine) {
            Some(ip) => ip,
            None => {
                eprintln!(
                    "orka: warning: could not resolve the docker bridge gateway; \
                     binding the credential proxy on all interfaces \
                     (requests still require the per-run token)"
                );
                "0.0.0.0".to_string()
            }
        },
        // Podman's host-gateway maps to the host's primary interface IP, not a
        // bridge gateway, and the interface it arrives on depends on the
        // rootless network mode — so no narrower bind can be predicted.
        _ => {
            eprintln!(
                "orka: note: binding the credential proxy on all interfaces \
                 (requests require the per-run token)"
            );
            "0.0.0.0".to_string()
        }
    }
}

/// Gateway IP of the default docker bridge (what `host-gateway` resolves to
/// inside containers on that bridge).
fn docker_bridge_gateway(engine: &str) -> Option<String> {
    let out = Command::new(engine)
        .args([
            "network",
            "inspect",
            "bridge",
            "--format",
            "{{range .IPAM.Config}}{{.Gateway}} {{end}}",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .find(|t| t.parse::<std::net::Ipv4Addr>().is_ok())
        .map(str::to_string)
}

/// Bind an ephemeral port on `bind_ip` and serve in background threads.
pub fn start(bind_ip: &str, token: String, upstreams: Vec<Upstream>) -> Result<Proxy, String> {
    // Bind via std first: tiny_http's own error type erases the OS error.
    let listener = TcpListener::bind((bind_ip, 0))
        .map_err(|e| format!("credential proxy failed to bind on {bind_ip}: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("credential proxy has no local address: {e}"))?
        .port();
    let server = tiny_http::Server::from_listener(listener, None)
        .map_err(|e| format!("credential proxy failed to start: {e}"))?;

    let token = Arc::new(token);
    let upstreams = Arc::new(upstreams);
    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            let token = Arc::clone(&token);
            let upstreams = Arc::clone(&upstreams);
            std::thread::spawn(move || handle(request, &token, &upstreams));
        }
    });

    Ok(Proxy { port })
}

/// Request headers that must not be copied to the upstream: connection
/// management belongs to each hop, and the credential headers are replaced.
const SKIP_REQUEST_HEADERS: &[&str] = &[
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "expect",
    "authorization",
    "x-api-key",
    "x-goog-api-key",
    "proxy-authorization",
];

/// Response headers owned by tiny_http's framing of the relayed body.
const SKIP_RESPONSE_HEADERS: &[&str] = &["connection", "content-length", "transfer-encoding"];

fn handle(mut request: tiny_http::Request, token: &str, upstreams: &[Upstream]) {
    if !authorized(&request, token) {
        respond_text(request, 401, "orka proxy: missing or invalid token");
        return;
    }

    let path = request.url().to_string();
    let Some((upstream, rest)) = route(upstreams, &path) else {
        respond_text(
            request,
            404,
            &format!("orka proxy: no upstream for this path: {path}"),
        );
        return;
    };
    let url = format!("{}{}", upstream.base, rest);

    let mut req = ureq::request(request.method().as_str(), &url);
    for h in request.headers() {
        let field = h.field.as_str().as_str().to_ascii_lowercase();
        if !SKIP_REQUEST_HEADERS.contains(&field.as_str()) {
            req = req.set(&field, h.value.as_str());
        }
    }
    req = req.set(upstream.header, &upstream.value);

    let mut body = Vec::new();
    if request.as_reader().read_to_end(&mut body).is_err() {
        respond_text(request, 400, "orka proxy: failed to read request body");
        return;
    }

    let result = if body.is_empty() {
        req.call()
    } else {
        req.send_bytes(&body)
    };

    match result {
        // 4xx/5xx from the upstream are still responses to relay verbatim.
        Ok(resp) | Err(ureq::Error::Status(_, resp)) => relay(request, resp),
        Err(ureq::Error::Transport(t)) => {
            respond_text(request, 502, &format!("orka proxy: upstream error: {t}"));
        }
    }
}

/// The container feeds the per-run token back through whichever credential
/// header its SDK uses.
fn authorized(request: &tiny_http::Request, token: &str) -> bool {
    request.headers().iter().any(|h| {
        (h.field.equiv("authorization")
            || h.field.equiv("x-api-key")
            || h.field.equiv("x-goog-api-key"))
            && credential_matches(h.value.as_str(), token)
    })
}

fn credential_matches(value: &str, token: &str) -> bool {
    value == token || value.strip_prefix("Bearer ") == Some(token)
}

/// Longest matching prefix wins; the match must end at a path boundary.
fn route<'a>(upstreams: &'a [Upstream], path: &'a str) -> Option<(&'a Upstream, &'a str)> {
    upstreams.iter().find_map(|u| {
        let rest = path.strip_prefix(u.prefix)?;
        if rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') {
            Some((u, rest))
        } else {
            None
        }
    })
}

/// Stream the upstream response back, preserving status and headers.  The body
/// length is left unknown so tiny_http chunks it, which keeps SSE streams
/// flowing as they arrive.
fn relay(request: tiny_http::Request, resp: ureq::Response) {
    let status = resp.status();
    let mut headers = Vec::new();
    for name in resp.headers_names() {
        if SKIP_RESPONSE_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
            continue;
        }
        if let Some(value) = resp.header(&name) {
            if let Ok(h) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
                headers.push(h);
            }
        }
    }
    let response = tiny_http::Response::new(
        tiny_http::StatusCode(status),
        headers,
        resp.into_reader(),
        None,
        None,
    );
    let _ = request.respond(response);
}

fn respond_text(request: tiny_http::Request, status: u16, message: &str) {
    let response = tiny_http::Response::from_string(message).with_status_code(status);
    let _ = request.respond(response);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stub upstream: plain-HTTP tiny_http server that echoes the request path
    /// and the credential header it received.
    fn stub_upstream(header: &'static str) -> (u16, std::thread::JoinHandle<()>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let handle = std::thread::spawn(move || {
            // Serve a single request then exit.
            if let Ok(request) = server.recv() {
                let cred = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv(header))
                    .map(|h| h.value.as_str().to_string())
                    .unwrap_or_default();
                let body = format!("path={} cred={}", request.url(), cred);
                let _ = request.respond(tiny_http::Response::from_string(body));
            }
        });
        (port, handle)
    }

    fn start_proxy(upstream_port: u16) -> Proxy {
        start(
            "127.0.0.1",
            "test-token".to_string(),
            vec![Upstream {
                prefix: "/anthropic",
                base: format!("http://127.0.0.1:{upstream_port}"),
                header: "x-api-key",
                value: "real-key".to_string(),
            }],
        )
        .unwrap()
    }

    #[test]
    fn valid_token_is_swapped_for_the_real_credential() {
        let (upstream_port, handle) = stub_upstream("x-api-key");
        let proxy = start_proxy(upstream_port);

        let resp = ureq::post(&format!(
            "http://127.0.0.1:{}/anthropic/v1/messages",
            proxy.port
        ))
        .set("x-api-key", "test-token")
        .send_string("{}")
        .unwrap();

        assert_eq!(resp.status(), 200);
        let body = resp.into_string().unwrap();
        assert!(body.contains("path=/v1/messages"), "{body}");
        assert!(body.contains("cred=real-key"), "{body}");
        handle.join().unwrap();
    }

    #[test]
    fn bearer_token_in_authorization_is_accepted() {
        let (upstream_port, handle) = stub_upstream("x-api-key");
        let proxy = start_proxy(upstream_port);

        let resp = ureq::get(&format!(
            "http://127.0.0.1:{}/anthropic/v1/models",
            proxy.port
        ))
        .set("authorization", "Bearer test-token")
        .call()
        .unwrap();

        assert_eq!(resp.status(), 200);
        handle.join().unwrap();
    }

    #[test]
    fn wrong_token_is_rejected_without_contacting_the_upstream() {
        // Port from a listener that was bound and dropped: connecting to it
        // would fail, so a 401 proves the upstream was never dialed.
        let closed_port = {
            let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            l.local_addr().unwrap().port()
        };
        let proxy = start_proxy(closed_port);

        let err = ureq::get(&format!(
            "http://127.0.0.1:{}/anthropic/v1/models",
            proxy.port
        ))
        .set("x-api-key", "wrong")
        .call()
        .unwrap_err();
        match err {
            ureq::Error::Status(code, _) => assert_eq!(code, 401),
            other => panic!("expected 401, got {other}"),
        }
    }

    #[test]
    fn unknown_prefix_is_404() {
        let proxy = start_proxy(1);
        let err = ureq::get(&format!("http://127.0.0.1:{}/openai/v1/models", proxy.port))
            .set("x-api-key", "test-token")
            .call()
            .unwrap_err();
        match err {
            ureq::Error::Status(code, _) => assert_eq!(code, 404),
            other => panic!("expected 404, got {other}"),
        }
    }

    #[test]
    /// A real pi request path for Gemini: the match must survive the ':'
    /// method segment and the query string.
    #[test]
    fn route_matches_streaming_gemini_paths() {
        let upstreams = vec![Upstream {
            prefix: "/google",
            base: "http://x".to_string(),
            header: "x-goog-api-key",
            value: String::new(),
        }];
        let path = "/google/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse";
        let (u, rest) = route(&upstreams, path).unwrap();
        assert_eq!(rest, "/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse");
        assert_eq!(u.header, "x-goog-api-key");
    }

    fn route_requires_a_path_boundary() {
        let upstreams = vec![Upstream {
            prefix: "/anthropic",
            base: "http://x".to_string(),
            header: "x-api-key",
            value: String::new(),
        }];
        assert!(route(&upstreams, "/anthropic/v1").is_some());
        assert!(route(&upstreams, "/anthropic?x=1").is_some());
        assert!(route(&upstreams, "/anthropic").is_some());
        assert!(route(&upstreams, "/anthropicX/v1").is_none());
    }

    #[test]
    fn generated_token_is_64_hex_chars() {
        let t = generate_token().unwrap();
        assert_eq!(t.len(), 64);
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(t, generate_token().unwrap());
    }
}
