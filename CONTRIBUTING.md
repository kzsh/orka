# Contributing

## Building from source

The pinned toolchain is in `rust-toolchain.toml`; rustup installs it automatically.

```sh
cargo build --release
# binary at target/release/orka
```

The Dockerfiles (`Dockerfile`, `Dockerfile.base`, `Dockerfile.claude`,
`Dockerfile.codex`), the entrypoint scripts, the config templates under
`config/`, and the orka skill (`skill/SKILL.md` plus every page under `docs/`)
are embedded in the binary at compile time via `include_str!`. The
released binary is self-contained, and changing any of those files requires a
rebuild.

## Tests

```sh
cargo test
```

Unit tests sit at the bottom of each module. `tests/` holds end-to-end tests that run the built binary; `tests/bwrap.rs` drives a real bubblewrap sandbox and skips itself where bwrap cannot create a network namespace.

`tests/engines.rs` runs against a live Docker or Podman and is ignored by default. The first run builds orka's images, which takes several minutes and needs network access. It requires `script` from util-linux, and the network control case needs internet access.

```sh
ORKA_E2E_ENGINE=docker cargo test --test engines -- --ignored
ORKA_E2E_ENGINE=podman cargo test --test engines -- --ignored
```

## Source layout

| Path | Contents |
|---|---|
| `src/cli.rs` | Clap definitions: every flag and subcommand |
| `src/docker.rs` | `RunConfig`, image tag logic, engine command builders |
| `src/bwrap.rs` | Bubblewrap backend |
| `src/proxy.rs` | Per-run credential-injecting reverse proxy |
| `src/skill.rs` | Bundled `orka` skill: file list, staging, and per-harness mount points |
| `skill/` | The skill's `SKILL.md` |
| `src/egress.rs` | Egress allowlist, Unix-socket forward proxy, and the in-sandbox forwarder |
| `src/overlay.rs` | Shared staging for container-scoped harness config overlays |
| `src/models_overlay.rs` | Container-scoped pi `models.json` overlay routing providers to the proxy |
| `src/codex_overlay.rs` | Container-scoped codex `config.toml` overlay routing OpenAI to the proxy |
| `src/config.rs` | `config.yaml` and `environments.yaml` parsing |
| `src/expand.rs` | `~` and `$VAR` expansion for config values |
| `src/shadow.rs` | `orkashadow` matching and stub mounts |
| `src/scratchpad.rs` | Scratchpad directory handling and selector |
| `config/` | Templates written by `orka config init` |
| `docs/` | User documentation published with the repo |

## Release scripts

| Script | Purpose |
|---|---|
| `scripts/build.sh` | Build every release artifact by running the two scripts below (`--linux-only` and `--macos-only` restrict it) |
| `scripts/build-linux.sh` | Cross-compile the four Linux targets into `dist/` (requires Docker and `cross`) |
| `scripts/build-macos.sh` | Build the Apple silicon binary on a remote Mac (`ORKA_BUILD_HOST`) |
| `scripts/mac-cargo.sh` | Run arbitrary cargo commands on that remote Mac |
| `scripts/gen-licenses.sh` | Regenerate `THIRD_PARTY_LICENSES` (requires `cargo-about`) |
| `scripts/publish.sh` | Upload `dist/` artifacts to GitHub releases (requires `gh`) |

`THIRD_PARTY_LICENSES` is committed and embedded in the binary. Regenerate it
whenever dependencies change.

## Documentation

User-facing changes belong in `CHANGELOG.md` under `latest`, and in `README.md`
or the relevant page under `docs/` when flags, subcommands, defaults, config
keys, or supported platforms change.

## License

Contributions are accepted under the MIT license; see `LICENSE`.
