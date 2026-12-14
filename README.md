# `owo-core-v2`

Unified Rust Cargo workspace for **The OwO Line v2 ("Playfully Powerful")**, consolidating the retired 8-repo core split (`owo-spec`, `owo-control`, `owo-mux`) into one repository (`Cargo.toml`).

## Governance & Architecture Docs

- [`CHARTER.md`](CHARTER.md) — Single canonical source of the **Six Core Tenets** (superseding exploratory drafts in `v2-master.md`), Six Pillars, frozen 5-primitive `owod` microkernel, `64 MiB` `owo-log.db` cap, and `§11` topology.
- [`docs/adr/metal-gpu-renderer.md`](docs/adr/metal-gpu-renderer.md) — ADR documenting `owo-mux`'s hand-rolled Apple Silicon `MetalSceneRenderer` (`CAMetalLayer` + 4 embedded MSL pipelines + CPU `SceneRasterTarget` fallback, zero `gpui` dependency).
- [`docs/new-product-guide.md`](docs/new-product-guide.md) — Zero-core-edit integration blueprint (`owo-component.json`, `AbilityManifest`, `owod.sock`, `StateTable`, `owo-log`).

## Workspace & Satellite Topology

| Scope | Crates / Role |
|---|---|
| **Core Workspace** (`Cargo.toml`) | `owo-ctl`, `owo-packs`, `owod`, `owo-cli`, `owo-ptyd`, `owo-authd`, `owo-buddyd`, `owo-hw-broker` (`service_id = "hw"`), `owo-stats`, `owo-mux`, `owo-ssh-bridge` + `spec/` |
| `OwO-Workshop/owo-speak-v2` | Native Swift / CoreML / ANE dictation & floating pill (`service_id = "speak"`) |
| `OwO-Workshop/owo-hardware-v2` | `OwO Pad` (`RP2040`) & `OwO Terminal` (`ESP32-S3`) firmware & hardware stack |
| `OwO-Workshop/owo-macros-v2` | Native Swift `CGEventTap` + `hw.input.key` macro router (`service_id = "macros"`) |
| `OwO-Workshop/owo-harness-v2` | Layer 0 agent harness, rules, skills, and workflow tooling (`service_id = "harness"`) |
| `OwO-Workshop/homebrew-owo-v2` | Homebrew tap and release bottling |

## Verification

```bash
cargo test --workspace
bash scripts/ci.sh
```
