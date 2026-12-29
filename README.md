# `owo-core`

Unified Rust Cargo workspace for **The OwO Line v2 ("Playfully Powerful")** — a local-first, zero-telemetry Apple Silicon (`aarch64-apple-darwin`) multi-agent control plane, terminal cockpit, and optional Fun companion.

## Highlights

- **Single `owod` Microkernel (`AF_UNIX` `0600`):** Frozen 5-primitive control plane (`service.*`, `config.*`, `state.*`/`events.*`, `log.*`, `stream.open`) over `~/.owo/global/run/owod.sock` with fail-closed Mach `audit_token_t` peer auth, zero-copy `RawValue` routing, versioned `config_history`, and unified `owo-log.db` FTS5 replay.
- **Control = Agent = User Parity:** Every service registers an `AbilityManifest` over `owod`, automatically exposed to `OwO Mux`, the thin `owo` CLI, and coding agents via `owo mcp` (`owo_<service>_<action>`).
- **Zone B1 Zero-Network Core:** All 9 core workspace daemons and libraries carry zero HTTP/network client or server crates and zero `std::net::` usage, enforced mechanically in CI.

## Products

### `OwO Mux` (`crates/owo-mux`)

120Hz Apple Silicon **Metal GPU** (`MetalSceneRenderer` + `CAMetalLayer`, with CPU `SceneRasterTarget` fallback) multi-agent terminal cockpit:

- **Biome #1 — Minimal / Classic (`minimal`, default):** Ships with 5 selectable color schemes (`slate-dark`, `graphite`, `paper-light`, `nord-clean`, `high-contrast`), a WCAG 2.1 AA Build-Your-Own custom color scheme editor (`display.color_scheme`, `display.custom_palette`), and a live `268×92` System Metrics strip (CPU + P/E split, RAM, SSD, sessions, `⌘M`) backed by `0.0%` idle polling when hidden.
- **10 Habitat Biomes (#2–#11):** Loaded dynamically from runtime packs under `~/.owo/packs/biomes/` and `~/.owo/buddy/`.
- **Unified Top-5+1 `AgentProfile` Registry:** First-class support for `agy`, `claude`, `codex`, `gemini`, `opencode`, and `aider` (plus `kimi`, `grok`, and `generic_shell`), driving live `CTX`, `5H`, `7D`, and `PACE` telemetry with strict Pillar 6 silent omission when a metric is unavailable.
- **Fast Multi-Session Workflow:** `Tab` session cycling across live `owo-ptyd` PTYs, `⌘M` Monitor / `⌘M ×2` Wire Inspector, headless `--headless` capture/inject parity, and a double-click `OwO Mux.app` macOS bundle (`scripts/package-mux-app.sh`).

### `OwO Buddy` (`crates/owo-buddyd`)

Optional Zone B1 zero-network Fun companion daemon (`service_id = "buddy"`):

- **Local Metal LLM Brain:** Runs quantized **Qwen2.5-1.5B-Instruct** (or `--tiny` **0.5B**) GGUF weights locally on Apple Silicon via `candle` (`scripts/fetch-buddy-model.sh` fetches weights outside Zone B1), with deterministic `Code` and `Off` fallback modes.
- **Live Reactions & Sprites:** Event-driven reactions, scrolling quip bubble, and **16 sprites** following the `owo.sprite.v1` contract. Self-exits to `0 MB` RAM whenever Biome #1 (`minimal`) is active or `buddy.enabled == false`.

## Hourly cutting-edge updates

On each development Mac, opt in once to automatically build and restart changed products on the hour. The channel follows the official default branches of Core (including Mux), Speak and Macros. Builds run with your account's privileges. Read [what gets built, when restarts are deferred and how rollback works](docs/cutting-edge-worker.md) before enabling.

Start from a managed development release with a running `owod`, Xcode tools, Rust, Python 3.9+ and an unlocked signing identity. Run from the Core checkout in your logged-in desktop account. For a new signed release staged by `scripts/dev-swap.sh`, omit the build and signing commands and run `bash scripts/install-updater.sh` without arguments.

```sh
cargo build --locked --release -p owo-updater -p owo-cli
bin="${CARGO_TARGET_DIR:-target}/release"
for tool in owo owo-updater; do
  bash scripts/codesign-owo.sh "$bin/$tool"
done
bash scripts/install-updater.sh --from "$bin"
export PATH="${OWO_HOME:-$HOME/.owo}/global/releases/current:$PATH"
owo --discover updater
owo updater status
owo updater enable
```

`scripts/codesign-owo.sh` resolves the signing identity in order `OWO_CODESIGN_IDENTITY` -> `OWO_DEV_CERT` -> `Developer ID Application` -> `Apple Development`, stamps the canonical `--identifier` and unified Dev <-> Prod Designated Requirement (`-r`), and enables Hardened Runtime so macOS TCC and Keychain grants survive rebuilds and Dev <-> Prod transitions. Export `OWO_CODESIGN_IDENTITY` before running `scripts/install-updater.sh` if your Mac signs with `Developer ID Application` (otherwise `install-updater.sh` defaults to `Apple Development`).

Setup keeps the prior release and preserves the existing setting. The initial value of `updater.cutting-edge` is off. The installer records the current tool paths and signing identity for the per-user LaunchAgents. Use `--dry-run` to inspect the jobs without changing anything. The updater reconnects when Control becomes available. Only the updater uses KeepAlive here.

The calendar job runs `owo updater check` at minute zero of every local hour while logged in. Sleeping Macs can receive one delayed invocation on wake. Use that command for an immediate check. It returns while work continues. Read `owo updater status` or `owo --state updater status` for the latest result. The updater switches to its new executable after the worker finishes and carries the result across that handoff. A fresh launch starts with empty run history. A check while disabled or busy is rejected without launching another worker.

Run `owo updater disable` to prevent future checks. It leaves an active update to finish. Agents can use `owo_updater_enable`, `owo_updater_disable`, `owo_updater_status` and `owo_updater_check` through `owo mcp`. Each takes an empty object.

## Discover services and read state

The control layer is the protocol for declarations, requests and results. In OwO, `owod` brokers that protocol. Each service owns its actions and defines the state it publishes. An optional observer (the “brain”) can subscribe to published state, aggregate it and present a shared view. It has no decision-making or command role.

| Human command | Agent tool | Result |
| --- | --- | --- |
| `owo --discover` | `owo_discover` with `{}` | Visible online services and the actions they offer |
| `owo --discover mux` | `owo_discover` with `{"service_id":"mux"}` | Mux action names, parameter and result schemas, state declarations |
| `owo --state mux` | `owo_state` with `{"service_id":"mux"}` | Current published entries, each with its key, payload and update timestamp |
| `owo --state mux KEY` | `owo_state` with `{"service_id":"mux","key":"KEY"}` | One named projection. Replace KEY with a published key |

Both read commands return version 1 JSON. The MCP bridge includes the same object in `structuredContent` and preserves JSON text in `content[0].text`. Discovery reads the current broker registry on every request. Refresh after a service joins, disconnects or changes its contract. Disabled third-party services stay hidden from these reads.

Use the action's `input_schema` to construct parameters. Invoke it with `owo SERVICE ACTION --json '{"limit":3}'` or pass that same argument object to the exact `tool` returned by discovery. The arguments here illustrate an action accepting an integer limit. The owner validates its own parameters. Reads through `state.get` only return published state, so they do not invoke a status command or trigger a state change.

Owners can declare a payload schema for each published key in the existing manifest extension map. For example, a product publishing a `progress` key can include the following fragment in its `abilities` object.

```json
{
  "state_schemas": {
    "progress": {
      "type": "object",
      "properties": {"count": {"type": "integer"}},
      "required": ["count"]
    }
  }
}
```

A missing state declaration produces `state_schemas: null`. For action results, only explicit object schemas appear in MCP `outputSchema`. Missing or incompatible declarations appear as `output_schema: null` in discovery. An empty `entries` array means the requested observation is unknown. A published `updated_at_unix_ms` marks the observation time. It cannot establish process liveness. Check for an absent service or tool error before interpreting a response.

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
| `owo-stats` | Tiny (`< 1 MB` RSS) Tier 0 System Metrics fallback card daemon gated on `hw.display_active` (`service_id = "stats"`) |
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
