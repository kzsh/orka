---
name: orka
description: The orka sandbox this agent is running in. Explains what is mounted, why files read as empty, why network requests are refused with an orka egress 403, how provider credentials are proxied, and how the user configures orka on the host (presets, allow-host, config.yaml, orkashadow). Use when a file, command, credential, or network request behaves unexpectedly, or when the user asks about orka or its configuration.
---

# orka

You are running inside an orka sandbox. orka is a CLI on the user's host that starts this agent in a container (Docker, Podman, or Apple `container`) or a bubblewrap namespace, with only the files and network access the user granted. This skill was injected by orka for this session and matches the orka version that started it.

You cannot change the sandbox from inside it. Every change below is made by the user on the host, and takes effect when they restart orka. Give them the exact flag or config snippet.

## Detecting the backend

| Check | Backend |
|---|---|
| `/run/.containerenv` exists | Podman |
| `/.dockerenv` exists | Docker |
| `/run/orka/orka` exists | bubblewrap with the egress proxy |
| None of the above | bubblewrap with `--network host`, or Apple `container` |

`env | grep ^ORKA_` shows orka's own variables.

## Filesystem

Only these are visible:

- The working directory orka was started in, or the files given with `-f`, or a scratch directory (`orka scratchpad`, `orka tmp`).
- The harness's state directory (`~/.pi`, `~/.claude`, or `~/.codex`) and `~/.agents`.
- Volumes from presets and `--volume`.
- On container engines, the image's own filesystem; under bubblewrap, read-only `/usr`, `/lib*`, `/bin`, `/sbin`, and a few files from `/etc`.

The rest of the user's home directory does not exist here. Writes to mounted paths reach the host, except where a mount is read-only (a trailing `:ro` on its spec). Anything written outside mounted paths is lost when the session ends.

A file that exists but reads as empty and refuses writes is shadowed: it matched a pattern in `~/.config/orka/orkashadow` or a `.orkashadow` at the root of a mounted directory. Its real content is deliberately withheld. Every `.orkashadow` file is itself shadowed. Do not try to recover shadowed content; tell the user the file is shadowed and that unshadowing it means editing those patterns (a `!pattern` line in the repository's `.orkashadow` negates a global pattern).

To give the agent another directory, the user passes `--volume PATH` (same path inside), `--volume HOST:CONTAINER`, or appends `:ro` for read-only, or adds it to a preset.

## Network

By default the sandbox has no network of its own. Outbound traffic goes through orka's egress proxy at `http://127.0.0.1:3128`, which `HTTP_PROXY`, `HTTPS_PROXY`, and `ALL_PROXY` point at. `NO_PROXY` covers `localhost,127.0.0.1`. The proxy admits only hosts on the allowlist, which is in `ORKA_EGRESS_ALLOW`.

A refused request gets HTTP 403 with a body like `orka egress: example.com:443 is not allowed. To allow it, restart orka with --allow-host example.com ...`. Many clients hide that body and report only a failed tunnel or a 403; check `ORKA_EGRESS_ALLOW` to confirm. Do not try to work around the proxy. Tell the user which host was refused and how to allow it:

- For one run: `orka --allow-host example.com`. A bare host admits ports 80 and 443; `example.com:22` admits port 22 only; `*.example.com` admits subdomains but not `example.com` itself.
- For every run, in `~/.config/orka/config.yaml`:

  ```yaml
  allow-host:
    - example.com
  ```

- For a group of tools, in a preset in `~/.config/orka/environments.yaml`:

  ```yaml
  environments:
    gh:
      allow-host:
        - api.github.com
        - github.com
        - github.com:22
  ```

Clients that ignore the proxy variables cannot connect at all. `ssh` needs `ProxyCommand socat - PROXY:127.0.0.1:%h:%p,proxyport=3128` and an allowlist entry with the port. If `HTTP_PROXY` is unset, the user started orka with `--network host` and egress is unrestricted.

## Credentials

If `ORKA_PROXY` is set, the provider keys it names hold a per-run token, not the real key. orka's credential proxy swaps in the real key for requests to the provider's API: Anthropic and OpenAI are reached through `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL`, Gemini and Fireworks through the `models.json` overlay's provider base URLs. The token is useless anywhere else; this is intentional. `OPEN_ROUTER_KEY` is withheld while the proxy is active. The user passes `--no-proxy` to forward real keys instead.

Other secrets reach the sandbox only as environment variables the user configured (`--env`, preset `env`, `config.yaml` `env`), except under bubblewrap, where the host environment is currently inherited.

## Privileges

On Docker and Podman the agent runs as the user's own UID with every Linux capability dropped and `no-new-privileges` set. `sudo` and setuid binaries do not work. Bubblewrap runs as the user in unshared namespaces with no capabilities and `no-new-privileges`, so the same applies.

## Helping the user configure orka

orka's config lives on the host under `${XDG_CONFIG_HOME:-~/.config}/orka/`, which is usually not mounted here; write snippets for the user to paste.

| File | Purpose |
|---|---|
| `config.yaml` | Defaults: `engine`, `harness`, `preset`, `env`, `volume`, `allow-host`, `network`, `no-proxy`, ... |
| `environments.yaml` | Named presets: `volumes`, `env`, `allow-host` |
| `orkashadow` | Global shadow patterns, `.gitignore` syntax |
| `Dockerfile.base` | Replacement base image for the container engines |

Annotated templates of the first three are in `config/` next to this file. `orka config init` writes them; `orka config path` prints the paths orka reads.

## Reference

The full documentation for this orka version is in `references/`. Read the page that matches the question before answering in detail:

| Page | Covers |
|---|---|
| `references/how-it-works.md` | Isolation model, shadow mounts, image building, user mapping |
| `references/egress.md` | Network proxy, allowlist format, limitations |
| `references/credential-proxy.md` | Key concealment and its limits |
| `references/writing-a-preset.md` | Building a preset step by step |
| `references/shadow-files.md` | `orkashadow` syntax |
| `references/choosing-a-backend.md` | Docker, Podman, Apple `container`, bubblewrap |
| `references/invocations.md` | Common command lines |
| `references/getting-started.md` | Installation and first run |
| `references/custom-base-image.md` | Custom `Dockerfile.base` |
