# ADR: Hand-Rolled Apple Silicon Metal GPU Renderer for `owo-mux`

- **Status:** Accepted (Implemented)
- **Component:** `crates/owo-mux`
- **Supersedes:** Early GPUI specifications in `CHARTER.md` (Pillar 3 / Wave 3 Risk Gate) and `design-context/artifacts/v2-master.md`

## Context

Initial OwO Line v2 design docs specified GPUI for `OwO Mux`. During implementation, `crates/owo-mux` required:

1. Deterministic headless offscreen `MTLTexture` capture under `NSApplicationActivationPolicyProhibited` (zero focus steal, zero Screen Recording TCC, reliable CI readback on macOS runners; `CHARTER.md` §9).
2. Strict pixel and `layout_rects` parity between live display and headless capture driven from a single pure scene model.
3. Minimal binary footprint and strict Zone B1 zero-network compliance (`scripts/ci.sh` Gate 7), without pulling a large cross-platform UI framework or transitive dependencies.

## Decision

`crates/owo-mux` uses a hand-rolled Apple Silicon Metal GPU renderer (`MetalSceneRenderer`) paired with AppKit `NSWindow`/`CAMetalLayer` for live windows, offscreen `MTLTexture` for headless capture, and a pure CPU `SceneRasterTarget` fallback — with **zero `gpui` dependency** (`crates/owo-mux/Cargo.toml`).

## Implemented Architecture

- **Embedded MSL Renderer (`crates/owo-mux/src/metal_renderer.rs:1-13`):** `MetalSceneRenderer` compiles a single embedded Metal Shading Language (MSL) library once per renderer with four instanced premultiplied-alpha pipelines targeting `MTLPixelFormatBGRA8Unorm` (80):
  1. `SceneGlow` — analytical 3-stop radial falloff per fragment.
  2. `SceneQuad` — analytical SDF rounded rects, borders, outlines, bevels, and hard/soft drop shadows.
  3. `SceneSprite` — nearest-neighbor pixel-art blits backed by a bounded `RGBA8Unorm` (`16 MiB`) GPU shelf atlas plus a bounded LRU fallback for oversized sprites.
  4. `SceneText` — `0xProto` CoreText tight-cropped `R8Unorm` (`4 MiB`) alpha-mask glyph shelf atlas with physical-pixel clipping.
- **Live Window & CPU Fallback (`crates/owo-mux/src/main.rs:604-612, 2507-2597`):** `OwoMuxView` attaches a triple-buffered `CAMetalLayer` (`BGRA8Unorm`) driven by `MetalSceneRenderer` and falls back to CPU `SceneRasterTarget` + `CALayer` when Metal is unavailable.
- **Headless Capture & Parity (`crates/owo-mux/src/main.rs:2792-2867`, `crates/owo-mux/src/render_target.rs:1-10`):** `CaptureRenderTarget` implements `MuxRenderTarget` over `MetalSceneRenderer`, CPU `SceneRasterTarget`, and `--verify-parity` mean-absolute-diff checks against the same pure `RenderScene`.

## Consequences

- **Positive:** Zero `gpui` dependency, fast compile times, clean Zone B1 zero-network boundary, and guaranteed `100%` scene/layout parity across live display, headless offscreen GPU capture, and CPU fallback.
- **Trade-off:** `crates/owo-mux` owns its AppKit view/input bridge, CoreText glyph atlas, and Metal pipelines directly, verified by `boring_shell`, `v16_shell_integration`, and `--verify-parity` tests.
