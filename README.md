# `owo-core`

Unified Rust Cargo workspace for **The OwO Line v2 ("Playfully Powerful")** — a local-first, zero-telemetry Apple Silicon (`aarch64-apple-darwin`) multi-agent control plane, terminal cockpit, and optional Fun companion.

## Highlights

- **Single `owod` Microkernel (`AF_UNIX` `0600`):** Frozen 5-primitive control plane (`service.*`, `config.*`, `state.*`/`events.*`, `log.*`, `stream.open`) over `~/.owo/global/run/owod.sock` with fail-closed Mach `audit_token_t` peer auth, zero-copy `RawValue` routing, versioned `config_history`, and unified `owo-log.db` FTS5 replay.
- **Control = Agent = User Parity:** Every service registers an `AbilityManifest` over `owod`, automatically exposed to `OwO Mux`, the thin `owo` CLI, and coding agents via `owo mcp` (`owo_<service>_<action>`).
- **Zone B1 Zero-Network Core:** All 9 core workspace daemons and libraries carry zero HTTP/network client or server crates and zero `std::net::` usage, enforced mechanically in CI.

## Products

### `OwO Mux` (`crates/owo-mux`)

120Hz Apple Silicon **Metal GPU** (`MetalSceneRenderer` + `CAMetalLayer`, with CPU `SceneRasterTarget` fallback) multi-agent terminal cockpit:

- **4 Boring Enterprise Palettes:** `slate-dark`, `graphite`, `paper-light`, and `nord-clean` — shipped 100% Boring by default with zero Fun assets on disk.
- **10 Fun Biomes:** Loaded dynamically from runtime packs under `~/.owo/buddy/` (or compiled in with `--features embedded-fun-assets`).
- **Unified Top-5+1 `AgentProfile` Registry:** First-class support for `agy`, `claude`, `codex`, `gemini`, `opencode`, and `aider` (plus `kimi`, `grok`, and `generic_shell`), driving live `CTX`, `5H`, `7D`, and `PACE` telemetry with strict Pillar 6 silent omission when a metric is unavailable.
- **Fast Multi-Session Workflow:** `Tab` session cycling across live `owo-ptyd` PTYs, `⌘M` Monitor / `⌘M ×2` Wire Inspector, headless `--headless` capture/inject parity, and a double-click `OwO Mux.app` macOS bundle (`scripts/package-mux-app.sh`).

### `OwO Buddy` (`crates/owo-buddyd`)

Optional Zone B1 zero-network Fun companion daemon (`service_id = "buddy"`):

- **Local Metal LLM Brain:** Runs quantized **Qwen2.5-1.5B-Instruct** (or `--tiny` **0.5B**) GGUF weights locally on Apple Silicon via `candle` (`scripts/fetch-buddy-model.sh` fetches weights outside Zone B1), with deterministic `Code` and `Off` fallback modes.
- **Live Reactions & Sprites:** Event-driven reactions, scrolling quip bubble, and **16 sprites** following the `owo.sprite.v1` contract. Self-exits to `0 MB` RAM whenever `display.mode == "boring"`.

## Install via Homebrew

```bash
brew tap OwO-Workshop/owo
brew install owo-core
owo doctor --fix
owo daemon install
```

Optional companions:

```bash
# Optional Fun companion daemon (OwO Buddy)
brew install owo-buddy

# Double-click macOS cockpit app (OwO Mux.app)
brew install --cask owo-mux
```

## Workspace Architecture (11 Crates)

| Crate | Role |
|---|---|
| `owod` | Frozen 5-primitive local microkernel (`owod.sock`), `owo.db` config/history, `StateTable`, `EventBus`, `owo-log.db` FTS5 |
| `owo-ctl` | Shared `AF_UNIX` wire codec, `LOCAL_PEERTOKEN` peer verification, `AbilityManifest` DTOs, `SimClock` / `InMemoryTransport` test seams |
| `owo-cli` | Thin `owo` CLI & `owo mcp` bridge (zero `rusqlite`; routes over `owod.sock` + offline `owo doctor` / `owo rollback`) |
| `owo-ptyd` | Headless PTY session host in an independent LaunchAgent domain (`4 MiB` scrollback ring, survives `owod` upgrades) |
| `owo-authd` | Local fleet authentication service (`service_id = "auth"`) |
| `owo-stats` | Tiny (`< 1 MB` RSS) Tier 0 Boring stats card daemon gated on `hw.display_active` (`service_id = "stats"`) |
| `owo-packs` | Palette, biome, and `owo.sprite.v1` pack parser & validator |
| `owo-ssh-bridge` | Signed Zone B2 SSH transport bridge reserved for remote host routing |
| `owo-hw-broker` | Display-blind USB HID/CDC hardware broker, 4-tier surface lease stack, headless capture/inject, and `owo hw sim` (`service_id = "hw"`) |
| `owo-mux` | 120Hz Apple Silicon Metal multi-agent terminal cockpit (`OwO Mux.app`, `service_id = "mux"`) |
| `owo-buddyd` | Optional Zone B1 Fun companion daemon with local Metal `candle` GGUF inference (`service_id = "buddy"`) |

Shared schemas, self-hosted fonts (`0xProto`, `OFL-1.1`), and bundled assets live in [`spec/`](spec/).

## Ecosystem

- [OwO Workshop](https://owoworkshop.dev) — Project home & documentation
- [`OwO-Workshop/owo-speak`](https://github.com/OwO-Workshop/owo-speak) — Native Swift / CoreML / ANE dictation & floating pill (`service_id = "speak"`)
- [`OwO-Workshop/owo-macros`](https://github.com/OwO-Workshop/owo-macros) — Native Swift `CGEventTap` + `hw.input.key` macro router (`service_id = "macros"`)
- [`OwO-Workshop/owo-harness`](https://github.com/OwO-Workshop/owo-harness) — Layer 0 agent harness, rules, skills, and workflow tooling (`service_id = "harness"`)
- [`OwO-Workshop/homebrew-owo`](https://github.com/OwO-Workshop/homebrew-owo) — Homebrew tap and release bottling
- OwO Hardware — coming later (`OwO Pad` & `OwO Terminal` firmware and hardware stack; the host `owo-hw-broker` simulator and lease stack already ship in `owo-core`)

## Governance & Architecture Docs

- [`CHARTER.md`](CHARTER.md) — Canonical specification for the Six Core Tenets, Six Pillars, frozen 5-primitive `owod` microkernel, `64 MiB` `owo-log.db` cap, and repository topology.
- [`docs/adr/metal-gpu-renderer.md`](docs/adr/metal-gpu-renderer.md) — ADR documenting `owo-mux`'s hand-rolled Apple Silicon `MetalSceneRenderer` (`CAMetalLayer` + 4 embedded MSL pipelines + CPU `SceneRasterTarget` fallback).
- [`docs/new-product-guide.md`](docs/new-product-guide.md) — Zero-core-edit integration blueprint (`owo-component.json`, `AbilityManifest`, `owod.sock`, `StateTable`, `owo-log`).
- [`AGENTS.md`](AGENTS.md) — Contributor & agent guardrails, Zone B1 boundaries, and CI gates.

## Development & Verification

```bash
cargo test --workspace
bash scripts/ci.sh
```

`scripts/ci.sh` runs all 8 verification gates (workspace tests, strict clippy, JSON schema & manifest validation, micro-benchmark smoke test, `OwO Mux.app` bundle layout check, `owo-cli` zero-`rusqlite` check, 9-crate Zone B1 zero-network/zero-`std::net::` check, and `ADR-0002` path leak scan).

## License

Apache-2.0 — see [`Cargo.toml`](Cargo.toml).
