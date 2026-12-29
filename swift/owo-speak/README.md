# OwO Speak

100% local, zero-network Apple Silicon voice dictation, meeting transcription, snippets, floating pill, menu-bar Studio Window, and sandboxed virtual camera overlay (`OwO Speak.app`) for macOS 15+.

## Install

### Homebrew

```bash
brew tap OwO-Workshop/owo
brew install --cask owo-speak
```

### Build from Source

Requires macOS 15+ (Apple Silicon) and Swift 6.0 / Xcode.

```bash
# Quick SwiftPM release build + app bundle (app + embedded XPC service)
# Pass --allow-adhoc on machines without a Developer ID / Apple Development cert, or --no-sign in CI.
swift build -c release
bash scripts/bundle-app.sh

# Full Xcode release build (app + embedded XPC service + sandboxed CMIOExtension)
bash scripts/build-release-app.sh --unsigned
```

For enterprise builds that clamp pixel biomes to clean minimal packs at compile time:

```bash
swift build -c release -Xswiftc -DNATIVE_MINIMAL_ONLY
```

## Capabilities

### Local Zero-Network ASR
- **`CoreMLANEASREngine`**: Apple Neural Engine / CoreML inference running inside an isolated XPC service (`dev.owo-workshop.owo-core-xpc`).
- **On-device fallback**: Falls back to macOS on-device `Speech.framework` recognition when CoreML models are unavailable.
- **Zone B1 zero-network guarantee**: Core audio and dictation sources make zero network calls, enforced in CI by blocking `URLSession`, `NWConnection`, and `CFStreamCreatePairWithSocketToHost` across `Sources/`.

### Floating Pill, Themes & Hotkeys
- **3-state Wispr Flow–style morphing pill**:
  - `76×10` minimized bar
  - `204×32` hover pill with quick **Dictate** / **Meeting** actions
  - `320×64` expanded live pill with an 8-band real-time audio waveform
- **Display themes (`display.biome`, default `minimal` + `display.color_scheme`, default `slate-dark`)**:
  - **Biome #1 (`minimal`) + 5 Built-in Color Schemes + Custom WCAG-AA Palettes**: `slate-dark`, `graphite`, `paper-light`, `nord-clean`, `high-contrast`, plus saved/custom palettes (`-DNATIVE_MINIMAL_ONLY` builds clamp to Biome #1 color schemes)
  - **10 Pixel `BiomePack`s**: `ancient-temple`, `space`, `christmas`, `cozy-studio`, `deep-ocean`, `sakura-shrine`, `cyber-arcade`, `enchanted-forest`, `fourth-of-july`, `halloween`
- **Global hotkeys**:
  - `⌘⇧D` — toggle dictation
  - Double-tap `⌘⇧D` — continuous dictation lock
  - Hold `Fn` — push-to-talk
  - `Esc` — cancel active dictation

### Menu Bar & Studio Window

When connected, the pill, hotkeys, menu and Studio send recording and history actions through OwO Control. Standalone mode uses the same local action handlers. Speak never repeats a rejected or timed-out Control action locally. Refresh history to check the result before retrying.

The dictation, meeting and snippet lists return a page that fits the 256 KiB Control frame. Pass each returned `next_offset` as `offset` until it is absent. An individual item larger than the page budget cannot be shown through this interface. Studio displays the affected category’s error and keeps other categories available.

- Native `NSStatusItem` menu-bar icon with instant dictation/meeting controls.
- Pinnable Variant C **Studio Window** with four tabs:
  - **Dictations** — browse transcripts, Copy/Delete, Start/End Dictation
  - **Meetings** — manage meeting sessions, Copy/Delete, Start/End Meeting
  - **Snippets** — create, edit, and delete voice-triggered text expansions
  - **Settings** — configure global Theme (`display.biome`), pill position, encryption, and virtual camera overlay

### Virtual Camera Overlay (`CMIOExtension`)

[Set up permissions, activate the camera and test a preview](docs/feature-map.md#virtual-camera-and-permissions).
- **`CameraOverlayCompositor`**: Metal-accelerated per-biome overlays (Biome #1 color schemes and all 10 pixel biomes) composited onto live video frames.
- **Sandboxed `OwO Speak Camera` system extension**: Sink→Source `CMIOExtension` (`dev.owo-workshop.owo-speak.camera-extension.systemextension`).
- **Demand-gated capture (`'owoc'`)**: Host webcam capture activates only while an external video app subscribes to `OwO Speak Camera` — **zero webcam LED when idle**.
- **Minimal extension entitlements & shared contract**: The `.systemextension` runs strictly under App Sandbox only (zero network, microphone, camera, or App Groups entitlements) and shares the compiled `SpeakCameraContract` library with `SpeakSkin` and `OwoSpeakApp`.

### Local Vault & `owod` Control Plane
- **Isolated local vault**: Stored under `~/.owo/products/speak/` (`0700` directories, `0600` files) for dictations, meetings, and snippets.
- **Snippets & trigger expansion**: Deterministic phrase-trigger replacement applied to transcripts.
- **Opt-in encryption**: `AES-256-GCM` `.owoe` vault encryption backed by macOS Keychain.
- **`owod` control plane (`OwodProductLink` / `OwoDaemonHost`)**: Exposes 28 `speak.*` RPC commands over `0600` `AF_UNIX` (`owod.sock`) — dictation, meetings, snippets, panel, skin, permissions, camera overlay, capture, inject, and status — plus lock-free `rms.f32x32.v1` shared-memory audio meter streaming (`4 KiB` seqlock slot over `SCM_RIGHTS`).

## Verification

```bash
# Full default suite (Biome #1 + 10 pixel BiomePacks)
swift test -Xswiftc -warnings-as-errors

# Clean minimal-only compile flag (clamps pixel biomes to native-minimal)
swift test -Xswiftc -DNATIVE_MINIMAL_ONLY -Xswiftc -warnings-as-errors

# Release build (warnings as errors)
swift build -c release -Xswiftc -warnings-as-errors

# Full Xcode bundle including CMIOExtension
bash scripts/build-release-app.sh --unsigned --version 2.0.0
```
