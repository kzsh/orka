# Egress

By default the sandbox has no network access of its own. Outbound connections go through a proxy in the orka process, which admits only allowed hosts. `--network host` restores the engine's unrestricted networking.

```sh
orka --allow-host github.com --allow-host github.com:22   # add hosts for this run
orka --network host                                       # unrestricted egress
```

## Allowing hosts

The allowlist is assembled from these sources, in order:

| Source | Form |
|---|---|
| The harness's provider hosts | Built in, see below |
| Presets | `allow-host` list in `environments.yaml` |
| `config.yaml` | `allow-host` list |
| Command line | `--allow-host`, repeatable |

Each entry is `HOST` or `HOST:PORT`. A bare `HOST` admits ports 80 and 443. `*.example.com` matches any subdomain of `example.com`, but not `example.com` itself. Matching ignores case. A malformed entry aborts the run before the sandbox starts. The startup banner prints the effective list on its `Egress:` line.

```yaml
environments:
  gh:
    allow-host:
      - api.github.com
      - github.com
      - github.com:22
```

The built-in hosts cover each harness talking to its provider directly, under an OAuth login or `--no-proxy`:

| Harness | Hosts |
|---|---|
| pi | `api.anthropic.com`, `api.openai.com`, `generativelanguage.googleapis.com`, `api.fireworks.ai`, `openrouter.ai` |
| claude | `api.anthropic.com`, `statsig.anthropic.com`, `sentry.io` |
| codex | `api.openai.com`, `auth.openai.com`, `chatgpt.com`, `ab.chatgpt.com` |

Requests through the [credential proxy](credential-proxy.md) are pinned to its upstreams and do not consult the allowlist. Pi providers other than Anthropic and OpenAI need their hosts added.

## How it works

The container engines run the sandbox with `--network=none`; bubblewrap unshares the network namespace. Either way the sandbox has only a private loopback interface, which a listener on the host's `127.0.0.1` cannot be reached through.

orka serves the proxy on a Unix socket in a `0700` temp directory and bind-mounts the socket at `/run/orka/egress.sock`. Inside the sandbox a forwarder listens on `127.0.0.1:3128` and relays each connection to the socket: `socat`, started by the image's entrypoint, on the container engines, and orka itself, mounted read-only and running the agent as its child, under bubblewrap. The sandbox receives:

| Variable | Value |
|---|---|
| `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and lower-case forms | `http://127.0.0.1:3128` |
| `NO_PROXY`, `no_proxy` | `localhost,127.0.0.1` |
| `NODE_USE_ENV_PROXY` | `1`, which makes Node's `fetch` honor the variables above |
| `ORKA_EGRESS_ALLOW` | The allowlist, comma-separated |

The proxy handles three kinds of request:

- `CONNECT host:port` opens a tunnel when the destination is allowed. TLS passes through unmodified.
- Absolute-form `http://` requests are forwarded when the destination is allowed, with `Connection: close` so a kept-alive connection cannot carry a request for another host.
- Origin-form requests, and requests addressed to the forwarder itself, are relayed to the credential proxy, which binds host loopback only.

Anything else is answered with `403`. The body names the refused destination and the `--allow-host` entry that would admit it; clients that report only the status of a failed `CONNECT` drop it. DNS is resolved on the host.

## Limitations

- Clients that ignore the proxy variables fail to connect instead of bypassing the proxy. `ssh` to a Git host needs a `ProxyCommand` that tunnels through `CONNECT`, for example `ProxyCommand socat - PROXY:127.0.0.1:%h:%p,proxyport=3128`, plus an allowlist entry with port 22. Chromium, as used by agent-browser, needs `--proxy-server`.
- The proxy sees the `CONNECT` authority, not the encrypted payload. A tunnel to an allowed host can carry a different `Host` header, which some shared CDNs honor.
- A custom `Dockerfile.base` must install `socat`; the entrypoint aborts without it.
- `--engine container` does not support the proxy and requires `--network host`.
