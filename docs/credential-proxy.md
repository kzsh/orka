# Credential proxy

By default, orka keeps provider API keys out of the sandbox. `--no-proxy` restores direct forwarding: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `FIREWORKS_API_KEY`, and `OPENROUTER_API_KEY` are passed from the host environment into the container, where the agent (and anything it runs) can read them.

```sh
orka -- "fix the build"             # keys concealed behind the proxy
orka --no-proxy -- "fix the build"  # keys forwarded directly
```

`--provider` restricts loading to the named providers; without it, every provider key present in the host environment is loaded. The restriction applies under `--no-proxy` too. The claude and codex harnesses each imply their own provider (`anthropic` and `openai`) and reject `--provider`.

The proxy is skipped when none of `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `FIREWORKS_API_KEY`, and `OPENROUTER_API_KEY` is set on the host. Otherwise, orka never falls back to direct forwarding on its own: where the proxy cannot be set up, the run aborts and names `--no-proxy` as the opt-in. This includes `--engine container`, which cannot reach a host-side proxy.

## How it works

Before the container starts, orka launches a reverse proxy inside its own process, bound to an ephemeral port. The proxy is the only holder of the real keys. The container receives, for each provider whose key is set on the host:

| Provider | Container env |
|---|---|
| Anthropic | `ANTHROPIC_API_KEY=<token>`, `ANTHROPIC_BASE_URL=http://orka-proxy.internal:<port>/anthropic` |
| OpenAI | `OPENAI_API_KEY=<token>`, `OPENAI_BASE_URL=http://orka-proxy.internal:<port>/openai/v1` |
| Google Gemini | `GEMINI_API_KEY=<token>` |
| Fireworks | `FIREWORKS_API_KEY=<token>` |
| OpenRouter | `OPENROUTER_API_KEY=<token>` |

Gemini, Fireworks, and OpenRouter have no base-URL env override; pi routes them through the proxy via the `models.json` overlay alone.

`ORKA_PROXY` is also set to the space-separated names of the proxied keys. The container startup banner reports each key as `proxied`, `set`, or `unset`; `set` means the raw credential is readable by the agent and is printed in yellow.

`<token>` is 32 random bytes, generated per run. The agent's SDK sends it back in its usual credential header; the proxy rejects any request without it, swaps in the real key on match, and forwards the request over TLS to the pinned provider host. Responses, including SSE streams, are relayed as they arrive. The proxy exits with orka.

## Harness routing

Only claude reaches the proxy through the base-URL env vars above. Pi and codex ignore them, so orka routes each by mounting a merged copy of its config file read-only over the harness's own path inside the container. The host file is never modified, and everything else in it is preserved in the merged copy.

| Harness | Route |
|---|---|
| Claude | `ANTHROPIC_BASE_URL` |
| Pi | `providers.<name>.baseUrl` in `~/.pi/agent/models.json` |
| Codex | `openai_base_url` in `~/.codex/config.toml` |

Pi's model catalog pins each SDK's base URL explicitly, so only a provider-level `baseUrl` overrides it. Its `models.json` is read as JSON5 (trailing commas and comments allowed), approximating the repair pass pi applies to it; the merged overlay is written as strict JSON.

Codex resolves the built-in `openai` provider's endpoint from `openai_base_url` alone, and entries under `model_providers` cannot override built-in provider ids. The merged `config.toml` keeps the user's comments and formatting.

When the route cannot be established — the user's config already points a proxied provider elsewhere (routing the token to an endpoint that expects the real key), codex's `model_provider` selects a provider the proxy does not cover, or the file cannot be parsed — orka refuses to run. Fix the file or pass `--no-proxy`.

## Reaching the proxy

Under `--network proxy`, the default, the sandbox has no network of its own and reaches the proxy through the [egress](egress.md) forwarder at `http://127.0.0.1:3128`, which relays base-URL requests to the proxy. The proxy then binds host loopback only.

Under `--network host`, the container reaches the proxy through `orka-proxy.internal`, added with `--add-host=orka-proxy.internal:host-gateway` (Docker 20.10+, Podman 4.1+), and the bubblewrap backend shares the host network namespace and uses `127.0.0.1` directly.

## Exposure

- The container-to-proxy hop is plain HTTP on a host-local interface; the proxy-to-provider hop is TLS.
- Under `--network proxy` the proxy binds `127.0.0.1` and is reached only through the egress socket. The remaining points apply to `--network host`.
- Under Docker, the proxy binds only to the bridge gateway address, so nothing off the host can reach it. Under Podman and bubblewrap fallback cases it binds all interfaces and prints a notice; the per-run token is then the access control. The token grants use of this proxy's pinned upstreams for the lifetime of the run — never the keys themselves.
- The agent can still spend your API quota through the proxy while it runs. Concealment stops exfiltration of the keys, not use of them.

## Limitations

- The mounted overlay is read-only, so a harness write to its own config file fails inside the container while the proxy is active: `~/.pi/agent/models.json` for pi, `~/.codex/config.toml` for codex.
- The allowlist sees the `CONNECT` authority, not the encrypted payload. A tunnel to an allowed host can carry a different `Host` header, and a shared CDN that routes on it forwards the request to a destination the allowlist never named, so an allowed host is a channel to any host. See [egress](egress.md).
- Provider credentials stored inside mounted agent config directories (`~/.pi`, `~/.claude`, `~/.codex`), such as OAuth tokens or `auth.json` keys, are outside the proxy's reach. Shadow those files if they must stay hidden — see [shadow files](shadow-files.md).
