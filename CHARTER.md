# The OwO Line v2 — Master Charter ("Playfully Powerful")

This charter is the single enforceable specification for **`OwO-Workshop/owo-core`** and **The OwO Line v2**. If a local doc or shortcut conflicts with this charter, this charter wins.

> **Headline:** **Playfully Powerful** — serious Apple Silicon engineering underneath, zero-friction delight on top.

---

## 1. Six Core Tenets

> **Single Canonical Source:** This section is the sole enforceable list of The OwO Line v2's **Six Core Tenets**; the local-first, Apple Silicon, FOSS, parity, and UX guarantees are enforced across §§1–2 below.

1. **One Control Plane, One Interface (Control = Agent = User Parity):** Every capability routes through `owod` (`owo-ctl` over `0600` `AF_UNIX`) and is equally reachable by UI (`OwO Mux`), CLI (`owo`), and coding agents (`owo mcp`).
2. **Playfully Powerful (Unified Biomes, Display-Blind Core):** Core daemons are 100% display-blind. Minimal/Classic is **Biome #1** (`display.biome = "minimal"`) alongside the 10 pixel biomes (#2–#11), pairing selectable presets and WCAG-AA validated custom color schemes (`display.color_scheme`, `display.custom_palette`) with a live `268×92` System Metrics strip (default `buddy.enabled = false`) via standard `config.*` keys.
3. **Zero-Friction, Self-Healing Local Software:** Every product "Just Works" out of the box with prefix-relative `owo-component.json` manifests, transparent cold-start, and 3-part plain-English errors (`Error` / `Cause` / `Fix`).
4. **Fail-Closed Host Security, 100% Permissive v2.0 Owner Control:** Host boundaries (Zone B1 zero-network, `0600`/`0700` permissions, `LOCAL_PEERTOKEN` Mach `audit_token_t`) fail closed; the verified local machine owner has unrestricted control by default in v2.0.
5. **Reversible by Default:** Every config write is versioned from Genesis (`config_history`), and every control-plane action is recorded for `< 1 ms` deterministic replay (`⌘M` Wire Inspector).
6. **HFT-Grade Apple Silicon Craft:** Engineered for `aarch64-apple-darwin` with zero-allocation steady-state hot paths, zero-copy binary streams, and `0.0%` idle daemon CPU.

---

## 2. The Six Non-Negotiable Pillars

1. **Pillar 1 — Free & Open Source Forever:** Zero telemetry, zero analytics, zero phone-home, zero SaaS/account walls, OSI-approved licenses (`Apache-2.0` / `MIT`), no CLA, zero vendor or coding-agent lock-in.
2. **Pillar 2 — Security-Focused to a Fault (Zone B1 Zero-Network):** Core binaries (`owod`, `owo-ctl`, `owo-buddyd`, `owo-hw-broker`, `owo-mux`) MUST carry **zero** HTTP/network client or server crates (`reqwest`, `hyper`, `ureq`) and zero network entitlements. All local IPC uses `0600` `AF_UNIX` with fail-closed `getpeereid` + `LOCAL_PEERPID` + `LOCAL_PEERTOKEN` (`audit_token_t`) verification. Zero personal or machine paths (`ADR-0002`) in tracked or generated files.
3. **Pillar 3 — Apple Silicon M-Series Only (`aarch64-apple-darwin`) + Max Performance:** Native Apple Silicon Metal (`MetalSceneRenderer` + `CAMetalLayer`; see [`docs/adr/metal-gpu-renderer.md`](docs/adr/metal-gpu-renderer.md)), Unified Memory zero-copy, CoreML/ANE, and benchmark-gated `aarch64` NEON / `core::arch::asm!` backed by safe Rust reference implementations and equivalence tests.
4. **Pillar 4 — Dogfooding via `OwO Harness`:** Test-first development (Unit -> Integration -> Sim/Soak -> Agent Fuzzing -> [OwO Control parity](spec/control-parity/README.md)), clean-slate discipline, and evidence-backed completion.
5. **Pillar 5 — Mandatory MCP & 100% Agent-User Action Parity:** Every product exposes an `AbilityManifest` over `owod` -> `owo mcp` (`owo_<service>_<action>`). Zero GUI-only backdoors.
6. **Pillar 6 — UX First & "Just Works":** Figma-First governance, zero manual setup tax, self-healing `owo doctor --fix`, and zero dead-end errors.

---

## 3. Frozen 5-Primitive Microkernel (`owod`)

`owod` is strictly frozen at **5 kernel verb families** (zero 6th kernel verb; zero HTTP/WebView proxy; `owod.sock` only):

| Namespace | Kernel Responsibility |
|---|---|
| `service.*` | `register`, `discover` (`AbilityManifest`), `call` (with `call_stack` cycle guard & `deadline_unix_ms`), lifecycle, `component.rescan`. |
| `config.*` | `schema`, `get`, `set`, `reload`, `export`, `import_batch`. Single writer for `owo.db` `config_kv` + `config_history`, persisted `config_rev: u64`, `origin_client_id` echo suppression. |
| `state.*` / `events.*` | Retained `StateTable` (`publish`/`get`/`watch`) + `EventBus` (`emit`/`subscribe`) with `EVFILT_PROC` auto-cleanup, `hub_epoch`, and monotonic `seq: u64` replay. |
| `log.*` | `emit` (`notify` hot path), `query` (SQLite FTS5), `subscribe` (drop-oldest rings with `log.lagged`) into `owo-log.db`. |
| `stream.open` | Out-of-band 1-FD binary handoff (`fd` via `SCM_RIGHTS`: `socket` \| `shm` \| `blob`) or `inband` only (**zero** `direct_socket_path` / `unix_path`). `owod` brokers auth and exits the data path (`0%` hub CPU). |

- **Functional State Ownership (Read-Only Projections, Actions-Only Mutation):** Each program decides which read-only state projections to publish to `StateTable` (`state.publish`) — exposing any information other programs, UIs, CLI commands, or agents would want to know. Published state is strictly **immutable** to `owod` and every other caller (`state.get` / `state.watch` read-only; cross-owner `state.publish` fails closed with `FORBIDDEN`). The **only** way to change a program's state is invoking an action declared in its `AbilityManifest` via `service.call` (`action(state, input) -> (next_state, effects)`), after which the owning program publishes the new immutable snapshot.
- **Thin `owo` CLI (`crates/owo-cli`):** Strictly forbidden from importing `rusqlite` or opening `owo.db` directly. Routes 95% of commands over `owod.sock`.
- **First-Party Services:** `owo-ptyd` (Option A headless PTY host in an independent LaunchAgent domain), `owo-authd` (fleet auth), `owo-buddyd` (`service_id = "buddy"`, optional Helper/Buddy daemon available in every biome including minimal clean biomes with lazy `0 MB` GGUF residency), and `owo-hw-broker` (`service_id = "hw"`, `VID 0x1209` / `VID 0x303A`) register via `service.register` + `AbilityManifest`.

---

## 4. Single-Root Data Layout (`~/.owo/`, `0700`)

All OwO Line user data, databases, packs, plugins, sockets, and harness state live under one root (`~/.owo/` / `$OWO_HOME`, mode `0700`) partitioned strictly into **Global**, optional **Buddy**, and **Products**:

```text
~/.owo/                                 (0700 — single master root / $OWO_HOME)
├── global/                             (core control plane & shared UI data)
│   ├── db/
│   │   ├── owo.db                      (0600 — config_kv, config_history, components, hosts, workspaces; fullfsync=ON)
│   │   └── owo-log.db                  (0600 — unified FTS5 log bus & deterministic wire replay; 64 MiB cap)
│   ├── palettes/                       (User-saved Biome #1 color schemes — validated fail-closed for WCAG AA)
│   ├── components/                     (Drop-in prefix-relative owo-component.json manifests)
│   ├── captures/                       (0700 — atomic 0600 headless PNG screenshots; kept outside volatile run/)
│   ├── run/                            (0700 — owod.sock only, zero side sockets; DARWIN_USER_TEMP_DIR fallback if >103B)
│   └── releases/                       (Verify-before-touch atomic upgrade staging & rollback roots)
├── buddy/                              (optional Buddy & Habitat pack root — absent in minimal installs)
│   ├── buddy.db                        (0600 WAL — buddy state, soft-floor Tamagotchi care, unlocks, mini-game scores)
│   ├── models/                         (Optional local LLM weights for LocalLlm BuddyBrain)
│   ├── global/
│   │   ├── buddies/                    (Per-buddy folders: <id>/buddy.json + owo.sprite.v1 strips)
│   │   ├── gear/                       (Open-slug equippable gear packs)
│   │   ├── audio/                      (Opt-in WAV/Opus OGG cues & tones.json)
│   │   └── minigames/                  (Declarative JSON FSM & post-v2 wasmi mini-game packs)
│   └── products/
│       ├── mux/                        (Habitat biome packs & ornaments for OwO Mux)
│       ├── speak/                      (Visual skin packs for OwO Speak)
│       └── hardware/                   (Visual sprite/biome packs for OwO Hardware)
└── products/                           (per-product 0600/0700 private state & data)
    ├── ptyd/
    ├── authd/
    ├── mux/
    ├── speak/
    ├── hardware/
    ├── macros/
    └── harness/
```

---

## 5. Unified Biome Model (Biome #1 Minimal + Biomes #2–#11), Option A `owo-buddy` Plugin & Unified Packs

- **Display-Blind Control Plane (Unified `display.biome` + `display.color_scheme` + `display.custom_palette`):** `owod` and `owo-ctl` have **zero** visual tables (`global_visual`, `boring_palettes`, `fun_biomes`) and **zero** `theme.set` / `visual.*` RPCs. Canonical display preferences are generic versioned `config_kv` keys:
  - `display.biome` (default `"minimal"`, Biome #1; stands alongside the 10 pixel biomes #2–#11 and open-slug custom biome packs — zero Fun vs. Boring mode split);
  - `display.color_scheme` (default `"slate-dark"` — built-in Biome #1 presets `slate-dark`, `graphite`, `paper-light`, `nord-clean`, `high-contrast`, user palettes under `~/.owo/global/palettes/<id>.json`, or `"custom"`);
  - `display.custom_palette` (optional JSON token override object for Biome #1's "Build Your Own" color scheme, validated fail-closed via `owo-packs` for strict CSS color syntax and WCAG AA `>= 4.5:1` contrast before mutating `config_kv` or `config_rev`);
  - `buddy.enabled` (default `false`), `buddy.brain`, and `display.audio`.
  World (`display.biome`), Biome #1 Color Scheme (`display.color_scheme` / `display.custom_palette`), and Actor (`buddy.enabled`) remain independently composable across all biomes.
- **Biome #1 Default & Option A `owo-buddy` Plugin:** Base OwO (`OwO Mux`, `OwO Speak`, `OwO Macros`, `OwO Hardware`) boots on **Biome #1** (`display.biome = "minimal"`, `display.color_scheme = "slate-dark"`, `buddy.enabled = false`) with **`0` pixel sprites or audio required on disk** and renders a live **System Metrics strip** (CPU/RAM/SSD/sessions, clicking opens `⌘M`, `0.0%` idle CPU when hidden/paused) inside the exact `268×92` left-rail slot (`STATUS_STRIP_HEIGHT = 92.0`). `owo-buddy` (`service_id = "buddy"`, optional `owo-component.json` plugin with a `BuddyBrain` trait: `Code` \| `LocalLlm` \| `Off`) owns all Buddy logic and packs under `~/.owo/buddy/` and serves as a Helper brain regardless of active biome (including Biome #1). `owo-buddyd` enforces **lazy `0 MB` GGUF weight loading**: model weights stay unloaded at `0 MB` until `LocalLlm` inference is actually invoked and are evicted under macOS memory pressure.
- **Strict 1-Manifest Buddy Isolation:** Strictly **1 `buddy.json` per buddy** (with optional `voice_prompt` for `LocalLlm`); zero cross-buddy borrowing and zero overlay folders.
- **Unified `owo.sprite.v1` Asset Contract, Props, Care & Tiered Mini-Games:**
  - All animated packs follow the unified **`owo.sprite.v1`** contract (PNG-32 sprite strips + JSON metadata, open slugs retiring closed 8-item gear enums and the 2-color cap), with debounced `FSEvents` Last-Known-Good (LKG) hot-reload.
  - Declarative JSON FSM props drive world motion (`z-index: 25` frame ornaments remain strictly `pointer-events: none`), paired with a non-punishing soft-floor Tamagotchi care seam.
  - Mini-games follow a strict 3-tier ladder: declarative **JSON FSM** -> compiled Rust **`MiniGame` trait** -> post-v2 pure-Rust no-IO **`wasmi`** (`0` WASI imports + Closed Output Firewall). Strictly **no Lua or JS** runtimes.
- **Opt-In Cross-Surface Audio:** `display.audio = false` by default; supports 16-bit mono 22.05 kHz WAV + Opus OGG + `tones.json` through a ~180 LOC CoreAudio `AudioQueue` engine that is created only when `display.audio == true` and disposed whenever `display.audio == false` for `0%` idle CPU regardless of biome. Fail-closed **`OwO Speak` `Listening` hard-mute** silences audio across both `OwO Mux` and `OwO Hardware`.

---

## 6. Dumb Hardware (`owo-hw-broker`), `OwO Macros` & Zero-Cycle Control Plane

- **100% Through `owod` (`owo-control`):** Every hardware, macro, and Buddy interaction routes strictly through `owod` — **zero direct daemon-to-daemon side channels**.
- **Dumb, Display-Blind `owo-hw-broker` (`service_id = "hw"`):** Completely buddy-blind and `display.mode`-blind, running independent USB actors:
  - **`OwO Pad`:** RP2040 QMK/Vial HID (`VID 0x1209`), works standalone with `0` Terminals attached, and falls back automatically to standard USB HID keyboard mode whenever the `owo-hw-broker` heartbeat is absent.
  - **`OwO Terminal`:** ESP32-S3 CDC (`VID 0x303A`, `250 ms` USB settle) with a BLAKE3 PSRAM asset cache and `< 2 KB` COBS `DrawCmd` frames sustaining `30–60 fps`.
- **Generic 4-Tier Priority Surface Lease Stack:** `3: overlay` (`TTL <= 60 s` + `Mute`) > `2: interactive` > `1: ambient` > `0: fallback` (`< 1 MB` `owo-stats`), with shadow-buffer `0-RTT` resume on release and `EVFILT_PROC` auto-release on owner exit.
- **`OwO Macros` Input Pipeline:** Intercepts all `hw.input.key` events plus `CGEventTap` host hotkeys with a per-key capability mask (`3-key chord <= 60 ms`, `double-tap <= 280 ms`, `hold >= 600 ms`) and an auto-activated `minigame` context layer (`0 ms` down lag, `EVFILT_PROC` auto-pop when the active mini-game exits).
- **Observation vs. Control Split & 4 Infinite-Loop Guardrails:** Split passive **Observation** (`log.emit("macro.fired")` -> `log.subscribe` for passive Buddy cheers/XP) from active **Control** (`service.call("buddy", ...)` within `< 150 µs` p99 for `minigame_start` / `minigame_input`), enforced by 4 fail-closed loop guardrails:
  1. `hw.draw` never emits `hw.input`;
  2. Self-log suppression on `log.subscribe`;
  3. `CodeBrain` wildcard match returns `None`;
  4. `reaction_depth == 0` with `ErrorCode::CycleDetected` rejection.

---

## 7. Versioned Configs, HFT Hot Path & `⌘M` Wire Inspector

- **Versioned Configs from Genesis (`config_history`):** Every `config.set` / `config.import_batch` atomically increments `config_rev` and records `(rev, key, old_val, new_val, actor_id, batch_id, tag, ts)` — powering `owo config history`, `owo config tag`, `owo config undo`, `owo config rollback`, and `owo undo --agent <id>`.
- **HFT `&RawValue` + `notify` `log.emit`:** Hot-path RPC dispatch uses zero-copy `serde_json::value::RawValue` framing and non-blocking `notify` `log.emit` into a bounded lock-free MPSC ring (`50 ms` batched SQLite WAL flush). Apple Silicon latency budgets: `< 50 µs` p50 / `< 150 µs` p99 cached control RPC, `< 20 µs` p99 `log.emit`, `< 300 µs` p99 `stream.open` data plane, `0.0%` idle `owod` CPU.
- **Deterministic Wire Replay & `⌘M` / `⌘M ×2`:** `⌘M` opens the Monitor overlay; `⌘M ×2` opens the live Wire Inspector backed by the same pure `step(state, event)` reducer as `owo replay`.
- **First-Class Atomic Upgrades & Backup/Restore:** `owo backup` / `owo restore` and verify-before-touch atomic upgrades broadcast `hub.draining` with `launchd` bound-FD handoff and `{ hub_epoch, since_seq }` resync so live `owo-ptyd` PTYs and `stream.open` streams never drop.

---

## 8. Figma-First UI Governance & Variant #16 North Star

- **Visual & UX North Star:** Interactive Prototype Variant `#16` (`?variant=16`) is the locked visual and UX North Star; keep referring back to Variant `#16` alongside the canonical Figma model so Figma and implementation never drift from it.
- **Canonical Figma Master File:** `bf6tRtZXkCbFK4kNMfH9gc` (`OwO Line v2` Master Design System).
- Every UI token, layout, chrome change, and buddy/icon asset is verified against Variant `#16` and Figma `bf6tRtZXkCbFK4kNMfH9gc` before implementation in `crates/owo-mux` or `spec/`.
- All bundled typography (`spec/fonts/0xProto-*.ttf`, `OFL-1.1`) and buddy assets (`spec/buddies/manifest.json`) are 100% self-hosted with zero external URLs.

---

## 9. Headless Render, UI Input, Screenshot & Virtual Hardware Simulator Seam (`RenderTarget` + `Clock` + `InputInjector`)

- **Three-Adapter Render Seam (Zero 6th Kernel Verb, Zero Screen Recording TCC):** Every native visual surface (`OwO Mux`, `OwO Speak`, `OwO Hardware` OLED) renders from the exact same pure state and layout engine behind one internal `RenderTarget` seam:
  - **Adapter A (Live Display):** `NSWindow`/`CAMetalLayer` (`OwO Mux`), floating `NSPanel` (`OwO Speak`), USB CDC `VID 0x303A` AMOLED (`OwO Hardware`).
  - **Adapter B (Headless Offscreen Capture):** `--headless` (`NSApplicationActivationPolicyProhibited`, zero focus steal) offscreen `MTLTexture` → PNG (`OwO Mux`), SwiftUI `ImageRenderer`/offscreen Metal → PNG (`OwO Speak`), software RGB565 `600×450` framebuffer → PNG (`OwO Hardware` headless CI via `--virtual-pad --virtual-terminal`).
  - **Adapter C (Live Interactive Virtual Hardware Simulator Window — `owo hw sim`):** Renders the exact `600×450` RGB565 screen plus 3 clickable `OwO Pad` keys (`k1`, `k2`, `k3`) wired strictly through `owod`, sharing the exact software RGB565 rasterizer and `hw.inject`/`hw.capture` parity with headless CI (`--virtual-pad --virtual-terminal`) so humans, CLI, and agents can drive and watch hardware interactively before physical hardware arrives.
- **Standard Control-Plane Abilities (`service.call` + `owo` CLI + `owo mcp`):** `owod` remains 100% display-blind; each visual surface registers `<surface>.capture` (`mux.capture`, `speak.capture`, `hw.capture` + thin `owo capture <mux|speak|hw|all>` CLI route) and strictly **in-process** `<surface>.inject` + deterministic `Clock` (`advance_ms`).
- **Full "Agent = Human" In-Process UI Input (`InputEvent[]`, Zero OS-Global Click Synthesis):** `<surface>.inject` accepts batchable `InputEvent` sequences routed directly through each surface's real hit-tester and keyboard/gesture state machine in logical `1440×900` coordinates matching `layout_rects`: full keyboard parity (`key_down`/`key_up`, `key_tap` single & double-tap chords such as `⌘K`, `⌘K ×2`, `⌘M ×2`, `⌘← ×2`, `key_hold` for 1.6s hold-`Esc`, UTF-8/IME `text`), full pointer/drop parity (`pointer_click(x, y)`, `pointer_down`/`move`/`up`, `pointer_hold(x, y, duration_ms)`, `scroll(x, y, dx, dy)`, `drop_files(x, y, paths[])`, optional semantic `target_id` resolved through the same hit-tester), WAV fixtures (`Speak`), synthetic hotkeys (`Macros`), and `advance_ms` clock steps (`<=300ms` double-taps, `1.6s` hold-to-delete). Never posts OS-global `CGEvent` clicks or keystrokes to other macOS apps (zero Accessibility TCC escalation).
- **Fail-Closed Capture Staging, Validation & Promotion (`owo-ctl` + `OwoKit` + RuneLite Java):** Every product-surface `<surface>.capture` / `<surface>.screenshot` (`Mux`, `Speak`, `Frame`, `Print`, `OSRS`, `Macros`) follows one unified three-step policy (`owo-hw-broker` `hw.capture` stays scoped to its hardware framebuffer writer until migrated separately):
  1. **Stage:** Allocate and write raw capture output strictly inside `~/.owo/global/captures/` (`0700` dir, `O_NOFOLLOW`, `0600` atomic temp+rename, kept outside volatile `run/`). Sandboxed and Java writers (including RuneLite `ScreenshotCaptureHandler`) stay permanently jailed to `~/.owo/global/captures/`.
  2. **Validate:** Verify a regular non-symlink `0600` file `<= 16 MiB` with valid PNG magic, unique 13-byte `IHDR`, chunk CRC-32, `IDAT`, zero-length `IEND`, and compute SHA-256.
  3. **Promote:** When a caller supplies an external `--out` path outside `~/.owo/global/captures/`, validate it upfront before rendering or staging (absolute `.png`, no `.`/`..`, no target or ancestor symlinks outside macOS top-level `/tmp`/`/var`, non-world-writable parent), atomically promote `0600` via dirfd-pinned `renameat` (or dirfd `0600` temp+rename on `EXDEV`), and remove the staging file on completion or error. Unsafe `--out` paths fail closed without creating or modifying the target.
  `<surface>.capture` returns `{ png_path, width, height, scale, sha256, skin, display_mode, chrome_style?, slot_mode?, color_scheme?, render_ms, layout_rects? }` — exposing canonical `chrome_style` (`"minimal"` \| `"pixel"`), `slot_mode` (`"metrics"` \| `"habitat"`), and `color_scheme` while retaining `display_mode` as a deprecated wire-compatibility alias (`"boring"` for `minimal`, `"fun"` for `pixel`) — so CI and coding agents mechanically enforce the Strict Layout Invariant (`26px` pills, `62px` tiles, `268×92` left-rail slot, identical hit-targets across Biome #1 and Habitat Biomes #2–#11) alongside Figma pixel diffs.
- **Wave 3 Risk Gate (Resolved):** `crates/owo-mux` ships a hand-rolled Apple Silicon `MetalSceneRenderer` (`CAMetalLayer` + offscreen `MTLTexture` + CPU `SceneRasterTarget` fallback, zero `gpui` dependency; see [`docs/adr/metal-gpu-renderer.md`](docs/adr/metal-gpu-renderer.md)) verifying zero-window readback on local Apple Silicon and macOS CI runners.

---

## 10. 10-Agent System Hardening & Zero-Core-Edit New-Product Base

1. **Zero-Core-Edit New Products (`owo-component.json` + `AbilityManifest`):** Adding any parked or third-party product requires zero edits to core (`owod`, `owo` CLI, `owo-mux`, `owo-macros`). `owo-component.json` declares prefix-relative `launch`, `storage.sqlite_dbs[]`, `doctor`, and `icon_rel`. `AbilityManifest` declares `StateTable`-triggered `macro_layers[]`, dynamic `surfaces[]` (auto-wiring `owo capture`), `x-owo-scope` / `x-owo-widget` settings hints, and `#[serde(flatten)] extra` forward-tolerance across schemas, while banning `_` in `service_id` to prevent MCP namespace collisions.
2. **Strict `owod`-Only Routing:** All daemons connect outbound-only to `~/.owo/global/run/owod.sock` with **zero side sockets**. `stream.open` negotiates `fd` (`SCM_RIGHTS`) or `inband` only (zero `direct_socket_path` / `unix_path`). `owo-buddyd` is the sole `FSEvents` pack watcher (publishing monotonic `pack_rev`), and offline `owo rollback` lives in `owo-cli` bootstrap so recovery works even if `owod` cannot boot.
3. **Zero-Bricking Multi-DB Rollback:** Before any schema migration, each DB owner creates an atomic `VACUUM INTO <db>.pre-v<N>.bak` snapshot and updates `db-versions.json`. Offline `rusqlite`-free `owo rollback` validates SQLite header bytes `[60..64]` (`user_version`) directly before atomically restoring pre-migration snapshots.
4. **Future Remote Products:** Reserve optional `host_id` across service, state, and artifact routing schemas (defaulting to local host) and isolate remote transport behind a signed Zone B2 `libexec/owo-ssh-bridge`.
5. **Sleep/Wake & Hung-Daemon Resilience:** Store screenshots in `~/.owo/global/captures/` outside volatile `run/`. Drive timers from monotonic `CLOCK_UPTIME_RAW` with a `3s` wake grace window, `1.5s` boot-reconcile window, and `launchd` socket handoff via `from_launchd_fd()`. Enforce renewable `ttl_ms` leases on Tiers `1..3` and `macro_layers`, on-demand `2s` hung-daemon eviction, and `(owner_pid, pidversion)` ownership stamping to defeat PID reuse.
6. **Security, Atomic Undo & 30-Day Battery Ceilings:**
   - **Atomic Config & Secrets:** Multi-key atomic `config.set` (`batch_id`), conflict-safe `owo config undo`, and fail-closed rejection of raw secret values on `secret`-typed keys.
   - **Plugin & Peer Hardening:** Sanitize third-party `AbilityManifest` tools/descriptions in `owo mcp`, require explicit `owo plugin enable` activation, stage hot-reloaded packs in `mkdtemp` before atomic swap, and handle cold `launchd` `pid == 1` activation cleanly in `peer.rs`.
   - **30-Day Resource & Battery Ceilings:** Cap `owo-log.db` at `64 MiB` (`DEFAULT_LOG_DB_MAX_BYTES = 64 * 1024 * 1024` in `crates/owod/src/log_store.rs`) with incremental vacuum, per-session PTY scrollback ring at `4 MiB`, and `OwO Mux` `AtlasCache` LRU at `64 MiB`; gate `owo-stats` sampling on `hw.display_active`; default `ping_interval_ms = 0` for macOS App Nap compatibility.

---

## 11. Workspace & Repository Topology

`OwO-Workshop/owo-core` consolidates the retired 8-repo core split (`owo-spec`, `owo-control`, `owo-mux`) into a single unified Rust Cargo workspace (`Cargo.toml`) alongside dedicated satellite repos:

| Repo / Scope | Contents / Role |
|---|---|
| `OwO-Workshop/owo-core` (`Cargo.toml`) | Unified monorepo: workspace crates (`owo-ctl`, `owo-packs`, `owod`, `owo-cli`, `owo-ptyd`, `owo-authd`, `owo-buddyd`, `owo-hw-broker` [`service_id = "hw"`], `owo-stats`, `owo-mux`, `owo-ssh-bridge`), `apps/{owo-print,owo-osrs}`, `swift/{owo-macros,owo-speak,owo-frame}`, plus `spec/` schemas, fonts, and assets. Shared `.app` packaging, inside-out signing, and Zone-B1 verification live in `scripts/owo_packaging/`. |
| OwO Hardware *(paused — post-MVP)* | `OwO Pad` (`RP2040`, `VID 0x1209`) & `OwO Terminal` (`ESP32-S3`, `VID 0x303A`) firmware, CAD/ECAD, and hardware tooling (host broker `owo-hw-broker` with `service_id = "hw"` ships in `owo-core`). |
| `OwO-Workshop/owo-harness` | Layer 0 agent harness, rules, skills, and workflow tooling (`service_id = "harness"`). |
| `OwO-Workshop/homebrew-owo` | Homebrew tap and release bottling for The OwO Line v2. |
