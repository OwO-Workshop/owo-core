# Agent Guide — `OwO-Workshop/owo-core`

This repository is the unified Rust Cargo workspace for **The OwO Line v2 ("Playfully Powerful")**.

## Before Making Any Change

1. Read [`CHARTER.md`](CHARTER.md) (Tenets, Six Pillars, 5-Primitive Microkernel, `~/.owo/` layout, HFT budgets, and unified Biome #1 Minimal + Habitat Biomes with display-blind `owod`/`owo-ctl`).
2. **Figma-First Rule:** Consult Figma Master File `bf6tRtZXkCbFK4kNMfH9gc` before changing any UI token, chrome, layout, icon, or buddy asset in `crates/owo-mux` or `spec/`.
3. **Zero Personal/Machine Paths (`ADR-0002`):** Never commit personal usernames, home directory paths, volume paths, or hardcoded package-manager prefixes into any tracked file.
4. **Hard Architecture Boundaries:**
   - `crates/owo-cli` MUST have **zero `rusqlite` dependency** (thin RPC wrapper over `owod.sock`).
   - Zone B1 core crates (`crates/owod`, `crates/owo-ctl`, `crates/owo-packs`, `crates/owo-buddyd`, `crates/owo-hw-broker`, `crates/owo-stats`, `crates/owo-mux`, `crates/owo-authd`, `crates/owo-ptyd`, `crates/owo-ghostty-vt` — 10 crates) plus Zone B1 app `apps/owo-osrs` (`owo-osrsd` + RuneLite plugin) MUST have **zero HTTP/network crates** (`reqwest`, `hyper`, `ureq`, `surf`, `isahc`, `awc`) and **zero `std::net::`** usage.
   - Keep `unwrap_used = "deny"`, `expect_used = "deny"`, and `panic = "deny"` clean across the workspace.

## Verification

Stage the pinned static `libghostty-vt` archive once per machine (offline Zone B1 prerequisite — `build.rs` never touches the network), then run the full local gate before opening or merging any PR:

```bash
bash scripts/fetch-libghostty-vt.sh
cargo test --workspace
bash scripts/ci.sh
```

`scripts/ci.sh` enforces all **8 gates**: workspace tests (`--locked --all-features`), `cargo clippy --workspace --locked --all-targets --all-features -- -D warnings`, schema & component manifest validation (`scripts/validate-schemas.py`), micro-benchmark smoke gate (`buddy_sprites_bench --test`), `.app` bundle layout checks for Mux, Buddy, Print, OSRS, Macros, Frame, and Speak (`python3 -B scripts/package-owo.py package --product <id> --check --no-sign`), the `owo-cli` zero-`rusqlite` boundary check, the 10-crate Zone B1 zero-network/zero-`std::net::` check plus `owo-osrsd`, and the `ADR-0002` path leak check.

## Tier 5 — OwO Control parity

Preserve unit, integration, sim/soak and agent fuzzing. Apply the [parity contract](spec/control-parity/README.md) to every new or changed product and human action, including UI-only changes. Update the inventory, exercise the human entry, CLI and MCP via the same owner through `owod`, and provide replayable evidence in the ticket and PR. Keep the parity debt list monotonically shrinking and disjoint from executable `CASES`. Missing or blocked coverage must stay visible.

## Ticket runbook

- Merge level: Free rein. Agents may merge after reviews and checks pass (`RULE-013`).
- Deploy: no deploy. Merging to `main` ships nothing on its own; releases are bottled separately via `OwO-Workshop/homebrew-owo`.
- Merge deploys: no.
- Autonomous deploy: no.
- Deploy window and freeze: none.

