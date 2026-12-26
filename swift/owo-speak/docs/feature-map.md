# Speak menu bar

The 16 pt voice waveform shows the current Speak state in both native and biome modes.

| What you see | Meaning |
| --- | --- |
| Five rounded strokes | Ready, or no active recording |
| Accent dot | Listening for dictation |
| Red dot and timer | Recording a meeting. Reduce Motion keeps the dot steady. |

Click the waveform to toggle Studio. Right-click for dictation, meetings, Open OwO Speak and Quit.
The waveform displays state only. The existing dictation and meeting handlers send actions via OwO Control.

Run `swift test --filter SpeakStudioAndMenuBarTests` on macOS to check the rendered waveform at 1× and 2×, menu labels and the Studio toggle.

## Virtual camera and permissions

Click the waveform and open **Settings**. On first launch Speak shows Settings if audio permissions are missing. Choose **Allow** for microphone and speech recognition to dictate. Accessibility enables global shortcuts and automatic paste. Use **Settings** to open the corresponding macOS privacy pane after a denial. A restricted permission needs the Mac administrator. Return to Speak to recheck. Reopen Speak if macOS asks.

1. Install the signed, full **OwO Speak.app** in **Applications**. The SwiftPM bundle has no camera extension. An unsigned Xcode build verifies packaging only.
2. Choose **Allow** for Camera. After macOS grants access, click **Enable** beside Virtual Camera. If approval is pending, use **Approve** and enable the camera extension under **General → Login Items & Extensions**. Restart if macOS requests it.
3. Turn on **Camera Overlay**. With no video clients, Speak should report zero subscribers and no capture.
4. In QuickTime Player, open **File → New Movie Recording**. Choose **OwO Speak Camera** in the camera menu and check the preview without starting a recording. With no other client open, check that closing the preview stops capture. If the camera is missing, restart the video app after approval.

| Studio | CLI | MCP |
| --- | --- | --- |
| Read setup and overlay state | `owo speak camera_status` | `owo_speak_camera_status` |
| Request permission or extension (canonical) | `owo speak request_permission --json '{"permission":"camera","mode":"auto"}'` | `owo_speak_request_permission` |
| Allow, Settings, Enable, Approve or Retry (alias) | `owo speak setup_request --json '{"target":"camera"}'` | `owo_speak_setup_request` |
| Camera Overlay | `owo speak camera_overlay_set --json '{"enabled":true}'` | `owo_speak_camera_overlay_set` |

Speak also publishes the unified `StateTable` key `permissions` (`schema_version: 1`, `service_id: "speak"`) covering `microphone`, `speech`, `accessibility`, `camera`, and `camera_extension` so `OwO Mux ⌘M` and `owo doctor` inspect permission readiness without triggering OS prompts.

Use the same JSON arguments for MCP. Targets are `microphone`, `speech`, `accessibility`, `camera` and `camera_extension`. Modes for `request_permission` are `auto`, `prompt`, `open_settings`, and `recheck`. Use only targets in `setup.available_requests` for `setup_request`. A request acknowledges dispatch. macOS controls consent. Check `camera_status` or `permissions` StateTable again before any retry. A headless process without a setup owner reports `setup: null`.

`enabled` is the saved overlay switch. `setup.camera_ready` requires discovery of the virtual device and camera permission. It does not imply the physical camera is available or delivering frames. Check `setup.subscribers` and `setup.capturing` while the preview is open and verify the image visually.

Run `swift test --filter Camera` for synthetic frame delivery, permission transitions, invalid requests, timeout behavior, discovery, packaging and Studio tests. For more information see [Apple's camera extension guide](https://developer.apple.com/documentation/coremediaio/creating-a-camera-extension-with-core-media-i-o).
