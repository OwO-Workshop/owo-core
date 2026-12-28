# New-Product Integration Guide (Zero-Core-Edit v2)

This guide is the engineering blueprint for adding a parked or third-party product to **The OwO Line v2 ("Playfully Powerful")** with **zero edits to core** (`owod`, `owo-cli`, `owo-mux`, `owo-macros`).

It derives from [`CHARTER.md`](../CHARTER.md) (including v2 §9–§10 extensions), [`AGENTS.md`](../AGENTS.md), [`scripts/ci.sh`](../scripts/ci.sh), and the [`owo-ctl`](../crates/owo-ctl/src/lib.rs) protocol contract. If anything here conflicts with `CHARTER.md`, `CHARTER.md` wins.

---

## Core Design Principles

1. **Zero-Core-Edit Extensibility:** Drop in a product manifest and register an `AbilityManifest` over `owod.sock`. Core binaries never add product-specific `match` arms, CLI subcommands, UI panels, or database schemas.
2. **Control = Agent = User Parity:** Every capability routes through `owod` and is automatically reachable via UI (`OwO Mux`), CLI (`owo`), and MCP (`owo mcp` as `owo_<service>_<action>`). Zero GUI-only backdoors.
3. **Display-Blind Product Logic:** Core daemons never read or branch on biomes (`display.biome`), `buddy.enabled`, or `owo-buddyd`. Visual skins live strictly in the display layer and optional `~/.owo/buddy/`.
4. **Fail-Closed Host Security (Zone B1):** Core and Zone B1 product binaries carry zero HTTP/network crates, communicate exclusively over `0600` `AF_UNIX` (`owod.sock`), verify peer credentials via kernel audit tokens, and never leak personal or machine paths (`ADR-0002`).
5. **Single-Root Data Layout (`~/.owo/`, `0700`):** All runtime sockets, manifests, databases, and captures live under `$OWO_HOME` (`~/.owo/`), with product-private state isolated under `~/.owo/products/<service_id>/` (`0700` dirs, `0600` files).

---

## Workspace & Satellite Repository Topology

`OwO-Workshop/owo-core` consolidates the retired 8-repo core split (`owo-spec`, `owo-control`, `owo-mux`) into a single Rust Cargo workspace (`Cargo.toml`):

| Scope | Crates / Role |
|---|---|
| `OwO-Workshop/owo-core` | 11 workspace crates (`owo-ctl`, `owo-packs`, `owod`, `owo-cli`, `owo-ptyd`, `owo-authd`, `owo-buddyd`, `owo-hw-broker` [`service_id = "hw"`], `owo-stats`, `owo-mux`, `owo-ssh-bridge`) + `spec/` schemas & assets |
| `OwO-Workshop/owo-speak` | Native Swift / CoreML / ANE dictation & floating `NSPanel` pill (`service_id = "speak"`) |
| OwO Hardware *(paused — post-MVP)* | `OwO Pad` (`RP2040`) & `OwO Terminal` (`ESP32-S3`) firmware & hardware stack (host broker `owo-hw-broker` ships in `owo-core`) |
| `OwO-Workshop/owo-macros` | Native Swift `CGEventTap` + `hw.input.key` macro router (`service_id = "macros"`) |
| `OwO-Workshop/owo-harness` | Layer 0 agent harness, rules, skills, and workflow tooling (`service_id = "harness"`) |
| `OwO-Workshop/homebrew-owo` | Homebrew tap and release bottling |

---

## Contract 1: `owo-component.json` v2 (Drop-In Manifest)

A product installs its drop-in component manifest under `~/.owo/global/components/<service_id>.json` (`$OWO_HOME/global/components/`) and triggers `service.*` `component.rescan` (or `owo` startup discovery).

### Required & Standard Fields

| Field | Contract | Notes |
|---|---|---|
| `schema_version` | Integer (`2`) | Identifies `owo-component` v2 manifest format. |
| `service_id` | `^[a-z0-9][a-z0-9-]{0,31}$` | **No `_` allowed** (reserved as MCP `owo_<service>_<action>` delimiter). |
| `launch` | Prefix-relative executable & args | Resolved relative to the installed component root (never hardcoded absolute user/machine paths per `ADR-0002`). |
| `storage.sqlite_dbs[]` | List of product SQLite DB specs | Paths under `~/.owo/products/<service_id>/`; each DB owner creates an atomic `VACUUM INTO <db>.pre-v<N>.bak` snapshot and updates `db-versions.json` before any schema migration so offline `owo rollback` can validate SQLite header bytes `[60..64]` (`user_version`) and restore safely. |
| `doctor` | Prefix-relative health/repair hook | Integrates with `owo doctor` and `owo doctor --fix` with 3-part plain-English errors (`Error` / `Cause` / `Fix`). |
| `icon_rel` | Prefix-relative SVG/PNG asset | Self-hosted icon asset (`0` external URLs) rendered by `OwO Mux`. |
| `settings_meta` | Optional `x-owo-*` schema metadata | Declares default config keys and UI hints without editing `OwO Mux` or `owod`. |
| `host_id` | Optional string (`"local"` default) | Reserved for future remote hosts (`"local"` and `"all"` are reserved); remote transport is isolated behind signed Zone B2 `libexec/owo-ssh-bridge`. |

### Forward-Tolerance & Activation

- **Unknown-field tolerance:** Schema parsers retain unknown fields (`#[serde(flatten)] extra` in Rust DTOs) so newer manifests remain readable by older components.
- **Explicit third-party activation:** Third-party plugins remain inactive until explicitly enabled via `owo plugin enable <service_id>`.
- **Example `owo-component.json` v2:**

```json
{
  "schema_version": 2,
  "service_id": "synth",
  "version": "2.0.0",
  "launch": {
    "bin_rel": "bin/owo-synthd",
    "args": ["--owod-sock", "${OWO_HOME}/global/run/owod.sock"]
  },
  "storage": {
    "sqlite_dbs": [
      {
        "name": "synth.db",
        "rel_path": "synth.db",
        "schema_version": 1
      }
    ]
  },
  "doctor": {
    "bin_rel": "bin/owo-synth-doctor",
    "supports_fix": true
  },
  "icon_rel": "assets/synth-icon.png",
  "settings_meta": {
    "x-owo-scope": "product",
    "properties": {
      "synth.polyphony": {
        "type": "integer",
        "minimum": 1,
        "maximum": 64,
        "default": 8,
        "x-owo-widget": "slider"
      }
    }
  }
}
```

---

## Contract 2: `AbilityManifest` v2 (`macro_layers[]`, `surfaces[]`, `x-owo-*`)

When your daemon connects to `owod.sock` and completes `hello`, it registers its live capabilities with `service.register` (wire method `register` in `owo-ctl`) carrying an `AbilityManifest`.

### Naming & Forward-Tolerance Rules

- **Ban `_` in `service_id`:** `CHARTER.md` §10 and `is_valid_service_id` in `crates/owo-ctl/src/model.rs` ban underscores in `service_id` (`^[a-z0-9][a-z0-9-]{0,31}$`) so MCP tool names (`owo_<service>_<action>`) remain unambiguous.
- **Forward tolerance:** `AbilityManifest` v2 DTOs include `#[serde(flatten)] extra` and open enums with `Unknown(String)` variants so new capabilities do not break older peers.
- **MCP sanitization:** `owo mcp` exposes every declared command as `owo_<service>_<action>` and sanitizes third-party tool names and descriptions before passing them to coding agents.

### Manifest Sections

1. **`commands[]` (`CommandSpec`, max 256):**
   - `name`: `<service_id>.<action>` (`^[a-z0-9][a-z0-9-]{0,31}\.[a-z][a-z0-9_]{0,63}$`).
   - `description`: 1..=512 chars plain-English summary.
   - `input_schema` / `output_schema`: JSON Schema objects (`additionalProperties: false` recommended).
   - `risk_tier`: `read_only` | `write` | `privileged` | `physical`.
   - `requires_approval`: boolean advisory UI metadata (policy enforcement stays in `owod` / MCP policy).
   - `async_job`, `idempotent`, `deprecated`, `since_version`, plus v2 `reversibility` metadata.
2. **`events[]` (`EventSpec`, max 128):**
   - `topic`: `<service_id>.<subtopic>` (2..=4 dot-separated segments, `<= 64` bytes).
   - `description` (1..=256 chars) and optional `payload_schema`.
3. **`surfaces[]` (`SurfaceSpec`, max 64):**
   - Declares visual surfaces (`surface`, optional `path`, `title`, `description`, `route_params[]`).
   - Any registered surface automatically wires `owo capture <surface>` and the in-process headless render/input parity seam (`<surface>.capture` and `<surface>.inject` accepting `InputEvent[]` + deterministic `Clock` `advance_ms`).
   - `<surface>.capture` writes an atomic `0600` PNG into `~/.owo/global/captures/` (never inside volatile `run/`, rejecting `..` and symlinks) and returns `{ png_path, width, height, scale, sha256, skin, display_mode, render_ms, layout_rects? }`.
4. **`macro_layers[]` (v2):**
   - Declares `StateTable`-triggered `OwO Macros` context layers (`0 ms` down lag when active).
   - Bound by renewable `ttl_ms` leases and `EVFILT_PROC` auto-pop so layers never wedge if the owning daemon exits or hangs.
5. **`x-owo-*` Hints:**
   - `x-owo-scope` (e.g., `"global"` | `"product"`) and `x-owo-widget` (e.g., `"toggle"`, `"slider"`, `"select"`, `"secret"`) inside JSON Schemas let `OwO Mux` render product settings dynamically and enforce fail-closed rejection of raw values on `secret`-typed keys.

### Example `service.register` (`AbilityManifest` v2)

```json
{
  "service_id": "synth",
  "version": "2.0.0",
  "pid": 51234,
  "capabilities": ["commands", "events", "state", "ui_surface"],
  "abilities": {
    "commands": [
      {
        "name": "synth.set_voice_count",
        "description": "Update active polyphony voices and publish new synth state.",
        "input_schema": {
          "type": "object",
          "additionalProperties": false,
          "required": ["voices"],
          "properties": {
            "voices": {
              "type": "integer",
              "minimum": 1,
              "maximum": 64,
              "x-owo-scope": "product",
              "x-owo-widget": "slider"
            }
          }
        },
        "output_schema": {
          "type": "object",
          "additionalProperties": false,
          "required": ["voices"],
          "properties": {
            "voices": { "type": "integer", "minimum": 1 }
          }
        },
        "risk_tier": "write",
        "requires_approval": false,
        "idempotent": true
      }
    ],
    "events": [
      {
        "topic": "synth.state.changed",
        "description": "Emitted when synthesizer engine state transitions."
      }
    ],
    "surfaces": [
      {
        "surface": "synth",
        "path": "patch-bay",
        "title": "OwO Synth",
        "description": "Drop-in synthesizer UI surface."
      }
    ],
    "macro_layers": [
      {
        "layer_id": "synth.perform",
        "when_state": { "service_id": "synth", "key": "status", "summary_state": "working" },
        "ttl_ms": 5000
      }
    ]
  }
}
```

---

## Contract 3: `0600` `AF_UNIX` `owod`-Only Routing

All product daemons, UIs, CLIs, and MCP bridges connect **outbound-only** to the single control-plane socket:

- **Socket path:** `resolve_socket_path()` resolves `~/.owo/global/run/owod.sock` (`$OWO_HOME/global/run/owod.sock`, overridable via `$OWO_CTL_SOCK`) inside a `0700` directory with `0600` socket permissions, falling back to macOS `confstr(_CS_DARWIN_USER_TEMP_DIR)` if the path exceeds `MAX_SUN_PATH_BYTES = 103` bytes.
- **Zero side sockets:** Products MUST NOT bind secondary Unix sockets or HTTP listeners. `RegisterParams::direct_socket_path` / `unix_path` is removed in v2 (`CHARTER.md` §10.2).

### Kernel Peer Authentication & Framing

1. **Fail-closed peer verification (`crates/owo-ctl/src/peer.rs` + v2 `owod`):** Every `AF_UNIX` connection verifies `getpeereid`, `LOCAL_PEERPID`, and `LOCAL_PEERTOKEN` (32-byte Mach `audit_token_t`, rejecting all-zero and `INVALID_AUDIT_TOKEN = [u32::MAX; 8]`) into `VerifiedPeer { euid, egid, pid, pidversion, audit_token }`. Server-side `accept_verified` fails closed on UID mismatch while client-side `verify_client_peer_with_policy` handles cold `launchd` `pid == 1` activation cleanly; v2 `owod` adds `(owner_pid, pidversion)` lease stamping and `from_launchd_fd()` socket handoff (`CHARTER.md` §10.5).
2. **Wire framing (`crates/owo-ctl/src/codec.rs` + v2 `owod`):**
   - `u32 BE` length prefix (`1..=MAX_FRAME_BYTES`, `262_144` bytes) + UTF-8 JSON payload (`MAX_JSON_DEPTH = 64`).
   - v2 `owod` forwards hot-path RPC payloads via zero-parse `serde_json::value::RawValue` framing (`CHARTER.md` §7).
3. **Mandatory frame #1 `hello` handshake:**
   - Completes within `HANDSHAKE_TIMEOUT_MS = 2_000` ms.
   - Negotiates `features[]` intersection (`"scm_rights"` is strictly gated to direct local sockets).
   - `ping_interval_ms = 0` is supported and default for macOS App Nap compatibility (`CHARTER.md` §10.6; `HelloResult::validate` accepts `0` or `1_000..=60_000`).
4. **Out-of-band bulk data (`stream.open`):**
   - Bulk audio, video, PTY, or frame streams negotiate `fd` (`SCM_RIGHTS` passing `socket` | `shm` | `blob`) or `inband` only.
   - `owod` brokers authorization and exits the data path (`0%` hub CPU).
5. **Loop, timeout, and sleep/wake resilience:**
   - `service.call` carries `call_stack` (cycle guard failing closed with `CycleDetected` per `CHARTER.md` §6), `deadline_unix_ms`, and `reaction_depth == 0` guardrails.
   - Timers use monotonic `CLOCK_UPTIME_RAW` with a `3s` wake grace window and `1.5s` boot-reconcile window.
   - Hung daemons face on-demand `2s` eviction; `hub.draining` + `{ hub_epoch, since_seq }` lets surviving daemons reconnect seamlessly across `launchd` upgrades.

---

## Contract 4: Functional State Ownership (`StateTable`)

OwO v2 separates **read-only state projections** from **action-only mutation**:

1. **Pure reducer pattern:** Model every product state transition as:
   ```text
   action(state, input) -> (next_state, effects)
   ```
2. **Owner-only writes (`state.publish`):**
   - Only the owning `service_id` may call `state.publish` for its keys (`service_id`, `key`, optional `summary_state` in `idle | thinking | working | happy | alert | sleeping`, and JSON `payload <= 4_096` bytes).
   - `owod` stamps `updated_at_unix_ms` and retains the latest snapshot in `StateTable`, emitting `state.delta` to subscribers and auto-cleaning entries via `EVFILT_PROC` when the owner exits.
3. **Read-only to everyone else (`state.get` / `state.watch`):**
   - `OwO Mux`, `owo` CLI, `owo mcp`, `OwO Macros`, and sibling products read state via `state.get` and `state.watch`.
   - Any cross-owner `state.publish` fails closed (`FORBIDDEN` per `CHARTER.md` §3 / `ErrorCode::PolicyDenied`).
4. **Action-only mutation (`service.call`):**
   - Callers never mutate `StateTable` directly. To change a product's state, invoke a declared command in its `AbilityManifest` via `service.call`; the product validates input, executes the transition, and publishes the updated projection.

---

## Contract 5: `owo-log` + Deterministic Replay

Every control-plane action, state change, and diagnostic record flows through the unified logging and replay bus:

1. **Non-blocking `log.emit` hot path:**
   - Daemons emit structured log events via `log.emit` (using `notify` framing into a bounded lock-free MPSC ring, `< 20 us` p99 budget).
   - `owod` flushes batches every `50 ms` into `~/.owo/global/db/owo-log.db` (`0600`, SQLite FTS5), enforced at a `64 MiB` ceiling (`DEFAULT_LOG_DB_MAX_BYTES = 64 * 1024 * 1024` in `crates/owod/src/log_store.rs`) with incremental vacuum.
2. **`log.query` & `log.subscribe`:**
   - Agents, CLI (`owo log`), and UI query historical records over FTS5 via `log.query` or stream live records via `log.subscribe`.
   - Slow subscribers receive `log.lagged` from drop-oldest rings rather than stalling `owod`.
   - Subscribers MUST enforce self-log suppression so observing `log.*` never triggers recursive `service.call` feedback loops.
3. **Local structured JSONL fallback (`owo_ctl::logging::OwoLogger`):**
   - Before `owod` connects (or during bootstrap/doctor), `OwoLogger` writes `ADR-0002`-redacted JSONL to `0700` dir / `0600` `O_NOFOLLOW` files (`default_log_dir()` resolves `$OWO_HOME/global/logs` unless `log_dir` is overridden) with `OWO_LOG` level overrides (`trace|debug|info|warn|error|off`) and size-based rotation.
4. **Deterministic replay & Genesis config history:**
   - Every routed message/event carries `(hub_epoch, seq: u64)`.
   - Recorded streams feed a pure `step(state, event)` reducer powering both `owo replay` and the `⌘M ×2` Wire Inspector (`< 1 ms` replay).
   - Every `config.set` / `config.import_batch` increments `config_rev` in `owo.db` (`config_kv` + `config_history`) with `origin_client_id` echo suppression and `batch_id` undo (`owo config undo`, `owo config rollback`).

---

## 4-Tier TDD Test Recipe

Write tests before implementation (`RULE-030`) and maintain workspace clippy ceilings (`unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"`).

### Tier 1 — Unit (Every Save)

- Test pure reducers `action(state, input) -> (next_state, effects)`, schema/manifest validators, codec framing, and edge boundaries (`PROG-020`) in memory.
- Use `owo_ctl::sim` seams (`#[cfg(any(test, feature = "sim"))]`) rather than real clocks, sockets, or sleep:
  - `SimClock` (`Clock` trait) for deterministic timeouts, leases, and double-tap/hold windows.
  - `InMemoryTransport` (`CtlTransport` trait), `InMemoryListener` (`CtlListener` trait), and `SimPeerAuth` (`PeerAuth` trait) for protocol state machines.
- If using `aarch64` NEON or `core::arch::asm!`, assert exact equivalence against a safe Rust reference implementation on identical inputs.

### Tier 2 — Integration (Every PR)

- Spawn your compiled binary against a real `0600` `AF_UNIX` `owod.sock` in an isolated `$TMPDIR` `$OWO_HOME` (`0700`).
- Verify end-to-end: `hello` -> `register` (`AbilityManifest`) -> `state.publish` -> `state.get`/`state.watch` -> `service.call` -> `stream.open` -> `log.emit`/`log.query` -> `owo doctor`.
- Assert exact typed error codes (`ErrorCode`) and unchanged state on unauthorized or malformed calls (sim-vs-real drift check).

### Tier 3 — Sim / Soak (Every PR Saved Seeds + Pre-Release Long Runs)

- Drive the full product + `owod` graph from a single deterministic seed over `SimClock` and simulated faults:
  - Inject hung-daemon `2s` eviction, sleep/wake `3s` grace boundaries, `hub.draining` reconnects with `{ hub_epoch, since_seq }`, dropped stream frames (`log.lagged`), and cycle attempts (`CycleDetected`).
  - Run a calm recovery phase with faults off and assert every predicate in your crate README's `## Invariants` section holds.
  - Print the seed on every run and save every failing seed as a Tier 1/Tier 3 regression test.

### Tier 4 — Agent Fuzzing (Pre-Release Verification)

- Exercise the built product strictly through public agent entry points with zero special test backdoors:
  - CLI (`owo ...` JSON output), MCP tools (`owo_<service>_<action>`), and visual surface parity (`<surface>.inject` with `InputEvent[]` + `advance_ms`, followed by `<surface>.capture` verifying `layout_rects`, `sha256`, and `0600` PNG output).
- Any panic, hung daemon, broken invariant, or `ADR-0002` leak is a failure; convert every reproduction into a saved lower-tier regression test.

---

## Zone B1 Zero-Network & `ADR-0002` Verification

Before opening or merging any PR, verify all architectural boundaries locally using the workspace CI script:

1. **Zero-Network Compliance (Zone B1):**
   - Core and Zone B1 binaries MUST NOT depend directly or transitively on HTTP/network client or server crates (`reqwest`, `hyper`, `ureq`) and MUST carry zero network entitlements.
   - `crates/owo-cli` MUST NOT depend on `rusqlite` (it routes commands over `owod.sock`; offline `owo rollback` parses SQLite header bytes `[60..64]` directly).
   - Check with `cargo tree -p <pkg> --prefix none`.
2. **Zero Personal or Machine Paths (`ADR-0002`):**
   - Never commit personal usernames, home directories, external volume mounts, or hardcoded package-manager prefixes in code, fixtures, schemas, docs, or logs.
   - Use `$OWO_HOME`, `~/.owo/`, `$TMPDIR`, or prefix-relative paths (`bin_rel`, `icon_rel`, `rel_path`) instead.
3. **Required Verification Commands:**

```bash
test -s docs/new-product-guide.md && bash scripts/ci.sh
```

`scripts/ci.sh` enforces all 8 workspace gates:
1. `cargo test --workspace --locked --all-features`
2. `cargo clippy --workspace --locked --all-targets --all-features -- -D warnings` (`unwrap_used`, `expect_used`, `panic` denied)
3. Schema & workspace `owo-component.json` manifest validation (`python3 scripts/validate-schemas.py`)
4. Micro-benchmark smoke gate (`cargo bench -p owo-mux --locked --bench buddy_sprites_bench -- --test`)
5. `.app` bundle layout checks (`python3 -B scripts/package-owo.py package --product <id> --check --no-sign`)
6. Zero `rusqlite` in `crates/owo-cli`
7. Zero HTTP/network crates (`reqwest`, `hyper`, `ureq`, `surf`, `isahc`, `awc`) and zero `std::net::` in all 9 Zone B1 crates (`owod`, `owo-ctl`, `owo-packs`, `owo-buddyd`, `owo-hw-broker`, `owo-stats`, `owo-mux`, `owo-authd`, `owo-ptyd`)
8. `ADR-0002` regex scan across all tracked non-binary files (`git ls-files`)
